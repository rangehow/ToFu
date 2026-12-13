//! Native desktop launcher: one packaged app process tree.
//!
//! `Tofu` (the bundle copy of the `tofu` binary) starts the lifecycle manager
//! for the application root, asks it to start the worker, opens the browser
//! when the worker is ready, and runs `tofu-node --tray --local-server` for the
//! in-process desktop node. The launcher hands the same one-shot process
//! capability to the manager environment, so the worker and the local node
//! agree without a stored credential. Quitting the tray, or the manager
//! exiting, ends the whole process tree.
//!
//! This replaces `desktop/launcher`; storage preparation, restart policy
//! and resident services stay in `tofu-manager`, and the tray, pairing and
//! permission owners stay in `packages/tofu-node/`.

use crate::bootstrap_status;
use crate::http_client;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tofu_manager::envpolicy::Env;

const USAGE: &str = "usage: Tofu desktop [OPTIONS]

Start the packaged Tofu desktop app (lifecycle manager + tray node + browser).

  --project PATH   application root (default: the bundle beside this binary)
  --port N         application port (default: configured PORT, else 15000)
  --no-browser     do not open the default browser
  --no-tray        run only the application server (headless smoke/debug)
  --manager PATH   explicit tofu-manager binary
  --node PATH      explicit tofu-node binary
  -h, --help       show this help";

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

#[cfg(not(unix))]
fn install_stop_handlers() {}

#[derive(Debug)]
struct Options {
    project: PathBuf,
    port: Option<u16>,
    open_browser: bool,
    tray: bool,
    manager: Option<PathBuf>,
    node: Option<PathBuf>,
}

fn parse_args(args: &[String]) -> Result<Option<Options>, String> {
    let mut project = None;
    let mut port = None;
    let mut open_browser = true;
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
            "--manager" => {
                manager = Some(PathBuf::from(value(index, "--manager")?));
                index += 2;
            }
            "--node" => {
                node = Some(PathBuf::from(value(index, "--node")?));
                index += 2;
            }
            "--no-browser" => {
                open_browser = false;
                index += 1;
            }
            "--no-tray" => {
                tray = false;
                index += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(Options {
        project: project.unwrap_or_else(default_project_root),
        port,
        open_browser,
        tray,
        manager,
        node,
    }))
}

fn looks_like_app_root(dir: &Path) -> bool {
    (dir.join("Cargo.toml").is_file() && dir.join("packages/tofu-server/Cargo.toml").is_file())
        || dir.join("release-slot.json").is_file()
        || dir.join(".tofu-release-state.json").is_file()
        || dir.join("current/release-slot.json").is_file()
        || (dir.join("VERSION").is_file() && dir.join("static/vite/manifest.json").is_file())
}

/// The packaged app keeps the runtime tree beside the executable. macOS puts
/// that tree in `Tofu.app/Contents/Resources`; Linux and Windows stage it next
/// to the executable.
fn default_project_root() -> PathBuf {
    if let Ok(explicit) = std::env::var("TOFU_PROJECT_PATH") {
        let explicit = PathBuf::from(explicit.trim());
        if looks_like_app_root(&explicit) {
            return fs::canonicalize(&explicit).unwrap_or(explicit);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [dir.to_path_buf(), dir.join(".."), dir.join("../Resources")] {
                if looks_like_app_root(&candidate) {
                    return fs::canonicalize(&candidate).unwrap_or(candidate);
                }
            }
            if let Some(found) = find_checkout_upward(dir) {
                return found;
            }
        }
    }
    crate::resolve_project_root(None)
}

fn find_checkout_upward(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if looks_like_app_root(dir) {
            return Some(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
        }
        current = dir.parent();
    }
    None
}

fn existing_binary_with_suffix(base: PathBuf, suffix: &str) -> Option<PathBuf> {
    if base.is_file() {
        return Some(base);
    }
    if suffix.is_empty() {
        return None;
    }
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    let candidate = PathBuf::from(name);
    candidate.is_file().then_some(candidate)
}

