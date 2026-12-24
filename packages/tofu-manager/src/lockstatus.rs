//! Instance-lock, storage-lease and listener observations (`server_manager`).

use crate::json::{read_object, Object, ObjectExt};
use crate::procfs;
use serde_json::{json, Value};
#[cfg(not(windows))]
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::Duration;

/// True for the serving process argv. `tofu-server` is the current entrypoint;
/// `server.py` remains recognized only so an in-flight pre-cutover process is
/// adopted and stopped normally instead of being mistaken for a foreign port
/// owner. Nothing in this repository spawns `server.py` any more.
pub fn is_server_command(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    lower.contains("tofu-server") || lower.contains("server.py")
}

/// `pid_is_server`: an unreadable live process is ambiguous and reads as live.
pub fn pid_is_server(pid: i64) -> bool {
    if !procfs::pid_is_alive(pid) {
        return false;
    }
    procfs::cmdline(pid)
        .map(|cmdline| is_server_command(&cmdline))
        .unwrap_or(true)
}

/// `read_lock_status` for the worker data directory resolved by [`crate::datapaths`].
pub fn read_lock_status(project: &Path, worker_data_directory: &Path) -> Object {
    let lock_path = worker_data_directory.join(".server.lock");
    let lock_present = lock_path.is_file();
    let mut map = Object::new();
    map.insert("projectPath".into(), json!(project.to_string_lossy()));
    map.insert("running".into(), Value::Bool(false));
    map.insert("pid".into(), Value::Null);
    map.insert("host".into(), Value::Null);
    map.insert("sameHost".into(), Value::Null);
    map.insert("lockPresent".into(), Value::Bool(lock_present));
    map.insert("stale".into(), Value::Bool(false));
    map.insert("processStartTime".into(), Value::Null);
    map.insert("processStartedAt".into(), Value::Null);
    map.insert("processCwd".into(), Value::Null);
    map.insert("projectMatches".into(), Value::Null);
    map.insert("cmdline".into(), Value::Null);
    map.insert("externalOwner".into(), Value::Null);
    if !lock_present {
        return map;
    }
    let Ok(text) = std::fs::read_to_string(&lock_path) else {
        map.insert("stale".into(), json!(true));
        return map;
    };
    let entry = text.lines().next().unwrap_or("").trim().to_owned();
    let Some((raw_pid, host)) = entry.split_once('@') else {
        map.insert("stale".into(), json!(true));
        return map;
    };
    if raw_pid.is_empty() || !raw_pid.chars().all(|c| c.is_ascii_digit()) {
        map.insert("stale".into(), json!(true));
        return map;
    }
    let pid: i64 = raw_pid.parse().unwrap_or(0);
    let here = procfs::hostname();
    let cwd = procfs::cwd(pid);
    map.insert("pid".into(), json!(pid));
    map.insert(
        "host".into(),
        if host.is_empty() {
            Value::Null
        } else {
            json!(host)
        },
    );
    map.insert(
        "sameHost".into(),
        if host.is_empty() {
            Value::Null
        } else {
            json!(procfs::same_host(host, &here))
        },
    );
    map.insert("processStartTime".into(), json!(procfs::start_ticks(pid)));
    map.insert("processStartedAt".into(), json!(procfs::start_epoch(pid)));
    map.insert("processCwd".into(), json!(cwd));
    map.insert(
        "projectMatches".into(),
        match &cwd {
            Some(cwd) => json!(Path::new(cwd) == project),
            None => Value::Null,
        },
    );
    map.insert("cmdline".into(), json!(procfs::cmdline(pid)));
    map.insert(
        "externalOwner".into(),
        json!(procfs::env_value(pid, "TOFU_MANAGED_BY")),
    );
    if map.get("sameHost") == Some(&json!(false)) {
        return map;
    }
    if pid_is_server(pid) {
        map.insert("running".into(), json!(true));
    } else {
        map.insert("stale".into(), json!(true));
    }
    map
}

