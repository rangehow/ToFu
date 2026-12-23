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
use crate::desktop_shell::{
    self, DesktopLang, DesktopSplashServer, DesktopSurfaceOptions, OpenedSurface, SplashAction,
    SplashStep, SurfaceKind, WindowMode,
};
use crate::http_client;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tofu_manager::envpolicy::Env;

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

const HARDLINKS_MANIFEST_REL: &str = "bin/hardlinks.tsv";
const WINDOWS_APP_USER_MODEL_ID: &str = "Tofu.Desktop.App";
#[cfg(windows)]
const WINDOWS_APP_MUTEX_NAME: &str = r"Local\TofuNativeDesktopInstance";
const PORT_SCAN_SPAN: u16 = 200;
const PORT_RACE_MAX_ATTEMPTS: usize = 3;

static DESKTOP_LOG_FILE: Mutex<Option<(PathBuf, fs::File)>> = Mutex::new(None);

fn configure_desktop_log(path: PathBuf) {
    let mut guard = DESKTOP_LOG_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_ref().is_some_and(|(active, _)| *active == path) {
        return;
    }
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
        *guard = Some((path, file));
    }
}

fn log_desktop_line(message: &str) {
    // GUI-subsystem Windows processes have no stderr handle; never let a
    // diagnostic write panic the launcher when launched from Explorer.
    let _ = writeln!(std::io::stderr().lock(), "{message}");
    let mut guard = DESKTOP_LOG_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, file)) = guard.as_mut() {
        let body = message.strip_prefix("[desktop] ").unwrap_or(message);
        let line = tofu_manager::log::format_line(
            tofu_manager::timing::now(),
            tofu_manager::log::Level::Info,
            "desktop",
            body,
        );
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

macro_rules! desktop_log {
    ($($arg:tt)*) => {
        log_desktop_line(&format!($($arg)*))
    };
}

fn env_truthy(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn should_show_error_dialog(open_browser: bool, tray: bool, no_dialog_env: Option<&str>) -> bool {
    if !open_browser && !tray {
        return false;
    }
    !env_truthy(no_dialog_env)
}

fn read_recent_log_tail(path: &Path, max_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let window = len.min(4096);
    file.seek(SeekFrom::Start(len - window)).ok()?;
    let mut buf = Vec::with_capacity(window as usize);
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join("\n"))
}

fn format_startup_error_dialog(
    summary: &str,
    logs_dir: Option<&Path>,
    lang: DesktopLang,
) -> String {
    let diag = desktop_shell::diagnose_startup_error(summary, lang);
    let mut body = if lang.is_zh() {
        format!(
            "{}\n\n{}\n{}\n\n详细信息：{summary}",
            diag.title, diag.explanation, diag.hint
        )
    } else {
        format!(
            "{}\n\n{}\n{}\n\nDetails: {summary}",
            diag.title, diag.explanation, diag.hint
        )
    };
    if let Some(logs) = logs_dir {
        let manager_log = logs.join("server-manager.log");
        if let Some(tail) = read_recent_log_tail(&manager_log, 4) {
            body.push_str(if lang.is_zh() {
                "\n\n最近服务日志：\n"
            } else {
                "\n\nRecent manager log:\n"
            });
            body.push_str(&tail);
        }
        body.push_str(&format!(
            "{}\n  {}\n  {}",
            if lang.is_zh() {
                "\n\n日志位置："
            } else {
                "\n\nLogs:"
            },
            logs.join("desktop.log").display(),
            manager_log.display()
        ));
    }
    body
}

fn report_startup_error(
    options: &Options,
    logs_dir: Option<&Path>,
    summary: &str,
    lang: DesktopLang,
) {
    desktop_log!("[desktop] {summary}");
    let no_dialog = std::env::var("TOFU_DESKTOP_NO_DIALOG").ok();
    if should_show_error_dialog(options.open_browser, options.tray, no_dialog.as_deref()) {
        let dialog_text = format_startup_error_dialog(summary, logs_dir, lang);
        let title = if lang.is_zh() {
            "Tofu — 启动失败"
        } else {
            "Tofu — Startup Failed"
        };
        desktop_shell::show_native_error_dialog(title, &dialog_text);
    }
}

fn is_safe_bundle_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains('\\')
        && !rel.contains(':')
        && rel
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn join_bundle_rel(root: &Path, rel: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for seg in rel.split('/') {
        path.push(seg);
    }
    path
}

fn alias_matches_target(alias: &fs::Metadata, target: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        alias.dev() == target.dev() && alias.ino() == target.ino()
    }
    #[cfg(not(unix))]
    {
        if alias.len() != target.len() {
            return false;
        }
        match (alias.modified(), target.modified()) {
            (Ok(a), Ok(t)) => a >= t,
            _ => false,
        }
    }
}

fn copy_atomically(target: &Path, alias: &Path, tmp: &Path) -> io::Result<()> {
    let _ = fs::remove_file(tmp);
    fs::copy(target, tmp)?;
    if let Err(err) = fs::rename(tmp, alias) {
        let _ = fs::remove_file(tmp);
        return Err(err);
    }
    Ok(())
}

