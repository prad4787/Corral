//! Back up and restore service data with each server's own tools.
//!
//! | Kind       | Formats                                  | Scope              |
//! |------------|------------------------------------------|--------------------|
//! | MySQL      | `.sql`, `.sql.gz` (mysqldump)            | one or all DBs     |
//! | PostgreSQL | `.sql`, `.sql.gz` (pg_dump/pg_dumpall),  | one or all DBs     |
//! |            | `.dump` (pg_dump custom format)          | one DB             |
//! | Valkey     | `.rdb` snapshot (valkey-cli --rdb)       | whole server       |
//! | MongoDB    | `.archive.gz` (mongodump, if installed)  | one or all DBs     |
//!
//! Backups are written to a hidden temporary file next to the destination
//! and renamed on success, so a failed backup never leaves a truncated file
//! that looks real. SQL travels through pipes, never argv.

use crate::manifest::Kind;
use crate::store::{self, Instance, ServicesFile};
use crate::{mysql, port_in_use, postgres};
use anyhow::{Context, bail};
use corral_core::paths::Paths;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    /// Plain SQL text.
    Sql,
    /// Gzip-compressed SQL text.
    SqlGz,
    /// `pg_dump -Fc`: compressed, restorable selectively with `pg_restore`.
    PgCustom,
    /// Valkey/Redis RDB snapshot.
    Rdb,
    /// `mongodump --archive --gzip`.
    MongoArchive,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Sql => "sql",
            Format::SqlGz => "sql.gz",
            Format::PgCustom => "dump",
            Format::Rdb => "rdb",
            Format::MongoArchive => "archive.gz",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Format::Sql => "SQL (.sql)",
            Format::SqlGz => "Compressed SQL (.sql.gz)",
            Format::PgCustom => "PostgreSQL custom (.dump)",
            Format::Rdb => "RDB snapshot (.rdb)",
            Format::MongoArchive => "Mongo archive (.archive.gz)",
        }
    }
    /// Whether this format can hold every database of the server at once.
    pub fn whole_server(self) -> bool {
        !matches!(self, Format::PgCustom)
    }
}

/// What the UI needs to offer a backup or restore for one instance.
#[derive(Debug, Serialize)]
pub struct Options {
    pub formats: Vec<FormatInfo>,
    /// User databases (empty when the kind has no per-database backups).
    pub databases: Vec<String>,
    /// False for Valkey: snapshots always contain the whole server.
    pub per_database: bool,
    /// Why backups are unavailable right now, if they are.
    pub unavailable: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct FormatInfo {
    pub id: Format,
    pub label: &'static str,
    pub extension: &'static str,
    pub whole_server: bool,
}

fn dist(paths: &Paths, inst: &Instance) -> PathBuf {
    store::dist_dir(paths, inst.kind, &inst.version)
}

fn tool(paths: &Paths, inst: &Instance, name: &str) -> PathBuf {
    dist(paths, inst).join("bin").join(name)
}

fn formats_for(kind: Kind) -> &'static [Format] {
    match kind {
        Kind::Mysql => &[Format::Sql, Format::SqlGz],
        Kind::Postgres => &[Format::Sql, Format::SqlGz, Format::PgCustom],
        Kind::Valkey => &[Format::Rdb],
        Kind::Mongodb => &[Format::MongoArchive],
    }
}

fn instance(paths: &Paths, name: &str) -> anyhow::Result<Instance> {
    Ok(ServicesFile::load(paths)?.get(name)?.clone())
}

fn ensure_running(name: &str, inst: &Instance) -> anyhow::Result<()> {
    if !port_in_use(inst.port) {
        bail!("{name} isn’t running. Start Corral and turn the service on first.");
    }
    Ok(())
}