fn try_flock(file: &File) -> bool {
    #[cfg(unix)]
    {
        let fd = file.as_raw_fd();
        unsafe {
            if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
                libc::flock(fd, libc::LOCK_UN);
                true
            } else {
                false
            }
        }
    }
    #[cfg(windows)]
    {
        if crate::win32::lock_file(file, true, true).is_ok() {
            let _ = crate::win32::unlock_file(file);
            true
        } else {
            false
        }
    }
}

const OFFLINE_STORAGE_COMMAND_LABELS: [(&str, &str); 2] = [
    ("scripts/storage_deep_clean.py", "SQLite deep clean"),
    (
        "scripts/migrate_sqlite_to_postgres.py",
        "SQLite to PostgreSQL migration",
    ),
];
const OFFLINE_STORAGECTL_COMMANDS: [&str; 4] =
    ["baseline", "integrity-check", "restore", "handoff"];

/// `_legacy_storage_lease_owner` for a live holder's command line.
pub fn legacy_storage_lease_owner(cmdline: &str) -> (&'static str, String) {
    for (marker, label) in OFFLINE_STORAGE_COMMAND_LABELS {
        if cmdline.contains(marker) {
            return ("offline_maintenance", label.to_owned());
        }
    }
    if cmdline.contains("scripts/storagectl.py") {
        for operation in OFFLINE_STORAGECTL_COMMANDS {
            if cmdline.split_whitespace().any(|token| token == operation) {
                return ("offline_maintenance", format!("Storage {operation}"));
            }
        }
    }
    if cmdline.contains("-m lib.storage_authority_sql") {
        return ("storage_authority_sql", "Storage sidecar".to_owned());
    }
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    if tokens.len() >= 2 {
        let base = Path::new(tokens[0])
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if (base == "tofu-db" || base == "tofu-db.exe") && tokens[1] == "serve" {
            return ("storage_authority_sql", "Storage sidecar".to_owned());
        }
        if (base == "tofu-sql-authority" || base == "tofu-sql-authority.exe")
            && (tokens[1] == "serve" || tokens[1] == "--root" || tokens[1].starts_with("--root="))
        {
            return ("storage_authority_sql", "Storage sidecar".to_owned());
        }
    }
    ("unknown", "Storage operation".to_owned())
}

/// `read_storage_lease_status`: the OS lock is the sole authority.
pub fn read_storage_lease_status(data_dir: &Path) -> Object {
    let lock_path = data_dir.join(".storage-sidecar.lock");
    let lease_path = data_dir.join(".storage-sidecar-lease.json");
    let mut result = Object::new();
    result.insert("held".into(), Value::Bool(false));
    result.insert("kind".into(), Value::Null);
    result.insert("label".into(), Value::Null);
    result.insert("pid".into(), Value::Null);
    result.insert("host".into(), Value::Null);
    result.insert("startedAt".into(), Value::Null);
    result.insert("ageSeconds".into(), Value::Null);
    result.insert("holderVerified".into(), Value::Bool(false));
    if !lock_path.is_file() {
        return result;
    }
    match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Err(_) => {
            result.insert("held".into(), json!(true));
            result.insert("kind".into(), json!("unknown"));
            result.insert("label".into(), json!("Storage operation"));
            return result;
        }
        Ok(file) => {
            if try_flock(&file) {
                return result;
            }
            result.insert("held".into(), json!(true));
        }
    }
    let stamp = read_object(&lease_path);
    let host: String = stamp.str_of("host").trim().chars().take(255).collect();
    let pid = stamp.i64_of("pid").filter(|pid| *pid > 1);
    let started_at = Some(stamp.f64_of("started_unix_ms") / 1000.0).filter(|value| *value > 0.0);
    let mut kind = match stamp.str_of("owner_kind").trim().to_lowercase().as_str() {
        "offline_maintenance" => "offline_maintenance".to_owned(),
        "storage_authority_sql" | "tofudb" => "storage_authority_sql".to_owned(),
        "storage_operation" => "storage_operation".to_owned(),
        _ => String::new(),
    };
    let mut label: String = stamp
        .str_of("owner_label")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    let same_host = !host.is_empty() && procfs::same_host(&host, &procfs::hostname());
    let alive_pid = pid.filter(|&pid| same_host && procfs::pid_is_alive(pid));
    let alive = alive_pid.is_some();
    if let Some(pid) = alive_pid {
        let (inferred_kind, inferred_label) =
            legacy_storage_lease_owner(&procfs::cmdline(pid).unwrap_or_default());
        if kind.is_empty() || inferred_kind == "offline_maintenance" {
            kind = inferred_kind.to_owned();
            label = inferred_label;
        }
    }
    if kind.is_empty() {
        kind = "unknown".into();
    }
    if label.is_empty() {
        label = match kind.as_str() {
            "offline_maintenance" => "Offline storage maintenance",
            "storage_authority_sql" => "Storage sidecar",
            _ => "Storage operation",
        }
        .to_owned();
    }
    result.insert("kind".into(), json!(kind));
    result.insert("label".into(), json!(label));
    result.insert("pid".into(), json!(pid));
    result.insert(
        "host".into(),
        if host.is_empty() {
            Value::Null
        } else {
            json!(host)
        },
    );
    result.insert("startedAt".into(), json!(started_at));
    result.insert(
        "ageSeconds".into(),
        json!(started_at.map(|at| ((crate::timing::now() - at).max(0.0) * 10.0).round() / 10.0)),
    );
    result.insert("holderVerified".into(), json!(alive));
    result
}

