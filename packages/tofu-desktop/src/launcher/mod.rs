//! Native desktop launcher: one packaged app process tree.
//!
//! `Tofu` (the bundle copy of the `tofu` binary) starts the lifecycle manager
//! for the application root, asks it to start the worker, opens the desktop
//! window when the worker is ready, and runs `tofu-node --tray --local-server`
//! for the system tray and local peer node.

mod instance;
mod log;
mod manager_rpc;
mod port_probe;

pub use instance::{
    ensure_bundle_hardlinks_for_current_exe, materialize_bundle_hardlinks,
    resolve_desktop_entry_executable,
};

use crate::shell::{
    self, DesktopSplashServer, DesktopSurfaceOptions, OpenedSurface, SplashAction, SplashStep,
    SurfaceKind, WindowMode,
};
use crate::DesktopHost;
use instance::{
    parse_loopback_url_addr, process_token, stop_running_desktop_instance,
    try_acquire_desktop_instance, DesktopInstanceLock, DesktopInstanceState,
};
use log::{
    configure_desktop_log, format_startup_error_dialog, log_desktop_line, report_startup_error,
};
use manager_rpc::{
    spawn_manager, spawn_tray, start_worker, stop_worker, wait_for_application, wait_for_manager,
};
use port_probe::{free_loopback_port_excluding, resolve_app_port, PortResolution};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tofu_desktop_shell::{WindowFrameStyle, WINDOWS_APP_USER_MODEL_ID};
use tofu_manager::envpolicy::{self, Env};

const USAGE: &str = "usage: Tofu desktop [OPTIONS]

Start the packaged Tofu desktop app (lifecycle manager + tray node + app window).

  --project PATH   application root (default: the bundle beside this binary)
  --port N         explicit application port (default: configured PORT or 15000, auto-switches if busy)
  --join TARGET    join a server's Resource Fabric via a tofu://pair URI or pairing link
  --browser-tab    open in the default browser tab instead of standalone app window
  --no-browser     do not open the desktop window or browser
  --no-tray        run only the application server (headless smoke/debug)
  --stop           gracefully stop a running Tofu desktop instance for this project
  --manager PATH   explicit tofu-manager binary
  --node PATH      explicit tofu-node binary
  -h, --help       show this help";

#[cfg(windows)]
const WINDOWS_APP_MUTEX_NAME: &str = r"Local\TofuNativeDesktopInstance";
const PORT_RACE_MAX_ATTEMPTS: usize = 3;

macro_rules! desktop_log {
    ($($arg:tt)*) => {
        log_desktop_line(&format!($($arg)*))
    };
}