/// Materialize single-copy multicall/launcher aliases recorded in
/// `<root>/bin/hardlinks.tsv` via `fs::hard_link` (with atomic `fs::copy`
/// fallback on filesystems without hardlink support such as FAT32/exFAT).
///
/// Windows portable ZIPs cannot store hardlinks; each unique binary ships once
/// and `tofu` / `Tofu.exe` materializes its aliases idempotently on startup.
pub fn materialize_bundle_hardlinks(root: &Path) -> Result<usize, String> {
    let manifest_path = join_bundle_rel(root, HARDLINKS_MANIFEST_REL);
    let raw = match fs::read_to_string(&manifest_path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(format!("could not read {}: {err}", manifest_path.display()));
        }
    };
    let mut created = 0usize;
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(alias_rel), Some(target_rel), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!(
                "invalid {HARDLINKS_MANIFEST_REL} entry: {raw_line}"
            ));
        };
        if !is_safe_bundle_rel(alias_rel)
            || !is_safe_bundle_rel(target_rel)
            || alias_rel == target_rel
        {
            return Err(format!(
                "unsafe {HARDLINKS_MANIFEST_REL} entry: {alias_rel} -> {target_rel}"
            ));
        }
        let target_path = join_bundle_rel(root, target_rel);
        let alias_path = join_bundle_rel(root, alias_rel);
        let target_meta = fs::symlink_metadata(&target_path).map_err(|err| {
            format!(
                "missing target {target_rel} for alias {alias_rel} ({}): {err}",
                target_path.display()
            )
        })?;
        if !target_meta.file_type().is_file() {
            return Err(format!(
                "refusing to hardlink non-regular target {target_rel} for alias {alias_rel}"
            ));
        }
        let mut alias_exists = false;
        if let Ok(alias_meta) = fs::symlink_metadata(&alias_path) {
            if alias_meta.file_type().is_file() && alias_matches_target(&alias_meta, &target_meta) {
                continue;
            }
            alias_exists = true;
        }
        let Some(parent) = alias_path.parent() else {
            return Err(format!("alias path has no parent: {alias_rel}"));
        };
        if !parent.is_dir() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
        }
        let file_name = alias_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "alias".to_owned());
        let tmp_path = parent.join(format!(".{file_name}.link-tmp.{}", std::process::id()));
        if !alias_exists {
            match fs::hard_link(&target_path, &alias_path) {
                Ok(()) => {
                    created += 1;
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if let Ok(alias_meta) = fs::symlink_metadata(&alias_path) {
                        if alias_meta.file_type().is_file()
                            && alias_matches_target(&alias_meta, &target_meta)
                        {
                            continue;
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(format!(
                        "permission denied creating {alias_rel} under {}: {err}",
                        root.display()
                    ));
                }
                Err(_) => {
                    copy_atomically(&target_path, &alias_path, &tmp_path).map_err(|err| {
                        format!(
                            "could not copy {target_rel} to {alias_rel} under {}: {err}",
                            root.display()
                        )
                    })?;
                    created += 1;
                    continue;
                }
            }
        }
        let _ = fs::remove_file(&tmp_path);
        match fs::hard_link(&target_path, &tmp_path) {
            Ok(()) => {
                if let Err(err) = fs::rename(&tmp_path, &alias_path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!(
                        "could not update {alias_rel} under {}: {err}",
                        root.display()
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                return Err(format!(
                    "permission denied updating {alias_rel} under {}: {err}",
                    root.display()
                ));
            }
            Err(_) => {
                copy_atomically(&target_path, &alias_path, &tmp_path).map_err(|err| {
                    format!(
                        "could not copy {target_rel} to {alias_rel} under {}: {err}",
                        root.display()
                    )
                })?;
            }
        }
        created += 1;
    }
    Ok(created)
}

/// If the running executable resides inside a deduplicated prebuilt bundle
/// (either `<root>/Tofu.exe` or `<root>/bin/tofu.exe`), materialize its
/// `bin/hardlinks.tsv` aliases idempotently.
pub(crate) fn ensure_bundle_hardlinks_for_current_exe() -> Result<(), String> {
    let Ok(exe) = std::env::current_exe() else {
        return Ok(());
    };
    let Some(dir) = exe.parent() else {
        return Ok(());
    };
    let candidates = [Some(dir), dir.parent()];
    for candidate in candidates.into_iter().flatten() {
        if candidate.join(".tofu-prebuilt").is_file()
            && join_bundle_rel(candidate, HARDLINKS_MANIFEST_REL).is_file()
        {
            materialize_bundle_hardlinks(candidate)?;
            return Ok(());
        }
    }
    Ok(())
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

fn parse_args(args: &[String]) -> Result<Option<Options>, String> {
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
            other if crate::desktop_join::is_tofu_uri(other) && join.is_none() => {
                join = Some(other.to_owned());
                index += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(Some(Options {
        project: project.unwrap_or_else(default_project_root),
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

/// The packaged app keeps the runtime tree beside the executable. macOS puts
/// that tree in `Tofu.app/Contents/Resources`; Linux and Windows stage it next
/// to the executable.
fn default_project_root() -> PathBuf {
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
    crate::resolve_project_root(None)
}

fn find_checkout_upward(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if looks_like_app_root(dir) {
            return Some(tofu_manager::win32::canonical_path(dir));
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
        let path = tofu_manager::win32::normalize_path(path);
        return path.is_file().then_some(path);
    }
    let exe = tofu_manager::win32::normalize_path(std::env::current_exe().ok()?);
    let dir = exe.parent()?;
    existing_binary(dir.join(name))
}

fn discover_from_project(project: &Path, name: &str, explicit: Option<PathBuf>) -> Option<PathBuf> {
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

pub(crate) fn default_project_root_for_join() -> PathBuf {
    default_project_root()
}

pub(crate) fn discover_node_for_join(project: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    discover_node(project, explicit)
}

fn resolve_runtime_root_for_project(project: &Path) -> PathBuf {
    let mut env = bootstrap_status::load_dotenv_into_env(project)
        .unwrap_or_else(|_| tofu_manager::envpolicy::process_environment());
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
/// daemon) is running in the background. Returns `true` when a new background
/// launcher was spawned, or `false` if one is already running (which will
/// hot-reload the updated `~/.tofu/desktop_agent.json` automatically).
pub(crate) fn ensure_background_desktop_running(project: &Path) -> bool {
    let canonical = tofu_manager::win32::canonical_path(project);
    let runtime_root = resolve_runtime_root_for_project(&canonical);
    match try_acquire_desktop_instance(&runtime_root) {
        Ok(DesktopInstanceState::AlreadyRunning { .. }) => return false,
        Ok(DesktopInstanceState::Acquired(lock)) => drop(lock),
        Err(_) => {}
    }
    let Ok(exe) = std::env::current_exe() else {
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
    hex::encode(bytes)
}

fn command_line(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null());
    tofu_manager::win32::configure_background_command(&mut command);
    command
}

/// Exclusive per-runtime-root launcher lock preventing duplicate `Tofu` apps
/// from racing on the same data directory and port.
struct DesktopInstanceLock {
    lock_file: fs::File,
    url_file: PathBuf,
    meta_file: PathBuf,
}

enum DesktopInstanceState {
    Acquired(DesktopInstanceLock),
    AlreadyRunning { url: Option<String> },
}

fn parse_loopback_url_addr(url: &str) -> Option<SocketAddr> {
    let stripped = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))?;
    let host_port = stripped.split('/').next()?;
    let (host, port_str) = host_port.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    let ip = match host {
        "127.0.0.1" | "localhost" => [127, 0, 0, 1],
        _ => return None,
    };
    Some(SocketAddr::from((ip, port)))
}

fn try_acquire_desktop_instance(runtime_root: &Path) -> io::Result<DesktopInstanceState> {
    let data_dir = runtime_root.join("data");
    fs::create_dir_all(&data_dir)?;
    let lock_path = data_dir.join(".desktop-launcher.lock");
    let url_file = data_dir.join(".desktop-launcher.url");
    let meta_file = data_dir.join(".desktop-launcher.meta.json");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    #[cfg(unix)]
    let acquired = {
        use std::os::unix::io::AsRawFd;
        if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            true
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                false
            } else {
                return Err(err);
            }
        }
    };
    #[cfg(windows)]
    let acquired = match tofu_manager::win32::lock_file(&lock_file, true, true) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::WouldBlock || err.raw_os_error() == Some(33) => {
            false
        }
        Err(err) => return Err(err),
    };
    #[cfg(not(any(unix, windows)))]
    let acquired = true;

    if acquired {
        let _ = fs::remove_file(&url_file);
        let _ = fs::remove_file(&meta_file);
        Ok(DesktopInstanceState::Acquired(DesktopInstanceLock {
            lock_file,
            url_file,
            meta_file,
        }))
    } else {
        let url = fs::read_to_string(&url_file)
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty());
        Ok(DesktopInstanceState::AlreadyRunning { url })
    }
}

impl DesktopInstanceLock {
    fn publish_url(&self, url: &str) {
        let _ = fs::write(&self.url_file, format!("{url}\n"));
    }

    fn publish_meta(&self, project: &Path, url: &str, app_port: u16, manager_port: u16) {
        let payload = json!({
            "pid": std::process::id(),
            "projectPath": project.to_string_lossy(),
            "url": url,
            "appPort": app_port,
            "managerPort": manager_port,
        });
        let _ = fs::write(&self.meta_file, payload.to_string());
    }
}

impl Drop for DesktopInstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.url_file);
        let _ = fs::remove_file(&self.meta_file);
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.lock_file.as_raw_fd(), libc::LOCK_UN);
            }
        }
        #[cfg(windows)]
        {
            let _ = tofu_manager::win32::unlock_file(&self.lock_file);
        }
    }
}