/// Inspect `/proc/<pid>/fd` and return the subset of listening socket `inodes`
/// held by `pid`.
#[cfg(target_os = "linux")]
fn pid_matching_inodes(
    pid: i64,
    inodes: &std::collections::HashSet<u64>,
) -> std::collections::HashSet<u64> {
    let mut matched = std::collections::HashSet::new();
    let fd_dir = format!("/proc/{pid}/fd");
    let Ok(fds) = std::fs::read_dir(fd_dir) else {
        return matched;
    };
    for fd in fds.flatten() {
        let Ok(link) = std::fs::read_link(fd.path()) else {
            continue;
        };
        let Some(link_str) = link.to_str() else {
            continue;
        };
        if let Some(rest) = link_str
            .strip_prefix("socket:[")
            .and_then(|s| s.strip_suffix(']'))
        {
            if let Ok(inode) = rest.parse::<u64>() {
                if inodes.contains(&inode) {
                    matched.insert(inode);
                    if matched.len() == inodes.len() {
                        break;
                    }
                }
            }
        }
    }
    matched
}

#[cfg(target_os = "linux")]
fn procfs_listener_inodes(port: u16) -> Option<(std::collections::HashSet<u64>, bool)> {
    let target_hex = format!("{port:04X}");
    let mut inodes = std::collections::HashSet::new();
    let mut complete = true;
    let mut parsed_any = false;

    for proc_net in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let content = match std::fs::read_to_string(proc_net) {
            Ok(content) => content,
            Err(error)
                if proc_net == "/proc/net/tcp6" && error.kind() == std::io::ErrorKind::NotFound =>
            {
                continue
            }
            Err(_) => {
                complete = false;
                continue;
            }
        };
        parsed_any = true;
        for line in content.lines().skip(1) {
            let mut cols = line.split_whitespace();
            let _sl = cols.next();
            let Some(local_addr) = cols.next() else {
                continue;
            };
            let _rem_addr = cols.next();
            let Some(state) = cols.next() else {
                continue;
            };
            if state != "0A" {
                continue;
            }
            let Some((_, hex_port)) = local_addr.rsplit_once(':') else {
                continue;
            };
            if !hex_port.eq_ignore_ascii_case(&target_hex) {
                continue;
            }
            // Columns 4..8: tx/rx_queue, tr/tm, retrnsmt, uid, timeout; column 9: inode.
            match cols.nth(5).and_then(|value| value.parse::<u64>().ok()) {
                Some(inode) if inode > 0 => {
                    inodes.insert(inode);
                }
                _ => complete = false,
            }
        }
    }

    parsed_any.then_some((inodes, complete))
}