pub async fn options(paths: &Paths, name: &str) -> anyhow::Result<Options> {
    let inst = instance(paths, name)?;
    let formats = formats_for(inst.kind)
        .iter()
        .map(|&f| FormatInfo {
            id: f,
            label: f.label(),
            extension: f.extension(),
            whole_server: f.whole_server(),
        })
        .collect();
    let running = port_in_use(inst.port);
    let mut unavailable = (!running)
        .then(|| format!("{name} isn’t running. Start Corral and turn the service on first."));
    if inst.kind == Kind::Mongodb && !tool(paths, &inst, "mongodump").is_file() {
        unavailable = Some(
            "MongoDB backups need the MongoDB Database Tools (mongodump), which Corral doesn’t install yet."
                .into(),
        );
    }
    let databases = if running {
        match inst.kind {
            Kind::Mysql => mysql::list_databases(paths, name, &inst).await?,
            Kind::Postgres => postgres::list_databases(paths, &inst).await?,
            Kind::Valkey | Kind::Mongodb => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok(Options {
        formats,
        databases,
        per_database: matches!(inst.kind, Kind::Mysql | Kind::Postgres),
        unavailable,
    })
}

/// Run a pipeline of commands (`a | b | c`). `input` feeds the first, the
/// last writes to `output`. Each stderr is collected on its own thread so a
/// chatty tool can never block the pipe.
fn pipeline(
    cmds: Vec<Command>,
    input: Option<std::fs::File>,
    output: Option<std::fs::File>,
) -> anyhow::Result<()> {
    let n = cmds.len();
    let mut children = Vec::with_capacity(n);
    let mut prev: Option<Stdio> = input.map(Stdio::from);
    for (i, mut c) in cmds.into_iter().enumerate() {
        c.stdin(prev.take().unwrap_or_else(Stdio::null));
        if i + 1 == n {
            match &output {
                Some(f) => c.stdout(Stdio::from(f.try_clone()?)),
                None => c.stdout(Stdio::null()),
            };
        } else {
            c.stdout(Stdio::piped());
        }
        c.stderr(Stdio::piped());
        let prog = c.get_program().to_string_lossy().into_owned();
        let mut child = c.spawn().with_context(|| format!("run {prog}"))?;
        if i + 1 < n {
            prev = Some(Stdio::from(child.stdout.take().expect("piped stdout")));
        }
        let mut err = child.stderr.take().expect("piped stderr");
        let reader = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = err.read_to_string(&mut s);
            s
        });
        children.push((prog, child, reader));
    }
    let mut failure = None;
    for (prog, mut child, reader) in children {
        let status = child.wait()?;
        let stderr = reader.join().unwrap_or_default();
        if !status.success() && failure.is_none() {
            let name = Path::new(&prog)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(prog);
            let tail: Vec<&str> = stderr.lines().rev().take(10).collect();
            failure = Some(format!(
                "{name} failed ({status}):\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            ));
        }
    }
    match failure {
        Some(f) => bail!(f),
        None => Ok(()),
    }
}

fn gzip_compress() -> Command {
    let mut c = Command::new("/usr/bin/gzip");
    c.arg("-c");
    c
}

fn gzip_decompress(file: &Path) -> Command {
    let mut c = Command::new("/usr/bin/gzip");
    c.arg("-dc").arg(file);
    c
}

fn mysql_defaults(paths: &Paths, name: &str) -> String {
    format!(
        "--defaults-file={}",
        store::conf_file(paths, name).display()
    )
}

fn pg_conn(c: &mut Command, paths: &Paths, name: &str, inst: &Instance) {
    c.args([
        "-h",
        "127.0.0.1",
        "-p",
        &inst.port.to_string(),
        "-U",
        "postgres",
    ]);
    if let Some(pw) = crate::auth::password(paths, name) {
        c.env("PGPASSWORD", pw);
    }
}

/// Write a backup to `dest`. `database: None` backs up every user database.
/// Returns the size of the written file in bytes.
pub async fn backup(
    paths: &Paths,
    name: &str,
    database: Option<&str>,
    format: Format,
    dest: &Path,
) -> anyhow::Result<u64> {
    let inst = instance(paths, name)?;
    ensure_running(name, &inst)?;
    if !formats_for(inst.kind).contains(&format) {
        bail!(
            "{} can’t be backed up as {}",
            inst.kind.label(),
            format.label()
        );
    }
    if let Some(db) = database
        && !mysql::valid_db_name(db)
    {
        bail!("invalid database name {db:?}");
    }
    if database.is_none() && !format.whole_server() {
        bail!("{} holds a single database; choose one", format.label());
    }
    // MySQL: name the databases explicitly so system schemas (and their
    // accounts) are never part of a backup.
    let mysql_all = match (inst.kind, database) {
        (Kind::Mysql, None) => {
            let dbs = mysql::list_databases(paths, name, &inst).await?;
            if dbs.is_empty() {
                bail!("{name} has no databases to back up");
            }
            dbs
        }
        _ => Vec::new(),
    };

    let mut cmds: Vec<Command> = Vec::new();
    match inst.kind {
        Kind::Mysql => {
            let mut c = Command::new(tool(paths, &inst, "mysqldump"));
            c.arg(mysql_defaults(paths, name)).args([
                "--single-transaction",
                "--routines",
                "--triggers",
                "--events",
                "--hex-blob",
                "--default-character-set=utf8mb4",
                "--set-gtid-purged=OFF",
            ]);
            match database {
                // No CREATE DATABASE / USE: restorable into any database name.
                Some(db) => {
                    c.arg(db);
                }
                None => {
                    c.arg("--databases").args(&mysql_all);
                }
            }
            cmds.push(c);
        }
        Kind::Postgres => {
            let mut c = match database {
                Some(db) => {
                    let mut c = Command::new(tool(paths, &inst, "pg_dump"));
                    pg_conn(&mut c, paths, name, &inst);
                    c.args(["-d", db]);
                    if format == Format::PgCustom {
                        c.arg("-Fc");
                    } else {
                        // Plain SQL that loads into any server and role setup.
                        // --clean: replaces the tables when they already exist.
                        c.args(["--no-owner", "--no-privileges"])
                            .args(["--clean", "--if-exists"]);
                    }
                    c
                }
                None => {
                    let mut c = Command::new(tool(paths, &inst, "pg_dumpall"));
                    pg_conn(&mut c, paths, name, &inst);
                    c
                }
            };
            c.arg("--no-password");
            cmds.push(c);
        }
        Kind::Valkey => {
            // valkey-cli writes the snapshot to a path itself.
            let tmp = partial_path(dest);
            let mut cli = tokio::process::Command::new(tool(paths, &inst, "valkey-cli"));
            if let Some(pw) = crate::auth::password(paths, name) {
                cli.env("REDISCLI_AUTH", pw);
            }
            let out = cli
                .args(["-h", "127.0.0.1", "-p", &inst.port.to_string(), "--rdb"])
                .arg(&tmp)
                .output()
                .await
                .context("run valkey-cli")?;
            if !out.status.success() || !tmp.is_file() {
                let _ = std::fs::remove_file(&tmp);
                bail!(
                    "valkey-cli failed: {}{}",
                    String::from_utf8_lossy(&out.stderr).trim(),
                    String::from_utf8_lossy(&out.stdout).trim()
                );
            }
            return finish(&tmp, dest);
        }
        Kind::Mongodb => {
            let bin = tool(paths, &inst, "mongodump");
            if !bin.is_file() {
                bail!("mongodump isn’t installed with this MongoDB");
            }
            let mut c = Command::new(bin);
            c.arg(format!("--uri=mongodb://127.0.0.1:{}", inst.port))
                .args(["--archive", "--gzip", "--quiet"]);
            if let Some(db) = database {
                c.arg(format!("--db={db}"));
            }
            cmds.push(c);
        }
    }
    if format == Format::SqlGz {
        cmds.push(gzip_compress());
    }

    let tmp = partial_path(dest);
    let file = std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let result = tokio::task::spawn_blocking(move || pipeline(cmds, None, Some(file))).await?;
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    finish(&tmp, dest)
}

fn partial_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "backup".into());
    dest.with_file_name(format!(".{name}.partial"))
}

