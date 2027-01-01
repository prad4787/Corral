//! Backup → restore round trips against a real PostgreSQL server.
//!
//! Ignored by default: the first run downloads and compiles the PostgreSQL
//! release from the catalog (a few minutes), later runs reuse it.
//!
//! ```sh
//! cargo test -p corral-services --test postgres_restore -- --ignored
//! ```

use corral_core::paths::Paths;
use corral_services::backup::{Format, backup, restore};
use corral_services::manifest::{self, Kind};
use corral_services::store::{self, Instance, ServicesFile};
use corral_services::{auth, install, postgres, prepare};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const NAME: &str = "postgres";

struct Server {
    paths: Paths,
    inst: Instance,
    dir: tempfile::TempDir,
}

impl Server {
    /// A fresh cluster on a free port, sharing one compiled PostgreSQL.
    async fn start() -> Self {
        static BUILD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let release = manifest::find(Kind::Postgres, None).unwrap();
        let cache = Paths::at(Path::new(env!("CARGO_TARGET_TMPDIR")).join("services-cache"));
        let dist = {
            let _one_build = BUILD.lock().await;
            cache.ensure().unwrap();
            install(&cache, release).await.unwrap()
        };

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        paths.ensure().unwrap();
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let inst = Instance {
            kind: Kind::Postgres,
            version: release.version.into(),
            port,
            enabled: true,
        };
        let link = store::dist_dir(&paths, inst.kind, &inst.version);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dist, &link).unwrap();
        let mut file = ServicesFile::default();
        file.add(NAME, inst.clone()).unwrap();
        file.save(&paths).unwrap();
        prepare(&paths, NAME, &inst).await.unwrap();

        let s = Server { paths, inst, dir };
        let ok = s
            .pg_ctl()
            .args(["start", "-w", "-l"])
            .arg(s.dir.path().join("pg.log"))
            .arg("-o")
            .arg(format!(
                "-p {port} -c listen_addresses=127.0.0.1 -c unix_socket_directories=''"
            ))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(ok.success(), "server did not start");
        postgres::ensure_dev_roles(&s.paths, &s.inst).await.unwrap();
        s
    }

    fn bin(&self, tool: &str) -> PathBuf {
        store::dist_dir(&self.paths, self.inst.kind, &self.inst.version)
            .join("bin")
            .join(tool)
    }

    fn pg_ctl(&self) -> Command {
        let mut c = Command::new(self.bin("pg_ctl"));
        c.arg("-D").arg(store::data_dir(&self.paths, NAME));
        c
    }

    /// Run SQL in `db` with the stored password.
    fn sql(&self, db: &str, sql: &str) -> String {
        let out = Command::new(self.bin("psql"))
            .args(["-h", "127.0.0.1", "-U", "postgres", "-d", db, "-p"])
            .arg(self.inst.port.to_string())
            .args(["-XqtA", "-w", "-v", "ON_ERROR_STOP=1", "-c", sql])
            .env(
                "PGPASSWORD",
                auth::password(&self.paths, NAME).unwrap_or_default(),
            )
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{sql}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    async fn create(&self, db: &str) {
        postgres::create_database(&self.paths, &self.inst, db)
            .await
            .unwrap();
        self.sql(
            db,
            "CREATE TABLE users (id serial PRIMARY KEY, name text); \
             CREATE TABLE posts (id serial PRIMARY KEY, user_id int REFERENCES users); \
             INSERT INTO users (name) VALUES ('original'); INSERT INTO posts (user_id) VALUES (1);",
        );
    }

    fn names(&self, db: &str) -> String {
        self.sql(db, "SELECT string_agg(name, ',' ORDER BY id) FROM users")
    }

    async fn databases(&self) -> Vec<String> {
        postgres::list_databases(&self.paths, &self.inst)
            .await
            .unwrap()
    }

    async fn backup(&self, db: Option<&str>, format: Format) -> PathBuf {
        let f = self
            .dir
            .path()
            .join(format!("backup.{}", format.extension()));
        backup(&self.paths, NAME, db, format, &f).await.unwrap();
        f
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self
            .pg_ctl()
            .args(["stop", "-m", "immediate"])
            .stdout(Stdio::null())
            .status();
    }
}

#[tokio::test]
#[ignore = "compiles PostgreSQL on the first run"]
async fn one_database_replaces_existing_tables_and_loads_into_a_new_one() {
    let s = Server::start().await;
    s.create("shop").await;
    for format in [Format::Sql, Format::SqlGz, Format::PgCustom] {
        let f = s.backup(Some("shop"), format).await;
        s.sql("shop", "UPDATE users SET name = 'changed'");
        restore(&s.paths, NAME, Some("shop"), &f).await.unwrap();
        assert_eq!(s.names("shop"), "original", "{format:?}");
        let copy = format!("copy_{}", format.extension().replace('.', "_"));
        restore(&s.paths, NAME, Some(&copy), &f).await.unwrap();
        assert_eq!(s.names(&copy), "original", "{format:?}");
    }
}

#[tokio::test]
#[ignore = "compiles PostgreSQL on the first run"]
async fn all_databases_restore_onto_the_same_server() {
    let s = Server::start().await;
    s.create("shop").await;
    s.create("my-app").await;
    postgres::ensure_app_user(&s.paths, &s.inst, "shop", "shop_user", "secret-pw-1")
        .await
        .unwrap();
    for format in [Format::Sql, Format::SqlGz] {
        let f = s.backup(None, format).await;
        s.sql("shop", "UPDATE users SET name = 'changed'");
        s.sql("postgres", "DROP DATABASE \"my-app\"");
        restore(&s.paths, NAME, None, &f).await.unwrap();
        assert_eq!(s.names("shop"), "original");
        assert_eq!(s.names("my-app"), "original");
        assert_eq!(s.databases().await, ["my-app", "shop"], "nothing left over");
        let owner = "SELECT pg_get_userbyid(datdba) FROM pg_database WHERE datname = 'shop'";
        assert_eq!(s.sql("postgres", owner), "shop_user");
    }
}

#[tokio::test]
#[ignore = "compiles PostgreSQL on the first run"]
async fn all_databases_restore_onto_a_server_with_another_password() {
    let (a, b) = (Server::start().await, Server::start().await);
    a.create("shop").await;
    for (s, pw) in [(&a, "password-of-a"), (&b, "password-of-b")] {
        auth::set_password(&s.paths, NAME, Some(pw)).await.unwrap();
    }
    let f = a.backup(None, Format::Sql).await;
    restore(&b.paths, NAME, None, &f).await.unwrap();
    // Logs in with b's own password.
    assert_eq!(b.names("shop"), "original");
}

#[tokio::test]
#[ignore = "compiles PostgreSQL on the first run"]
async fn failed_restore_of_all_databases_puts_everything_back() {
    let s = Server::start().await;
    s.create("shop").await;
    let f = s.backup(None, Format::Sql).await;
    s.sql("shop", "UPDATE users SET name = 'current'");
    let mut dump = std::fs::read_to_string(&f).unwrap();
    dump.push_str("\nSELECT broken;\n");
    std::fs::write(&f, dump).unwrap();
    let e = restore(&s.paths, NAME, None, &f).await.unwrap_err();
    assert!(e.to_string().contains("broken"), "{e}");
    assert_eq!(s.names("shop"), "current");
    assert_eq!(s.databases().await, ["shop"]);
}
