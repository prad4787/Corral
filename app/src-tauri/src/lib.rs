//! Tauri shell. Kept deliberately thin: every command delegates to
//! `corral-core` / `corral-engine` / `corral-services`, the same code the CLI uses.

use corral_core::php::{self, PhpVersion};
use corral_core::sites::{Registry, Site};
use corral_core::{Config, Paths};
use corral_engine::{install, orphans};
use corral_services::store::ServicesFile;
use serde::Serialize;
use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tokio::sync::oneshot;

/// Errors cross the IPC boundary as plain strings.
type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

struct AppState {
    paths: Paths,
    /// Present while the app's own engine is running; sending stops it.
    engine: Mutex<Option<oneshot::Sender<()>>>,
    /// Public tunnels by site name. Dropping one stops cloudflared.
    shares: Mutex<std::collections::HashMap<String, corral_engine::share::Share>>,
}

#[derive(Serialize)]
struct SiteView {
    #[serde(flatten)]
    site: Site,
    url: String,
    driver_label: &'static str,
}

#[derive(Serialize)]
struct PhpView {
    version: String,
    is_default: bool,
    build: php::Build,
}

#[derive(Serialize)]
struct ServiceView {
    name: String,
    kind: String,
    label: &'static str,
    version: String,
    port: u16,
    enabled: bool,
    listening: bool,
    /// Optional extensions (PostgreSQL contrib) are missing.
    extras_missing: bool,
    /// An admin password is set.
    secured: bool,
}

/// One of Corral's own background services, with live status.
#[derive(Serialize)]
struct CoreService {
    id: &'static str,
    name: String,
    detail: String,
    running: bool,
}

/// A database tool (Adminer, phpMyAdmin, pgweb, Redis Commander).
#[derive(Serialize)]
struct ToolView {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    host: String,
    installed: bool,
    running: bool,
    /// Why it would not work right now, if anything.
    note: Option<String>,
}

fn tool_views(paths: &Paths, cfg: &Config) -> Vec<ToolView> {
    use corral_engine::tools::{self, Serve, Tool};
    Tool::ALL
        .into_iter()
        .map(|t| {
            let installed = t.installed(paths);
            let running = installed
                && match tools::serve(paths, t) {
                    Some(Serve::Upstream(dial)) => dial
                        .rsplit(':')
                        .next()
                        .and_then(|p| p.parse().ok())
                        .is_some_and(tcp_up),
                    Some(Serve::Php { php, .. }) => unix_up(&paths.fpm_socket(&php.to_string())),
                    None => false,
                };
            ToolView {
                id: t.id(),
                label: t.label(),
                description: t.description(),
                host: t.host(&cfg.tld),
                installed,
                running,
                note: tools::note(paths, t),
            }
        })
        .collect()
}

/// Catalog entry for a service that can be added.
#[derive(Serialize)]
struct CatalogItem {
    kind: &'static str,
    label: &'static str,
    version: &'static str,
    license: &'static str,
    available: bool,
    installed: bool,
}

fn tcp_up(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::time::Duration::from_millis(80),
    )
    .is_ok()
}