fn finish(tmp: &Path, dest: &Path) -> anyhow::Result<u64> {
    let size = std::fs::metadata(tmp)?.len();
    if size == 0 {
        let _ = std::fs::remove_file(tmp);
        bail!("the backup came out empty");
    }
    std::fs::rename(tmp, dest).with_context(|| format!("save {}", dest.display()))?;
    Ok(size)
}

/// What a backup file holds, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detected {
    Sql,
    SqlGz,
    PgCustom,
    Rdb,
    /// gzip that is not SQL text, e.g. a Mongo archive.
    OtherGz,
}

pub fn detect(file: &Path) -> anyhow::Result<Detected> {
    let mut head = [0u8; 5];
    let n = std::fs::File::open(file)
        .with_context(|| format!("open {}", file.display()))?
        .read(&mut head)?;
    let head = &head[..n];
    let name = file.to_string_lossy().to_lowercase();
    Ok(if head.starts_with(b"PGDMP") {
        Detected::PgCustom
    } else if head.starts_with(b"REDIS") {
        Detected::Rdb
    } else if head.starts_with(&[0x1f, 0x8b]) {
        if !name.contains(".archive") {
            Detected::SqlGz
        } else {
            Detected::OtherGz
        }
    } else {
        Detected::Sql
    })
}