/// Gracefully stop a running Tofu desktop instance for `project` (used by the
/// Windows installer before in-place upgrade/uninstall so TofuDB flushes cleanly
/// before any forceful cleanup).
fn stop_running_desktop_instance(project: &Path) -> i32 {
    let canonical = tofu_manager::win32::canonical_path(project);
    let runtime_root = resolve_runtime_root_for_project(&canonical);
    let meta_path = runtime_root
        .join("data")
        .join(".desktop-launcher.meta.json");
    let mut candidate_ports: Vec<u16> = Vec::new();
    let mut target_project = canonical.clone();
    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<Value>(&raw) {
            if let Some(port) = meta
                .get("managerPort")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
            {
                candidate_ports.push(port);
            }
            if let Some(proj) = meta
                .get("projectPath")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                target_project = PathBuf::from(proj);
            }
        }
    }
    if let Ok(env_port) = std::env::var("TOFU_SUPERVISOR_PORT") {
        if let Ok(port) = env_port.trim().parse::<u16>() {
            if port > 0 && !candidate_ports.contains(&port) {
                candidate_ports.push(port);
            }
        }
    }
    if !candidate_ports.contains(&15001) {
        candidate_ports.push(15001);
    }
    for port in candidate_ports {
        let body = json!({
            "projectPath": target_project.to_string_lossy(),
            "source": "installer-stop",
        });
        let _ = http_client::post_json("127.0.0.1", port, "/stop", &body, 3.0);
    }
    // Wait briefly for the launcher lock to clear after graceful drain.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match try_acquire_desktop_instance(&runtime_root) {
            Ok(DesktopInstanceState::Acquired(lock)) => {
                drop(lock);
                return 0;
            }
            Ok(DesktopInstanceState::AlreadyRunning { .. }) => {
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(_) => break,
        }
    }
    0
}