/// Resolve listening socket inodes for `port` directly from Linux
/// `/proc/net/tcp` and `/proc/net/tcp6` (state `0A` = `TCP_LISTEN`), then map
/// those inodes to owning PIDs via `/proc/<pid>/fd` — zero subprocess forks.
///
/// When `expected_pid` is provided, `/proc/<expected_pid>/fd` is inspected
/// first; if every listening socket inode for `port` is accounted for by that
/// PID, the function returns immediately without walking `/proc` across every
/// process on the host. Falls back to a full `/proc` walk whenever an
/// unmatched listening inode remains.
#[cfg(target_os = "linux")]
fn listener_pids_procfs_hinted(port: u16, expected_pid: Option<u32>) -> Option<Vec<i64>> {
    use std::collections::BTreeSet;

    let (inodes, _) = procfs_listener_inodes(port)?;
    if inodes.is_empty() {
        return Some(Vec::new());
    }

    let mut found = BTreeSet::new();
    let hinted_i64 = expected_pid.filter(|&p| p > 0).map(i64::from);
    if let Some(hint_pid) = hinted_i64 {
        let matched = pid_matching_inodes(hint_pid, &inodes);
        if !matched.is_empty() {
            found.insert(hint_pid);
            if matched.len() == inodes.len() {
                return Some(found.into_iter().collect());
            }
        }
    }

    let Ok(proc_entries) = std::fs::read_dir("/proc") else {
        return None;
    };
    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = pid_str.parse::<i64>() else {
            continue;
        };
        if hinted_i64 == Some(pid) {
            continue;
        }
        if !pid_matching_inodes(pid, &inodes).is_empty() {
            found.insert(pid);
        }
    }
    Some(found.into_iter().collect())
}

/// Confirm the worker owns all listening sockets on the port.
pub(crate) fn worker_owns_listeners(pid: i64, port: u16) -> bool {
    #[cfg(target_os = "linux")]
    {
        procfs_listener_inodes(port).is_some_and(|(inodes, complete)| {
            complete && !inodes.is_empty() && pid_matching_inodes(pid, &inodes) == inodes
        })
    }
    #[cfg(windows)]
    {
        crate::win32::tcp_listener_pids(port)
            .is_some_and(|pids| !pids.is_empty() && pids.iter().all(|owner| *owner == pid))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (pid, port);
        false
    }
}

#[cfg(all(target_os = "linux", test))]
fn listener_pids_procfs(port: u16) -> Option<Vec<i64>> {
    listener_pids_procfs_hinted(port, None)
}

/// Resolve PIDs listening on TCP `port`. On Linux, reads `/proc/net/tcp{,6}`
/// and `/proc/<pid>/fd` directly (avoiding ~17,280 `ss -ltnp` forks/day on the
/// 5s reconcile tick); falls back to `ss -ltnp` if procfs is unavailable.
pub fn listener_pids(port: u16) -> Vec<i64> {
    listener_pids_hinted(port, None)
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn listener_pids_via_ss(program: &OsStr, port: u16, timeout: f64) -> Vec<i64> {
    let Ok(output) = crate::child::run_captured(crate::child::CaptureSpec {
        program,
        args: vec![OsString::from("-ltnp")],
        cwd: None,
        env_clear: false,
        envs: Vec::new(),
        timeout,
        stdin: None,
        cancel: None,
    }) else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let suffix = format!(":{port}");
    let mut found = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if !columns
            .iter()
            .take(6)
            .any(|column| column.ends_with(&suffix))
        {
            continue;
        }
        let mut rest = line;
        while let Some(at) = rest.find("pid=") {
            rest = &rest[at + 4..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(pid) = digits.parse() {
                found.insert(pid);
            }
        }
    }
    found.into_iter().collect()
}

#[cfg(target_os = "macos")]
fn listener_pids_via_lsof(port: u16, timeout: f64) -> Vec<i64> {
    let Ok(output) = crate::child::run_captured(crate::child::CaptureSpec {
        program: OsStr::new("lsof"),
        args: vec![
            OsString::from("-nP"),
            OsString::from(format!("-iTCP:{port}")),
            OsString::from("-sTCP:LISTEN"),
            OsString::from("-Fp"),
        ],
        cwd: None,
        env_clear: false,
        envs: Vec::new(),
        timeout,
        stdin: None,
        cancel: None,
    }) else {
        return Vec::new();
    };
    let mut found = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(raw) = line.strip_prefix('p') {
            if let Ok(pid) = raw.trim().parse::<i64>() {
                if pid > 0 {
                    found.insert(pid);
                }
            }
        }
    }
    found.into_iter().collect()
}