/// Restore `file` into the instance. For MySQL and PostgreSQL, `database`
/// names the target (created when missing); `None` replays a whole-server
/// backup that creates its own databases.
pub async fn restore(
    paths: &Paths,
    name: &str,
    database: Option<&str>,
    file: &Path,
) -> anyhow::Result<()> {
    let inst = instance(paths, name)?;
    if let Some(db) = database
        && !mysql::valid_db_name(db)
    {
        bail!("invalid database name {db:?}: use letters, digits, '_' and '-'");
    }
    let kind = detect(file)?;
    match inst.kind {
        Kind::Valkey => {
            if kind != Detected::Rdb {
                bail!("that file isn’t an RDB snapshot");
            }
            return restore_valkey(paths, name, &inst, file, Duration::from_secs(60)).await;
        }
        Kind::Mongodb => {
            ensure_running(name, &inst)?;
            let bin = tool(paths, &inst, "mongorestore");
            if !bin.is_file() {
                bail!("mongorestore isn’t installed with this MongoDB");
            }
            let mut c = Command::new(bin);
            c.arg(format!("--uri=mongodb://127.0.0.1:{}", inst.port))
                .arg(format!("--archive={}", file.display()))
                .args(["--gzip", "--drop", "--quiet"]);
            if let Some(db) = database {
                c.arg(format!("--nsInclude={db}.*"));
            }
            return run_blocking(vec![c], None).await;
        }
        Kind::Mysql | Kind::Postgres => ensure_running(name, &inst)?,
    }
    if matches!(kind, Detected::Rdb | Detected::OtherGz) {
        bail!("that file isn’t a SQL backup");
    }
    if inst.kind == Kind::Postgres && database.is_none() && kind != Detected::PgCustom {
        return restore_pg_cluster(paths, name, &inst, file, kind == Detected::SqlGz).await;
    }
    if let Some(db) = database {
        match inst.kind {
            Kind::Mysql => mysql::create_database(paths, name, &inst, db).await?,
            _ => postgres::create_database(paths, &inst, db).await?,
        }
    }

    let mut cmds = Vec::new();
    let mut input = None;
    match kind {
        Detected::SqlGz => cmds.push(gzip_decompress(file)),
        Detected::Sql => input = Some(std::fs::File::open(file)?),
        _ => {}
    }
    match (inst.kind, kind) {
        (Kind::Mysql, Detected::PgCustom) => bail!("that’s a PostgreSQL backup"),
        (Kind::Mysql, _) => {
            let mut c = Command::new(mysql::client(&dist(paths, &inst)));
            c.arg(mysql_defaults(paths, name))
                .arg("--default-character-set=utf8mb4");
            if let Some(db) = database {
                c.arg(db);
            }
            cmds.push(c);
        }
        (_, Detected::PgCustom) => {
            let db = database.context("choose the database to restore into")?;
            let mut c = Command::new(tool(paths, &inst, "pg_restore"));
            pg_conn(&mut c, paths, name, &inst);
            c.args(["-d", db, "--no-password", "--no-owner", "--no-privileges"])
                .args(["--clean", "--if-exists", "--exit-on-error"])
                .arg(file);
            cmds.push(c);
        }
        (_, _) => {
            let db = database.context("choose the database to restore into")?;
            let mut c = psql(paths, name, &inst, db);
            // One transaction: a failed restore leaves the database as it was.
            c.arg("--single-transaction");
            cmds.push(c);
        }
    }
    run_blocking(cmds, input).await
}

async fn run_blocking(cmds: Vec<Command>, input: Option<std::fs::File>) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || pipeline(cmds, input, None))
        .await?
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("extension \"") && msg.contains("is not available") {
                anyhow::anyhow!(
                    "{msg}\n\nThe backup uses a PostgreSQL extension that isn’t installed. \
                     Choose Install Extensions under PostgreSQL in Services, then restore again."
                )
            } else if msg.contains("psql failed") && msg.contains("already exists") {
                anyhow::anyhow!(
                    "{msg}\n\nThis backup can’t replace existing tables. \
                     Restore it into a new database instead."
                )
            } else {
                e
            }
        })
}