fn desktop_app_shell_profile_dir(runtime_root: &Path) -> PathBuf {
    runtime_root.join("data").join("app-shell")
}

fn desktop_splash_profile_dir(runtime_root: &Path) -> PathBuf {
    runtime_root
        .join("data")
        .join(format!(".splash-shell-{}", std::process::id()))
}

fn desktop_icon_path(project: &Path) -> Option<PathBuf> {
    let ico = project.join("static").join("icons").join("tofu.ico");
    ico.is_file().then_some(ico)
}

fn desktop_workspace_frame_style() -> tofu_manager::win32::WindowFrameStyle {
    // Match the default landing workspace (#/world walnut chrome) or warm Tofu
    // parchment cleanly on first paint; index.html <meta name="theme-color">
    // continues synchronizing dynamically as the user switches views/themes.
    tofu_manager::win32::WindowFrameStyle::WORLD_WALNUT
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
            desktop_log!("[desktop] could not open {}: {error}", path.display());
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

/// Strict cross-platform loopback port availability check:
/// 1. No OS process holds a listening IPv4/IPv6 TCP socket on `port`.
/// 2. Neither `127.0.0.1:port` nor `[::1]:port` accepts a connection.
/// 3. `TcpListener::bind((127.0.0.1, port))` succeeds cleanly.
fn port_is_available(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    if !tofu_manager::lockstatus::listener_pids(port).is_empty() {
        return false;
    }
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&v4, Duration::from_millis(120)).is_ok() {
        return false;
    }
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&v6, Duration::from_millis(120)).is_ok() {
        return false;
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

fn free_loopback_port_excluding(preferred: u16, excluded: &[u16]) -> u16 {
    let start = preferred.max(1024);
    let end = start.saturating_add(PORT_SCAN_SPAN);
    for port in start..=end {
        if excluded.contains(&port) {
            continue;
        }
        if port_is_available(port) {
            return port;
        }
    }
    for _ in 0..16 {
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            if let Ok(addr) = listener.local_addr() {
                let port = addr.port();
                drop(listener);
                if !excluded.contains(&port) && port_is_available(port) {
                    return port;
                }
            }
        }
    }
    preferred
}