fn existing_binary(base: PathBuf) -> Option<PathBuf> {
    existing_binary_with_suffix(base, std::env::consts::EXE_SUFFIX)
}

fn sibling_binary(name: &str, explicit: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return path.is_file().then_some(path);
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    existing_binary(dir.join(name))
}

fn discover_from_project(project: &Path, name: &str, explicit: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = sibling_binary(name, explicit) {
        return Some(path);
    }
    for relative in [
        format!("current/bin/{name}"),
        format!("bin/{name}"),
        format!("target/release/{name}"),
        format!("target/debug/{name}"),
    ] {
        if let Some(candidate) = existing_binary(project.join(relative)) {
            return Some(candidate);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| existing_binary(dir.join(name)))
}

fn discover_node(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    discover_from_project(project, "tofu-node", explicit)
}

fn discover_manager(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    discover_from_project(project, "tofu-manager", explicit)
}

fn process_token() -> String {
    let inherited = std::env::var("TOFU_DESKTOP_AGENT_TOKEN").unwrap_or_default();
    if !inherited.trim().is_empty() {
        return inherited.trim().to_owned();
    }
    let mut bytes = [0u8; 32];
    if getrandom::getrandom(&mut bytes).is_err() {
        // The capability is only a loopback secret; a degraded entropy source
        // must not make the app unusable. Mix the clock and process identity.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        let mixed = now.rotate_left(17) ^ pid.rotate_left(63);
        bytes[..16].copy_from_slice(&mixed.to_le_bytes());
        bytes[16..].copy_from_slice(&mixed.rotate_left(64).to_le_bytes());
    }
    let mut token = String::with_capacity(64);
    for byte in bytes {
        token.push_str(&format!("{byte:02x}"));
    }
    token
}

fn command_line(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    command
}

fn open_log(directory: &Path) -> Stdio {
    open_log_file(&directory.join("desktop.log"))
}

fn open_log_file(path: &Path) -> Stdio {
    if let Some(directory) = path.parent() {
        if fs::create_dir_all(directory).is_err() {
            return Stdio::inherit();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
        }
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            Stdio::from(file)
        }
        Err(error) => {
            eprintln!("[desktop] could not open {}: {error}", path.display());
            Stdio::inherit()
        }
    }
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

fn free_loopback_port(preferred: u16) -> u16 {
    for port in preferred..=preferred.saturating_add(100) {
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|listener| listener.local_addr().ok())
        .map(|address| address.port())
        .unwrap_or(preferred)
}

fn spawn_manager(
    project: &Path,
    binary: &Path,
    app_port: u16,
    manager_port: u16,
    token: &str,
    logs: &Path,
    env: &mut Env,
) -> io::Result<Child> {
    env.insert(
        "TOFU_PROJECT_PATH".into(),
        project.to_string_lossy().into_owned(),
    );
    env.insert(
        "TOFU_SUPERVISOR_PROJECTS".into(),
        project.to_string_lossy().into_owned(),
    );
    env.insert("TOFU_SUPERVISOR_HOST".into(), "127.0.0.1".into());
    env.insert("TOFU_SUPERVISOR_PORT".into(), manager_port.to_string());
    env.insert("TOFU_DESKTOP_AGENT_TOKEN".into(), token.to_owned());
    if !env.contains_key("PORT") {
        env.insert("PORT".into(), app_port.to_string());
    }
    env.entry("BIND_HOST".into())
        .or_insert_with(|| "127.0.0.1".to_owned());
    #[cfg(windows)]
    {
        let release = project.join("target/release");
        for (key, name) in [
            ("TOFU_SERVER_BINARY", "tofu-server"),
            ("TOFUDB_BIN", "tofu-db"),
            ("TOFU_CORE_RS_BIN", "tofu-engine"),
            ("TOFU_SQL_AUTHORITY_BIN", "tofu-sql-authority"),
        ] {
            if let Some(path) = existing_binary(release.join(name)) {
                env.insert(key.to_owned(), path.to_string_lossy().into_owned());
            }
        }
        if let Ok(current) = std::env::current_exe() {
            env.insert(
                "TOFU_CLI_BINARY".into(),
                current.to_string_lossy().into_owned(),
            );
        }
    }
    tofu_manager::resource_policy::install_process_resource_defaults(project, env, None);
    let mut command = command_line(binary);
    command
        .arg("manager")
        .arg("--source-root")
        .arg(project)
        .arg("--stop-source-on-exit")
        .current_dir(project)
        .env_clear()
        .envs(env.iter());
    let manager_log = logs.join("server-manager.log");
    command
        .stdout(open_log_file(&manager_log))
        .stderr(open_log_file(&manager_log));
    command.spawn()
}

fn wait_for_manager(
    manager: &mut Child,
    host: &str,
    port: u16,
    project: &Path,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(60);
    let project_text = project.to_string_lossy();
    while Instant::now() < deadline {
        if manager
            .try_wait()
            .map_err(|error| format!("manager wait failed: {error}"))?
            .is_some()
        {
            return Err("lifecycle manager exited during startup".to_owned());
        }
        if let Ok(response) = http_client::get_json(host, port, "/health", 1.0) {
            if response.status == 200
                && response.json.get("ok") == Some(&Value::Bool(true))
                && response
                    .json
                    .get("projects")
                    .and_then(Value::as_array)
                    .is_some_and(|projects| {
                        projects
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|candidate| candidate == project_text.as_ref())
                    })
            {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "lifecycle manager did not become ready on http://{host}:{port}"
    ))
}

fn start_worker(host: &str, port: u16, project: &Path) -> Result<(), String> {
    let body = json!({
        "projectPath": project.to_string_lossy(),
        "source": "desktop",
        "serverArgs": [],
        "serverEnv": {},
    });
    let response = http_client::post_json(host, port, "/start", &body, 30.0)
        .map_err(|error| format!("manager start failed: {error}"))?;
    if response.json.get("ok") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    let message = response
        .json
        .get("message")
        .or_else(|| response.json.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("manager refused to start the worker");
    Err(message.to_owned())
}

fn wait_for_application(
    manager: &mut Child,
    host: &str,
    manager_port: u16,
    app_port: u16,
    project: &Path,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let project_text = project.to_string_lossy();
    let query = format!(
        "/status?projectPath={}&probe=1",
        crate::http_client::percent_encode(project_text.as_ref())
    );
    while Instant::now() < deadline {
        if manager
            .try_wait()
            .map_err(|error| format!("manager wait failed: {error}"))?
            .is_some()
        {
            return Err("lifecycle manager exited while starting the worker".to_owned());
        }
        if let Ok(response) = http_client::get_json(host, manager_port, &query, 2.0) {
            let status = &response.json;
            let ready = status.get("running") == Some(&Value::Bool(true))
                && status.get("observed").and_then(Value::as_str) == Some("running")
                && status.get("ready") == Some(&Value::Bool(true));
            if ready {
                if let Some(url) = status
                    .get("applicationUrl")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                {
                    return Ok(url.to_owned());
                }
                return Ok(format!("http://{host}:{app_port}"));
            }
            if let Some(error) = status
                .get("lastError")
                .and_then(Value::as_str)
                .filter(|error| !error.is_empty())
            {
                eprintln!("[desktop] worker not ready: {error}");
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err("application worker did not become ready within 120s".to_owned())
}

fn stop_worker(host: &str, port: u16, project: &Path) {
    let body = json!({"projectPath": project.to_string_lossy(), "source": "desktop"});
    let _ = http_client::post_json(host, port, "/stop", &body, 15.0);
}

fn spawn_tray(
    project: &Path,
    binary: &Path,
    url: &str,
    token: &str,
    logs: &Path,
) -> io::Result<Child> {
    let mut command = command_line(binary);
    command
        .args(["--tray", "--local-server", url])
        .current_dir(project)
        .env("TOFU_PROJECT_PATH", project)
        .env("TOFU_DESKTOP_AGENT_TOKEN", token);
    command.stdout(open_log(logs)).stderr(open_log(logs));
    command.spawn()
}

fn browser_command(url: &str) -> Command {
    if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(url);
        command
    } else if cfg!(windows) {
        let mut command = Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    }
}

fn open_browser_when_ready(address: SocketAddr, url: String) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !STOP.load(Ordering::SeqCst) {
            if TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok() {
                match browser_command(&url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(_) => {}
                    Err(error) => eprintln!("[desktop] could not open browser: {error}"),
                }
                return;
            }
            if Instant::now() >= deadline {
                eprintln!(
                    "[desktop] application did not accept on {address} within 120s; open {url} manually"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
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

pub fn run(args: &[String]) -> i32 {
    let options = match parse_args(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(error) => {
            eprintln!("Tofu desktop: {error}\n\n{USAGE}");
            return 2;
        }
    };
    install_stop_handlers();

    let project = fs::canonicalize(&options.project).unwrap_or(options.project);
    let mut env = match bootstrap_status::load_dotenv_into_env(&project) {
        Ok(env) => env,
        Err(error) => {
            eprintln!(
                "[desktop] could not read {}/.env: {error}",
                project.display()
            );
            tofu_manager::envpolicy::process_environment()
        }
    };
    let (configured_host, configured_port) = match bootstrap_status::get_config(&env) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("[desktop] invalid configuration: {error}");
            return 2;
        }
    };
    let app_port = options.port.unwrap_or(configured_port);
    if configured_host != "127.0.0.1" && configured_host != "0.0.0.0" {
        eprintln!("[desktop] forcing loopback binding (configured {configured_host})");
    }
    env.insert("BIND_HOST".into(), "127.0.0.1".into());
    env.insert("PORT".into(), app_port.to_string());
    // A macOS app bundle and a read-only install must never write into the
    // application tree. Name the per-user runtime root explicitly so the
    // manager and worker agree; a writable tarball keeps data beside the app.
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

    if let Err(error) = crate::bootstrap_install::native_source::initialize_storage(&project, &env)
    {
        eprintln!("[desktop] storage initialization failed: {error}");
        return 1;
    }

    let manager_binary = match discover_manager(&project, options.manager.clone()) {
        Some(binary) => binary,
        None => {
            eprintln!(
                "[desktop] no tofu-manager binary next to {}; run `make build-native`",
                project.display()
            );
            return 1;
        }
    };

    let manager_port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or_else(|| free_loopback_port(15001));
    let token = process_token();
    let runtime_root = tofu_manager::datapaths::runtime_base(&project, &env);
    let logs = runtime_root.join("logs");
    eprintln!(
        "[desktop] starting {} (app :{}, manager :{}, root {})",
        manager_binary.display(),
        app_port,
        manager_port,
        project.display()
    );
    let mut manager = match spawn_manager(
        &project,
        &manager_binary,
        app_port,
        manager_port,
        &token,
        &logs,
        &mut env,
    ) {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "[desktop] could not start {}: {error}",
                manager_binary.display()
            );
            return 1;
        }
    };

    let host = "127.0.0.1";
    if let Err(error) = wait_for_manager(&mut manager, host, manager_port, &project) {
        eprintln!("[desktop] {error}");
        terminate(&mut manager);
        return 1;
    }
    if let Err(error) = start_worker(host, manager_port, &project) {
        eprintln!("[desktop] {error}");
        terminate(&mut manager);
        return 1;
    }
    let url = match wait_for_application(&mut manager, host, manager_port, app_port, &project) {
        Ok(url) => url,
        Err(error) => {
            eprintln!("[desktop] {error}");
            stop_worker(host, manager_port, &project);
            terminate(&mut manager);
            return 1;
        }
    };
    eprintln!("[desktop] application ready at {url}");

    if options.open_browser {
        let address = format!("{host}:{app_port}")
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], app_port)));
        open_browser_when_ready(address, url.clone());
    }

    let mut tray = if options.tray {
        match discover_node(&project, options.node.clone()) {
            Some(binary) => match spawn_tray(&project, &binary, &url, &token, &logs) {
                Ok(child) => {
                    eprintln!("[desktop] tray node started: {}", binary.display());
                    Some(child)
                }
                Err(error) => {
                    eprintln!("[desktop] tray unavailable ({error}); server keeps running");
                    None
                }
            },
            None => {
                eprintln!("[desktop] tofu-node not found; server keeps running without a tray");
                None
            }
        }
    } else {
        None
    };

    let mut manager_status = None;
    let mut tray_status = None;
    while !STOP.load(Ordering::SeqCst) {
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
        eprintln!("[desktop] stopping");
    }
    stop_worker(host, manager_port, &project);
    if let Some(child) = tray.as_mut() {
        terminate(child);
    }
    terminate(&mut manager);

    if let Some(status) = tray_status {
        eprintln!("[desktop] tray exited; application stopped");
        let code = exit_code(status);
        return if code == 0 { 0 } else { code };
    }
    if let Some(status) = manager_status {
        let code = exit_code(status);
        if code != 0 {
            eprintln!("[desktop] lifecycle manager exited with {code}");
        }
        return code;
    }
    0
}

