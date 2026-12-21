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
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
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

const HARDLINKS_MANIFEST_REL: &str = "bin/hardlinks.tsv";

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

fn format_startup_error_dialog(summary: &str, logs_dir: Option<&Path>) -> String {
    let mut body = format!("Tofu could not start.\n\n{summary}");
    if let Some(logs) = logs_dir {
        let manager_log = logs.join("server-manager.log");
        if summary.contains("lifecycle manager exited") {
            if let Some(tail) = read_recent_log_tail(&manager_log, 3) {
                body.push_str("\n\nRecent manager log:\n");
                body.push_str(&tail);
            }
        }
        body.push_str(&format!(
            "\n\nLogs:\n  {}\n  {}",
            logs.join("desktop.log").display(),
            manager_log.display()
        ));
    }
    body
}

fn report_startup_error(options: &Options, logs_dir: Option<&Path>, summary: &str) {
    desktop_log!("[desktop] {summary}");
    let no_dialog = std::env::var("TOFU_DESKTOP_NO_DIALOG").ok();
    if should_show_error_dialog(options.open_browser, options.tray, no_dialog.as_deref()) {
        let dialog_text = format_startup_error_dialog(summary, logs_dir);
        tofu_manager::win32::show_error_dialog("Tofu — Startup Failed", &dialog_text);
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
        Ok(DesktopInstanceState::Acquired(DesktopInstanceLock {
            lock_file,
            url_file,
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
}

impl Drop for DesktopInstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.url_file);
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
                desktop_log!("[desktop] worker not ready: {error}");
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

fn build_tray_command(
    project: &Path,
    binary: &Path,
    url: &str,
    token: &str,
    manager_port: u16,
    logs: &Path,
) -> Command {
    let mut command = command_line(binary);
    command
        .args(["--tray", "--local-server", url])
        .current_dir(project)
        .env("TOFU_PROJECT_PATH", project)
        .env("TOFU_DESKTOP_AGENT_TOKEN", token)
        .env("TOFU_SUPERVISOR_PORT", manager_port.to_string())
        .env("TOFU_LOGS_DIR", logs);
    command
}

fn spawn_tray(
    project: &Path,
    binary: &Path,
    url: &str,
    token: &str,
    manager_port: u16,
    logs: &Path,
) -> io::Result<Child> {
    let mut command = build_tray_command(project, binary, url, token, manager_port, logs);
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
        tofu_manager::win32::configure_background_command(&mut command);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    }
}

fn open_browser_url(url: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        if tofu_manager::win32::open_url_native(url).is_ok() {
            return Ok(());
        }
    }
    browser_command(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

fn open_browser_when_ready(address: SocketAddr, url: String) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !STOP.load(Ordering::SeqCst) {
            if TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok() {
                if let Err(error) = open_browser_url(&url) {
                    desktop_log!("[desktop] could not open browser: {error}");
                }
                return;
            }
            if Instant::now() >= deadline {
                desktop_log!(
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
            let _ = writeln!(std::io::stdout().lock(), "{USAGE}");
            return 0;
        }
        Err(error) => {
            desktop_log!("Tofu desktop: {error}\n\n{USAGE}");
            return 2;
        }
    };
    install_stop_handlers();

    let project = tofu_manager::win32::canonical_path(&options.project);
    let initial_logs = if writable_project(&project) {
        let logs = project.join("logs");
        configure_desktop_log(logs.join("desktop.log"));
        Some(logs)
    } else {
        None
    };
    if let Err(error) = materialize_bundle_hardlinks(&project) {
        report_startup_error(
            &options,
            initial_logs.as_deref(),
            &format!(
                "failed to prepare runtime aliases under {}: {error}\n\nIf installed in a read-only folder (such as C:\\Program Files\\Tofu), run Create-Tofu-Shortcut.ps1 once as Administrator or extract the ZIP into a writable folder.",
                project.display()
            ),
        );
        return 1;
    }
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
            );
            return 2;
        }
    };
    let app_port = options.port.unwrap_or(configured_port);
    if configured_host != "127.0.0.1" && configured_host != "0.0.0.0" {
        desktop_log!("[desktop] forcing loopback binding (configured {configured_host})");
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

    let runtime_root = tofu_manager::datapaths::runtime_base(&project, &env);
    let logs = runtime_root.join("logs");
    configure_desktop_log(logs.join("desktop.log"));
    let instance_lock = match try_acquire_desktop_instance(&runtime_root) {
        Ok(DesktopInstanceState::Acquired(lock)) => Some(lock),
        Ok(DesktopInstanceState::AlreadyRunning { url }) => {
            if let Some(existing_url) = url {
                desktop_log!("[desktop] Tofu is already running at {existing_url}");
                if options.open_browser {
                    let reachable = parse_loopback_url_addr(&existing_url).is_some_and(|addr| {
                        TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
                    });
                    if reachable {
                        if let Err(error) = open_browser_url(&existing_url) {
                            desktop_log!("[desktop] could not open browser: {error}");
                        }
                    }
                }
            } else {
                desktop_log!(
                    "[desktop] another Tofu desktop instance is already starting for {}",
                    runtime_root.display()
                );
            }
            return 0;
        }
        Err(error) => {
            desktop_log!("[desktop] warning: could not acquire single-instance lock: {error}");
            None
        }
    };

    #[cfg(windows)]
    if env.get("TOFUDB_BIN").is_none_or(String::is_empty) {
        if let Some(path) = discover_from_project(&project, "tofu-db", None) {
            env.insert("TOFUDB_BIN".into(), path.to_string_lossy().into_owned());
        }
    }
    if let Err(error) =
        crate::bootstrap_install::native_source::initialize_storage(&project, &env, None)
    {
        report_startup_error(
            &options,
            Some(&logs),
            &format!("storage initialization failed: {error}"),
        );
        return 1;
    }

    let manager_binary = match discover_manager(&project, options.manager.clone()) {
        Some(binary) => binary,
        None => {
            report_startup_error(
                &options,
                Some(&logs),
                &format!(
                    "no tofu-manager binary next to {}; run `make build-native`",
                    project.display()
                ),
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
    #[cfg(windows)]
    let process_job = tofu_manager::win32::ProcessJob::new().ok();
    desktop_log!(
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
            report_startup_error(
                &options,
                Some(&logs),
                &format!("could not start {}: {error}", manager_binary.display()),
            );
            return 1;
        }
    };
    #[cfg(windows)]
    if let Some(ref job) = process_job {
        let _ = job.assign_child(&manager);
    }

    let host = "127.0.0.1";
    if let Err(error) = wait_for_manager(&mut manager, host, manager_port, &project) {
        terminate(&mut manager);
        report_startup_error(&options, Some(&logs), &error);
        return 1;
    }
    if let Err(error) = start_worker(host, manager_port, &project) {
        terminate(&mut manager);
        report_startup_error(&options, Some(&logs), &error);
        return 1;
    }
    let url = match wait_for_application(&mut manager, host, manager_port, app_port, &project) {
        Ok(url) => url,
        Err(error) => {
            stop_worker(host, manager_port, &project);
            terminate(&mut manager);
            report_startup_error(&options, Some(&logs), &error);
            return 1;
        }
    };
    desktop_log!("[desktop] application ready at {url}");
    if let Some(ref lock) = instance_lock {
        lock.publish_url(&url);
    }

    if options.open_browser {
        let address = format!("{host}:{app_port}")
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], app_port)));
        open_browser_when_ready(address, url.clone());
    }

    let mut tray = if options.tray {
        match discover_node(&project, options.node.clone()) {
            Some(binary) => {
                match spawn_tray(&project, &binary, &url, &token, manager_port, &logs) {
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