/// Hinted variant of [`listener_pids`]: checks `/proc/<expected_pid>/fd` first
/// and skips walking the rest of `/proc` when every listening socket inode on
/// `port` belongs to `expected_pid`.
pub fn listener_pids_hinted(port: u16, expected_pid: Option<u32>) -> Vec<i64> {
    #[cfg(target_os = "linux")]
    {
        if let Some(pids) = listener_pids_procfs_hinted(port, expected_pid) {
            return pids;
        }
        listener_pids_via_ss(
            OsStr::new("ss"),
            port,
            crate::engine_control::PROBE_TIMEOUT.as_secs_f64(),
        )
    }
    #[cfg(windows)]
    {
        let _ = expected_pid;
        crate::win32::tcp_listener_pids(port).unwrap_or_default()
    }
    #[cfg(target_os = "macos")]
    {
        let _ = expected_pid;
        listener_pids_via_lsof(port, crate::engine_control::PROBE_TIMEOUT.as_secs_f64())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = expected_pid;
        listener_pids_via_ss(
            OsStr::new("ss"),
            port,
            crate::engine_control::PROBE_TIMEOUT.as_secs_f64(),
        )
    }
}

/// TCP ports currently in `LISTEN` state owned by `pid` (used on Windows where
/// `/proc/<pid>/cmdline` and `/proc/<pid>/environ` are unavailable).
pub fn listening_ports_for_pid(pid: i64) -> Vec<u16> {
    #[cfg(windows)]
    {
        u32::try_from(pid)
            .ok()
            .and_then(crate::win32::tcp_listening_ports_for_pid)
            .unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        Vec::new()
    }
}