/// `Tofu` and `tofu-desktop` are the packaged desktop entry names. A bare
/// `tofu` keeps the CLI's usage behavior.
pub fn invoked_as_desktop(argv0: &str) -> bool {
    Path::new(argv0)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem == "Tofu" || stem == "tofu-desktop")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_names_are_detected_without_capturing_the_cli() {
        assert!(invoked_as_desktop("/opt/Tofu/Tofu"));
        assert!(invoked_as_desktop("tofu-desktop"));
        assert!(!invoked_as_desktop("/usr/local/bin/tofu"));
        assert!(!invoked_as_desktop("tofu.exe"));
    }

    #[test]
    fn executable_suffix_is_discovered_explicitly() {
        let directory = std::env::temp_dir().join(format!(
            "tofu-desktop-suffix-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if directory.exists() {
            fs::remove_dir_all(&directory).expect("clean prior dir");
        }
        fs::create_dir_all(&directory).expect("create dir");
        let base = directory.join("tool");
        fs::write(directory.join("tool.exe"), b"fixture").expect("write exe fixture");
        assert_eq!(
            existing_binary_with_suffix(base.clone(), ".exe"),
            Some(directory.join("tool.exe"))
        );
        assert_eq!(existing_binary_with_suffix(base, ""), None);
        fs::remove_dir_all(&directory).expect("remove dir");
    }

    #[test]
    fn parse_args_validates_flags_values_and_reports_exact_diagnostics() {
        let s = |items: &[&str]| -> Vec<String> { items.iter().map(|v| (*v).to_owned()).collect() };

        assert_eq!(
            parse_args(&s(&["--port", "0"])).unwrap_err(),
            "--port must be between 1 and 65535"
        );
        assert_eq!(
            parse_args(&s(&["--port", "70000"])).unwrap_err(),
            "invalid --port `70000`"
        );
        assert_eq!(
            parse_args(&s(&["--port", "abc"])).unwrap_err(),
            "invalid --port `abc`"
        );
        for flag in ["--port", "--project", "--manager", "--node"] {
            assert_eq!(
                parse_args(&s(&[flag])).unwrap_err(),
                format!("{flag} requires a value")
            );
        }
        assert_eq!(
            parse_args(&s(&["--bogus"])).unwrap_err(),
            "unknown argument `--bogus`"
        );
        assert!(parse_args(&s(&["--help"])).unwrap().is_none());
        assert!(parse_args(&s(&["-h"])).unwrap().is_none());

        let parsed = parse_args(&s(&[
            "--project",
            "/tmp/app-root",
            "--port",
            "18420",
            "--no-browser",
            "--no-tray",
            "--manager",
            "/opt/tofu-manager",
            "--node",
            "/opt/tofu-node",
        ]))
        .expect("valid flags parse")
        .expect("non-help returns options");
        assert_eq!(parsed.project, PathBuf::from("/tmp/app-root"));
        assert_eq!(parsed.port, Some(18420));
        assert!(!parsed.open_browser);
        assert!(!parsed.tray);
        assert_eq!(parsed.manager, Some(PathBuf::from("/opt/tofu-manager")));
        assert_eq!(parsed.node, Some(PathBuf::from("/opt/tofu-node")));
    }

    #[test]
    fn app_root_and_binary_discovery_follow_precedence_and_fail_closed() {
        let root = std::env::temp_dir().join(format!(
            "tofu-desktop-root-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if root.exists() {
            fs::remove_dir_all(&root).expect("clean prior root");
        }
        fs::create_dir_all(root.join("nested/sub")).expect("create nested");
        assert!(!looks_like_app_root(&root));
        assert_eq!(find_checkout_upward(&root.join("nested/sub")), None);

        // Source checkout requires both Cargo.toml and packages/tofu-server/Cargo.toml.
        fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("write root Cargo.toml");
        assert!(!looks_like_app_root(&root));
        fs::create_dir_all(root.join("packages/tofu-server")).expect("create server crate dir");
        fs::write(
            root.join("packages/tofu-server/Cargo.toml"),
            "[package]\nname = \"tofu-server\"\n",
        )
        .expect("write server Cargo.toml");
        assert!(looks_like_app_root(&root));
        assert_eq!(
            find_checkout_upward(&root.join("nested/sub")),
            Some(fs::canonicalize(&root).expect("canonical root"))
        );

        // Packaged release marker recognition.
        let packaged = root.join("packaged");
        fs::create_dir_all(packaged.join("static/vite")).expect("create vite dir");
        fs::write(packaged.join("VERSION"), "1.0.0\n").expect("write VERSION");
        assert!(!looks_like_app_root(&packaged));
        fs::write(packaged.join("static/vite/manifest.json"), "{}").expect("write manifest");
        assert!(looks_like_app_root(&packaged));

        // Explicit missing binary fails closed instead of falling back to project paths.
        let debug_bin = root.join("target/debug/tofu-manager");
        fs::create_dir_all(debug_bin.parent().unwrap()).expect("create debug dir");
        fs::write(&debug_bin, b"debug").expect("write debug bin");
        assert_eq!(
            sibling_binary("tofu-manager", Some(root.join("does-not-exist"))),
            None
        );

        // Discovery prefers current/bin > bin > target/release > target/debug.
        let release_bin = root.join("target/release/tofu-manager");
        fs::create_dir_all(release_bin.parent().unwrap()).expect("create release dir");
        fs::write(&release_bin, b"release").expect("write release bin");
        let current_bin = root.join("current/bin/tofu-manager");
        fs::create_dir_all(current_bin.parent().unwrap()).expect("create current/bin dir");
        fs::write(&current_bin, b"current").expect("write current bin");
        assert_eq!(
            discover_from_project(&root, "tofu-manager", Some(release_bin.clone())),
            Some(release_bin.clone())
        );

        fs::remove_dir_all(&root).expect("remove root");
    }

    #[test]
    fn free_loopback_port_skips_occupied_port_and_returns_bindable_port() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
        let busy_port = occupied.local_addr().expect("busy addr").port();
        let chosen = free_loopback_port(busy_port);
        assert_ne!(chosen, busy_port, "must skip already-occupied port");
        let verify = TcpListener::bind(("127.0.0.1", chosen)).expect("chosen port is bindable");
        assert_eq!(verify.local_addr().expect("verify addr").port(), chosen);
        drop(verify);
        drop(occupied);
    }

    #[test]
    fn manager_and_application_probes_resolve_url_and_surface_errors() {
        use std::io::{Read, Write};

        let project = std::env::temp_dir().join(format!(
            "tofu-desktop-http-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if project.exists() {
            fs::remove_dir_all(&project).expect("clean prior dir");
        }
        fs::create_dir_all(&project).expect("create project dir");
        let project_str = project.to_string_lossy().into_owned();

        // Loopback fake manager serving /health, /start, and /status.
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fake manager");
        let port = listener.local_addr().expect("fake manager addr").port();
        let project_for_srv = project_str.clone();
        let handle = std::thread::spawn(move || {
            for response_body in [
                (200u16, json!({"ok": true, "projects": [project_for_srv]})),
                (200u16, json!({"ok": true})),
                (409u16, json!({"ok": false, "message": "worker port busy"})),
                (
                    200u16,
                    json!({
                        "running": true,
                        "observed": "running",
                        "ready": true,
                        "applicationUrl": "http://127.0.0.1:19444"
                    }),
                ),
                (
                    200u16,
                    json!({
                        "running": true,
                        "observed": "running",
                        "ready": true,
                        "applicationUrl": ""
                    }),
                ),
            ] {
                use std::io::{BufRead, BufReader};
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(&mut stream);
                let mut req_line = String::new();
                assert!(reader.read_line(&mut req_line).expect("read request line") > 0);
                let mut content_length: usize = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read header line");
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = trimmed.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().expect("valid content-length");
                        }
                    }
                }
                if content_length > 0 {
                    let mut body_buf = vec![0u8; content_length];
                    reader.read_exact(&mut body_buf).expect("read request body");
                }
                let body = response_body.1.to_string();
                let reply = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    response_body.0,
                    body.len()
                );
                stream.write_all(reply.as_bytes()).expect("write reply");
                stream.flush().expect("flush reply");
            }
        });

        let mut live_child = Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn live child");
        wait_for_manager(&mut live_child, "127.0.0.1", port, &project)
            .expect("manager health check succeeds");
        start_worker("127.0.0.1", port, &project).expect("start_worker succeeds");
        let err = start_worker("127.0.0.1", port, &project).unwrap_err();
        assert_eq!(err, "worker port busy");

        // Explicit applicationUrl wins over app_port fallback.
        let explicit_url =
            wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project)
                .expect("explicit applicationUrl resolves");
        assert_eq!(explicit_url, "http://127.0.0.1:19444");

        // Empty applicationUrl falls back to http://{host}:{app_port}.
        let fallback_url =
            wait_for_application(&mut live_child, "127.0.0.1", port, 18000, &project)
                .expect("fallback applicationUrl resolves");
        assert_eq!(fallback_url, "http://127.0.0.1:18000");

        terminate(&mut live_child);
        handle.join().expect("server thread exits cleanly");

        // An already-exited manager child causes immediate failure instead of waiting.
        let mut dead_child = Command::new("true").spawn().expect("spawn exiting child");
        let _status = dead_child.wait().expect("reap exiting child");
        assert_eq!(
            wait_for_manager(&mut dead_child, "127.0.0.1", port, &project).unwrap_err(),
            "lifecycle manager exited during startup"
        );
        assert_eq!(
            wait_for_application(&mut dead_child, "127.0.0.1", port, 18000, &project).unwrap_err(),
            "lifecycle manager exited while starting the worker"
        );

        fs::remove_dir_all(&project).expect("remove project dir");
    }
}