fn unix_up(path: &std::path::Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn core_services(paths: &Paths, cfg: &Config, engine_up: bool, ports_ok: bool) -> Vec<CoreService> {
    let mut v = vec![CoreService {
        id: "web",
        name: "Web server (Caddy)".into(),
        detail: if ports_ok {
            format!(
                "HTTPS 443 → {} · HTTP 80 → {}",
                cfg.internal_https_port, cfg.internal_http_port
            )
        } else {
            format!(
                "HTTPS {} · HTTP {}",
                cfg.internal_https_port, cfg.internal_http_port
            )
        },
        running: tcp_up(cfg.internal_https_port),
    }];
    v.push(CoreService {
        id: "dns",
        name: "DNS".into(),
        detail: format!("*.{} → 127.0.0.1 · UDP {}", cfg.tld, cfg.dns_port),
        // UDP cannot be probed with a connect; the engine owns the resolver.
        running: engine_up,
    });
    for inst in php::installed(paths).unwrap_or_default() {
        let v_ = inst.version.to_string();
        let sock = paths.fpm_socket(&v_);
        v.push(CoreService {
            id: "php",
            name: format!("PHP-FPM {v_}"),
            detail: format!(
                "{}{}",
                sock.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
                if php::xdebug_available(&inst) {
                    " · Xdebug pool"
                } else {
                    ""
                }
            ),
            running: unix_up(&sock),
        });
    }
    if cfg.mail_port != 0 {
        v.push(CoreService {
            id: "mail",
            name: "Mail catcher".into(),
            detail: format!("SMTP 127.0.0.1:{}", cfg.mail_port),
            running: tcp_up(cfg.mail_port),
        });
    }
    if cfg.dumps {
        v.push(CoreService {
            id: "dumps",
            name: "Dump server".into(),
            detail: "dump() and watcher events".into(),
            running: unix_up(&corral_dumps::socket_path(&paths.root)),
        });
    }
    v
}

#[derive(Serialize)]
struct NodeView {
    major: u32,
    version: String,
    is_default: bool,
}

#[derive(Serialize)]
struct Overview {
    node: Vec<NodeView>,
    sites: Vec<SiteView>,
    php: Vec<PhpView>,
    services: Vec<ServiceView>,
    tld: String,
    parked: Vec<String>,
    default_php: Option<String>,
    /// The app's own engine is running.
    running: bool,
    /// An engine started elsewhere (`corral start`) is running.
    running_elsewhere: bool,
    caddy_installed: bool,
    composer_installed: bool,
    path_configured: bool,
    autostart: bool,
    http_port: u16,
    https_port: u16,
    system: corral_system::Status,
    adminer: bool,
    mail_port: u16,
    core: Vec<CoreService>,
    tools: Vec<ToolView>,
    catalog: Vec<CatalogItem>,
    /// (site, public url) for active shares.
    shares: Vec<(String, String)>,
}

fn home() -> std::path::PathBuf {
    std::env::var_os("HOME").map(Into::into).unwrap_or_default()
}

fn overview_inner(app: &AppHandle, state: &AppState) -> anyhow::Result<Overview> {
    let paths = &state.paths;
    let cfg = Config::load(paths)?;
    let sites = Registry::load(paths)?
        .resolve(&cfg)?
        .into_iter()
        .map(|s| SiteView {
            url: s.url(&cfg),
            driver_label: s.driver.kind.label(),
            site: s,
        })
        .collect();
    let php = php::installed(paths)?
        .into_iter()
        .map(|i| PhpView {
            is_default: cfg.default_php.as_deref() == Some(&i.version.to_string()),
            build: php::build(&i),
            version: i.version.to_string(),
        })
        .collect();
    let services = ServicesFile::load(paths)?
        .instances
        .into_iter()
        .map(|(name, i)| ServiceView {
            extras_missing: !corral_services::extras_installed(paths, &i),
            secured: corral_services::auth::password(paths, &name).is_some(),
            name,
            kind: i.kind.as_str().into(),
            label: i.kind.label(),
            version: i.version,
            port: i.port,
            enabled: i.enabled,
            listening: corral_services::port_in_use(i.port),
        })
        .collect();
    let running = state.engine.lock().unwrap().is_some();
    let node = corral_engine::node::installed(paths)
        .into_iter()
        .map(|(major, version)| NodeView {
            is_default: cfg.default_node == Some(major),
            major,
            version,
        })
        .collect();
    let system = corral_system::status(paths, &cfg);
    Ok(Overview {
        node,
        sites,
        php,
        services,
        tld: cfg.tld.clone(),
        parked: cfg.parked.iter().map(|p| p.display().to_string()).collect(),
        default_php: cfg.default_php.clone(),
        running,
        running_elsewhere: !running && orphans::engine_running(paths),
        caddy_installed: install::caddy_bin(paths).exists(),
        composer_installed: install::composer_phar(paths).exists(),
        path_configured: corral_core::shell::rc_files(&home())
            .iter()
            .any(|f| corral_core::shell::has_block(f)),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        http_port: cfg.http_port,
        https_port: cfg.https_port,
        system: system.clone(),
        adminer: corral_engine::adminer::installed(paths),
        mail_port: cfg.mail_port,
        tools: tool_views(paths, &cfg),
        core: {
            let engine_up = running || orphans::engine_running(paths);
            core_services(paths, &cfg, engine_up, system.ports)
        },
        catalog: {
            let installed: Vec<corral_services::manifest::Kind> = ServicesFile::load(paths)
                .map(|f| f.instances.values().map(|i| i.kind).collect())
                .unwrap_or_default();
            corral_services::manifest::RELEASES
                .iter()
                .map(|r| CatalogItem {
                    kind: r.kind.as_str(),
                    label: r.kind.label(),
                    version: r.version,
                    license: r.kind.license(),
                    available: r.artifact().is_some(),
                    installed: installed.contains(&r.kind),
                })
                .collect()
        },
        shares: {
            let mut m = state.shares.lock().unwrap();
            m.retain(|_, sh| sh.alive());
            let mut v: Vec<(String, String)> = m
                .iter()
                .map(|(k, sh)| (k.clone(), sh.url.clone()))
                .collect();
            v.sort();
            v
        },
    })
}

macro_rules! ov {
    ($app:expr, $state:expr) => {
        overview_inner(&$app, &$state).map_err(err)
    };
}

#[tauri::command]
fn overview(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Overview> {
    ov!(app, state)
}

#[tauri::command]
fn park(app: AppHandle, state: State<'_, AppState>, dir: String) -> CmdResult<Overview> {
    let mut cfg = Config::load(&state.paths).map_err(err)?;
    let dir = std::path::PathBuf::from(dir).canonicalize().map_err(err)?;
    if !cfg.parked.contains(&dir) {
        cfg.parked.push(dir);
        cfg.save(&state.paths).map_err(err)?;
    }
    ov!(app, state)
}

#[tauri::command]
fn unpark(app: AppHandle, state: State<'_, AppState>, dir: String) -> CmdResult<Overview> {
    let mut cfg = Config::load(&state.paths).map_err(err)?;
    cfg.parked.retain(|p| p.display().to_string() != dir);
    cfg.save(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn link(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    name: Option<String>,
) -> CmdResult<Overview> {
    let mut reg = Registry::load(&state.paths).map_err(err)?;
    reg.link(
        std::path::Path::new(&path),
        name.as_deref().filter(|n| !n.is_empty()),
    )
    .map_err(err)?;
    reg.save().map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn unlink(app: AppHandle, state: State<'_, AppState>, name: String) -> CmdResult<Overview> {
    let mut reg = Registry::load(&state.paths).map_err(err)?;
    reg.unlink(&name).map_err(err)?;
    reg.save().map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn set_site_php(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    version: Option<String>,
) -> CmdResult<Overview> {
    let cfg = Config::load(&state.paths).map_err(err)?;
    let version = match version.filter(|v| !v.is_empty()) {
        Some(v) => Some(
            PhpVersion::parse(&v)
                .ok_or("invalid PHP version")?
                .to_string(),
        ),
        None => None,
    };
    let mut reg = Registry::load(&state.paths).map_err(err)?;
    reg.isolate(&cfg, &name, version).map_err(err)?;
    reg.save().map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn set_site_secure(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    secure: bool,
) -> CmdResult<Overview> {
    let cfg = Config::load(&state.paths).map_err(err)?;
    let mut reg = Registry::load(&state.paths).map_err(err)?;
    let value = (secure != cfg.secure_by_default).then_some(secure);
    reg.set_secure(&cfg, &name, value).map_err(err)?;
    reg.save().map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn set_default_php(
    app: AppHandle,
    state: State<'_, AppState>,
    version: String,
) -> CmdResult<Overview> {
    let v = PhpVersion::parse(&version).ok_or("invalid PHP version")?;
    let mut cfg = Config::load(&state.paths).map_err(err)?;
    cfg.default_php = Some(v.to_string());
    cfg.save(&state.paths).map_err(err)?;
    php::write_shims(&state.paths, Some(v)).map_err(err)?;
    ov!(app, state)
}

fn start_engine_inner(app: &AppHandle, state: &AppState) -> CmdResult<()> {
    let mut guard = state.engine.lock().unwrap();
    if guard.is_some() {
        return Ok(());
    }
    if orphans::engine_running(&state.paths) {
        return Err(
            "Corral is already running from the terminal (`corral start`). Stop it there first."
                .into(),
        );
    }
    if !install::caddy_bin(&state.paths).exists() {
        return Err("Install the web server first (Setup).".into());
    }
    let (tx, rx) = oneshot::channel::<()>();
    let paths = state.paths.clone();
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let result = corral_engine::run(paths, async {
            let _ = rx.await;
        })
        .await;
        if let Err(e) = result {
            tracing::error!(error = %e, "engine stopped with an error");
        }
        // Engine ended (stopped or failed): clear state so the UI reflects it.
        if let Some(st) = handle.try_state::<AppState>() {
            st.engine.lock().unwrap().take();
        }
        refresh_tray(&handle);
    });
    *guard = Some(tx);
    drop(guard);
    refresh_tray(app);
    Ok(())
}

fn stop_engine_inner(app: &AppHandle, state: &AppState) {
    if let Some(tx) = state.engine.lock().unwrap().take() {
        let _ = tx.send(());
    }
    refresh_tray(app);
}

#[tauri::command]
fn start_engine(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Overview> {
    start_engine_inner(&app, &state)?;
    ov!(app, state)
}

#[tauri::command]
fn stop_engine(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Overview> {
    stop_engine_inner(&app, &state);
    ov!(app, state)
}

/// Long-running installs. `what`: "web" (Caddy + Composer), "php" (needs
/// `version`, optional `build` "standard"|"extended"; reinstalling switches
/// the build in place), a tool, or a service kind.
#[tauri::command]
async fn install_component(
    app: AppHandle,
    state: State<'_, AppState>,
    what: String,
    version: Option<String>,
    build: Option<String>,
) -> CmdResult<Overview> {
    let paths = state.paths.clone();
    match what.as_str() {
        "web" => {
            if !install::caddy_bin(&paths).exists() {
                install::install_caddy(&paths).await.map_err(err)?;
            }
            if !install::composer_phar(&paths).exists() {
                install::install_composer(&paths).await.map_err(err)?;
            }
            // First run on a machine where ports 80/443 need the helper: use high ports.
            let mut cfg = Config::load(&paths).map_err(err)?;
            if cfg.http_port == 80 {
                cfg.http_port = cfg.internal_http_port;
                cfg.https_port = cfg.internal_https_port;
                cfg.save(&paths).map_err(err)?;
            }
        }
        "php" => {
            let v = PhpVersion::parse(version.as_deref().unwrap_or("8.4"))
                .ok_or("invalid PHP version")?;
            let b = build
                .as_deref()
                .map(|b| php::Build::parse(b).ok_or("unknown PHP build"))
                .transpose()?
                .unwrap_or(php::Build::Standard);
            install::install_php_build(&paths, v, b)
                .await
                .map_err(err)?;
            let mut cfg = Config::load(&paths).map_err(err)?;
            if cfg.default_php.is_none() {
                cfg.default_php = Some(v.to_string());
                cfg.save(&paths).map_err(err)?;
            }
        }
        "adminer" => {
            corral_engine::adminer::install(&paths).await.map_err(err)?;
        }
        "mysql" | "valkey" | "postgres" | "mongodb" => {
            let kind = corral_services::manifest::Kind::parse(&what).ok_or("unknown service")?;
            corral_services::add(&paths, kind, version.as_deref(), None, None)
                .await
                .map_err(err)?;
        }
        other => return Err(format!("unknown component {other:?}")),
    }
    corral_engine::render(&paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn set_service_enabled(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
) -> CmdResult<Overview> {
    let mut f = ServicesFile::load(&state.paths).map_err(err)?;
    f.set_enabled(&name, enabled).map_err(err)?;
    f.save(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn set_shell_path(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> CmdResult<Overview> {
    for rc in corral_core::shell::rc_files(&home()) {
        if enabled {
            corral_core::shell::install(&rc, &state.paths.bin).map_err(err)?;
        } else {
            corral_core::shell::uninstall(&rc).map_err(err)?;
        }
    }
    ov!(app, state)
}

#[tauri::command]
fn set_autostart(app: AppHandle, state: State<'_, AppState>, enabled: bool) -> CmdResult<Overview> {
    let al = app.autolaunch();
    if enabled {
        al.enable().map_err(err)?;
    } else {
        al.disable().map_err(err)?;
    }
    ov!(app, state)
}

fn site_path(state: &AppState, name: &str) -> CmdResult<std::path::PathBuf> {
    let cfg = Config::load(&state.paths).map_err(err)?;
    Registry::load(&state.paths)
        .map_err(err)?
        .resolve(&cfg)
        .map_err(err)?
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| s.path)
        .ok_or_else(|| format!("no site named {name:?}"))
}

/// Read a site's `.env` (only for sites Corral manages).
#[tauri::command]
fn read_env(state: State<'_, AppState>, site: String) -> CmdResult<Option<String>> {
    let f = site_path(&state, &site)?.join(".env");
    match std::fs::read_to_string(&f) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(e)),
    }
}

/// Save a site's `.env`. The first save keeps `.env.corral-backup`.
#[tauri::command]
fn write_env(state: State<'_, AppState>, site: String, contents: String) -> CmdResult<()> {
    let f = site_path(&state, &site)?.join(".env");
    let backup = f.with_file_name(".env.corral-backup");
    if f.exists() && !backup.exists() {
        std::fs::copy(&f, &backup).map_err(err)?;
    }
    corral_core::fsutil::write_atomic(&f, contents.as_bytes()).map_err(err)
}

/// One PHP version in detail: build, compiled-in extensions and settings.
#[derive(Serialize)]
struct PhpDetails {
    version: String,
    build: php::Build,
    modules: Vec<String>,
    xdebug: bool,
    /// What PHP uses (base ini + conf.d).
    settings: std::collections::BTreeMap<String, String>,
    /// Only the user's overrides.
    overrides: std::collections::BTreeMap<String, String>,
}

fn find_php(state: &AppState, version: &str) -> Result<php::Installation, String> {
    let v = PhpVersion::parse(version).ok_or("invalid PHP version")?;
    php::find(&state.paths, v)
        .map_err(err)?
        .ok_or_else(|| format!("PHP {v} is not installed"))
}

#[tauri::command]
async fn php_details(state: State<'_, AppState>, version: String) -> CmdResult<PhpDetails> {
    let inst = find_php(&state, &version)?;
    // `php -m` runs a process: keep it off the main thread.
    tauri::async_runtime::spawn_blocking(move || PhpDetails {
        version: inst.version.to_string(),
        build: php::build(&inst),
        modules: php::modules(&inst),
        xdebug: php::xdebug_available(&inst),
        settings: php::effective_settings(&inst),
        overrides: php::user_settings(&inst),
    })
    .await
    .map_err(err)
}

/// Apply setting changes to 90-user.ini (`null` removes the override, so the
/// Corral default applies). The engine restarts the pool on change.
#[tauri::command]
fn set_php_settings(
    state: State<'_, AppState>,
    version: String,
    changes: std::collections::BTreeMap<String, Option<String>>,
) -> CmdResult<()> {
    let inst = find_php(&state, &version)?;
    for (k, v) in &changes {
        php::set_user_ini(
            &inst,
            k,
            v.as_deref().map(str::trim).filter(|v| !v.is_empty()),
        )
        .map_err(err)?;
    }
    Ok(())
}

#[tauri::command]
fn read_php_ini(state: State<'_, AppState>, version: String) -> CmdResult<String> {
    let v = PhpVersion::parse(&version).ok_or("invalid PHP version")?;
    let inst = php::find(&state.paths, v)
        .map_err(err)?
        .ok_or("PHP version not installed")?;
    Ok(
        std::fs::read_to_string(php::user_ini(&inst)).unwrap_or_else(|_| {
            "; Your PHP overrides, e.g.\n; memory_limit = 1G\n; upload_max_filesize = 1G\n".into()
        }),
    )
}

/// Save the version's 90-user.ini; a running engine restarts that pool.
#[tauri::command]
fn write_php_ini(state: State<'_, AppState>, version: String, contents: String) -> CmdResult<()> {
    let v = PhpVersion::parse(&version).ok_or("invalid PHP version")?;
    let inst = php::find(&state.paths, v)
        .map_err(err)?
        .ok_or("PHP version not installed")?;
    std::fs::create_dir_all(inst.conf_d()).map_err(err)?;
    corral_core::fsutil::write_atomic(&php::user_ini(&inst), contents.as_bytes()).map_err(err)
}

#[tauri::command]
async fn node_install(
    app: AppHandle,
    state: State<'_, AppState>,
    major: Option<u32>,
) -> CmdResult<Overview> {
    let paths = state.paths.clone();
    let (m, _) = corral_engine::node::install(&paths, major)
        .await
        .map_err(err)?;
    let mut cfg = Config::load(&paths).map_err(err)?;
    if cfg.default_node.is_none() {
        cfg.default_node = Some(m);
        cfg.save(&paths).map_err(err)?;
    }
    corral_engine::node::write_shims(&paths, cfg.default_node).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn node_use(app: AppHandle, state: State<'_, AppState>, major: u32) -> CmdResult<Overview> {
    corral_engine::node::write_shims(&state.paths, Some(major)).map_err(err)?;
    let mut cfg = Config::load(&state.paths).map_err(err)?;
    cfg.default_node = Some(major);
    cfg.save(&state.paths).map_err(err)?;
    ov!(app, state)
}

/// Create a Laravel project (optionally from a starter kit) in the first
/// parked folder via `composer create-project`.
#[tauri::command]
async fn new_project(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    kit: String,
) -> CmdResult<Overview> {
    let paths = state.paths.clone();
    let package = match kit.as_str() {
        "none" | "" => "laravel/laravel",
        "react" => "laravel/react-starter-kit",
        "vue" => "laravel/vue-starter-kit",
        "livewire" => "laravel/livewire-starter-kit",
        _ => return Err(format!("unknown kit {kit:?}")),
    };
    if corral_core::sites::slugify(&name).as_deref() != Some(name.as_str()) {
        return Err("Use lowercase letters, digits and '-' for the project name.".into());
    }
    let cfg = Config::load(&paths).map_err(err)?;
    let parent = cfg
        .parked
        .first()
        .cloned()
        .ok_or("Park a folder first; new projects are created inside it.")?;
    let dir = parent.join(&name);
    if dir.exists() {
        return Err(format!("{} already exists", dir.display()));
    }
    if !install::composer_phar(&paths).exists() || !paths.bin.join("php").exists() {
        return Err("Install the web server (with Composer) and PHP first.".into());
    }
    let out = tokio::process::Command::new(paths.bin.join("composer"))
        .args(["create-project", package])
        .arg(&dir)
        .args(["--no-interaction", "--prefer-dist", "--no-ansi"])
        .env(
            "PATH",
            format!(
                "{}:{}",
                paths.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .await
        .map_err(err)?;
    if !out.status.success() {
        let tail: Vec<String> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .rev()
            .take(12)
            .map(str::to_owned)
            .collect();
        return Err(format!(
            "composer create-project failed:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    ov!(app, state)
}

fn mail_store(state: &AppState) -> corral_mail::Store {
    corral_mail::Store::new(corral_mail::store_dir(&state.paths.root))
}

#[tauri::command]
fn mail_list(state: State<'_, AppState>, limit: Option<usize>) -> Vec<corral_mail::Summary> {
    mail_store(&state).list(limit.unwrap_or(200))
}

#[tauri::command]
fn mail_detail(state: State<'_, AppState>, id: String) -> CmdResult<corral_mail::Detail> {
    mail_store(&state).detail(&id).map_err(err)
}

#[tauri::command]
fn mail_delete(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    mail_store(&state).delete(&id).map_err(err)
}

#[tauri::command]
fn mail_clear(state: State<'_, AppState>) -> CmdResult<usize> {
    mail_store(&state).clear().map_err(err)
}

/// Save an attachment to ~/Downloads (never overwriting) and return its path.
#[tauri::command]
fn mail_save_attachment(state: State<'_, AppState>, id: String, index: usize) -> CmdResult<String> {
    let (name, bytes) = mail_store(&state).attachment(&id, index).map_err(err)?;
    let dir = home().join("Downloads");
    std::fs::create_dir_all(&dir).map_err(err)?;
    let base = std::path::Path::new(&name);
    let (stem, ext) = (
        base.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment"),
        base.extension().and_then(|s| s.to_str()),
    );
    let mut path = dir.join(&name);
    let mut n = 1;
    while path.exists() {
        path = dir.join(match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        });
        n += 1;
    }
    std::fs::write(&path, bytes).map_err(err)?;
    Ok(path.display().to_string())
}

#[tauri::command]
fn dumps_list(state: State<'_, AppState>, limit: Option<usize>) -> Vec<corral_dumps::Dump> {
    corral_dumps::Store::new(corral_dumps::store_file(&state.paths.root)).list(limit.unwrap_or(100))
}

#[tauri::command]
fn events_list(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Vec<corral_dumps::events::Event> {
    corral_dumps::events::store(&state.paths.root).list(limit.unwrap_or(300))
}

#[tauri::command]
fn events_clear(state: State<'_, AppState>) -> CmdResult<()> {
    corral_dumps::events::store(&state.paths.root)
        .clear()
        .map_err(err)
}

#[tauri::command]
fn dumps_clear(state: State<'_, AppState>) -> CmdResult<()> {
    corral_dumps::Store::new(corral_dumps::store_file(&state.paths.root))
        .clear()
        .map_err(err)
}

#[tauri::command]
fn site_logs(
    state: State<'_, AppState>,
    site: String,
    level: Option<String>,
    limit: Option<usize>,
) -> CmdResult<Vec<corral_core::logs::Entry>> {
    use corral_core::logs;
    let path = site_path(&state, &site)?;
    let Some(file) = logs::log_files(&path).into_iter().next() else {
        return Ok(Vec::new());
    };
    let min = level.as_deref().and_then(logs::Level::parse);
    logs::tail(&file, 4 << 20, limit.unwrap_or(100), min).map_err(err)
}

/// One macOS password dialog (plus the certificate-trust confirmation) sets
/// up .test DNS, HTTPS trust and ports 80/443.
#[tauri::command]
async fn system_setup(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Overview> {
    let paths = state.paths.clone();
    let exe = std::env::current_exe().map_err(err)?;
    tauri::async_runtime::spawn_blocking(move || corral_system::setup(&paths, &exe))
        .await
        .map_err(err)?
        .map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
async fn system_undo(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Overview> {
    let paths = state.paths.clone();
    tauri::async_runtime::spawn_blocking(move || corral_system::undo(&paths))
        .await
        .map_err(err)?
        .map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[derive(Serialize)]
struct ProjectInfo {
    laravel: bool,
    watchers: bool,
    db: Option<corral_engine::project::EnvDb>,
    processes: Vec<&'static str>,
    reverb_available: bool,
}

#[tauri::command]
fn project_info(state: State<'_, AppState>, site: String) -> CmdResult<ProjectInfo> {
    let path = site_path(&state, &site)?;
    Ok(ProjectInfo {
        laravel: corral_engine::project::is_laravel(&path),
        watchers: corral_engine::project::watchers_enabled(&path),
        db: corral_engine::project::env_db(&state.paths, &path).map_err(err)?,
        processes: {
            let cfg = Config::load(&state.paths).map_err(err)?;
            Registry::load(&state.paths)
                .map_err(err)?
                .resolve(&cfg)
                .map_err(err)?
                .into_iter()
                .find(|s| s.name == site)
                .map(|s| s.processes.iter().map(|p| p.as_str()).collect())
                .unwrap_or_default()
        },
        reverb_available: path.join("vendor/laravel/reverb").is_dir(),
    })
}

#[tauri::command]
fn set_site_process(
    state: State<'_, AppState>,
    site: String,
    kind: String,
    on: bool,
) -> CmdResult<()> {
    let p = corral_core::sites::Process::parse(&kind).ok_or("unknown process")?;
    let cfg = Config::load(&state.paths).map_err(err)?;
    let mut reg = Registry::load(&state.paths).map_err(err)?;
    reg.set_process(&cfg, &site, p, on).map_err(err)?;
    reg.save().map_err(err)
}

#[tauri::command]
fn adminer_remove(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Overview> {
    corral_engine::adminer::remove(&state.paths).map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
async fn tool_install(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Overview> {
    let t = corral_engine::tools::Tool::parse(&id).ok_or("unknown tool")?;
    corral_engine::tools::install(&state.paths, t)
        .await
        .map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn tool_remove(app: AppHandle, state: State<'_, AppState>, id: String) -> CmdResult<Overview> {
    let t = corral_engine::tools::Tool::parse(&id).ok_or("unknown tool")?;
    corral_engine::tools::remove(&state.paths, t).map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

/// Stop, then delete a service with its runtime, config, logs and (optionally) data.
#[tauri::command]
async fn service_uninstall(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    delete_data: bool,
) -> CmdResult<Overview> {
    let r = corral_services::uninstall(&state.paths, &name, delete_data)
        .await
        .map_err(err)?;
    tracing::info!(service = %name, runtime = r.runtime, data = r.data, "service uninstalled");
    ov!(app, state)
}

/// Host, port, user, password and ready-made settings for one service.
#[tauri::command]
fn service_connection(
    state: State<'_, AppState>,
    name: String,
) -> CmdResult<corral_services::auth::Connection> {
    corral_services::auth::connection(&state.paths, &name).map_err(err)
}

/// Set (or with `null`, remove) a service's admin password, then re-render
/// so tools (phpMyAdmin, pgweb, Redis Commander) use the new credentials.
#[tauri::command]
async fn set_service_password(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
    password: Option<String>,
) -> CmdResult<Overview> {
    corral_services::auth::set_password(
        &state.paths,
        &name,
        password.as_deref().filter(|p| !p.is_empty()),
    )
    .await
    .map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
fn generate_password() -> CmdResult<String> {
    corral_services::auth::generate().map_err(err)
}

/// Build and add a service's optional extensions (PostgreSQL contrib).
#[tauri::command]
async fn install_service_extras(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> CmdResult<Overview> {
    corral_services::install_extras(&state.paths, &name)
        .await
        .map_err(err)?;
    ov!(app, state)
}

#[tauri::command]
async fn backup_options(
    state: State<'_, AppState>,
    name: String,
) -> CmdResult<corral_services::backup::Options> {
    corral_services::backup::options(&state.paths, &name)
        .await
        .map_err(err)
}

/// Back up one database (or all, when `database` is null) to `dest`.
/// Returns the file size in bytes.
#[tauri::command]
async fn backup_database(
    state: State<'_, AppState>,
    name: String,
    database: Option<String>,
    format: corral_services::backup::Format,
    dest: String,
) -> CmdResult<u64> {
    let dest = std::path::PathBuf::from(dest);
    if !dest.is_absolute() {
        return Err("choose where to save the backup".into());
    }
    corral_services::backup::backup(
        &state.paths,
        &name,
        database.as_deref().filter(|d| !d.is_empty()),
        format,
        &dest,
    )
    .await
    .map_err(err)
}

/// Restore `file` into `database` (created if missing), or replay a
/// whole-server backup when `database` is null.
#[tauri::command]
async fn restore_database(
    state: State<'_, AppState>,
    name: String,
    database: Option<String>,
    file: String,
) -> CmdResult<()> {
    corral_services::backup::restore(
        &state.paths,
        &name,
        database.as_deref().filter(|d| !d.is_empty()),
        std::path::Path::new(&file),
    )
    .await
    .map_err(err)
}

/// Delete an installed PHP version. Refuses the default version and versions
/// sites are pinned to; the engine stops that version's pools on re-render.
#[tauri::command]
fn php_remove(app: AppHandle, state: State<'_, AppState>, version: String) -> CmdResult<Overview> {
    let inst = find_php(&state, &version)?;
    let v = inst.version.to_string();
    let cfg = Config::load(&state.paths).map_err(err)?;
    if cfg.default_php.as_deref() == Some(v.as_str()) {
        return Err(format!(
            "PHP {v} is the default. Make another version the default first."
        ));
    }
    let pinned: Vec<String> = Registry::load(&state.paths)
        .map_err(err)?
        .resolve(&cfg)
        .map_err(err)?
        .into_iter()
        .filter(|s| s.isolated && s.php.as_deref() == Some(v.as_str()))
        .map(|s| s.host)
        .collect();
    if !pinned.is_empty() {
        return Err(format!(
            "PHP {v} is used by {}. Switch those sites to another version first.",
            pinned.join(", ")
        ));
    }
    if !state.paths.owns(&inst.dir) {
        return Err(format!("refusing to delete {}", inst.dir.display()));
    }
    std::fs::remove_dir_all(&inst.dir).map_err(err)?;
    let default = cfg.default_php.as_deref().and_then(PhpVersion::parse);
    php::write_shims(&state.paths, default).map_err(err)?;
    // Touch the config so a running engine re-renders and drops the pools.
    cfg.save(&state.paths).map_err(err)?;
    corral_engine::render(&state.paths).map_err(err)?;
    ov!(app, state)
}

/// Delete an installed Node.js major. Removing the default is allowed only
/// when it is the last one (the shims are removed with it).
#[tauri::command]
fn node_remove(app: AppHandle, state: State<'_, AppState>, major: u32) -> CmdResult<Overview> {
    let mut cfg = Config::load(&state.paths).map_err(err)?;
    let installed = corral_engine::node::installed(&state.paths);
    if cfg.default_node == Some(major) && installed.len() > 1 {
        return Err(format!(
            "Node.js {major} is the default. Make another version the default first."
        ));
    }
    corral_engine::node::remove(&state.paths, major).map_err(err)?;
    if cfg.default_node == Some(major) {
        cfg.default_node = None;
        cfg.save(&state.paths).map_err(err)?;
    }
    corral_engine::node::write_shims(&state.paths, cfg.default_node).map_err(err)?;
    ov!(app, state)
}

/// Start a public tunnel for a site (installing cloudflared on first use).
#[tauri::command]
async fn share_start(
    app: AppHandle,
    state: State<'_, AppState>,
    site: String,
) -> CmdResult<Overview> {
    let paths = state.paths.clone();
    if !running(&app) && !orphans::engine_running(&paths) {
        return Err("Start Corral first.".into());
    }
    let cfg = Config::load(&paths).map_err(err)?;
    let s = Registry::load(&paths)
        .map_err(err)?
        .resolve(&cfg)
        .map_err(err)?
        .into_iter()
        .find(|x| x.name == site)
        .ok_or("no such site")?;
    if !corral_engine::share::bin(&paths).exists() {
        corral_engine::share::install(&paths).await.map_err(err)?;
    }
    let share = corral_engine::share::start(&paths, &cfg, &s)
        .await
        .map_err(err)?;
    if let Some(old) = state.shares.lock().unwrap().insert(site, share) {
        drop(old); // kill_on_drop stops a previous tunnel
    }
    ov!(app, state)
}

#[tauri::command]
async fn share_stop(
    app: AppHandle,
    state: State<'_, AppState>,
    site: String,
) -> CmdResult<Overview> {
    let old = state.shares.lock().unwrap().remove(&site);
    if let Some(sh) = old {
        sh.stop().await;
    }
    ov!(app, state)
}

#[tauri::command]
async fn set_watchers(state: State<'_, AppState>, site: String, enable: bool) -> CmdResult<()> {
    let path = site_path(&state, &site)?;
    let paths = state.paths.clone();
    tauri::async_runtime::spawn_blocking(move || {
        corral_engine::project::set_watchers(&paths, &path, enable)
    })
    .await
    .map_err(err)?
    .map_err(err)
}

#[tauri::command]
async fn create_database(
    state: State<'_, AppState>,
    site: String,
    dedicated_user: Option<String>,
) -> CmdResult<String> {
    let path = site_path(&state, &site)?;
    corral_engine::project::create_db_from_env(&state.paths, &path, dedicated_user.as_deref())
        .await
        .map_err(err)
}

/// Undo system integration, stop everything, remove Corral's files, quit.
#[tauri::command]
async fn uninstall_corral(
    app: AppHandle,
    state: State<'_, AppState>,
    delete_data: bool,
) -> CmdResult<()> {
    stop_engine_inner(&app, &state);
    let paths = state.paths.clone();
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<()> {
        for _ in 0..240 {
            if !orphans::engine_running(&paths) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        if corral_system::owned(&paths) {
            corral_system::undo(&paths)?;
        }
        let plan = corral_engine::uninstall::plan(&paths, &home(), delete_data)?;
        corral_engine::uninstall::apply(&paths, &plan)?;
        Ok(())
    })
    .await
    .map_err(err)?
    .map_err(err)?;
    app.exit(0);
    Ok(())
}

#[derive(Serialize)]
struct UpdateInfo {
    current: String,
    latest: Option<String>,
    newer: bool,
    url: Option<String>,
}

fn version_key(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(['.', '-'])
        .map_while(|p| p.parse().ok())
        .collect()
}

/// Ask GitHub for the latest release (no data is sent besides the request).
#[tauri::command]
async fn check_update() -> CmdResult<UpdateInfo> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let repo = env!("CARGO_PKG_REPOSITORY")
        .trim_end_matches('/')
        .trim_start_matches("https://github.com/")
        .to_string();
    let body = corral_fetch::client()
        .map_err(err)?
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(err)?;
    if body.status() == 404 {
        return Ok(UpdateInfo {
            current,
            latest: None,
            newer: false,
            url: None,
        });
    }
    let text = body
        .error_for_status()
        .map_err(err)?
        .text()
        .await
        .map_err(err)?;
    let rel: serde_json::Value = serde_json::from_str(&text).map_err(err)?;
    let latest = rel["tag_name"].as_str().map(str::to_owned);
    let newer = latest
        .as_deref()
        .is_some_and(|l| version_key(l) > version_key(&current));
    Ok(UpdateInfo {
        current,
        latest,
        newer,
        url: rel["html_url"].as_str().map(str::to_owned),
    })
}

/// Open a project folder in an editor or terminal.
#[tauri::command]
fn open_in(path: String, target: String) -> CmdResult<()> {
    let dir = std::path::PathBuf::from(&path);
    if !dir.is_dir() {
        return Err(format!("{path} is not a directory"));
    }
    let try_bundle = |id: &str| {
        std::process::Command::new("/usr/bin/open")
            .args(["-b", id])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success())
    };
    let ok = match target.as_str() {
        "editor" => [
            "com.microsoft.VSCode",
            "com.todesktop.230313mzl4w4u92", // Cursor
            "dev.zed.Zed",
            "com.jetbrains.PhpStorm",
            "com.sublimetext.4",
        ]
        .iter()
        .any(|id| try_bundle(id)),
        "terminal" => [
            "com.mitchellh.ghostty",
            "dev.warp.Warp-Stable",
            "com.googlecode.iterm2",
            "com.apple.Terminal",
        ]
        .iter()
        .any(|id| try_bundle(id)),
        "tinker" => {
            // A .command file opens in Terminal and runs in the project.
            let script =
                std::env::temp_dir().join(format!("corral-tinker-{}.command", std::process::id()));
            let bin = Paths::discover().map_err(err)?.bin;
            let body = format!(
                "#!/bin/sh\ncd \"{}\" || exit 1\nexport PATH=\"{}:$PATH\"\nrm -f \"$0\"\nexec php artisan tinker\n",
                dir.display(),
                bin.display()
            );
            std::fs::write(&script, body).map_err(err)?;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
                    .map_err(err)?;
            }
            std::process::Command::new("/usr/bin/open")
                .args(["-b", "com.apple.Terminal"])
                .arg(&script)
                .status()
                .is_ok_and(|s| s.success())
        }
        other => return Err(format!("unknown target {other:?}")),
    };
    if ok {
        Ok(())
    } else {
        Err(format!("no supported {target} app found"))
    }
}

fn running(app: &AppHandle) -> bool {
    app.try_state::<AppState>()
        .is_some_and(|s| s.engine.lock().unwrap().is_some())
}

fn refresh_tray(app: &AppHandle) {
    if let Some(item) = app.try_state::<MenuItem<tauri::Wry>>() {
        let _ = item.set_text(if running(app) {
            "Stop Corral"
        } else {
            "Start Corral"
        });
    }
}

/// `corral://open` and `corral://site/<name>`: bring the window forward and
/// tell the UI which site to show.
fn handle_deep_link(app: &AppHandle, url: &str) {
    use tauri::Emitter;
    show_main(app);
    let rest = url.trim_start_matches("corral://").trim_end_matches('/');
    if let Some(name) = rest.strip_prefix("site/") {
        let name: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if !name.is_empty() {
            let _ = app.emit("corral://site", name);
        }
    }
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Corral", true, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "Start Corral", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Corral", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&open, &toggle, &sep, &quit])?;
    app.manage(toggle.clone());
    let mut builder = TrayIconBuilder::with_id("corral")
        .tooltip("Corral")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            "toggle" => {
                let state = app.state::<AppState>();
                if running(app) {
                    stop_engine_inner(app, &state);
                } else if let Err(e) = start_engine_inner(app, &state) {
                    tracing::warn!(error = %e, "start from tray failed");
                    show_main(app);
                }
            }
            "quit" => {
                let state = app.state::<AppState>();
                stop_engine_inner(app, &state);
                // Give the engine a moment to stop children cleanly.
                let app = app.clone();
                std::thread::spawn(move || {
                    let paths = app.state::<AppState>().paths.clone();
                    for _ in 0..120 {
                        if !orphans::engine_running(&paths) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                    app.exit(0);
                });
            }
            _ => {}
        });
    // Its own glyph: macOS draws only the alpha of a template image, so the
    // filled app icon would be a solid block.
    builder = builder
        .icon(tauri::include_image!("icons/tray.png"))
        .icon_as_template(true);
    builder.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CORRAL_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let paths = Paths::discover().expect("resolve data directory");
    paths.ensure().expect("create data directory");

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .manage(AppState {
            paths,
            engine: Mutex::new(None),
            shares: Mutex::new(Default::default()),
        })
        .setup(|app| {
            build_tray(app)?;
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        handle_deep_link(&handle, url.as_str());
                    }
                });
            }
            // GUI-first: serve sites as soon as the app opens (if set up).
            {
                let handle = app.handle().clone();
                let state = app.state::<AppState>();
                let ready = install::caddy_bin(&state.paths).exists()
                    && !php::installed(&state.paths).unwrap_or_default().is_empty();
                if ready
                    && !orphans::engine_running(&state.paths)
                    && let Err(e) = start_engine_inner(&handle, &state)
                {
                    tracing::warn!(error = %e, "engine not started on launch");
                }
            }
            // Launched at login: start serving and stay in the menu bar.
            if std::env::args().any(|a| a == "--background") {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
                let handle = app.handle().clone();
                let state = app.state::<AppState>();
                if let Err(e) = start_engine_inner(&handle, &state) {
                    tracing::warn!(error = %e, "autostart: engine not started");
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps Corral running in the menu bar.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            overview,
            park,
            unpark,
            link,
            unlink,
            set_site_php,
            set_site_secure,
            set_default_php,
            start_engine,
            stop_engine,
            install_component,
            set_service_enabled,
            set_shell_path,
            set_autostart,
            open_in,
            read_env,
            write_env,
            read_php_ini,
            php_details,
            set_php_settings,
            write_php_ini,
            node_install,
            node_use,
            new_project,
            mail_list,
            mail_detail,
            mail_delete,
            mail_clear,
            mail_save_attachment,
            dumps_list,
            dumps_clear,
            events_list,
            events_clear,
            system_setup,
            system_undo,
            project_info,
            set_watchers,
            create_database,
            uninstall_corral,
            set_site_process,
            adminer_remove,
            share_start,
            share_stop,
            check_update,
            tool_install,
            tool_remove,
            service_uninstall,
            install_service_extras,
            service_connection,
            set_service_password,
            generate_password,
            backup_options,
            backup_database,
            restore_database,
            php_remove,
            node_remove,
            site_logs
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            tauri::RunEvent::Reopen { .. } => show_main(app),
            // ⌘Q / Dock → Quit: stop the engine (and its children) first.
            tauri::RunEvent::ExitRequested { api, .. } if running(app) => {
                api.prevent_exit();
                let state = app.state::<AppState>();
                stop_engine_inner(app, &state);
                let app = app.clone();
                std::thread::spawn(move || {
                    let paths = app.state::<AppState>().paths.clone();
                    for _ in 0..240 {
                        if !orphans::engine_running(&paths) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                    app.exit(0);
                });
            }
            // An Apple-Event quit (Dock, logout, `osascript … quit`) arrives as
            // Exit without ExitRequested: stop the engine synchronously. The
            // async runtime keeps running on its own threads meanwhile.
            tauri::RunEvent::Exit => {
                let state = app.state::<AppState>();
                // Close public tunnels (kill_on_drop) before anything else.
                state.shares.lock().unwrap().clear();
                if running(app) {
                    stop_engine_inner(app, &state);
                    for _ in 0..240 {
                        if !orphans::engine_running(&state.paths) {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                }
            }
            _ => {}
        });
}