static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn request_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_stop_handlers() {
    unsafe {
        libc::signal(
            libc::SIGINT,
            request_stop as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            request_stop as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(windows)]
extern "system" fn on_windows_ctrl(ctrl_type: u32) -> tofu_manager::win32::Bool {
    if matches!(
        ctrl_type,
        tofu_manager::win32::CTRL_C_EVENT
            | tofu_manager::win32::CTRL_BREAK_EVENT
            | tofu_manager::win32::CTRL_CLOSE_EVENT
            | tofu_manager::win32::CTRL_LOGOFF_EVENT
            | tofu_manager::win32::CTRL_SHUTDOWN_EVENT
    ) {
        STOP.store(true, Ordering::SeqCst);
        return 1;
    }
    0
}

#[cfg(windows)]
fn install_stop_handlers() {
    tofu_manager::win32::install_ctrl_handler(on_windows_ctrl);
}

#[cfg(not(any(unix, windows)))]
fn install_stop_handlers() {}

fn load_dotenv_into_env(project: &Path) -> Result<Env, String> {
    let values = envpolicy::read_dotenv(&project.join(".env"))?;
    let mut merged = envpolicy::process_environment();
    for (k, v) in values {
        merged.entry(k).or_insert(v);
    }
    Ok(merged)
}

fn read_server_endpoint(env: &Env) -> Result<(String, u16), String> {
    let host = env
        .get("BIND_HOST")
        .cloned()
        .unwrap_or_else(|| "0.0.0.0".into());
    let raw_port = env.get("PORT").map(String::as_str).unwrap_or("15000");
    let port = envpolicy::valid_port(raw_port)
        .ok_or_else(|| format!("PORT must be an integer from 1 to 65535 (got '{raw_port}')"))?;
    Ok((host, port))
}

#[derive(Debug)]
struct Options {
    project: PathBuf,
    port: Option<u16>,
    join: Option<String>,
    stop: bool,
    open_browser: bool,
    browser_tab: bool,
    tray: bool,
    manager: Option<PathBuf>,
    node: Option<PathBuf>,
}

fn parse_args_with_fallback(
    args: &[String],
    default_root: impl FnOnce() -> PathBuf,
) -> Result<Option<Options>, String> {
    let mut project = None;
    let mut port = None;
    let mut join = None;
    let mut stop = false;
    let mut open_browser = true;
    let mut browser_tab = false;
    let mut tray = true;
    let mut manager = None;
    let mut node = None;
    let mut index = 0;
    while index < args.len() {
        let argument = args[index].as_str();
        let value = |index: usize, flag: &str| -> Result<String, String> {
            args.get(index + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match argument {
            "-h" | "--help" => return Ok(None),
            "--project" => {
                project = Some(PathBuf::from(value(index, "--project")?));
                index += 2;
            }
            "--port" => {
                let raw = value(index, "--port")?;
                let parsed = raw
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --port `{raw}`"))?;
                if parsed == 0 {
                    return Err("--port must be between 1 and 65535".to_owned());
                }
                port = Some(parsed);
                index += 2;
            }
            "--join" => {
                let raw = value(index, "--join")?;
                if raw.trim().is_empty() {
                    return Err("--join requires a pairing URI or link".to_owned());
                }
                join = Some(raw);
                index += 2;
            }
            "--stop" => {
                stop = true;
                index += 1;
            }
            "--manager" => {
                manager = Some(PathBuf::from(value(index, "--manager")?));
                index += 2;
            }
            "--node" => {
                node = Some(PathBuf::from(value(index, "--node")?));
                index += 2;
            }
            "--browser-tab" => {
                browser_tab = true;
                index += 1;
            }
            "--no-browser" => {
                open_browser = false;
                index += 1;
            }
            "--no-tray" => {
                tray = false;
                index += 1;
            }
            other if crate::join::is_tofu_uri(other) && join.is_none() => {
                join = Some(other.to_owned());
                index += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(Options {
        project: project.unwrap_or_else(default_root),
        port,
        join,
        stop,
        open_browser,
        browser_tab,
        tray,
        manager,
        node,
    }))
}

fn looks_like_app_root(dir: &Path) -> bool {
    (dir.join("Cargo.toml").is_file()
        && dir
            .join("packages")
            .join("tofu-server")
            .join("Cargo.toml")
            .is_file())
        || dir.join("release-slot.json").is_file()
        || dir.join(".tofu-release-state.json").is_file()
        || dir.join("current").join("release-slot.json").is_file()
        || (dir.join("VERSION").is_file()
            && dir
                .join("static")
                .join("vite")
                .join("manifest.json")
                .is_file())
}

fn default_project_root(host: &dyn DesktopHost) -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_PROJECT_PATH") {
        let explicit = tofu_manager::win32::normalize_path(PathBuf::from(explicit.trim()));
        if looks_like_app_root(&explicit) {
            return tofu_manager::win32::canonical_path(&explicit);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let exe = tofu_manager::win32::normalize_path(exe);
        if let Some(dir) = exe.parent() {
            let mut candidates = vec![dir.to_path_buf()];
            if let Some(parent) = dir.parent() {
                candidates.push(parent.to_path_buf());
                candidates.push(parent.join("Resources"));
            }
            for candidate in candidates {
                if looks_like_app_root(&candidate) {
                    return tofu_manager::win32::canonical_path(&candidate);
                }
            }
            if let Some(found) = find_checkout_upward(dir) {
                return found;
            }
        }
    }
    host.resolve_project_root(None)
}

fn find_checkout_upward(start: &Path) -> Option<PathBuf> {
    checkout_in(start.ancestors())
}

fn checkout_in<'a>(mut ancestors: impl Iterator<Item = &'a Path>) -> Option<PathBuf> {
    ancestors
        .find(|dir| looks_like_app_root(dir))
        .map(tofu_manager::win32::canonical_path)
}

fn is_exact_case_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    fs::read_dir(parent)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .any(|e| e.file_name() == name && e.path().is_file())
        })
        .unwrap_or(false)
}

fn existing_binary_with_suffix(base: PathBuf, suffix: &str) -> Option<PathBuf> {
    // On Windows, `Path::is_file` is case-insensitive on NTFS, so checking
    // `Tofu.exe` must not match an existing bare CLI `tofu.exe` in the same dir.
    if is_exact_case_file(&base) {
        return Some(base);
    }
    if suffix.is_empty() {
        return None;
    }
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    let candidate = PathBuf::from(name);
    is_exact_case_file(&candidate).then_some(candidate)
}

pub(super) fn existing_binary(base: PathBuf) -> Option<PathBuf> {
    existing_binary_with_suffix(base, std::env::consts::EXE_SUFFIX)
}

fn sibling_binary(name: &str, explicit: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        let path = tofu_manager::win32::normalize_path(path);
        return path.is_file().then_some(path);
    }
    let exe = tofu_manager::win32::normalize_path(std::env::current_exe().ok()?);
    let dir = exe.parent()?;
    existing_binary(dir.join(name))
}