fn psql(paths: &Paths, name: &str, inst: &Instance, db: &str) -> Command {
    let mut c = Command::new(tool(paths, inst, "psql"));
    pg_conn(&mut c, paths, name, inst);
    c.args(["-X", "-q", "--no-password", "-v", "ON_ERROR_STOP=1"])
        .args(["-d", db]);
    c
}

/// Adapts `pg_dumpall` output line by line so it loads into a server that
/// already has some of its roles. (`psql` can't just ignore errors: real ones
/// would go unnoticed.) Table data passes through untouched.
struct ClusterDump {
    /// Before the first `\connect`, where the roles are.
    globals: bool,
    /// Inside `COPY … FROM stdin` data.
    copy: bool,
}

impl ClusterDump {
    fn new() -> Self {
        Self {
            globals: true,
            copy: false,
        }
    }

    /// The line to send to psql instead of `line`, and the database it creates.
    fn line(&mut self, line: &[u8]) -> (Option<String>, Option<String>) {
        let end = line.trim_ascii_end();
        if self.copy {
            self.copy = end != b"\\.";
            return (None, None);
        }
        if line.starts_with(b"COPY ") && end.ends_with(b" FROM stdin;") {
            self.copy = true;
        } else if line.starts_with(b"\\connect ") {
            self.globals = false;
        } else if let Ok(text) = std::str::from_utf8(end) {
            if let Some((db, _)) = text.strip_prefix("CREATE DATABASE ").and_then(pg_ident) {
                return (None, Some(db));
            }
            if self.globals {
                return (Self::role(text), None);
            }
        }
        (None, None)
    }

    fn role(text: &str) -> Option<String> {
        if let Some((role, _)) = text.strip_prefix("CREATE ROLE ").and_then(pg_ident) {
            return Some(format!(
                "DO $corral$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = {}) \
                 THEN {text} END IF; END $corral$;\n",
                postgres::lit(&role)
            ));
        }
        // Keep this server's own admin accounts: taking over the password in
        // the backup would lock Corral out.
        let (role, rest) = text.strip_prefix("ALTER ROLE ").and_then(pg_ident)?;
        (matches!(role.as_str(), "postgres" | "root") && rest.starts_with(" WITH "))
            .then(|| "\n".into())
    }
}

/// Split a leading, possibly quoted, identifier off `s`.
fn pg_ident(s: &str) -> Option<(String, &str)> {
    let Some(quoted) = s.strip_prefix('"') else {
        let n = s.find([' ', ';'])?;
        return (n > 0).then(|| (s[..n].to_string(), &s[n..]));
    };
    let mut name = String::new();
    let mut chars = quoted.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '"' {
            name.push(c);
        } else if chars.next_if(|&(_, n)| n == '"').is_some() {
            name.push('"');
        } else {
            return Some((name, &quoted[i + 1..]));
        }
    }
    None
}

/// Feed every line of a (gzipped) file to `f` until it returns false.
fn each_line(
    file: &Path,
    gz: bool,
    mut f: impl FnMut(&[u8]) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let mut child = None;
    let input: Box<dyn Read> = if gz {
        let mut c = gzip_decompress(file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("run gzip")?;
        let out = c.stdout.take().expect("piped stdout");
        child = Some(c);
        Box::new(out)
    } else {
        Box::new(std::fs::File::open(file).with_context(|| format!("open {}", file.display()))?)
    };
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    let mut result = Ok(true);
    while matches!(result, Ok(true)) {
        line.clear();
        result = match input.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => f(&line),
            Err(e) => Err(e.into()),
        };
    }
    drop(input); // Ends gzip if we stopped early.
    if let Some(mut c) = child {
        let status = c.wait()?;
        if matches!(result, Ok(true)) && !status.success() {
            bail!("the backup file is damaged or incomplete");
        }
    }
    result.map(|_| ())
}

/// Names of the databases a `pg_dumpall` file creates.
fn cluster_databases(file: &Path, gz: bool) -> anyhow::Result<Vec<String>> {
    let mut dump = ClusterDump::new();
    let mut names = Vec::new();
    each_line(file, gz, |l| {
        names.extend(dump.line(l).1);
        Ok(true)
    })?;
    names.sort();
    names.dedup();
    Ok(names)
}