pub fn port_accepts(port: u16) -> bool {
    let v4: SocketAddr = ([127, 0, 0, 1], port).into();
    if TcpStream::connect_timeout(&v4, Duration::from_millis(500)).is_ok() {
        return true;
    }
    let v6: SocketAddr = (std::net::Ipv6Addr::LOCALHOST, port).into();
    TcpStream::connect_timeout(&v6, Duration::from_millis(200)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_live_lock_holder_reports_running_with_identity() {
        use std::os::unix::process::CommandExt;

        let directory =
            std::env::temp_dir().join(format!("tofu-manager-lock-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        // argv[0] must name server.py, as the production worker does. Setting
        // it directly is portable; `sh -c 'exec -a ...'` is a bashism and fails
        // on hosts whose /bin/sh is dash, leaving the holder already exited.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .arg0("server.py")
            .spawn()
            .unwrap();
        std::fs::write(
            directory.join(".server.lock"),
            format!("{}@{}\n", child.id(), procfs::hostname()),
        )
        .unwrap();
        let deadline = crate::timing::Deadline::after(10.0);
        while !procfs::cmdline(child.id() as i64)
            .unwrap_or_default()
            .contains("server.py")
            && !deadline.expired()
        {
            crate::timing::sleep(0.02);
        }
        let status = read_lock_status(Path::new("/nonexistent-project"), &directory);
        assert_eq!(status["pid"], json!(child.id()));
        assert_eq!(status["sameHost"], json!(true));
        assert_eq!(status["running"], json!(true), "{status:?}");
        assert_eq!(status["projectMatches"], json!(false));
        let _ = child.kill();
        let _ = child.wait();
        let stale = read_lock_status(Path::new("/x"), &directory);
        assert_eq!(stale["stale"], json!(true));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn is_server_command_matches_windows_mixed_case_executable_paths() {
        assert!(is_server_command(
            r"C:\Program Files\Tofu\bin\TOFU-SERVER.EXE"
        ));
        assert!(is_server_command(
            r"C:\Users\Alice\AppData\Local\Programs\Tofu\bin\tofu-server.exe"
        ));
        assert!(is_server_command("/usr/local/bin/tofu-server serve"));
        assert!(!is_server_command(r"C:\Windows\System32\notepad.exe"));
    }

    #[test]
    fn lock_host_comparison_ignores_case() {
        let directory =
            std::env::temp_dir().join(format!("tofu-manager-lock-ci-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let host = procfs::hostname().to_ascii_uppercase();
        if !host.is_empty() {
            std::fs::write(
                directory.join(".server.lock"),
                format!("{}@{}\n", std::process::id(), host),
            )
            .unwrap();
            let status = read_lock_status(Path::new("/nonexistent-project"), &directory);
            assert_eq!(status["sameHost"], json!(true), "{status:?}");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_unheld_storage_lock_is_free() {
        let directory =
            std::env::temp_dir().join(format!("tofu-manager-lease-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(".storage-sidecar.lock"), b"").unwrap();
        assert_eq!(read_storage_lease_status(&directory)["held"], json!(false));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn procfs_listener_pids_finds_bound_loopback_socket_without_spawning_ss() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let self_pid = std::process::id();
        let self_pid_i64 = i64::from(self_pid);
        // Fast path: hinted to owning PID accounts for all inodes directly.
        let hinted =
            listener_pids_procfs_hinted(port, Some(self_pid)).expect("procfs readable on Linux");
        assert_eq!(hinted, vec![self_pid_i64]);
        assert!(worker_owns_listeners(self_pid_i64, port));
        assert!(!worker_owns_listeners(1, port));
        // Fallback path: wrong hint still discovers the true owner via `/proc`.
        let wrong_hint =
            listener_pids_procfs_hinted(port, Some(1)).expect("procfs fallback readable on Linux");
        assert!(
            wrong_hint.contains(&self_pid_i64),
            "expected fallback procfs lookup to find {self_pid_i64}, got {wrong_hint:?}"
        );
        // Unhinted path remains compatible.
        let pids = listener_pids_procfs(port).expect("procfs readable on Linux");
        assert!(
            pids.contains(&self_pid_i64),
            "expected procfs listener_pids({port}) to contain {self_pid_i64}, got {pids:?}"
        );
        drop(listener);
    }

    #[cfg(unix)]
    #[test]
    fn ss_fallback_separates_stderr_and_bounds_timeout() {
        let dir = std::env::temp_dir().join(format!("tofu-manager-ss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake_ss = dir.join("ss");
        crate::write_executable(
            &fake_ss,
            concat!(
                "#!/bin/sh\n",
                "echo 'LISTEN 0 128 127.0.0.1:15000 0.0.0.0:* users:((\"evil\",pid=999,fd=3))' >&2\n",
                "echo 'LISTEN 0 128 127.0.0.1:15000 0.0.0.0:* users:((\"tofu\",pid=4242,fd=4))'\n",
            ),
        );
        assert_eq!(
            listener_pids_via_ss(fake_ss.as_os_str(), 15000, 5.0),
            vec![4242]
        );

        let hanging_ss = dir.join("ss-hang");
        crate::write_executable(&hanging_ss, "#!/bin/sh\nsleep 60 &\nwait\n");
        assert_eq!(
            listener_pids_via_ss(hanging_ss.as_os_str(), 15000, 0.25),
            Vec::<i64>::new()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