pub(super) fn discover_from_project(
    project: &Path,
    name: &str,
    explicit: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = sibling_binary(name, explicit) {
        return Some(path);
    }
    for candidate in [
        project.join("current").join("bin").join(name),
        project.join("bin").join(name),
        project.join("target").join("release").join(name),
        project.join("target").join("debug").join(name),
    ] {
        if let Some(found) = existing_binary(candidate) {
            return Some(found);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| existing_binary(dir.join(name)))
}

fn discover_node(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    discover_from_project(project, "tofu-node", explicit)
}

pub(crate) fn default_project_root_for_join(host: &dyn DesktopHost) -> PathBuf {
    default_project_root(host)
}

pub(crate) fn discover_node_for_join(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    discover_node(project, explicit)
}

pub(super) fn resolve_runtime_root_for_project(project: &Path) -> PathBuf {
    let mut env =
        load_dotenv_into_env(project).unwrap_or_else(|_| envpolicy::process_environment());
    let macos_bundle = project.to_string_lossy().ends_with("Contents/Resources");
    let portable = macos_bundle || !writable_project(project);
    env.insert(
        "TOFU_DATA_LAYOUT".into(),
        if portable { "xdg" } else { "intree" }.to_owned(),
    );
    if portable {
        let data_root = tofu_manager::datapaths::runtime_base(project, &env);
        env.insert(
            "TOFU_DATA_DIR".into(),
            data_root.to_string_lossy().into_owned(),
        );
    }
    tofu_manager::datapaths::runtime_base(project, &env)
}

/// Ensure the packaged desktop app (and its `tofu-node --tray` Resource Fabric
/// daemon) is running in the background.
pub(crate) fn ensure_background_desktop_running(project: &Path) -> bool {
    let canonical = tofu_manager::win32::canonical_path(project);
    let runtime_root = resolve_runtime_root_for_project(&canonical);
    match try_acquire_desktop_instance(&runtime_root) {
        Ok(DesktopInstanceState::AlreadyRunning { .. }) => return false,
        Ok(DesktopInstanceState::Acquired(lock)) => drop(lock),
        Err(_) => {}
    }
    let Some(exe) =
        resolve_desktop_entry_executable(&canonical).or_else(|| std::env::current_exe().ok())
    else {
        return false;
    };
    let exe = tofu_manager::win32::normalize_path(exe);
    let mut cmd = command_line(&exe);
    cmd.arg("desktop")
        .arg("--no-browser")
        .arg("--project")
        .arg(&canonical)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().is_ok()
}

fn discover_manager(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    discover_from_project(project, "tofu-manager", explicit)
}

pub(super) fn command_line(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    tofu_manager::win32::configure_background_command(&mut command);
    command
}

pub(super) fn desktop_app_shell_profile_dir(runtime_root: &Path) -> PathBuf {
    runtime_root.join("data").join("app-shell")
}

pub(super) fn desktop_icon_path(project: &Path) -> Option<PathBuf> {
    let ico = project.join("static").join("icons").join("tofu.ico");
    ico.is_file().then_some(ico)
}

fn desktop_workspace_frame_style() -> WindowFrameStyle {
    WindowFrameStyle::WORLD_WALNUT
}

fn writable_project(project: &Path) -> bool {
    let probe = project.join(format!(".tofu-desktop-probe-{}", std::process::id()));
    match OpenOptions::new().create_new(true).write(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn wait_for_existing_instance_url(runtime_root: &Path, timeout: Duration) -> Option<String> {
    let url_file = runtime_root.join("data").join(".desktop-launcher.url");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !STOP.load(Ordering::SeqCst) {
        if let Ok(raw) = fs::read_to_string(&url_file) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && parse_loopback_url_addr(trimmed).is_some_and(|addr| {
                    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
                })
            {
                return Some(trimmed.to_owned());
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    None
}

struct RunningDesktop {
    manager: Child,
    manager_port: u16,
    app_port: u16,
    url: String,
    token: Option<String>,
}

fn attempt_desktop_startup(
    host_ports: &dyn DesktopHost,
    project: &Path,
    base_env: &Env,
    configured_port: u16,
    explicit_port: Option<u16>,
    manager_override: Option<PathBuf>,
    logs: &Path,
    splash: Option<&DesktopSplashServer>,
) -> Result<RunningDesktop, String> {
    if let Some(s) = splash {
        s.set_step(SplashStep::Preparing);
    }
    if let Err(error) = materialize_bundle_hardlinks(project) {
        return Err(format!(
            "failed to prepare runtime aliases under {}: {error}\n\nIf installed in a read-only folder (such as C:\\Program Files\\Tofu), run Create-Tofu-Shortcut.ps1 once as Administrator or extract the ZIP into a writable folder.",
            project.display()
        ));
    }

    let mut env = base_env.clone();
    let mut excluded_ports: Vec<u16> = Vec::new();
    let mut resolution = resolve_app_port(explicit_port, configured_port, &excluded_ports)?;
    let mut app_port = resolution.port();
    if let PortResolution::AutoSwitched {
        requested,
        selected,
    } = resolution
    {
        desktop_log!(
            "[desktop] port {requested} is already in use; automatically selected http://127.0.0.1:{selected}"
        );
        if let Some(s) = splash {
            s.set_port_switched(requested, selected);
        }
    }
    env.insert("BIND_HOST".into(), "127.0.0.1".into());
    env.insert("PORT".into(), app_port.to_string());

    if let Some(s) = splash {
        s.set_step(SplashStep::Storage);
        s.set_detail(if s.lang().is_zh() {
            "正在检查并初始化本地存储…"
        } else {
            "Checking and initializing local storage…"
        });
    }
    #[cfg(windows)]
    if env.get("TOFUDB_BIN").is_none_or(String::is_empty) {
        if let Some(path) = discover_from_project(project, "tofu-db", None) {
            env.insert("TOFUDB_BIN".into(), path.to_string_lossy().into_owned());
        }
    }
    if let Err(error) = host_ports.initialize_storage(project, &env) {
        return Err(format!("storage initialization failed: {error}"));
    }

    if let Some(s) = splash {
        s.set_step(SplashStep::Server);
    }
    let manager_binary = discover_manager(project, manager_override).ok_or_else(|| {
        format!(
            "no tofu-manager binary next to {}; run `make build-native`",
            project.display()
        )
    })?;

    let manager_port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0 && *port != app_port)
        .unwrap_or_else(|| free_loopback_port_excluding(15001, &[app_port]));
    let (token, inherited_token) = process_token()?;
    desktop_log!(
        "[desktop] starting {} (app :{}, manager :{}, root {})",
        manager_binary.display(),
        app_port,
        manager_port,
        project.display()
    );
    let mut manager = spawn_manager(
        project,
        &manager_binary,
        app_port,
        manager_port,
        &token,
        logs,
        &mut env,
    )
    .map_err(|error| format!("could not start {}: {error}", manager_binary.display()))?;
    #[cfg(windows)]
    if let Some(job) = tofu_manager::win32::process_job() {
        let _ = job.assign_child(&manager);
    }

    let host = "127.0.0.1";
    if let Some(s) = splash {
        s.set_detail(if s.lang().is_zh() {
            "正在连接生命周期管理器…"
        } else {
            "Connecting to lifecycle manager…"
        });
    }
    if let Err(error) = wait_for_manager(&mut manager, host, manager_port, project) {
        terminate(&mut manager);
        return Err(error);
    }

    let mut start_attempt = 0usize;
    let mut adopted_existing = false;
    loop {
        if let Some(s) = splash {
            s.set_detail(if s.lang().is_zh() {
                format!("正在启动服务与存储引擎 (127.0.0.1:{app_port})…")
            } else {
                format!("Starting server and storage engine (127.0.0.1:{app_port})…")
            });
        }
        match start_worker(host, manager_port, project, app_port) {
            Ok(outcome) => {
                if outcome.already_running {
                    adopted_existing = true;
                    if let Some(live_port) = outcome.port.filter(|&p| p > 0 && p != app_port) {
                        desktop_log!(
                            "[desktop] adopted existing worker already running on http://127.0.0.1:{live_port} (requested :{app_port})"
                        );
                        app_port = live_port;
                    }
                }
                break;
            }
            Err(error) => {
                start_attempt += 1;
                let can_retry_port = explicit_port.is_none()
                    && shell::is_port_conflict_message(&error)
                    && start_attempt < PORT_RACE_MAX_ATTEMPTS;
                if can_retry_port {
                    excluded_ports.push(app_port);
                    if !excluded_ports.contains(&manager_port) {
                        excluded_ports.push(manager_port);
                    }
                    match resolve_app_port(None, configured_port, &excluded_ports) {
                        Ok(next_res) => {
                            resolution = next_res;
                            app_port = resolution.port();
                            desktop_log!(
                                "[desktop] port conflict race ({error}); retrying on http://127.0.0.1:{app_port}"
                            );
                            if let Some(s) = splash {
                                s.set_port_switched(configured_port, app_port);
                            }
                            continue;
                        }
                        Err(fallback_err) => {
                            terminate(&mut manager);
                            return Err(fallback_err);
                        }
                    }
                }
                terminate(&mut manager);
                return Err(error);
            }
        }
    }

    if let Some(s) = splash {
        s.set_detail(if s.lang().is_zh() {
            format!("正在等待本地服务就绪 (127.0.0.1:{app_port})…")
        } else {
            format!("Waiting for local service readiness on 127.0.0.1:{app_port}…")
        });
    }
    let url =
        match wait_for_application(&mut manager, host, manager_port, app_port, project, splash) {
            Ok(url) => url,
            Err(error) => {
                stop_worker(host, manager_port, project);
                terminate(&mut manager);
                return Err(error);
            }
        };

    let tray_token = if adopted_existing && !inherited_token {
        desktop_log!(
            "[desktop] adopted existing worker without inherited TOFU_DESKTOP_AGENT_TOKEN; omitting mismatched local-server token for tray node"
        );
        None
    } else {
        Some(token)
    };

    Ok(RunningDesktop {
        manager,
        manager_port,
        app_port,
        url,
        token: tray_token,
    })
}

fn terminate(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = child.kill();
    for _ in 0..40 {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        128 + status.signal().unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

pub fn run(args: &[String], host_ports: &dyn DesktopHost) -> i32 {
    let options = match parse_args_with_fallback(args, || default_project_root(host_ports)) {
        Ok(Some(options)) => options,
        Ok(None) => {
            let _ = writeln!(std::io::stdout().lock(), "{USAGE}");
            return 0;
        }
        Err(error) => {
            desktop_log!("Tofu desktop: {error}\n\n{USAGE}");
            return 2;
        }
    };
    if options.stop {
        return stop_running_desktop_instance(&options.project);
    }
    if let Some(join_target) = options.join.as_deref() {
        return crate::join::run_join_flow(
            host_ports,
            join_target,
            Some(&options.project),
            options.node.clone(),
            options.browser_tab,
        );
    }
    tofu_desktop_shell::set_app_user_model_id(WINDOWS_APP_USER_MODEL_ID);
    install_stop_handlers();
    let lang = shell::detect_lang();
    let window_mode = shell::configured_window_mode(options.browser_tab);

    let project = tofu_manager::win32::canonical_path(&options.project);

    if let Some(desktop_exe) = resolve_desktop_entry_executable(&project) {
        let _ = tofu_desktop_shell::ensure_url_protocol_registered("tofu", &desktop_exe);
    }

    #[cfg(windows)]
    let _app_mutex = tofu_manager::win32::NamedMutex::create(WINDOWS_APP_MUTEX_NAME).ok();

    let initial_logs = if writable_project(&project) {
        let logs = project.join("logs");
        configure_desktop_log(logs.join("desktop.log"));
        Some(logs)
    } else {
        None
    };

    let mut env = match load_dotenv_into_env(&project) {
        Ok(env) => env,
        Err(error) => {
            desktop_log!(
                "[desktop] could not read {}/.env: {error}",
                project.display()
            );
            envpolicy::process_environment()
        }
    };
    let (configured_host, configured_port) = match read_server_endpoint(&env) {
        Ok(config) => config,
        Err(error) => {
            report_startup_error(
                options.open_browser,
                options.tray,
                initial_logs.as_deref(),
                &format!("invalid configuration: {error}"),
                lang,
            );
            return 2;
        }
    };
    if configured_host != "127.0.0.1" && configured_host != "0.0.0.0" {
        desktop_log!("[desktop] forcing loopback binding (configured {configured_host})");
    }

    let macos_bundle = project.to_string_lossy().ends_with("Contents/Resources");
    let portable = macos_bundle || !writable_project(&project);
    env.insert(
        "TOFU_DATA_LAYOUT".into(),
        if portable { "xdg" } else { "intree" }.to_owned(),
    );
    if portable {
        let data_root = tofu_manager::datapaths::runtime_base(&project, &env);
        env.insert(
            "TOFU_DATA_DIR".into(),
            data_root.to_string_lossy().into_owned(),
        );
    }

    let runtime_root = tofu_manager::datapaths::runtime_base(&project, &env);
    let logs = runtime_root.join("logs");
    configure_desktop_log(logs.join("desktop.log"));
    let workspace_profile_dir = desktop_app_shell_profile_dir(&runtime_root);
    let icon_path = desktop_icon_path(&project);
    let workspace_surface_opts = DesktopSurfaceOptions {
        profile_dir: Some(workspace_profile_dir.as_path()),
        icon_path: icon_path.as_deref(),
        frame_style: Some(desktop_workspace_frame_style()),
        geometry: None,
    };

    let mut instance_lock = match try_acquire_desktop_instance(&runtime_root) {
        Ok(DesktopInstanceState::Acquired(lock)) => Some(lock),
        Ok(DesktopInstanceState::AlreadyRunning { url }) => {
            let resolved_url = url
                .filter(|existing| {
                    parse_loopback_url_addr(existing).is_some_and(|addr| {
                        TcpStream::connect_timeout(&addr, Duration::from_millis(400)).is_ok()
                    })
                })
                .or_else(|| {
                    desktop_log!(
                        "[desktop] another Tofu desktop instance is starting for {}; waiting for URL",
                        runtime_root.display()
                    );
                    wait_for_existing_instance_url(&runtime_root, Duration::from_secs(15))
                });
            if let Some(existing_url) = resolved_url {
                desktop_log!("[desktop] Tofu is already running at {existing_url}");
                if options.open_browser {
                    if let Err(error) = shell::open_desktop_surface_with_options(
                        &existing_url,
                        SurfaceKind::Workspace,
                        window_mode,
                        &workspace_surface_opts,
                    ) {
                        desktop_log!("[desktop] could not open existing instance: {error}");
                    }
                }
                return 0;
            }
            match try_acquire_desktop_instance(&runtime_root) {
                Ok(DesktopInstanceState::Acquired(lock)) => Some(lock),
                _ => {
                    desktop_log!(
                        "[desktop] another Tofu desktop instance still holds lock for {}",
                        runtime_root.display()
                    );
                    return 0;
                }
            }
        }
        Err(error) => {
            desktop_log!("[desktop] warning: could not acquire single-instance lock: {error}");
            None
        }
    };

    let mut splash: Option<DesktopSplashServer> = None;
    let mut splash_surface: Option<OpenedSurface> = None;
    let splash_geometry = shell::compute_surface_geometry(
        SurfaceKind::Workspace,
        tofu_desktop_shell::primary_work_area_dip(),
    );
    if options.open_browser {
        match DesktopSplashServer::start(lang, host_ports.app_version().to_owned()) {
            Ok(server) => {
                let initial_url = server.url(window_mode == WindowMode::App);
                let splash_opts = DesktopSurfaceOptions {
                    profile_dir: Some(workspace_profile_dir.as_path()),
                    icon_path: icon_path.as_deref(),
                    frame_style: Some(WindowFrameStyle::TOFU_LIGHT),
                    geometry: Some(splash_geometry),
                };
                match shell::open_desktop_surface_with_options(
                    &initial_url,
                    SurfaceKind::Splash,
                    window_mode,
                    &splash_opts,
                ) {
                    Ok(opened) => {
                        splash_surface = Some(opened);
                        splash = Some(server);
                        #[cfg(windows)]
                        if let (Some(job), OpenedSurface::AppWindow { pid }) =
                            (tofu_manager::win32::process_job(), opened)
                        {
                            let _ = job.assign_pid(pid);
                        }
                    }
                    Err(error) => {
                        desktop_log!("[desktop] could not open splash surface: {error}");
                        server.shutdown_now();
                    }
                }
            }
            Err(error) => {
                desktop_log!("[desktop] splash server unavailable: {error}");
            }
        }
    }

    let mut explicit_port = options.port;
    let running = loop {
        match attempt_desktop_startup(
            host_ports,
            &project,
            &env,
            configured_port,
            explicit_port,
            options.manager.clone(),
            &logs,
            splash.as_ref(),
        ) {
            Ok(started) => break started,
            Err(error) => {
                desktop_log!("[desktop] {error}");
                if let Some(ref srv) = splash {
                    let diag = format_startup_error_dialog(&error, Some(&logs), lang);
                    let can_auto_port =
                        explicit_port.is_some() && shell::is_port_conflict_message(&error);
                    srv.mark_error(&error, can_auto_port, Some(&logs), diag);
                    match srv.wait_for_recovery_action(&STOP) {
                        SplashAction::RetrySame => {
                            srv.reset_for_retry();
                            continue;
                        }
                        SplashAction::RetryAutoPort => {
                            explicit_port = None;
                            srv.reset_for_retry();
                            continue;
                        }
                        SplashAction::Quit => {
                            if let Some(s) = splash.take() {
                                s.shutdown_now();
                            }
                            return 1;
                        }
                    }
                }
                report_startup_error(
                    options.open_browser,
                    options.tray,
                    Some(&logs),
                    &error,
                    lang,
                );
                return 1;
            }
        }
    };

    let RunningDesktop {
        mut manager,
        manager_port,
        app_port,
        url,
        token,
    } = running;

    desktop_log!("[desktop] application ready at {url} (app :{app_port}, manager :{manager_port})");
    if let Some(ref mut lock) = instance_lock {
        lock.publish_url(&url);
        lock.publish_meta(
            &project,
            &url,
            app_port,
            manager_port,
            Some(manager.id()),
            None,
        );
    }

    if options.open_browser {
        match (splash.take(), splash_surface) {
            (Some(srv), Some(OpenedSurface::AppWindow { pid })) => {
                let target = shell::decorate_desktop_app_url(&url);
                srv.mark_ready(&target);
                srv.retire_after_handoff();
                #[cfg(windows)]
                {
                    let icon = icon_path.clone();
                    let style = desktop_workspace_frame_style();
                    let _ = std::thread::Builder::new()
                        .name("tofu-window-frame-handoff".into())
                        .spawn(move || {
                            std::thread::sleep(Duration::from_millis(900));
                            tofu_desktop_shell::style_app_window_for_pid(pid, icon, style);
                        });
                }
                #[cfg(not(windows))]
                let _ = pid;
            }
            (Some(srv), Some(OpenedSurface::BrowserTab)) => {
                srv.mark_ready(&url);
                srv.retire_after_handoff();
            }
            (Some(srv), None) => {
                srv.shutdown_now();
                let _ = shell::open_desktop_surface_with_options(
                    &url,
                    SurfaceKind::Workspace,
                    window_mode,
                    &workspace_surface_opts,
                );
            }
            (None, _) => {
                if let Err(error) = shell::open_desktop_surface_with_options(
                    &url,
                    SurfaceKind::Workspace,
                    window_mode,
                    &workspace_surface_opts,
                ) {
                    desktop_log!("[desktop] could not open workspace: {error}");
                }
            }
        }
    }

    let host = "127.0.0.1";
    let mut tray = if options.tray {
        match discover_node(&project, options.node.clone()) {
            Some(binary) => {
                match spawn_tray(
                    &project,
                    &binary,
                    &url,
                    token.as_deref(),
                    manager_port,
                    &logs,
                    window_mode,
                ) {
                    Ok(child) => {
                        #[cfg(windows)]
                        if let Some(job) = tofu_manager::win32::process_job() {
                            let _ = job.assign_child(&child);
                        }
                        if let Some(ref lock) = instance_lock {
                            lock.publish_meta(
                                &project,
                                &url,
                                app_port,
                                manager_port,
                                Some(manager.id()),
                                Some(child.id()),
                            );
                        }
                        desktop_log!("[desktop] tray node started: {}", binary.display());
                        Some(child)
                    }
                    Err(error) => {
                        desktop_log!("[desktop] tray unavailable ({error}); server keeps running");
                        None
                    }
                }
            }
            None => {
                desktop_log!("[desktop] tofu-node not found; server keeps running without a tray");
                None
            }
        }
    } else {
        None
    };

    let mut manager_status = None;
    let mut tray_status = None;
    while !STOP.load(Ordering::SeqCst) {
        if instance_lock
            .as_ref()
            .is_some_and(DesktopInstanceLock::stop_requested)
        {
            STOP.store(true, Ordering::SeqCst);
            break;
        }
        if manager_status.is_none() {
            manager_status = manager.try_wait().ok().flatten();
        }
        if let Some(child) = tray.as_mut() {
            if tray_status.is_none() {
                tray_status = child.try_wait().ok().flatten();
            }
        }
        if manager_status.is_some() || tray_status.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }

    if STOP.load(Ordering::SeqCst) {
        desktop_log!("[desktop] stopping");
    }
    stop_worker(host, manager_port, &project);
    if let Some(child) = tray.as_mut() {
        terminate(child);
    }
    terminate(&mut manager);
    drop(instance_lock);

    if let Some(status) = tray_status {
        desktop_log!("[desktop] tray exited; application stopped");
        let code = exit_code(status);
        return if code == 0 { 0 } else { code };
    }
    if let Some(status) = manager_status {
        let code = exit_code(status);
        if code != 0 {
            desktop_log!("[desktop] lifecycle manager exited with {code}");
        }
        return code;
    }
    0
}

/// `Tofu` and `tofu-desktop` are the packaged desktop entry names. A bare
/// `tofu` keeps the CLI's usage behavior.
pub fn invoked_as_desktop(argv0: &str) -> bool {
    let base = crate::basename_cross_platform(argv0);
    let stem = crate::strip_exe_suffix(base);
    stem == "Tofu" || stem.eq_ignore_ascii_case("tofu-desktop")
}

#[cfg(test)]
mod tests;