#[cfg(test)]
fn free_loopback_port(preferred: u16) -> u16 {
    free_loopback_port_excluding(preferred, &[])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortResolution {
    Requested(u16),
    AutoSwitched { requested: u16, selected: u16 },
}

impl PortResolution {
    fn port(self) -> u16 {
        match self {
            PortResolution::Requested(p) => p,
            PortResolution::AutoSwitched { selected, .. } => selected,
        }
    }
}

/// Resolve the application loopback port:
/// - Explicit `--port N`: honor strictly; if occupied, fail clearly with PID info.
/// - Default / configured port: use it when free, otherwise automatically
///   select the next open loopback port so a busy port 15000 never blocks launch.
fn resolve_app_port(
    explicit_port: Option<u16>,
    configured_port: u16,
    excluded: &[u16],
) -> Result<PortResolution, String> {
    if let Some(port) = explicit_port {
        if !excluded.contains(&port) && port_is_available(port) {
            return Ok(PortResolution::Requested(port));
        }
        let pids = tofu_manager::lockstatus::listener_pids(port);
        let detail = if pids.is_empty() {
            format!("port {port} is already in use by another process")
        } else {
            format!("port {port} owned by pid(s) {pids:?}")
        };
        return Err(detail);
    }
    if !excluded.contains(&configured_port) && port_is_available(configured_port) {
        return Ok(PortResolution::Requested(configured_port));
    }
    let next_preferred = configured_port.saturating_add(1);
    let selected = free_loopback_port_excluding(next_preferred, excluded);
    if selected == configured_port && !port_is_available(selected) {
        return Err(format!(
            "port {configured_port} is already in use and no fallback loopback port was available"
        ));
    }
    Ok(PortResolution::AutoSwitched {
        requested: configured_port,
        selected,
    })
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
    env.insert("PORT".into(), app_port.to_string());
    env.insert("BIND_HOST".into(), "127.0.0.1".into());
    #[cfg(windows)]
    {
        for (key, name) in [
            ("TOFU_SERVER_BINARY", "tofu-server"),
            ("TOFU_CORE_RS_BIN", "tofu-engine"),
            ("TOFU_SQL_AUTHORITY_BIN", "tofu-sql-authority"),
        ] {
            if let Some(path) = discover_from_project(project, name, None) {
                env.insert(key.to_owned(), path.to_string_lossy().into_owned());
            }
        }
        let cli_bin = discover_from_project(project, "tofu", None).or_else(|| {
            std::env::current_exe()
                .ok()
                .map(tofu_manager::win32::normalize_path)
        });
        if let Some(path) = cli_bin {
            env.insert(
                "TOFU_CLI_BINARY".into(),
                path.to_string_lossy().into_owned(),
            );
        }
        // Windows portable ZIPs omit duplicate `target/release/*.exe` copies;
        // prepend `bin/` to PATH so companion stdio MCP binaries resolve.
        let bin_dir = project.join("bin");
        if bin_dir.is_dir() {
            let bin_str = bin_dir.to_string_lossy().into_owned();
            let existing = env.get("PATH").cloned().unwrap_or_default();
            let already = existing
                .split(';')
                .any(|entry| entry.trim().eq_ignore_ascii_case(&bin_str));
            if !already {
                let updated = if existing.is_empty() {
                    bin_str
                } else {
                    format!("{bin_str};{existing}")
                };
                env.insert("PATH".into(), updated);
            }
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

fn paths_match(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(right.trim_end_matches(['\\', '/']))
    }
    #[cfg(not(windows))]
    {
        left.trim_end_matches('/') == right.trim_end_matches('/')
    }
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
        if let Ok(response) = http_client::get_json(host, port, "/health", 3.0) {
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
                            .any(|candidate| paths_match(candidate, project_text.as_ref()))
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StartWorkerOutcome {
    already_running: bool,
    port: Option<u16>,
}

fn start_worker(
    host: &str,
    port: u16,
    project: &Path,
    app_port: u16,
) -> Result<StartWorkerOutcome, String> {
    let body = json!({
        "projectPath": project.to_string_lossy(),
        "source": "desktop",
        "serverArgs": [],
        "serverEnv": {
            "PORT": app_port.to_string(),
            "BIND_HOST": "127.0.0.1",
        },
    });
    let response = http_client::post_json(host, port, "/start", &body, 90.0)
        .map_err(|error| format!("manager start failed: {error}"))?;
    if response.json.get("blockedByStorageLease") == Some(&Value::Bool(true))
        || response.json.get("waitingForMaintenance") == Some(&Value::Bool(true))
    {
        let message = response
            .json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("storage directory is held by another Tofu process");
        return Err(message.to_owned());
    }
    if response.json.get("ok") == Some(&Value::Bool(true)) {
        let already_running = response.json.get("alreadyRunning") == Some(&Value::Bool(true));
        let live_port = response
            .json
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0);
        return Ok(StartWorkerOutcome {
            already_running,
            port: live_port,
        });
    }
    let message = response
        .json
        .get("message")
        .or_else(|| response.json.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("manager refused to start the worker");
    Err(message.to_owned())
}

fn read_worker_log_tail(status: &Value) -> Option<String> {
    let path = status
        .get("workerLog")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())?;
    read_recent_log_tail(Path::new(path), 1).map(|line| line.chars().take(240).collect())
}

fn direct_app_ready(host: &str, app_port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, app_port));
    if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_err() {
        return false;
    }
    http_client::get_json(host, app_port, "/api/ready", 2.0)
        .map(|resp| {
            (200..300).contains(&resp.status)
                && resp.json.get("ok") == Some(&Value::Bool(true))
                && resp.json.get("ready") == Some(&Value::Bool(true))
        })
        .unwrap_or(false)
}

fn wait_for_application(
    manager: &mut Child,
    host: &str,
    manager_port: u16,
    app_port: u16,
    project: &Path,
    splash: Option<&DesktopSplashServer>,
) -> Result<String, String> {
    let started_at = Instant::now();
    let deadline = started_at + Duration::from_secs(120);
    let project_text = project.to_string_lossy();
    let query = format!(
        "/status?projectPath={}&probe=1",
        crate::http_client::percent_encode(project_text.as_ref())
    );
    let mut last_logged_error = String::new();
    while Instant::now() < deadline {
        if manager
            .try_wait()
            .map_err(|error| format!("manager wait failed: {error}"))?
            .is_some()
        {
            return Err("lifecycle manager exited while starting the worker".to_owned());
        }
        // Use a 15s client timeout so a cold-boot Windows surface probe never
        // drops the response mid-flight and queues duplicate `/status?probe=1`
        // requests behind the lifecycle manager lock.
        if let Ok(response) = http_client::get_json(host, manager_port, &query, 15.0) {
            let status = &response.json;
            if response.status >= 400 || status.get("ok") == Some(&Value::Bool(false)) {
                let err = status
                    .get("message")
                    .or_else(|| status.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "lifecycle manager status query failed (HTTP {})",
                            response.status
                        )
                    });
                return Err(err);
            }

            let effective_port = status
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
                .unwrap_or(app_port);
            let running = status.get("running") == Some(&Value::Bool(true));
            let observed = status.get("observed").and_then(Value::as_str).unwrap_or("");
            let ready = status.get("ready") == Some(&Value::Bool(true));
            let storage_ready = status.get("storageReady").and_then(Value::as_bool);
            let storage_svc_state = status
                .pointer("/nativeStorageService/state")
                .and_then(Value::as_str)
                .unwrap_or("");
            let storage_svc_error = status
                .pointer("/nativeStorageService/error")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let last_error = status
                .get("lastError")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            if running && observed == "running" && ready {
                if let Some(url) = status
                    .get("applicationUrl")
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                {
                    return Ok(url.to_owned());
                }
                return Ok(format!("http://{host}:{effective_port}"));
            }

            // Direct `/api/ready` fast-path: handles private/auth-enabled installs
            // (where `GET /` redirects to `/login` so manager surface probes stay
            // `ready: false`) AND avoids stalling when `tofu-server` is already
            // serving on `effective_port` before `.server.lock` settles.
            if observed != "conflict"
                && storage_ready != Some(false)
                && storage_svc_state != "failed"
                && direct_app_ready(host, effective_port)
            {
                return Ok(format!("http://{host}:{effective_port}"));
            }

            if storage_svc_state == "failed" {
                let detail = if storage_svc_error.is_empty() {
                    "native storage engine failed during startup".to_owned()
                } else {
                    format!("native storage engine failed: {storage_svc_error}")
                };
                return Err(detail);
            }

            // Fail fast on terminal lifecycle states or an immediate non-zero
            // exit of the freshly spawned worker instead of spinning 120s.
            let worker_pid = status.pointer("/worker/pid").and_then(Value::as_i64);
            let exit_pid = status
                .pointer("/lastWorkerProcessExit/pid")
                .and_then(Value::as_i64);
            let exit_code = status
                .pointer("/lastWorkerProcessExit/exitCode")
                .and_then(Value::as_i64);
            let consecutive_failures = status
                .get("consecutiveFailures")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let current_worker_crashed = !running
                && exit_code.is_some_and(|code| code != 0)
                && (worker_pid.is_some() && worker_pid == exit_pid || consecutive_failures >= 1);

            if matches!(observed, "conflict" | "crashloop")
                || (observed == "stopped"
                    && status.get("desired").and_then(Value::as_str) == Some("stopped")
                    && !last_error.is_empty())
                || current_worker_crashed
            {
                let mut detail = if !last_error.is_empty() {
                    last_error.to_owned()
                } else if let Some(code) = exit_code {
                    format!("worker process exited during startup (exit code {code})")
                } else {
                    format!("worker entered terminal state `{observed}`")
                };
                if let Some(tail) = read_worker_log_tail(status) {
                    if !detail.contains(&tail) {
                        detail = format!("{detail}\n{tail}");
                    }
                }
                return Err(detail);
            }

            if !last_error.is_empty() && last_error != last_logged_error {
                desktop_log!("[desktop] worker not ready (observed={observed}): {last_error}");
                last_logged_error = last_error.to_owned();
            }

            if let Some(s) = splash {
                let elapsed = started_at.elapsed().as_secs();
                let elapsed_suffix = if elapsed >= 10 {
                    format!(" ({elapsed}s)")
                } else {
                    String::new()
                };
                let detail = if !last_error.is_empty() {
                    last_error.to_owned()
                } else if s.lang().is_zh() {
                    match (running, worker_pid) {
                        (true, Some(pid)) => format!(
                            "工作进程 (PID {pid}) 已运行，正在校验就绪接口 (127.0.0.1:{effective_port}){elapsed_suffix}"
                        ),
                        (false, Some(pid)) => format!(
                            "工作进程 (PID {pid}) 正在初始化监听 (127.0.0.1:{effective_port}){elapsed_suffix}"
                        ),
                        _ => format!(
                            "正在启动本地服务 (127.0.0.1:{effective_port}, 状态: {observed}){elapsed_suffix}"
                        ),
                    }
                } else {
                    match (running, worker_pid) {
                        (true, Some(pid)) => format!(
                            "Worker (PID {pid}) running — checking readiness on 127.0.0.1:{effective_port}{elapsed_suffix}"
                        ),
                        (false, Some(pid)) => format!(
                            "Worker (PID {pid}) initializing listener on 127.0.0.1:{effective_port}{elapsed_suffix}"
                        ),
                        _ => format!(
                            "Starting local server on 127.0.0.1:{effective_port} ({observed}){elapsed_suffix}"
                        ),
                    }
                };
                s.set_detail(detail);
            }
        } else if direct_app_ready(host, app_port) {
            return Ok(format!("http://{host}:{app_port}"));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if !last_logged_error.is_empty() {
        return Err(format!(
            "application worker did not become ready within 120s: {last_logged_error}"
        ));
    }
    Err("application worker did not become ready within 120s".to_owned())
}

fn stop_worker(host: &str, port: u16, project: &Path) {
    let body = json!({"projectPath": project.to_string_lossy(), "source": "desktop"});
    let _ = http_client::post_json(host, port, "/stop", &body, 15.0);
}

fn build_tray_command(
    project: &Path,
    binary: &Path,
    url: &str,
    token: &str,
    manager_port: u16,
    logs: &Path,
    window_mode: WindowMode,
) -> Command {
    let mut command = command_line(binary);
    command
        .args(["--tray", "--local-server", url])
        .current_dir(project)
        .env("TOFU_PROJECT_PATH", project)
        .env("TOFU_DESKTOP_AGENT_TOKEN", token)
        .env("TOFU_SUPERVISOR_PORT", manager_port.to_string())
        .env("TOFU_LOGS_DIR", logs)
        .env(
            "TOFU_DESKTOP_WINDOW_MODE",
            match window_mode {
                WindowMode::App => "app",
                WindowMode::Browser => "browser",
            },
        );
    if let Some(runtime_root) = logs.parent() {
        command.env(
            "TOFU_DESKTOP_SHELL_PROFILE",
            desktop_app_shell_profile_dir(runtime_root),
        );
    }
    if let Some(ico) = desktop_icon_path(project) {
        command.env("TOFU_DESKTOP_APP_ICON", ico);
    }
    if let Ok(exe) = std::env::current_exe() {
        command.env(
            "TOFU_DESKTOP_LAUNCHER_BIN",
            tofu_manager::win32::normalize_path(exe),
        );
    }
    command
}

fn spawn_tray(
    project: &Path,
    binary: &Path,
    url: &str,
    token: &str,
    manager_port: u16,
    logs: &Path,
    window_mode: WindowMode,
) -> io::Result<Child> {
    let mut command =
        build_tray_command(project, binary, url, token, manager_port, logs, window_mode);
    command.stdout(open_log(logs)).stderr(open_log(logs));
    command.spawn()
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
    token: String,
    #[cfg(windows)]
    process_job: Option<tofu_manager::win32::ProcessJob>,
}

fn attempt_desktop_startup(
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
    }
    #[cfg(windows)]
    if env.get("TOFUDB_BIN").is_none_or(String::is_empty) {
        if let Some(path) = discover_from_project(project, "tofu-db", None) {
            env.insert("TOFUDB_BIN".into(), path.to_string_lossy().into_owned());
        }
    }
    if let Err(error) =
        crate::bootstrap_install::native_source::initialize_storage(project, &env, None)
    {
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
    let token = process_token();
    #[cfg(windows)]
    let process_job = tofu_manager::win32::ProcessJob::new().ok();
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
    if let Some(ref job) = process_job {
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

    // Start the worker with explicit PORT/BIND_HOST so any stale port saved in
    // `server-manager-state.json` is cleanly overridden. If another process
    // grabbed the chosen port in the TOCTOU window (and `--port` wasn't forced),
    // automatically pick another open port and retry immediately.
    let mut start_attempt = 0usize;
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
                    && desktop_shell::is_port_conflict_message(&error)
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

    let url =
        match wait_for_application(&mut manager, host, manager_port, app_port, project, splash) {
            Ok(url) => url,
            Err(error) => {
                stop_worker(host, manager_port, project);
                terminate(&mut manager);
                return Err(error);
            }
        };

    Ok(RunningDesktop {
        manager,
        manager_port,
        app_port,
        url,
        token,
        #[cfg(windows)]
        process_job,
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

pub fn run(args: &[String]) -> i32 {
    let options = match parse_args(args) {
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
        return crate::desktop_join::run_join_flow(
            join_target,
            Some(&options.project),
            options.node.clone(),
            options.browser_tab,
        );
    }
    tofu_manager::win32::set_app_user_model_id(WINDOWS_APP_USER_MODEL_ID);
    install_stop_handlers();
    let lang = desktop_shell::detect_lang();
    let window_mode = desktop_shell::configured_window_mode(options.browser_tab);

    // Ensure `tofu://` custom URL protocol is registered for this executable
    // (per-user HKCU on Windows; no-op on Unix where bundle metadata owns it)
    // so portable installs and moved folders still support one-click server join.
    if let Ok(exe) = std::env::current_exe() {
        let _ = tofu_manager::win32::ensure_url_protocol_registered("tofu", &exe);
    }

    // Hold a named Win32 mutex while active so Inno Setup upgrades detect a
    // running Tofu instance cleanly instead of failing on locked executables.
    #[cfg(windows)]
    let _app_mutex = tofu_manager::win32::NamedMutex::create(WINDOWS_APP_MUTEX_NAME).ok();

    let project = tofu_manager::win32::canonical_path(&options.project);
    let initial_logs = if writable_project(&project) {
        let logs = project.join("logs");
        configure_desktop_log(logs.join("desktop.log"));
        Some(logs)
    } else {
        None
    };

    let mut env = match bootstrap_status::load_dotenv_into_env(&project) {
        Ok(env) => env,
        Err(error) => {
            desktop_log!(
                "[desktop] could not read {}/.env: {error}",
                project.display()
            );
            tofu_manager::envpolicy::process_environment()
        }
    };
    let (configured_host, configured_port) = match bootstrap_status::get_config(&env) {
        Ok(config) => config,
        Err(error) => {
            report_startup_error(
                &options,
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

    let runtime_root = tofu_manager::datapaths::runtime_base(&project, &env);
    let logs = runtime_root.join("logs");
    configure_desktop_log(logs.join("desktop.log"));
    let workspace_profile_dir = desktop_app_shell_profile_dir(&runtime_root);
    let icon_path = desktop_icon_path(&project);
    let workspace_surface_opts = DesktopSurfaceOptions {
        profile_dir: Some(workspace_profile_dir.as_path()),
        icon_path: icon_path.as_deref(),
        frame_style: Some(desktop_workspace_frame_style()),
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
                    if let Err(error) = desktop_shell::open_desktop_surface_with_options(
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
            // If the earlier launcher died while booting and released the lock,
            // seamlessly take over instead of silently exiting with no window.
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

    // Launch the instant branded splash surface BEFORE any slow setup so the
    // user sees immediate polished feedback (<100ms) across all platforms.
    // Use a separate ephemeral profile dir for Splash so it opens at its exact
    // centered 440x380 size without contending with Workspace's persistent profile.
    let mut splash: Option<DesktopSplashServer> = None;
    let mut splash_surface: Option<OpenedSurface> = None;
    let splash_profile_dir = desktop_splash_profile_dir(&runtime_root);
    if options.open_browser {
        match DesktopSplashServer::start(lang, crate::BUILTIN_APP_VERSION.to_owned()) {
            Ok(server) => {
                let initial_url = server.url(window_mode == WindowMode::App);
                let splash_opts = DesktopSurfaceOptions {
                    profile_dir: Some(splash_profile_dir.as_path()),
                    icon_path: icon_path.as_deref(),
                    frame_style: Some(tofu_manager::win32::WindowFrameStyle::TOFU_LIGHT),
                };
                match desktop_shell::open_desktop_surface_with_options(
                    &initial_url,
                    SurfaceKind::Splash,
                    window_mode,
                    &splash_opts,
                ) {
                    Ok(opened) => {
                        splash_surface = Some(opened);
                        splash = Some(server);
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
                        explicit_port.is_some() && desktop_shell::is_port_conflict_message(&error);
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
                report_startup_error(&options, Some(&logs), &error, lang);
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
        #[cfg(windows)]
        process_job,
    } = running;

    desktop_log!("[desktop] application ready at {url} (app :{app_port}, manager :{manager_port})");
    if let Some(ref mut lock) = instance_lock {
        lock.publish_url(&url);
        lock.publish_meta(&project, &url, app_port, manager_port);
    }

    if options.open_browser {
        match (splash.take(), splash_surface) {
            (Some(srv), Some(OpenedSurface::AppWindow)) => {
                // Open the full-size workspace directly on the real app origin
                // in Tofu's isolated app-shell profile so Chromium honors exact
                // centered proportions with zero browser chrome clutter, then
                // let the compact splash close itself and clean up its temp dir.
                if let Err(error) = desktop_shell::open_desktop_surface_with_options(
                    &url,
                    SurfaceKind::Workspace,
                    window_mode,
                    &workspace_surface_opts,
                ) {
                    desktop_log!("[desktop] could not open workspace window: {error}");
                    srv.mark_ready(&url, false);
                } else {
                    srv.mark_ready(&url, true);
                }
                srv.retire_after_handoff();
                let cleanup_dir = splash_profile_dir.clone();
                let _ = std::thread::Builder::new()
                    .name("tofu-splash-profile-clean".into())
                    .spawn(move || {
                        std::thread::sleep(Duration::from_secs(6));
                        let _ = fs::remove_dir_all(&cleanup_dir);
                    });
            }
            (Some(srv), Some(OpenedSurface::BrowserTab)) => {
                // Navigate the already-open splash tab seamlessly into the app.
                srv.mark_ready(&url, false);
                srv.retire_after_handoff();
            }
            (Some(srv), None) => {
                srv.shutdown_now();
                let _ = desktop_shell::open_desktop_surface_with_options(
                    &url,
                    SurfaceKind::Workspace,
                    window_mode,
                    &workspace_surface_opts,
                );
            }
            (None, _) => {
                if let Err(error) = desktop_shell::open_desktop_surface_with_options(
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
                    &token,
                    manager_port,
                    &logs,
                    window_mode,
                ) {
                    Ok(child) => {
                        #[cfg(windows)]
                        if let Some(ref job) = process_job {
                            let _ = job.assign_child(&child);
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
#[path = "desktop_launcher_tests.rs"]
mod tests;