/// Load a `pg_dumpall` file through `psql`.
fn replay_cluster(mut psql: Command, file: &Path, gz: bool) -> anyhow::Result<()> {
    let mut child = psql
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("run psql")?;
    let mut stdin = std::io::BufWriter::new(child.stdin.take().expect("piped stdin"));
    let mut err = child.stderr.take().expect("piped stderr");
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = err.read_to_end(&mut s);
        String::from_utf8_lossy(&s).into_owned()
    });
    let mut dump = ClusterDump::new();
    let fed = each_line(file, gz, |l| {
        let replaced = dump.line(l).0;
        // psql stops reading at the first error, which it reports itself.
        Ok(stdin
            .write_all(replaced.as_ref().map_or(l, |r| r.as_bytes()))
            .is_ok())
    });
    let _ = stdin.flush();
    drop(stdin);
    let status = child.wait()?;
    let stderr = reader.join().unwrap_or_default();
    fed?;
    if !status.success() {
        bail!("psql failed ({status}):\n{}", stderr.trim());
    }
    Ok(())
}

/// Replay a whole-server backup. Databases it creates that already exist are
/// renamed out of the way first; they are dropped once everything has loaded
/// and put back if anything fails.
async fn restore_pg_cluster(
    paths: &Paths,
    name: &str,
    inst: &Instance,
    file: &Path,
    gz: bool,
) -> anyhow::Result<()> {
    let sql = async |s: String| postgres::run_sql(paths, name, inst, &s).await;
    let path = file.to_path_buf();
    let wanted = tokio::task::spawn_blocking(move || cluster_databases(&path, gz)).await??;
    let existing = postgres::list_databases(paths, inst).await?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();

    let mut aside: Vec<(String, String)> = Vec::new();
    let mut result = Ok(());
    for (i, db) in wanted.iter().filter(|d| existing.contains(d)).enumerate() {
        let old = format!("corral_old_{stamp}_{i}");
        aside.push((postgres::ident(db), postgres::ident(&old)));
        let moved = sql(format!(
            "ALTER DATABASE {db} ALLOW_CONNECTIONS false;\n\
             SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE datname = {l};\n\
             ALTER DATABASE {db} RENAME TO {old};\n",
            l = postgres::lit(db),
            db = postgres::ident(db),
        ))
        .await;
        if let Err(e) = moved {
            // Still under its own name: nothing to put back.
            aside.pop();
            let _ = sql(format!(
                "ALTER DATABASE {} ALLOW_CONNECTIONS true;",
                postgres::ident(db)
            ))
            .await;
            result = Err(e.context(format!("setting the current {db} aside")));
            break;
        }
    }
    let loading = result.is_ok();
    if loading {
        let cmd = psql(paths, name, inst, "postgres");
        let path = file.to_path_buf();
        result = tokio::task::spawn_blocking(move || replay_cluster(cmd, &path, gz)).await?;
    }

    if let Err(e) = result {
        let mut undo = String::new();
        if loading {
            for db in &wanted {
                undo += &format!(
                    "DROP DATABASE IF EXISTS {} WITH (FORCE);\n",
                    postgres::ident(db)
                );
            }
        }
        for (db, old) in &aside {
            undo += &format!(
                "ALTER DATABASE {old} RENAME TO {db};\nALTER DATABASE {db} ALLOW_CONNECTIONS true;\n"
            );
        }
        if let Err(u) = sql(undo).await {
            let kept: Vec<_> = aside.iter().map(|(d, o)| format!("{d} is {o}")).collect();
            return Err(e.context(format!(
                "the restore failed and the previous databases could not be put back ({u}). \
                 They are kept under other names: {}",
                kept.join(", ")
            )));
        }
        return Err(e);
    }
    // Only drop an old database once its replacement is really there.
    let now = postgres::list_databases(paths, inst).await?;
    for (db, old) in &aside {
        let replaced = now.iter().any(|n| postgres::ident(n) == *db);
        sql(if replaced {
            format!("DROP DATABASE {old};")
        } else {
            format!(
                "ALTER DATABASE {old} RENAME TO {db};\nALTER DATABASE {db} ALLOW_CONNECTIONS true;"
            )
        })
        .await?;
    }
    Ok(())
}

