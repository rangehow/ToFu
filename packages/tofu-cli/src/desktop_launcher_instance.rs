//! Desktop single-instance lock, bundle hardlink materialization, desktop entry
//! executable resolution, CSPRNG process capability token, and graceful `--stop`
//! coordination extracted from `desktop_launcher.rs`.

use super::{existing_binary, invoked_as_desktop, resolve_runtime_root_for_project};
use crate::http_client;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HARDLINKS_MANIFEST_REL: &str = "bin/hardlinks.tsv";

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

/// Resolve the packaged desktop launcher executable (`Tofu`, `Tofu.exe`, or
/// `tofu-desktop`) for OS autostart and `tofu://` URI protocol registration.
///
/// Never returns bare `bin/tofu` / `tofu.exe`, because invoking the CLI alias
/// with `--no-browser` or a bare `tofu://` URI fails when `argv[0]` is not a
/// desktop entry name (`invoked_as_desktop`).
pub(crate) fn resolve_desktop_entry_executable(project: &Path) -> Option<PathBuf> {
    let current = std::env::current_exe()
        .ok()
        .map(tofu_manager::win32::normalize_path);
    resolve_desktop_entry_executable_with_current(project, current.as_deref())
}

pub(super) fn resolve_desktop_entry_executable_with_current(
    project: &Path,
    current_exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(exe) = current_exe {
        if exe.is_file() && invoked_as_desktop(&exe.to_string_lossy()) {
            return Some(exe.to_path_buf());
        }
    }
    let mut candidates = vec![
        project.join("Tofu"),
        project.join("tofu-desktop"),
        project.join("current").join("Tofu"),
        project.join("bin").join("tofu-desktop"),
    ];
    // macOS app bundle: `project` is `Tofu.app/Contents/Resources`, while the
    // launcher executable lives at `Tofu.app/Contents/MacOS/Tofu`.
    if let Some(contents) = project.parent() {
        candidates.push(contents.join("MacOS").join("Tofu"));
    }
    if let Some(exe) = current_exe {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("Tofu"));
            candidates.push(dir.join("tofu-desktop"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("Tofu"));
                candidates.push(parent.join("tofu-desktop"));
            }
        }
    }
    for base in candidates {
        if let Some(found) = existing_binary(base) {
            if invoked_as_desktop(&found.to_string_lossy()) {
                return Some(found);
            }
        }
    }
    None
}

/// Acquire the per-launch desktop agent token. Returns `(token, inherited)`
/// where `inherited == true` when `TOFU_DESKTOP_AGENT_TOKEN` was provided by
/// the parent environment. Fails closed if the OS CSPRNG fails rather than
/// falling back to predictable PID + timestamp entropy.
pub(super) fn process_token() -> Result<(String, bool), String> {
    let inherited = std::env::var("TOFU_DESKTOP_AGENT_TOKEN").unwrap_or_default();
    if !inherited.trim().is_empty() {
        return Ok((inherited.trim().to_owned(), true));
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|err| format!("OS CSPRNG unavailable for desktop agent token: {err}"))?;
    Ok((hex::encode(bytes), false))
}

/// Exclusive per-runtime-root launcher lock preventing duplicate `Tofu` apps
/// from racing on the same data directory and port.
pub(super) struct DesktopInstanceLock {
    lock_file: fs::File,
    url_file: PathBuf,
    meta_file: PathBuf,
    stop_file: PathBuf,
}

pub(super) enum DesktopInstanceState {
    Acquired(DesktopInstanceLock),
    AlreadyRunning { url: Option<String> },
}