/// Stop Valkey, swap in the snapshot (keeping the old one as
/// `dump.rdb.before-restore`), then start it again if it was on. Whatever
/// fails, the service is turned back on with its current data.
async fn restore_valkey(
    paths: &Paths,
    name: &str,
    inst: &Instance,
    file: &Path,
    stop_timeout: Duration,
) -> anyhow::Result<()> {
    let data = store::data_dir(paths, name);
    std::fs::create_dir_all(&data)?;
    // Copy while the server still runs: an unreadable file or a full disk
    // shows up before anything is touched.
    let incoming = data.join("dump.rdb.incoming");
    if let Err(e) = std::fs::copy(file, &incoming) {
        let _ = std::fs::remove_file(&incoming);
        return Err(e).with_context(|| format!("copy {}", file.display()));
    }
    let set_enabled = |on: bool| -> anyhow::Result<()> {
        let mut f = ServicesFile::load(paths)?;
        f.set_enabled(name, on)?;
        f.save(paths)?;
        Ok(())
    };
    let result = async {
        if inst.enabled {
            set_enabled(false)?;
        }
        let deadline = tokio::time::Instant::now() + stop_timeout;
        while port_in_use(inst.port) {
            if tokio::time::Instant::now() >= deadline {
                bail!("{name} didn’t stop, so nothing was restored; try again");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // Valkey writes its own snapshot while exiting; let it finish.
        tokio::time::sleep(Duration::from_millis(500)).await;
        swap_snapshot(&data, &incoming)
    }
    .await;
    let _ = std::fs::remove_file(&incoming);
    let restarted = if inst.enabled {
        set_enabled(true)
    } else {
        Ok(())
    };
    result.and(restarted)
}

/// Put `incoming` in place as `dump.rdb`, or leave the current one there.
fn swap_snapshot(data: &Path, incoming: &Path) -> anyhow::Result<()> {
    let target = data.join("dump.rdb");
    let previous = data.join("dump.rdb.before-restore");
    let had = target.exists();
    if had {
        std::fs::rename(&target, &previous)?;
    }
    if let Err(e) = std::fs::rename(incoming, &target) {
        if had {
            std::fs::rename(&previous, &target)?;
        }
        return Err(e).context("put the snapshot in place");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats() {
        let t = tempfile::tempdir().unwrap();
        let w = |n: &str, b: &[u8]| {
            let p = t.path().join(n);
            std::fs::write(&p, b).unwrap();
            p
        };
        assert_eq!(
            detect(&w("a.sql", b"-- MySQL dump")).unwrap(),
            Detected::Sql
        );
        assert_eq!(
            detect(&w("a.dump", b"PGDMP\x01")).unwrap(),
            Detected::PgCustom
        );
        assert_eq!(detect(&w("a.rdb", b"REDIS0011")).unwrap(), Detected::Rdb);
        assert_eq!(
            detect(&w("a.sql.gz", &[0x1f, 0x8b, 8])).unwrap(),
            Detected::SqlGz
        );
        assert_eq!(
            detect(&w("m.archive.gz", &[0x1f, 0x8b, 8])).unwrap(),
            Detected::OtherGz
        );
    }

    #[test]
    fn pipeline_pipes_and_reports_failures() {
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("out.gz");
        let mut echo = Command::new("/bin/echo");
        echo.arg("hello");
        pipeline(
            vec![echo, gzip_compress()],
            None,
            Some(std::fs::File::create(&out).unwrap()),
        )
        .unwrap();
        let back = Command::new("/usr/bin/gzip")
            .arg("-dc")
            .arg(&out)
            .output()
            .unwrap();
        assert_eq!(back.stdout, b"hello\n");

        let e = pipeline(vec![Command::new("/usr/bin/false")], None, None).unwrap_err();
        assert!(e.to_string().contains("false failed"), "{e}");
    }

    #[test]
    fn partial_is_hidden_sibling() {
        let p = partial_path(Path::new("/x/y/db.sql.gz"));
        assert_eq!(p, Path::new("/x/y/.db.sql.gz.partial"));
    }

    #[test]
    fn cluster_dump_tolerates_existing_roles() {
        let mut d = ClusterDump::new();
        let (r, _) = d.line(b"CREATE ROLE \"we\"\"ird\";\n");
        let r = r.unwrap();
        assert!(r.contains(r#"rolname = 'we"ird'"#), "{r}");
        assert!(r.contains(r#"THEN CREATE ROLE "we""ird"; END IF"#), "{r}");
        // Admin accounts keep this server's password; other roles get theirs.
        let admin = d.line(b"ALTER ROLE postgres WITH SUPERUSER PASSWORD 'x';\n");
        assert_eq!(admin.0.as_deref(), Some("\n"));
        assert_eq!(
            d.line(b"ALTER ROLE shop WITH LOGIN PASSWORD 'x';\n").0,
            None
        );
        d.line(b"\\connect shop\n");
        assert_eq!(d.line(b"CREATE ROLE postgres;\n").0, None, "only globals");
    }

    #[test]
    fn cluster_dump_finds_databases_but_not_in_table_data() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("all.sql");
        std::fs::write(
            &f,
            b"CREATE DATABASE shop WITH TEMPLATE = template0;\n\\connect shop\n\
              COPY public.t (a) FROM stdin;\nCREATE DATABASE trap WITH x;\n\xff\n\\.\n\
              CREATE DATABASE \"my-app\" WITH TEMPLATE = template0;\n",
        )
        .unwrap();
        assert_eq!(cluster_databases(&f, false).unwrap(), ["my-app", "shop"]);
    }

    #[test]
    fn truncated_gzip_is_an_error() {
        let t = tempfile::tempdir().unwrap();
        let (f, gz) = (t.path().join("a.sql"), t.path().join("a.sql.gz"));
        std::fs::write(&f, "SELECT 1;\n".repeat(1000)).unwrap();
        let out = gzip_compress().arg(&f).output().unwrap().stdout;
        std::fs::write(&gz, &out).unwrap();
        cluster_databases(&gz, true).unwrap();
        std::fs::write(&gz, &out[..out.len() - 10]).unwrap();
        assert!(cluster_databases(&gz, true).is_err());
    }

    /// An enabled Valkey instance with data `old`, and a snapshot `new`.
    fn valkey(t: &Path, port: u16) -> (Paths, Instance, PathBuf) {
        let p = Paths::at(t);
        p.ensure().unwrap();
        let inst = Instance {
            kind: Kind::Valkey,
            version: "9.1.3".into(),
            port,
            enabled: true,
        };
        let mut f = ServicesFile::default();
        f.add("valkey", inst.clone()).unwrap();
        f.save(&p).unwrap();
        let data = store::data_dir(&p, "valkey");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("dump.rdb"), "REDIS old").unwrap();
        let snap = t.join("snap.rdb");
        std::fs::write(&snap, "REDIS new").unwrap();
        (p, inst, snap)
    }

    fn valkey_state(p: &Paths) -> (bool, String) {
        let data = store::data_dir(p, "valkey");
        assert!(!data.join("dump.rdb.incoming").exists());
        (
            instance(p, "valkey").unwrap().enabled,
            std::fs::read_to_string(data.join("dump.rdb")).unwrap(),
        )
    }

    #[tokio::test]
    async fn valkey_restore_swaps_and_keeps_previous() {
        let t = tempfile::tempdir().unwrap();
        let (p, _, snap) = valkey(t.path(), 39121);
        restore(&p, "valkey", None, &snap).await.unwrap();
        assert_eq!(valkey_state(&p), (true, "REDIS new".into()));
        let prev = store::data_dir(&p, "valkey").join("dump.rdb.before-restore");
        assert_eq!(std::fs::read_to_string(prev).unwrap(), "REDIS old");
    }

    #[tokio::test]
    async fn valkey_that_does_not_stop_is_turned_back_on() {
        let t = tempfile::tempdir().unwrap();
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (p, inst, snap) = valkey(t.path(), held.local_addr().unwrap().port());
        let wait = Duration::from_millis(300);
        let e = restore_valkey(&p, "valkey", &inst, &snap, wait)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("didn’t stop"), "{e}");
        assert_eq!(valkey_state(&p), (true, "REDIS old".into()));
    }

    #[tokio::test]
    async fn valkey_keeps_its_data_when_the_snapshot_cannot_be_used() {
        let t = tempfile::tempdir().unwrap();
        let (p, inst, _) = valkey(t.path(), 39122);
        let gone = t.path().join("gone.rdb");
        let wait = Duration::from_secs(1);
        restore_valkey(&p, "valkey", &inst, &gone, wait)
            .await
            .unwrap_err();
        assert_eq!(valkey_state(&p), (true, "REDIS old".into()));
        // The final rename failing puts the old snapshot back.
        swap_snapshot(&store::data_dir(&p, "valkey"), &gone).unwrap_err();
        assert_eq!(valkey_state(&p), (true, "REDIS old".into()));
    }
}