pub(super) fn parse_loopback_url_addr(url: &str) -> Option<SocketAddr> {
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

pub(super) fn try_acquire_desktop_instance(
    runtime_root: &Path,
) -> io::Result<DesktopInstanceState> {
    let data_dir = runtime_root.join("data");
    fs::create_dir_all(&data_dir)?;
    let lock_path = data_dir.join(".desktop-launcher.lock");
    let url_file = data_dir.join(".desktop-launcher.url");
    let meta_file = data_dir.join(".desktop-launcher.meta.json");
    let stop_file = data_dir.join(".desktop-launcher.stop");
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
        let _ = fs::remove_file(&stop_file);
        Ok(DesktopInstanceState::Acquired(DesktopInstanceLock {
            lock_file,
            url_file,
            meta_file,
            stop_file,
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
    pub(super) fn publish_url(&self, url: &str) {
        let _ = fs::write(&self.url_file, format!("{url}\n"));
    }

    pub(super) fn publish_meta(
        &self,
        project: &Path,
        url: &str,
        app_port: u16,
        manager_port: u16,
        manager_pid: Option<u32>,
        tray_pid: Option<u32>,
    ) {
        let pid = std::process::id();
        let start_ticks = tofu_manager::procfs::start_ticks(pid as i64);
        let payload = json!({
            "pid": pid,
            "startTicks": start_ticks,
            "projectPath": project.to_string_lossy(),
            "url": url,
            "appPort": app_port,
            "managerPort": manager_port,
            "managerPid": manager_pid,
            "trayPid": tray_pid,
        });
        let _ = fs::write(&self.meta_file, payload.to_string());
    }

    pub(super) fn stop_requested(&self) -> bool {
        self.stop_file.is_file()
    }
}

impl Drop for DesktopInstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.url_file);
        let _ = fs::remove_file(&self.meta_file);
        let _ = fs::remove_file(&self.stop_file);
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

#[cfg(unix)]
fn signal_verified_launcher_pid(pid: i64, expected_start_ticks: Option<i64>) {
    if pid <= 1 || pid == std::process::id() as i64 {
        return;
    }
    if let Some(expected) = expected_start_ticks {
        if tofu_manager::procfs::start_ticks(pid) != Some(expected) {
            return;
        }
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

/// Gracefully stop a running Tofu desktop instance for `project` (used by the
/// Windows installer before in-place upgrade/uninstall so TofuDB flushes cleanly
/// before any forceful cleanup, and by `Tofu --stop`).
///
/// Signals the running launcher (via the cross-platform `.desktop-launcher.stop`
/// sentinel + verified Unix `SIGTERM`) so the launcher drains the worker, stops
/// `tofu-node --tray` and `tofu-manager`, and releases `.desktop-launcher.lock`.
/// Returns `0` only once the launcher lock is released, or `1` if the instance
/// did not stop within the drain deadline.
pub(super) fn stop_running_desktop_instance(project: &Path) -> i32 {
    let canonical = tofu_manager::win32::canonical_path(project);
    let runtime_root = resolve_runtime_root_for_project(&canonical);
    let configured = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|port| port.trim().parse::<u16>().ok())
        .filter(|port| *port != 0);
    stop_desktop_at(
        &canonical,
        &runtime_root,
        configured.into_iter().chain([15001]),
        Duration::from_secs(15),
    )
}

// Only the production boundary above resolves ambient paths and fallback ports.
pub(super) fn stop_desktop_at(
    project: &Path,
    runtime_root: &Path,
    fallback_ports: impl IntoIterator<Item = u16>,
    wait_timeout: Duration,
) -> i32 {
    let data_dir = runtime_root.join("data");
    let meta_path = data_dir.join(".desktop-launcher.meta.json");
    let stop_file = data_dir.join(".desktop-launcher.stop");

    let mut candidate_ports: Vec<u16> = Vec::new();
    let mut target_project = project.to_path_buf();
    let mut launcher_pid: Option<i64> = None;
    let mut launcher_start_ticks: Option<i64> = None;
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
            launcher_pid = meta.get("pid").and_then(Value::as_i64);
            launcher_start_ticks = meta.get("startTicks").and_then(Value::as_i64);
        }
    }

    // Write the cross-platform stop sentinel before contacting the supervisor so
    // the running launcher tears down worker, tray, and manager together.
    if data_dir.is_dir() || fs::create_dir_all(&data_dir).is_ok() {
        let _ = fs::write(&stop_file, format!("{}\n", std::process::id()));
    }
    #[cfg(unix)]
    if let Some(pid) = launcher_pid {
        signal_verified_launcher_pid(pid, launcher_start_ticks);
    }
    #[cfg(not(unix))]
    let _ = (launcher_pid, launcher_start_ticks);

    for port in fallback_ports {
        if !candidate_ports.contains(&port) {
            candidate_ports.push(port);
        }
    }
    for port in candidate_ports {
        let body = json!({
            "projectPath": target_project.to_string_lossy(),
            "source": "installer-stop",
        });
        let _ = http_client::post_json("127.0.0.1", port, "/stop", &body, 3.0);
    }

    let deadline = Instant::now() + wait_timeout;
    loop {
        match try_acquire_desktop_instance(runtime_root) {
            Ok(DesktopInstanceState::Acquired(lock)) => {
                drop(lock);
                return 0;
            }
            Ok(DesktopInstanceState::AlreadyRunning { .. }) => {
                if Instant::now() >= deadline {
                    return 1;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(_) => {
                let _ = fs::remove_file(&stop_file);
                return 1;
            }
        }
    }
}
