//! Native Rust diagnostics (`tofu doctor`, `tofu ctl doctor`, `tofu ctl health`)
//! replacing `healthcheck` and `tofu ctl doctor`.
//!
//! Probes the lifecycle supervisor (`/health`, `/status`), live server
//! (`/healthz`, `/api/health`, `/api/ready`), storage authority (`tofu-sql-authority status`
//! and TofuDB/SQLite data roots), `.server.lock` and `.storage-sidecar-lease.json`
//! via `tofu_manager::lockstatus`, TCP listener occupancy, cgroup memory & disk
//! snapshots, SQLite backup freshness, cron recovery state, and the compiled Rust
//! binary inventory.

use crate::bounded_exec;
use crate::dispatch;
use crate::http_client::{self, percent_encode};
use crate::login_url::parse_env_boolean;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
#[cfg(unix)]
use std::ffi::CString;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::fingerprint;
use tofu_manager::json::{python_pretty, ObjectExt};
use tofu_manager::lockstatus;
use tofu_manager::probe;
use tofu_manager::resource_policy;
use tofu_manager::timing;

pub const DEFAULT_PROBE_TIMEOUT_SECS: f64 = 2.5;
pub const STARTUP_STUCK_SECONDS: f64 = 300.0;
const FINITE_MEMORY_SENTINEL: u64 = 1u64 << 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorMode {
    Doctor,
    Health,
}

impl DoctorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DoctorMode::Doctor => "doctor",
            DoctorMode::Health => "health",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DoctorOptions {
    pub project: PathBuf,
    pub supervisor_host: String,
    pub supervisor_port: u16,
    pub port_override: Option<u16>,
    pub front_port_override: Option<u16>,
    pub json: bool,
    pub mode: DoctorMode,
    pub probe_timeout_secs: f64,
}

fn canonical_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn env_truthy(raw: Option<&str>) -> bool {
    matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on" | "enabled")
    )
}

pub fn lookup_setting(ambient: &Env, dotenv: &Env, key: &str) -> Option<String> {
    let mut names = vec![key.to_owned()];
    if let Some(rest) = key.strip_prefix("TOFU_") {
        names.push(format!("CHATUI_{rest}"));
    }
    for name in &names {
        if let Some(value) = ambient.get(name).filter(|v| !v.trim().is_empty()) {
            return Some(value.trim().to_owned());
        }
    }
    for name in &names {
        if let Some(value) = dotenv.get(name).filter(|v| !v.trim().is_empty()) {
            return Some(value.trim().to_owned());
        }
    }
    None
}

/// Extract repeated single-value options from a forwarded argument list.
pub fn forwarded_option_values(args: &[String], name: &str) -> Result<Vec<String>, String> {
    let mut values = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let item = args[index].as_str();
        if item == name {
            if index + 1 >= args.len() || args[index + 1].starts_with("--") {
                return Err(format!("{name} requires a value"));
            }
            values.push(args[index + 1].clone());
            index += 2;
            continue;
        }
        if let Some(rest) = item.strip_prefix(&format!("{name}=")) {
            if rest.is_empty() {
                return Err(format!("{name} requires a value"));
            }
            values.push(rest.to_owned());
        }
        index += 1;
    }
    if values.len() > 1 {
        return Err(format!("{name} may be supplied only once"));
    }
    Ok(values)
}

/// Exact port of `tofu ctl::_forwarded_server_options_error`.
pub fn validate_forwarded_server_options(
    project: &Path,
    args: &[String],
    server_env: &Env,
) -> Option<String> {
    const VALUE_OPTIONS: &[&str] = &["--host", "--port", "--certfile", "--keyfile", "--workers"];
    let mut seen_flags: BTreeSet<&str> = BTreeSet::new();
    let mut index = 0;
    while index < args.len() {
        let item = args[index].as_str();
        if item == "--no-tls" {
            if !seen_flags.insert("--no-tls") {
                return Some("--no-tls may be supplied only once".into());
            }
            index += 1;
            continue;
        }
        if VALUE_OPTIONS.contains(&item) {
            if index + 1 >= args.len() || args[index + 1].starts_with("--") {
                return Some(format!("{item} requires a value"));
            }
            index += 2;
            continue;
        }
        if let Some((opt, val)) = item.split_once('=') {
            if VALUE_OPTIONS.contains(&opt) {
                if val.is_empty() {
                    return Some(format!("{opt} requires a value"));
                }
                index += 1;
                continue;
            }
        }
        if item.starts_with('-') {
            return Some("unsupported server option. Run `tofu ctl --help`".into());
        }
        return Some("positional server arguments are not supported".into());
    }

    let ports = match forwarded_option_values(args, "--port") {
        Ok(v) => v,
        Err(err) => return Some(err),
    };
    let raw_port = ports
        .first()
        .map(String::as_str)
        .or_else(|| server_env.get("PORT").map(String::as_str));
    if let Some(raw) = raw_port {
        if envpolicy::valid_port(raw).is_none() {
            let source = if !ports.is_empty() { "--port" } else { "PORT" };
            return Some(format!(
                "{source} must be an integer from 1 to 65535 (got {raw:?})"
            ));
        }
    }

    let workers = match forwarded_option_values(args, "--workers") {
        Ok(v) => v,
        Err(err) => return Some(err),
    };
    if let Some(raw_workers) = workers.first() {
        let count = raw_workers.trim().parse::<i64>().unwrap_or(0);
        if count != 1 {
            return Some("--workers must be 1; scale with separate replicas".into());
        }
    }

    let mut certs = Vec::new();
    let mut keys = Vec::new();
    for opt in ["--host", "--certfile", "--keyfile"] {
        match forwarded_option_values(args, opt) {
            Ok(vals) => {
                if opt == "--certfile" {
                    certs = vals;
                } else if opt == "--keyfile" {
                    keys = vals;
                }
            }
            Err(err) => return Some(err),
        }
    }
    let cert_configured = !certs.is_empty()
        || server_env
            .get("TLS_CERTFILE")
            .is_some_and(|v| !v.is_empty());
    let key_configured =
        !keys.is_empty() || server_env.get("TLS_KEYFILE").is_some_and(|v| !v.is_empty());
    if cert_configured != key_configured {
        return Some("--certfile and --keyfile must be configured together".into());
    }
    if cert_configured && key_configured {
        let cert_val = certs
            .first()
            .cloned()
            .or_else(|| server_env.get("TLS_CERTFILE").cloned())
            .unwrap_or_default();
        let key_val = keys
            .first()
            .cloned()
            .or_else(|| server_env.get("TLS_KEYFILE").cloned())
            .unwrap_or_default();
        for (label, raw_path) in [
            ("--certfile/TLS_CERTFILE", cert_val),
            ("--keyfile/TLS_KEYFILE", key_val),
        ] {
            let mut p = PathBuf::from(&raw_path);
            if !p.is_absolute() {
                p = project.join(p);
            }
            if !p.is_file() {
                return Some(format!("{label} file does not exist: {}", p.display()));
            }
        }
    }

    let raw_tls = server_env.get("TOFU_TLS").map(|s| s.trim()).unwrap_or("");
    if !raw_tls.is_empty()
        && parse_env_boolean(raw_tls).is_none()
        && !seen_flags.contains("--no-tls")
        && !(cert_configured && key_configured)
    {
        return Some(format!(
            "unsupported TOFU_TLS={raw_tls:?}; expected 0/1, false/true, no/yes, off/on, or disabled/enabled"
        ));
    }
    None
}

pub fn requested_server_port(args: &[String], server_env: &Env) -> Option<u16> {
    let ports = forwarded_option_values(args, "--port").ok()?;
    let raw = ports
        .first()
        .map(String::as_str)
        .or_else(|| server_env.get("PORT").map(String::as_str))?;
    envpolicy::valid_port(raw)
}

/// Resolve `PORT` for offline diagnostics and retain invalid-config evidence.
pub fn configured_port_snapshot(project: &Path, ambient: &Env) -> Value {
    if let Some(raw) = ambient.get("PORT") {
        let valid = envpolicy::valid_port(raw);
        return json!({
            "source": "environment",
            "raw": raw.chars().take(80).collect::<String>(),
            "valid": valid.is_some(),
            "port": valid.unwrap_or(envpolicy::DEFAULT_SERVER_PORT),
        });
    }
    let dotenv_path = project.join(".env");
    match envpolicy::read_dotenv(&dotenv_path) {
        Ok(values) => {
            let (source, raw) = match values.get("PORT") {
                Some(v) => ("project .env", v.as_str()),
                None => ("default", "15000"),
            };
            let valid = envpolicy::valid_port(raw);
            json!({
                "source": source,
                "raw": raw.chars().take(80).collect::<String>(),
                "valid": valid.is_some(),
                "port": valid.unwrap_or(envpolicy::DEFAULT_SERVER_PORT),
            })
        }
        Err(err) => json!({
            "source": "project .env",
            "raw": "",
            "valid": false,
            "port": envpolicy::DEFAULT_SERVER_PORT,
            "error": err.chars().take(300).collect::<String>(),
        }),
    }
}

/// Read filesystem disk usage for `path`.
pub fn disk_snapshot(path: &Path) -> Value {
    let target = if path.exists() {
        path
    } else {
        path.parent().unwrap_or(Path::new("."))
    };
    #[cfg(unix)]
    {
        let Ok(cpath) = CString::new(target.as_os_str().as_bytes()) else {
            return json!({"error": "invalid path"});
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc != 0 {
            return json!({"error": std::io::Error::last_os_error().to_string()});
        }
        let frsize = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        let total = (stat.f_blocks as u64).saturating_mul(frsize);
        let free = (stat.f_bavail as u64).saturating_mul(frsize);
        let used = total.saturating_sub((stat.f_bfree as u64).saturating_mul(frsize));
        json!({
            "totalBytes": total,
            "usedBytes": used,
            "freeBytes": free,
        })
    }
    #[cfg(windows)]
    {
        match tofu_manager::win32::disk_capacity_bytes(target) {
            (Some(total), Some(free)) => json!({
                "totalBytes": total,
                "usedBytes": total.saturating_sub(free),
                "freeBytes": free,
            }),
            _ => json!({"error": "GetDiskFreeSpaceExW failed"}),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = target;
        json!({"error": "disk usage unsupported on this platform"})
    }
}

fn read_first_text(paths: &[&str]) -> Option<String> {
    for p in paths {
        if let Ok(text) = fs::read_to_string(p) {
            return Some(text.trim().to_owned());
        }
    }
    None
}

fn parse_counter(text: Option<&str>, name: &str) -> Option<u64> {
    for line in text?.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(name) {
            return fields.next()?.parse::<u64>().ok();
        }
    }
    None
}

fn finite_bytes(text: Option<&str>) -> Option<u64> {
    let val = text?.trim().parse::<u64>().ok()?;
    (val < FINITE_MEMORY_SENTINEL).then_some(val)
}

/// Best-effort cgroup memory & worker RSS observation (read-only diagnostics).
pub fn cgroup_memory_snapshot(worker_pid: Option<i64>) -> Value {
    let usage = finite_bytes(
        read_first_text(&[
            "/sys/fs/cgroup/memory.current",
            "/sys/fs/cgroup/memory/memory.usage_in_bytes",
        ])
        .as_deref(),
    );
    let limit = finite_bytes(
        read_first_text(&[
            "/sys/fs/cgroup/memory.max",
            "/sys/fs/cgroup/memory/memory.limit_in_bytes",
        ])
        .as_deref(),
    );
    let stat_text = read_first_text(&[
        "/sys/fs/cgroup/memory.stat",
        "/sys/fs/cgroup/memory/memory.stat",
    ]);
    let reclaimable = parse_counter(stat_text.as_deref(), "total_inactive_file")
        .or_else(|| parse_counter(stat_text.as_deref(), "inactive_file"));
    let effective_usage = match (usage, reclaimable) {
        (Some(u), Some(r)) => Some(u.saturating_sub(r)),
        _ => None,
    };
    let v2_swap = finite_bytes(read_first_text(&["/sys/fs/cgroup/memory.swap.max"]).as_deref());
    let memsw_limit = finite_bytes(
        read_first_text(&["/sys/fs/cgroup/memory/memory.memsw.limit_in_bytes"]).as_deref(),
    );
    let swap_limit = match (v2_swap, memsw_limit, limit) {
        (Some(s), _, _) => Some(s),
        (None, Some(ms), Some(l)) => Some(ms.saturating_sub(l)),
        _ => None,
    };
    let events = read_first_text(&[
        "/sys/fs/cgroup/memory.events",
        "/sys/fs/cgroup/memory/memory.oom_control",
    ]);
    let oom_kills = parse_counter(events.as_deref(), "oom_kill");
    let failcnt =
        finite_bytes(read_first_text(&["/sys/fs/cgroup/memory/memory.failcnt"]).as_deref());
    #[cfg(unix)]
    let worker_rss = worker_pid.filter(|&pid| pid > 0).and_then(|pid| {
        let text = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let rss_pages = text.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if page_size > 0 {
            Some(rss_pages.saturating_mul(page_size as u64))
        } else {
            None
        }
    });
    #[cfg(not(unix))]
    let worker_rss: Option<u64> = {
        let _ = worker_pid;
        None
    };
    let usage_pct = match (usage, limit) {
        (Some(u), Some(l)) if l > 0 => Some(((u as f64) * 1000.0 / (l as f64)).round() / 10.0),
        _ => None,
    };
    let effective_usage_pct = match (effective_usage, limit) {
        (Some(e), Some(l)) if l > 0 => Some(((e as f64) * 1000.0 / (l as f64)).round() / 10.0),
        _ => None,
    };
    json!({
        "usageBytes": usage,
        "limitBytes": limit,
        "usagePct": usage_pct,
        "reclaimableFileBytes": reclaimable,
        "effectiveUsageBytes": effective_usage,
        "effectiveUsagePct": effective_usage_pct,
        "swapLimitBytes": swap_limit,
        "oomKills": oom_kills,
        "failCount": failcnt,
        "workerRssBytes": worker_rss,
    })
}

/// Separate legacy `tofu_guard` cron entries from `# tofu_manager` entries.
pub fn classify_recovery_cron(text: &str) -> (Vec<String>, Vec<String>) {
    let mut legacy = Vec::new();
    let mut manager = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.contains("tofu_guard") {
            legacy.push(line.to_owned());
        }
        if line.contains("# tofu_manager")
            && (line.contains("serverctl.py ensure") || line.contains("ctl ensure"))
        {
            manager.push(line.to_owned());
        }
    }
    (legacy, manager)
}

pub fn read_recovery_cron() -> (Vec<String>, Vec<String>) {
    let mut cmd = Command::new("crontab");
    cmd.arg("-l");
    let Ok(output) = bounded_exec::run_command_output(
        cmd,
        Duration::from_secs_f64(DEFAULT_PROBE_TIMEOUT_SECS),
        None,
        bounded_exec::STREAM_LIMIT,
        bounded_exec::OUTPUT_LIMIT,
    ) else {
        return (Vec::new(), Vec::new());
    };
    if !output.success() || output.stdout_truncated {
        return (Vec::new(), Vec::new());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    classify_recovery_cron(&text)
}

/// Scan `/proc` for live processes whose command line contains both `needle` and `project`.
pub fn matching_proc_pids_and_lines(needle: &str, project: &str) -> Vec<(i64, String)> {
    let mut matches = Vec::new();
    let self_pid = std::process::id() as i64;
    let Ok(entries) = fs::read_dir("/proc") else {
        return matches;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i64>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let cmdline = bytes
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s))
            .collect::<Vec<_>>()
            .join(" ");
        if cmdline.contains(needle) && (project.is_empty() || cmdline.contains(project)) {
            matches.push((pid, format!("{pid} {cmdline}")));
        }
    }
    matches
}

fn legacy_snapshot_inventory(data_dir: &Path) -> Value {
    let legacy_dir = data_dir.join("db_snapshots");
    let mut published_count: u64 = 0;
    let mut temporary_count: u64 = 0;
    let mut published_bytes: u64 = 0;
    let mut temporary_bytes: u64 = 0;
    let mut published_alloc: u64 = 0;
    let mut temporary_alloc: u64 = 0;
    let mut matched: usize = 0;
    let mut truncated = false;

    if let Ok(entries) = fs::read_dir(&legacy_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_published = name.starts_with("tofu-") && name.ends_with(".sqlite3");
            let is_temporary = name.starts_with(".tofu-")
                && name.contains(".sqlite3.tmp-")
                && !name.ends_with("-journal")
                && !name.ends_with("-wal")
                && !name.ends_with("-shm");
            if !(is_published || is_temporary) {
                continue;
            }
            matched += 1;
            if matched > 256 {
                truncated = true;
                break;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let size = meta.len();
            #[cfg(unix)]
            let alloc = meta.blocks().saturating_mul(512);
            #[cfg(not(unix))]
            let alloc = size;
            if is_published {
                published_count += 1;
                published_bytes = published_bytes.saturating_add(size);
                published_alloc = published_alloc.saturating_add(alloc);
            } else {
                temporary_count += 1;
                temporary_bytes = temporary_bytes.saturating_add(size);
                temporary_alloc = temporary_alloc.saturating_add(alloc);
            }
        }
    }
    json!({
        "publishedCount": published_count,
        "publishedBytes": published_bytes,
        "publishedAllocatedBytes": published_alloc,
        "temporaryCount": temporary_count,
        "temporaryBytes": temporary_bytes,
        "temporaryAllocatedBytes": temporary_alloc,
        "totalBytes": published_bytes.saturating_add(temporary_bytes),
        "totalAllocatedBytes": published_alloc.saturating_add(temporary_alloc),
        "allocatedBytesAvailable": cfg!(unix),
        "scanTruncated": truncated,
    })
}

/// Howard Hinnant's civil-to-days algorithm (UTC Unix epoch seconds).
fn utc_civil_to_epoch(year: i32, mon: i32, day: i32, hour: i32, min: i32, sec: i32) -> Option<i64> {
    if !(1..=12).contains(&mon)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let y = year as i64 - if mon <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = mon as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour as i64 * 3600 + min as i64 * 60 + sec as i64)
}

fn parse_iso8601_utc_epoch(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i32 = s.get(0..4)?.parse().ok()?;
    if s.as_bytes().get(4) != Some(&b'-') {
        return None;
    }
    let mon: i32 = s.get(5..7)?.parse().ok()?;
    if s.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let day: i32 = s.get(8..10)?.parse().ok()?;
    if !matches!(s.as_bytes().get(10), Some(b'T' | b' ')) {
        return None;
    }
    let hour: i32 = s.get(11..13)?.parse().ok()?;
    if s.as_bytes().get(13) != Some(&b':') {
        return None;
    }
    let min: i32 = s.get(14..16)?.parse().ok()?;
    if s.as_bytes().get(16) != Some(&b':') {
        return None;
    }
    let sec: i32 = s.get(17..19)?.parse().ok()?;
    let rest = &s[19..];
    // Skip optional fractional seconds
    let tz_part = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        &after_dot[digits..]
    } else {
        rest
    };
    let tz_offset_secs: i64 = if tz_part == "Z" || tz_part == "z" {
        0
    } else if tz_part.len() == 6 && matches!(tz_part.as_bytes()[0], b'+' | b'-') {
        let sign: i64 = if tz_part.as_bytes()[0] == b'-' { -1 } else { 1 };
        let oh: i64 = tz_part.get(1..3)?.parse().ok()?;
        if tz_part.as_bytes()[3] != b':' {
            return None;
        }
        let om: i64 = tz_part.get(4..6)?.parse().ok()?;
        sign * (oh * 3600 + om * 60)
    } else {
        return None; // Require explicit timezone like Python's parsed.tzinfo is None check.
    };

    let base = utc_civil_to_epoch(year, mon, day, hour, min, sec)?;
    let epoch = (base - tz_offset_secs) as f64;
    (epoch.is_finite() && epoch > 0.0).then_some(epoch)
}

/// Resolve the effective active storage backend from live health, explicit
/// `TOFU_STORAGE_BACKEND` config, or on-disk authority detection.
pub fn resolve_active_storage_backend(
    storage_reported: Option<&Map<String, Value>>,
    ambient: &Env,
    dotenv: &Env,
    storage_authority: &Value,
) -> String {
    if let Some(live_backend) = storage_reported
        .and_then(|s| s.get("backend"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return live_backend.to_ascii_lowercase();
    }
    if let Some(configured) = lookup_setting(ambient, dotenv, "TOFU_STORAGE_BACKEND") {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            return trimmed.to_ascii_lowercase();
        }
    }
    storage_authority
        .get("detectedBackend")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "uninitialized".into())
}

/// Inspect TofuDB online closed-store backup health across candidate backup roots.
pub fn tofudb_backup_status(
    project: &Path,
    storage_data_dir: &Path,
    ambient: &Env,
    dotenv: &Env,
) -> Value {
    let raw_dir = lookup_setting(ambient, dotenv, "TOFU_SQLITE_SNAPSHOT_DIR").unwrap_or_default();
    let mut configured_dir = if raw_dir.is_empty() {
        project.join("data/backups")
    } else {
        PathBuf::from(&raw_dir)
    };
    if !configured_dir.is_absolute() {
        configured_dir = project.join(configured_dir);
    }
    let max_age_hours = lookup_setting(ambient, dotenv, "TOFU_SQLITE_SNAPSHOT_MAX_AGE_HOURS")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(26.0)
        .clamp(1.0, 24.0 * 30.0);

    let candidate_dirs = [
        configured_dir.join("closed"),
        configured_dir.join("tofudb/closed"),
        storage_data_dir.join("backups/tofudb/closed"),
        project.join("data/backups/closed"),
        project.join("data/backups/tofudb/closed"),
    ];
    let now = timing::now();
    // Track recovery points at millisecond precision (`u64`) so filesystem
    // sub-millisecond `mtime` nanoseconds never outrank an authoritative
    // `LAST_EPOCH` `finished_unix_ms` recorded during the same millisecond
    // (which would otherwise drop `durableSequence`).
    let mut best: Option<(u64, PathBuf, Option<String>, Option<u64>, &'static str)> = None;
    let mut seen = HashSet::new();
    let mut snapshot_count = 0usize;

    for closed_dir in candidate_dirs {
        let canon = canonical_path(&closed_dir);
        if !seen.insert(canon) || !closed_dir.is_dir() {
            continue;
        }
        let snapshots_dir = closed_dir.join("snapshots");
        if let Ok(entries) = fs::read_dir(&snapshots_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("snapshot-") && name.ends_with(".manifest") {
                    let path = entry.path();
                    if let Ok(meta) = fs::symlink_metadata(&path) {
                        if meta.file_type().is_file() {
                            snapshot_count += 1;
                            let mtime_ms = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            if best.as_ref().is_none_or(|cur| mtime_ms > cur.0) {
                                best = Some((
                                    mtime_ms,
                                    closed_dir.clone(),
                                    Some(path.to_string_lossy().into_owned()),
                                    None,
                                    "snapshot-manifest-mtime",
                                ));
                            }
                        }
                    }
                }
            }
        }
        let last_epoch_path = closed_dir.join("LAST_EPOCH");
        if let Ok(text) = fs::read_to_string(&last_epoch_path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                let outcome = parsed.get("outcome").and_then(Value::as_str).unwrap_or("");
                let manifest = parsed
                    .get("manifest")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let manifest_exists = manifest.as_deref().is_some_and(|p| Path::new(p).is_file());
                if outcome == "published" && manifest_exists {
                    let finished_ms = parsed
                        .get("finished_unix_ms")
                        .and_then(Value::as_u64)
                        .filter(|&ms| ms > 0)
                        .or_else(|| {
                            fs::metadata(&last_epoch_path)
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as u64)
                                .filter(|&ms| ms > 0)
                        });
                    if let Some(ts_ms) = finished_ms {
                        let seq = parsed.get("durable_sequence").and_then(Value::as_u64);
                        let same_manifest = best
                            .as_ref()
                            .and_then(|cur| cur.2.as_deref())
                            .zip(manifest.as_deref())
                            .is_some_and(|(cur_path, epoch_path)| {
                                canonical_path(Path::new(cur_path))
                                    == canonical_path(Path::new(epoch_path))
                            });
                        if best
                            .as_ref()
                            .is_none_or(|cur| ts_ms >= cur.0 || same_manifest)
                        {
                            best = Some((ts_ms, closed_dir.clone(), manifest, seq, "last-epoch"));
                        }
                    }
                }
            }
        }
    }

    let best_secs = best.as_ref().map(|item| item.0 as f64 / 1000.0);
    let age_hours = best_secs.map(|ts| ((now - ts).max(0.0) / 3600.0 * 100.0).round() / 100.0);
    json!({
        "backend": "tofudb",
        "snapshotCount": snapshot_count,
        "storeDir": best.as_ref().map(|b| b.1.to_string_lossy().into_owned()),
        "latestManifest": best.as_ref().and_then(|b| b.2.clone()),
        "durableSequence": best.as_ref().and_then(|b| b.3),
        "latestRecoveryPoint": best_secs,
        "latestRecoveryPointSource": best.as_ref().map(|b| b.4),
        "latestAgeHours": age_hours,
        "maxAgeHours": max_age_hours,
        "fresh": age_hours.is_some_and(|h| h <= max_age_hours),
    })
}

/// Cheap canonical SQLite backup freshness and legacy-owner inventory.
pub fn sqlite_snapshot_status(project: &Path, ambient: &Env, dotenv: &Env) -> Value {
    sqlite_snapshot_status_for_backend(project, ambient, dotenv, None)
}

/// Storage-aware SQLite backup status: only marks SQLite snapshots as required
/// when the active storage backend is actually `sqlite` (never produces false
/// positives on `tofudb` or `postgres` deployments with a leftover `tofu.db`).
pub fn sqlite_snapshot_status_for_backend(
    project: &Path,
    ambient: &Env,
    dotenv: &Env,
    active_backend: Option<&str>,
) -> Value {
    let deployment_mode = lookup_setting(ambient, dotenv, "TOFU_DEPLOYMENT_MODE")
        .unwrap_or_else(|| "personal".into())
        .to_ascii_lowercase();
    let db_path = project.join("data/tofu.db");
    let raw_dir = lookup_setting(ambient, dotenv, "TOFU_SQLITE_SNAPSHOT_DIR").unwrap_or_default();
    let mut snapshot_dir = if raw_dir.is_empty() {
        project.join("data/backups")
    } else {
        PathBuf::from(&raw_dir)
    };
    if !snapshot_dir.is_absolute() {
        snapshot_dir = project.join(snapshot_dir);
    }
    let max_age_hours = lookup_setting(ambient, dotenv, "TOFU_SQLITE_SNAPSHOT_MAX_AGE_HOURS")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(26.0)
        .clamp(1.0, 24.0 * 30.0);

    let now = timing::now();
    let mut candidates: Vec<(f64, f64, u64, PathBuf, &'static str)> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    if let Ok(entries) = fs::read_dir(&snapshot_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("storage-sqlite-") && name.ends_with(".sqlite3")) {
                continue;
            }
            scanned += 1;
            if scanned > 256 {
                truncated = true;
                break;
            }
            let path = snapshot_dir.join(&name);
            let manifest_path = snapshot_dir.join(format!("{name}.manifest.json"));
            let Ok(sym_meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
                continue;
            }
            let Ok(manifest_text) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(payload) = serde_json::from_str::<Value>(&manifest_text) else {
                continue;
            };
            let Some(obj) = payload.as_object() else {
                continue;
            };
            let manifest_bytes = obj.get("bytes").and_then(Value::as_u64);
            let sha_ok = obj
                .get("sha256")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() == 64);
            if obj.get("backend").and_then(Value::as_str) != Some("sqlite")
                || obj.get("artifact").and_then(Value::as_str) != Some(name.as_str())
                || obj.get("integrity").and_then(Value::as_str) != Some("ok")
                || manifest_bytes != Some(sym_meta.len())
                || !sha_ok
            {
                continue;
            }
            let mtime = sym_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let (rec_ts, rec_src) = match obj.get("recovery_point_at") {
                None | Some(Value::Null) => (mtime, "artifact-mtime-fallback"),
                Some(Value::String(s)) if s.is_empty() => (mtime, "artifact-mtime-fallback"),
                Some(Value::String(s)) => match parse_iso8601_utc_epoch(s) {
                    Some(ts) => (ts, "manifest"),
                    None => continue,
                },
                _ => continue,
            };
            candidates.push((rec_ts, mtime, sym_meta.len(), path, rec_src));
        }
    }

    let latest = candidates.iter().max_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.3.cmp(&b.3))
    });
    let age_hours = latest.map(|item| ((now - item.0).max(0.0) / 3600.0 * 100.0).round() / 100.0);
    let backend_requires_sqlite = match active_backend.map(str::trim) {
        Some("sqlite") => true,
        Some("tofudb" | "postgres" | "postgresql" | "uninitialized") => false,
        _ => true,
    };
    let required = deployment_mode != "distributed" && backend_requires_sqlite && db_path.is_file();
    let skipped_reason = if !backend_requires_sqlite {
        active_backend.map(|b| format!("active storage backend is {b}"))
    } else {
        None
    };
    json!({
        "activeBackend": active_backend,
        "required": required,
        "skippedReason": skipped_reason,
        "destinationConfigured": !raw_dir.is_empty(),
        "databasePath": db_path.to_string_lossy(),
        "snapshotDir": snapshot_dir.to_string_lossy(),
        "snapshotCount": candidates.len(),
        "snapshotScanTruncated": truncated,
        "latestPath": latest.map(|l| l.3.to_string_lossy().into_owned()),
        "latestSizeBytes": latest.map(|l| l.2),
        "latestMtime": latest.map(|l| l.1),
        "latestRecoveryPoint": latest.map(|l| l.0),
        "latestRecoveryPointSource": latest.map(|l| l.4),
        "latestAgeHours": age_hours,
        "maxAgeHours": max_age_hours,
        "fresh": age_hours.is_some_and(|h| h <= max_age_hours),
        "legacy": legacy_snapshot_inventory(&project.join("data")),
    })
}

/// Probe native Rust storage authority (`tofu-sql-authority status` + TofuDB/SQLite files).
/// Never imports or shells out to Python `lib.storage_authority_sql`.
pub fn storage_authority_probe(project: &Path, storage_data_dir: &Path) -> Value {
    let tofudb_dir = storage_data_dir.join("tofudb-authority");
    let tofudb_present = tofudb_dir.join("CONTROL").is_file();
    let sqlite_path = storage_data_dir.join("tofu.db");
    let sqlite_present = sqlite_path.is_file();

    let sql_auth_spec = dispatch::find_dispatched_subcommand("sql-authority");
    let sql_auth_bin =
        sql_auth_spec.and_then(|spec| dispatch::resolve_binary(spec, Some(project)).ok());

    let mut sql_authority_status: Option<Value> = None;
    let mut sql_authority_error: Option<String> = None;
    if let Some(resolved) = &sql_auth_bin {
        let mut cmd = Command::new(&resolved.path);
        cmd.args(["status", "--root"]).arg(project).arg("--json");
        match bounded_exec::run_command_output(
            cmd,
            Duration::from_secs_f64(DEFAULT_PROBE_TIMEOUT_SECS),
            None,
            bounded_exec::STREAM_LIMIT,
            bounded_exec::OUTPUT_LIMIT,
        ) {
            Ok(out) if out.timed_out => {
                sql_authority_error = Some(format!(
                    "sql-authority status timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s"
                ));
            }
            Ok(out) if out.stdout_truncated => {
                sql_authority_error = Some(format!(
                    "sql-authority status output exceeded {} bytes",
                    bounded_exec::STREAM_LIMIT
                ));
            }
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Ok(parsed) = serde_json::from_str::<Value>(stdout.trim()) {
                    sql_authority_status = Some(parsed);
                } else if !out.success() {
                    sql_authority_error = Some(
                        String::from_utf8_lossy(&out.stderr)
                            .trim()
                            .chars()
                            .take(300)
                            .collect(),
                    );
                }
            }
            Err(err) => {
                sql_authority_error = Some(err.to_string());
            }
        }
    }

    let detected_backend = if tofudb_present {
        "tofudb"
    } else if sqlite_present {
        "sqlite"
    } else {
        "uninitialized"
    };

    json!({
        "detectedBackend": detected_backend,
        "storageDataDir": storage_data_dir.to_string_lossy(),
        "tofudbAuthorityDir": tofudb_dir.to_string_lossy(),
        "tofudbPresent": tofudb_present,
        "sqliteDbPath": sqlite_path.to_string_lossy(),
        "sqlitePresent": sqlite_present,
        "sqlAuthorityBinary": sql_auth_bin.as_ref().map(|r| r.path.to_string_lossy().into_owned()),
        "sqlAuthorityStatus": sql_authority_status,
        "sqlAuthorityError": sql_authority_error,
    })
}

/// Detect whether the manager's configured port disagrees with a live worker's `--port`.
pub fn worker_port_drift(
    manager_status: Option<&Value>,
    lock: &Map<String, Value>,
) -> Option<Value> {
    if !lock.truthy("running") {
        return None;
    }
    let cmdline = lock.str_of("cmdline").trim();
    if cmdline.is_empty() {
        return None;
    }
    let args: Vec<String> = cmdline.split_whitespace().map(str::to_owned).collect();
    let declared_port = forwarded_option_values(&args, "--port")
        .ok()
        .and_then(|vals| vals.first().and_then(|v| envpolicy::valid_port(v)))?;
    let manager_port = manager_status
        .and_then(|s| s.get("port"))
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())?;
    if declared_port == manager_port {
        return None;
    }
    let preferred_scheme = manager_status
        .and_then(|s| s.get("scheme"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let worker_pid = lock.i64_of("pid");
    let probe_result = probe::probe_application_readiness(
        declared_port,
        worker_pid,
        &preferred_scheme,
        DEFAULT_PROBE_TIMEOUT_SECS,
    );
    let mut out = probe_result;
    out.insert("managerPort".into(), json!(manager_port));
    out.insert("workerDeclaredPort".into(), json!(declared_port));
    out.insert("workerPid".into(), json!(worker_pid));
    out.insert(
        "listenerPids".into(),
        json!(lockstatus::listener_pids(declared_port)),
    );
    Some(Value::Object(out))
}

fn parse_clf_timestamp(raw: &str) -> Option<f64> {
    // Format: DD/Mon/YYYY:HH:MM:SS +ZZZZ
    let (date_time, tz) = raw.trim().split_once(' ')?;
    let (date_part, time_part) = date_time.split_once(':')?;
    let date_bits: Vec<&str> = date_part.split('/').collect();
    let time_bits: Vec<&str> = time_part.split(':').collect();
    if date_bits.len() != 3 || time_bits.len() != 3 || tz.len() != 5 {
        return None;
    }
    let day: i32 = date_bits[0].parse().ok()?;
    let mon: i32 = match date_bits[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i32 = date_bits[2].parse().ok()?;
    let hour: i32 = time_bits[0].parse().ok()?;
    let min: i32 = time_bits[1].parse().ok()?;
    let sec: i32 = time_bits[2].parse().ok()?;
    let sign: i64 = match tz.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let oh: i64 = tz[1..3].parse().ok()?;
    let om: i64 = tz[3..5].parse().ok()?;
    let base = utc_civil_to_epoch(year, mon, day, hour, min, sec)?;
    Some((base - sign * (oh * 3600 + om * 60)) as f64)
}

const ACCESS_LOG_TAIL_BYTES: u64 = 2 * 1024 * 1024;

fn read_access_log_tail<R: Read + Seek>(
    reader: &mut R,
    len: u64,
) -> std::io::Result<(u64, Vec<u8>)> {
    let start = len.saturating_sub(ACCESS_LOG_TAIL_BYTES);
    reader.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take(ACCESS_LOG_TAIL_BYTES)
        .read_to_end(&mut buf)?;
    Ok((start, buf))
}

/// Detect last non-headless browser load of `/` in `logs/access.log` (up to last 2 MiB).
pub fn client_ui_load_state(project: &Path, status: Option<&Value>) -> (Option<f64>, bool) {
    let access_log = project.join("logs/access.log");
    let started = status
        .and_then(|s| s.get("processStartedAt"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let last = crate::companion::open_regular_nofollow(&access_log)
        .ok()
        .and_then(|mut f| {
            let len = f.metadata().ok()?.len();
            let (start, buf) = read_access_log_tail(&mut f, len).ok()?;
            let text = String::from_utf8_lossy(&buf);
            let body = if start > 0 {
                text.split_once('\n').map(|(_, rest)| rest).unwrap_or(&text)
            } else {
                &text
            };
            for line in body.lines().rev() {
                if !line.contains("\"GET / ") && !line.contains("\"GET /?") {
                    continue;
                }
                if !line.contains("Mozilla/") || line.contains("HeadlessChrome") {
                    continue;
                }
                let Some(lb) = line.find('[') else { continue };
                let Some(rb) = line[lb + 1..].find(']') else {
                    continue;
                };
                if let Some(ts) = parse_clf_timestamp(&line[lb + 1..lb + 1 + rb]) {
                    return Some(ts);
                }
            }
            None
        });
    let stale = started > 0.0 && last.is_some_and(|t| t < started);
    (last, stale)
}

pub(crate) fn reported_worker_port(status: &Value) -> Option<u16> {
    status
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
}

pub(crate) fn supervisor_project_status(
    project: &Path,
    host: &str,
    port: u16,
    probe: bool,
    timeout: f64,
) -> Result<http_client::HttpResponse, http_client::HttpError> {
    let query = format!(
        "/status?projectPath={}&probe={}",
        percent_encode(&project.to_string_lossy()),
        u8::from(probe),
    );
    http_client::get_json(host, port, &query, timeout)
}

/// Only a successful status for this checkout from a loopback peer may
/// select paths to inspect on the local filesystem.
pub(crate) fn local_project_status<'a>(
    project: &Path,
    response: &'a http_client::HttpResponse,
) -> Option<&'a Value> {
    (response.status == 200
        && response.json.get("ok") == Some(&Value::Bool(true))
        && tofu_contracts::net::is_loopback_or_mapped(response.peer_addr.ip())
        && response.json.get("projectPath").and_then(Value::as_str)
            == Some(project.to_string_lossy().as_ref()))
    .then_some(&response.json)
}

pub(crate) fn diagnostic_data_dir(
    project: &Path,
    dotenv: &Env,
    local_status: Option<&Value>,
) -> PathBuf {
    if let Some(directory) = local_status
        .and_then(|status| status.get("workerDataDir"))
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|path| path.is_absolute())
    {
        return directory.to_path_buf();
    }
    // Older managers publish their forwarded values in serverEnv.
    let server_env = local_status
        .and_then(|status| status.get("serverEnv"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect();
    datapaths::worker_data_directory(project, dotenv, &server_env)
}

fn resolve_worker_port(
    override_port: Option<u16>,
    manager_status: Option<&Value>,
    ambient: &Env,
    dotenv: &Env,
) -> u16 {
    if let Some(port) = override_port {
        return port;
    }
    if let Some(port) = manager_status.and_then(reported_worker_port) {
        return port;
    }
    if let Some(raw) = lookup_setting(ambient, dotenv, "PORT") {
        if let Some(port) = envpolicy::valid_port(&raw) {
            return port;
        }
    }
    envpolicy::DEFAULT_SERVER_PORT
}

fn resolve_healthz_target(
    front_port_override: Option<u16>,
    worker_port: u16,
    ambient: &Env,
    dotenv: &Env,
) -> (String, u16, &'static str) {
    if let Some(port) = front_port_override {
        return ("127.0.0.1".into(), port, "front-port-flag");
    }
    if let Some(raw) = lookup_setting(ambient, dotenv, "TOFU_FRONT_LISTEN") {
        if let Ok(addr) = raw.trim().parse::<SocketAddr>() {
            let host = match addr.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.to_string(),
                IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.to_string(),
                ip => ip.to_string(),
            };
            return (host, addr.port(), "TOFU_FRONT_LISTEN");
        }
    }
    ("127.0.0.1".into(), worker_port, "worker-port")
}

pub fn probe_api_endpoint(
    port: u16,
    path: &str,
    preferred_scheme: &str,
    timeout_secs: f64,
) -> (Value, Option<String>) {
    let schemes = if preferred_scheme == "https" {
        ["https", "http"]
    } else {
        ["http", "https"]
    };
    let mut last_error = String::new();
    for scheme in schemes {
        match probe::get_json_over(port, path, timeout_secs, scheme) {
            Ok((status, payload)) => {
                let url = format!("{scheme}://127.0.0.1:{port}{path}");
                let ok_flag =
                    (200..300).contains(&status) && payload.get("ok") != Some(&Value::Bool(false));
                let mut result = Map::new();
                result.insert("reachable".into(), json!(true));
                result.insert("ok".into(), json!(ok_flag));
                result.insert("httpStatus".into(), json!(status));
                result.insert("scheme".into(), json!(scheme));
                result.insert("url".into(), json!(url));
                for field in ["version", "bootId", "pid", "ready", "state", "storage"] {
                    if let Some(val) = payload.get(field) {
                        result.insert(field.into(), val.clone());
                    }
                }
                result.insert("error".into(), Value::Null);
                return (Value::Object(result), Some(scheme.to_owned()));
            }
            Err(error) => {
                last_error = format!("{scheme}://127.0.0.1:{port}{path}: {error}");
            }
        }
    }
    (
        json!({
            "reachable": false,
            "ok": false,
            "httpStatus": null,
            "scheme": null,
            "url": format!("{}://127.0.0.1:{port}{path}", schemes[0]),
            "error": last_error,
        }),
        None,
    )
}

pub fn probe_healthz_endpoint(host: &str, port: u16, source: &str, timeout_secs: f64) -> Value {
    let url = format!("http://{host}:{port}/healthz");
    match http_client::get_json(host, port, "/healthz", timeout_secs) {
        Ok(response) => {
            let ok_flag =
                response.status == 200 && response.json.get("ok") == Some(&Value::Bool(true));
            let service = response
                .json
                .get("service")
                .and_then(Value::as_str)
                .map(str::to_owned);
            json!({
                "reachable": true,
                "ok": ok_flag,
                "httpStatus": response.status,
                "url": url,
                "targetSource": source,
                "service": service,
                "error": if ok_flag { Value::Null } else { json!(format!("HTTP {}", response.status)) },
            })
        }
        Err(error) => json!({
            "reachable": false,
            "ok": false,
            "httpStatus": null,
            "url": url,
            "targetSource": source,
            "service": null,
            "error": error.to_string(),
        }),
    }
}

fn push_finding(
    findings: &mut Vec<Value>,
    code: &str,
    severity: &str,
    message: impl Into<String>,
    command: Option<&str>,
) {
    findings.push(json!({
        "code": code,
        "severity": severity,
        "message": message.into(),
        "command": command,
    }));
}

fn gib_text(bytes: Option<u64>) -> String {
    match bytes {
        None => "unknown".into(),
        Some(v) => format!("{:.1} GiB", (v as f64) / ((1u64 << 30) as f64)),
    }
}

fn mib_text(bytes: u64) -> String {
    format!("{:.1} MiB", (bytes as f64) / ((1u64 << 20) as f64))
}

fn collect_manifest_asset_refs(
    manifest_path: &Path,
    referenced: &mut HashSet<String>,
) -> Result<bool, String> {
    let text = match fs::read_to_string(manifest_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.to_string()),
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|err| err.to_string())?;
    let Some(obj) = parsed.as_object() else {
        return Err("manifest root must be a JSON object".into());
    };
    let mut record_ref = |raw: &str| {
        let normalized = raw.trim().trim_start_matches("./").trim_start_matches('/');
        if !normalized.is_empty() && !normalized.contains("..") {
            referenced.insert(normalized.to_owned());
        }
    };
    for entry in obj.values() {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        if let Some(file) = entry_obj.get("file").and_then(Value::as_str) {
            record_ref(file);
        }
        for key in ["css", "assets"] {
            if let Some(items) = entry_obj.get(key).and_then(Value::as_array) {
                for item in items {
                    if let Some(path) = item.as_str() {
                        record_ref(path);
                    }
                }
            }
        }
    }
    Ok(true)
}

fn walk_asset_files(
    dir: &Path,
    vite_root: &Path,
    referenced: &HashSet<String>,
    total_files: &mut u64,
    total_bytes: &mut u64,
    referenced_files: &mut u64,
    referenced_bytes: &mut u64,
    unreferenced_files: &mut u64,
    unreferenced_bytes: &mut u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".publish-") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_asset_files(
                &path,
                vite_root,
                referenced,
                total_files,
                total_bytes,
                referenced_files,
                referenced_bytes,
                unreferenced_files,
                unreferenced_bytes,
            );
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Ok(rel) = path.strip_prefix(vite_root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let len = meta.len();
        *total_files = total_files.saturating_add(1);
        *total_bytes = total_bytes.saturating_add(len);
        if referenced.contains(&rel_str) {
            *referenced_files = referenced_files.saturating_add(1);
            *referenced_bytes = referenced_bytes.saturating_add(len);
        } else {
            *unreferenced_files = unreferenced_files.saturating_add(1);
            *unreferenced_bytes = unreferenced_bytes.saturating_add(len);
        }
    }
}

/// Read-only audit of `static/vite/assets/` against `manifest.json` and
/// optional `previous-manifest.json` (zero-downtime rolling window).
pub fn frontend_assets_hygiene_snapshot(project: &Path) -> Value {
    let vite_root = project.join("static/vite");
    let assets_dir = vite_root.join("assets");
    if !assets_dir.is_dir() {
        return json!({
            "available": false,
            "assetsDir": assets_dir.to_string_lossy(),
            "manifestPresent": vite_root.join("manifest.json").is_file(),
            "manifestValid": false,
            "previousManifestPresent": vite_root.join("previous-manifest.json").is_file(),
            "totalFiles": 0,
            "totalBytes": 0,
            "referencedFiles": 0,
            "referencedBytes": 0,
            "unreferencedFiles": 0,
            "unreferencedBytes": 0,
        });
    }
    let mut referenced = HashSet::new();
    let mut manifest_error: Option<String> = None;
    let current = collect_manifest_asset_refs(&vite_root.join("manifest.json"), &mut referenced);
    let previous =
        collect_manifest_asset_refs(&vite_root.join("previous-manifest.json"), &mut referenced);
    let (manifest_present, manifest_valid) = match current {
        Ok(true) => (true, true),
        Ok(false) => (false, false),
        Err(err) => {
            manifest_error = Some(err);
            (true, false)
        }
    };
    let (previous_present, previous_valid) = match previous {
        Ok(true) => (true, true),
        Ok(false) => (false, true),
        Err(err) => {
            if manifest_error.is_none() {
                manifest_error = Some(format!("previous-manifest.json: {err}"));
            }
            (true, false)
        }
    };

    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut referenced_files = 0u64;
    let mut referenced_bytes = 0u64;
    let mut unreferenced_files = 0u64;
    let mut unreferenced_bytes = 0u64;
    walk_asset_files(
        &assets_dir,
        &vite_root,
        &referenced,
        &mut total_files,
        &mut total_bytes,
        &mut referenced_files,
        &mut referenced_bytes,
        &mut unreferenced_files,
        &mut unreferenced_bytes,
    );
    let fully_valid = manifest_valid && previous_valid;
    json!({
        "available": true,
        "assetsDir": assets_dir.to_string_lossy(),
        "manifestPresent": manifest_present,
        "manifestValid": fully_valid,
        "previousManifestPresent": previous_present,
        "manifestError": manifest_error,
        "totalFiles": total_files,
        "totalBytes": total_bytes,
        "referencedFiles": if fully_valid { referenced_files } else { 0 },
        "referencedBytes": if fully_valid { referenced_bytes } else { 0 },
        "unreferencedFiles": if fully_valid { unreferenced_files } else { 0 },
        "unreferencedBytes": if fully_valid { unreferenced_bytes } else { 0 },
    })
}

/// Fast read-only Git worktree hygiene snapshot (single `git worktree list` +
/// single `git rev-list --stdin --not HEAD` ancestry batch).
pub fn git_worktree_hygiene_snapshot(project: &Path) -> Value {
    let probe_timeout = Duration::from_secs_f64(DEFAULT_PROBE_TIMEOUT_SECS);
    let mut wt_cmd = Command::new("git");
    wt_cmd
        .arg("-C")
        .arg(project)
        .args([
            "-c",
            "core.fsmonitor=false",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0");
    let wt_out = match bounded_exec::run_command_output(
        wt_cmd,
        probe_timeout,
        None,
        MAX_FRAME_BODY_BYTES,
        bounded_exec::OUTPUT_LIMIT,
    ) {
        Ok(out) if out.timed_out => {
            return json!({
                "available": false,
                "error": format!("git worktree list timed out after {DEFAULT_PROBE_TIMEOUT_SECS}s"),
            });
        }
        Ok(out) if !out.success() => {
            return json!({
                "available": false,
                "error": String::from_utf8_lossy(&out.stderr).trim().chars().take(200).collect::<String>(),
            });
        }
        Ok(out) if out.stdout_truncated => {
            return json!({
                "available": false,
                "error": format!("git worktree list output exceeded {MAX_FRAME_BODY_BYTES} bytes"),
            });
        }
        Ok(out) => out,
        Err(err) => {
            return json!({
                "available": false,
                "error": err.to_string(),
            });
        }
    };
    let raw = String::from_utf8_lossy(&wt_out.stdout);
    struct WtItem {
        path: PathBuf,
        head: Option<String>,
        locked: bool,
        prunable: bool,
    }
    let mut items: Vec<WtItem> = Vec::new();
    let mut current: Option<WtItem> = None;
    for token in raw.split('\0') {
        if token.is_empty() {
            if let Some(item) = current.take() {
                items.push(item);
            }
            continue;
        }
        if let Some(path) = token.strip_prefix("worktree ") {
            if let Some(prev) = current.take() {
                items.push(prev);
            }
            current = Some(WtItem {
                path: PathBuf::from(path),
                head: None,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(item) = current.as_mut() else {
            continue;
        };
        if let Some(head) = token.strip_prefix("HEAD ") {
            let trimmed = head.trim();
            if !trimmed.is_empty() {
                item.head = Some(trimmed.to_owned());
            }
        } else if token == "locked" || token.starts_with("locked ") {
            item.locked = true;
        } else if token == "prunable" || token.starts_with("prunable ") {
            item.prunable = true;
        }
    }
    if let Some(item) = current.take() {
        items.push(item);
    }

    let total = items.len() as u64;
    let linked = total.saturating_sub(1);
    let main_root = items
        .first()
        .map(|it| canonical_path(&it.path))
        .unwrap_or_else(|| canonical_path(project));
    let integration_root = main_root.join("data/integration/worktrees");
    let raw_integration_root = project.join("data/integration/worktrees");

    let mut missing: u64 = 0;
    let mut prunable: u64 = 0;
    let mut locked: u64 = 0;
    let mut integration: u64 = 0;
    let mut candidate_heads: Vec<&str> = Vec::new();

    for item in items.iter().skip(1) {
        if item.locked {
            locked += 1;
        }
        if item.prunable {
            prunable += 1;
        }
        let exists = item.path.exists();
        if !exists {
            missing += 1;
        }
        let check_path = if exists {
            canonical_path(&item.path)
        } else {
            item.path.clone()
        };
        if check_path.starts_with(&integration_root) || item.path.starts_with(&raw_integration_root)
        {
            integration += 1;
        }
        let is_spare = item
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(".spare-"));
        if exists && !item.locked && !item.prunable && !is_spare {
            if let Some(head) = item.head.as_deref() {
                if matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()) {
                    candidate_heads.push(head);
                }
            }
        }
    }

    let merged_linked: u64 = if candidate_heads.is_empty() {
        0
    } else {
        let mut head_cmd = Command::new("git");
        head_cmd
            .arg("-C")
            .arg(&main_root)
            .args([
                "-c",
                "core.fsmonitor=false",
                "rev-parse",
                "--verify",
                "--quiet",
                "HEAD",
            ])
            .env("GIT_OPTIONAL_LOCKS", "0");
        let head_ok = bounded_exec::run_command_output(
            head_cmd,
            probe_timeout,
            None,
            bounded_exec::OUTPUT_LIMIT,
            bounded_exec::OUTPUT_LIMIT,
        )
        .ok()
        .is_some_and(|out| out.success());
        if !head_ok {
            0
        } else {
            let mut stdin_buf = Vec::new();
            let mut uniq = HashSet::new();
            for head in &candidate_heads {
                if uniq.insert(*head) {
                    stdin_buf.extend_from_slice(head.as_bytes());
                    stdin_buf.push(b'\n');
                }
            }
            let mut rev_cmd = Command::new("git");
            rev_cmd
                .arg("-C")
                .arg(&main_root)
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "rev-list",
                    "--stdin",
                    "--not",
                    "HEAD",
                ])
                .env("GIT_OPTIONAL_LOCKS", "0");
            let unmerged_set: Option<HashSet<String>> = bounded_exec::run_command_output(
                rev_cmd,
                probe_timeout,
                Some(&stdin_buf),
                MAX_FRAME_BODY_BYTES,
                bounded_exec::OUTPUT_LIMIT,
            )
            .ok()
            .filter(|out| out.success() && !out.stdout_truncated)
            .map(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect()
            });
            match unmerged_set {
                Some(unmerged) => candidate_heads
                    .iter()
                    .filter(|head| !unmerged.contains(**head))
                    .count() as u64,
                None => 0,
            }
        }
    };

    let corrupt_refs_report =
        tofu_project::worktree_prune::inspect_or_repair_corrupt_git_refs(project, false, None).ok();
    let corrupt_ref_count = corrupt_refs_report
        .as_ref()
        .map(|r| r.corrupt_refs.len() as u64)
        .unwrap_or(0);
    let corrupt_ref_names: Vec<String> = corrupt_refs_report
        .as_ref()
        .map(|r| {
            r.corrupt_refs
                .iter()
                .map(|item| item.ref_name.clone())
                .collect()
        })
        .unwrap_or_default();

    json!({
        "available": true,
        "totalWorktrees": total,
        "linkedWorktrees": linked,
        "missingWorktrees": missing,
        "prunableWorktrees": prunable,
        "lockedWorktrees": locked,
        "integrationWorktrees": integration,
        "mergedLinkedWorktrees": merged_linked,
        "corruptRefCount": corrupt_ref_count,
        "corruptRefs": corrupt_ref_names,
    })
}

/// Build the complete structured diagnostic report for `tofu doctor` / `tofu ctl health`.
pub fn build_doctor_report(opts: &DoctorOptions) -> Value {
    let project = canonical_path(&opts.project);
    let project_text = project.to_string_lossy().into_owned();
    let ambient = envpolicy::process_environment();
    let dotenv = resource_policy::read_project_dotenv(&project);
    let port_config = configured_port_snapshot(&project, &ambient);
    let startup_env = crate::ctl::collect_forwarded_server_env(&project);
    let startup_err = validate_forwarded_server_options(&project, &[], &startup_env);
    let startup_config = json!({
        "valid": startup_err.is_none(),
        "error": startup_err,
        "tlsRequested": startup_env.get("TOFU_TLS").and_then(|v| parse_env_boolean(v)) == Some(true)
            || startup_env.get("TLS_CERTFILE").is_some_and(|v| !v.is_empty()),
        "customCertificateConfigured": startup_env.get("TLS_CERTFILE").is_some_and(|v| !v.is_empty())
            && startup_env.get("TLS_KEYFILE").is_some_and(|v| !v.is_empty()),
    });

    let timeout = opts.probe_timeout_secs.clamp(0.1, 30.0);
    let manager_health = http_client::get_json(
        &opts.supervisor_host,
        opts.supervisor_port,
        "/health",
        timeout,
    )
    .ok()
    .filter(|resp| resp.status == 200 && resp.json.get("ok") == Some(&Value::Bool(true)))
    .map(|resp| resp.json);

    let status_response = supervisor_project_status(
        &project,
        &opts.supervisor_host,
        opts.supervisor_port,
        true,
        timeout,
    )
    .ok()
    .filter(|resp| resp.status == 200);
    let local_status = status_response
        .as_ref()
        .and_then(|resp| local_project_status(&project, resp));
    let worker_data_dir = diagnostic_data_dir(&project, &dotenv, local_status);
    let storage_data_dir = &worker_data_dir;
    let lock = lockstatus::read_lock_status(&project, &worker_data_dir);
    let storage_lease = lockstatus::read_storage_lease_status(storage_data_dir);
    let manager_status = status_response.map(|resp| resp.json);

    let manager_online = manager_status.is_some();
    let expected_fp = fingerprint::supervisor_source_fingerprint(&project);
    let loaded_fp = manager_status
        .as_ref()
        .and_then(|s| s.get("supervisorSourceFingerprint"))
        .or_else(|| {
            manager_health
                .as_ref()
                .and_then(|h| h.get("sourceFingerprint"))
        })
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let generation_current = manager_online && loaded_fp.as_deref() == Some(expected_fp.as_str());

    let manager_generation = json!({
        "current": generation_current,
        "loadedFingerprint": loaded_fp,
        "expectedFingerprint": expected_fp,
        "version": manager_status
            .as_ref()
            .and_then(|s| s.get("supervisorVersion"))
            .or_else(|| manager_health.as_ref().and_then(|h| h.get("version")))
            .cloned()
            .unwrap_or(Value::Null),
        "implementation": manager_health
            .as_ref()
            .and_then(|h| h.get("implementation"))
            .cloned()
            .unwrap_or(Value::Null),
        "startedAt": manager_status
            .as_ref()
            .and_then(|s| s.get("supervisorStartedAt"))
            .or_else(|| manager_health.as_ref().and_then(|h| h.get("startedAt")))
            .cloned()
            .unwrap_or(Value::Null),
    });

    let worker_port = resolve_worker_port(
        opts.port_override,
        manager_status.as_ref(),
        &ambient,
        &dotenv,
    );
    let preferred_scheme = if env_truthy(lookup_setting(&ambient, &dotenv, "TOFU_TLS").as_deref()) {
        "https"
    } else {
        "http"
    };

    let (api_health, detected_scheme) =
        probe_api_endpoint(worker_port, "/api/health", preferred_scheme, timeout);
    let ready_scheme = detected_scheme.as_deref().unwrap_or(preferred_scheme);
    let (api_ready, _) = probe_api_endpoint(worker_port, "/api/ready", ready_scheme, timeout);

    let (hz_host, hz_port, hz_source) =
        resolve_healthz_target(opts.front_port_override, worker_port, &ambient, &dotenv);
    let healthz = probe_healthz_endpoint(&hz_host, hz_port, hz_source, timeout);

    let listener_pids = lockstatus::listener_pids(worker_port);
    let port_accepting = lockstatus::port_accepts(worker_port);
    let port_drift = worker_port_drift(
        manager_status
            .as_ref()
            .or(Some(&json!({"port": worker_port}))),
        &lock,
    );

    let guard_flag_disabled = project.join("data/.tofu_guard_disabled").exists();
    let guard_loops: Vec<String> =
        matching_proc_pids_and_lines("tofu_guard.sh --loop", &project_text)
            .into_iter()
            .map(|(_, line)| line)
            .collect();
    let (legacy_cron, manager_cron) = read_recovery_cron();
    let memory = cgroup_memory_snapshot(lock.i64_of("pid"));
    let disk = disk_snapshot(&project);
    let storage_authority = storage_authority_probe(&project, storage_data_dir);
    let storage_reported_for_backup = api_health.get("storage").and_then(Value::as_object);
    let active_storage_backend = resolve_active_storage_backend(
        storage_reported_for_backup,
        &ambient,
        &dotenv,
        &storage_authority,
    );
    let snapshot = sqlite_snapshot_status_for_backend(
        &project,
        &ambient,
        &dotenv,
        Some(&active_storage_backend),
    );
    let tofudb_backup = if active_storage_backend == "tofudb" {
        Some(tofudb_backup_status(
            &project,
            storage_data_dir,
            &ambient,
            &dotenv,
        ))
    } else {
        None
    };
    let git_worktrees = git_worktree_hygiene_snapshot(&project);
    let frontend_assets = frontend_assets_hygiene_snapshot(&project);

    let binaries = dispatch::binary_inventory(Some(&project));
    let binaries_found = binaries
        .iter()
        .filter(|entry| entry.get("found") == Some(&Value::Bool(true)))
        .count();
    let binaries_total = binaries.len();

    let api_health_ok = api_health.get("ok") == Some(&Value::Bool(true));
    let healthz_ok = healthz.get("ok") == Some(&Value::Bool(true));
    let api_ready_ok = api_ready.get("ok") == Some(&Value::Bool(true))
        && api_ready.get("ready") != Some(&Value::Bool(false));
    let storage_reported = api_health.get("storage").and_then(Value::as_object);
    let storage_ready = storage_reported.map(|obj| obj.get("ready") == Some(&Value::Bool(true)));
    let server_reachable = api_health_ok || healthz_ok;
    let server_healthy = server_reachable && storage_ready.unwrap_or(true);
    let manager_ready = manager_status.as_ref().is_some_and(|s| {
        s.get("running") == Some(&Value::Bool(true))
            && s.get("observed").and_then(Value::as_str) == Some("running")
            && (s.get("liveness") == Some(&Value::Bool(true))
                || s.get("health") == Some(&Value::Bool(true)))
            && s.get("ready") == Some(&Value::Bool(true))
    });

    let application_url = if api_health_ok {
        api_health
            .get("scheme")
            .and_then(Value::as_str)
            .map(|scheme| format!("{scheme}://localhost:{worker_port}"))
    } else if healthz_ok {
        Some(format!("http://{hz_host}:{hz_port}"))
    } else {
        port_drift
            .as_ref()
            .filter(|d| d.get("ready") == Some(&Value::Bool(true)))
            .and_then(|d| d.get("url"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };

    let mut findings: Vec<Value> = Vec::new();

    if let Some(err) = port_config.get("error").and_then(Value::as_str) {
        push_finding(
            &mut findings,
            "dotenv_unreadable",
            if manager_ready { "warning" } else { "error" },
            format!("cannot read project .env: {err}"),
            Some("rewrite .env as valid UTF-8 under 262144 bytes and verify its permissions"),
        );
    } else if port_config.get("valid") == Some(&Value::Bool(false)) {
        push_finding(
            &mut findings,
            "port_config_invalid",
            if manager_ready { "warning" } else { "error" },
            format!(
                "invalid PORT={:?} from {}; diagnostics fell back to 15000",
                port_config["raw"].as_str().unwrap_or(""),
                port_config["source"].as_str().unwrap_or("unknown"),
            ),
            Some("set PORT to an integer from 1 to 65535 in .env"),
        );
    } else if let Some(err) = startup_config.get("error").and_then(Value::as_str) {
        push_finding(
            &mut findings,
            "startup_config_invalid",
            if manager_ready { "warning" } else { "error" },
            format!("next startup is blocked by invalid listener configuration: {err}"),
            Some("tofu ctl restart"),
        );
    }

    let drift_explains = port_drift
        .as_ref()
        .is_some_and(|d| d.get("ready") == Some(&Value::Bool(true)));
    if let Some(drift) = &port_drift {
        let mgr_p = drift["managerPort"].as_u64().unwrap_or(0);
        let wk_p = drift["workerDeclaredPort"].as_u64().unwrap_or(0);
        let wk_pid = drift["workerPid"].as_i64().unwrap_or(0);
        if drift_explains {
            let url = drift["url"].as_str().unwrap_or("");
            push_finding(
                &mut findings,
                "worker_port_drift",
                "error",
                format!(
                    "manager probes port {mgr_p}, but locked worker PID {wk_pid} is ready at {url}"
                ),
                Some("tofu ctl restart"),
            );
        } else {
            push_finding(
                &mut findings,
                "worker_port_drift",
                "error",
                format!("manager expects port {mgr_p}, while locked worker PID {wk_pid} declares {wk_p}"),
                Some("tofu ctl logs -n 200"),
            );
        }
    }

    match opts.mode {
        DoctorMode::Health => {
            if !server_reachable {
                push_finding(
                    &mut findings,
                    "server_unreachable",
                    "error",
                    format!(
                        "server did not answer /api/health on port {worker_port} or /healthz on {hz_host}:{hz_port}"
                    ),
                    Some("tofu ctl start"),
                );
            }
            if storage_ready == Some(false) {
                let state = storage_reported
                    .and_then(|s| s.get("state"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let detail = storage_reported
                    .and_then(|s| s.get("last_error"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("storage not ready");
                push_finding(
                    &mut findings,
                    "storage_not_ready",
                    "error",
                    format!("storage authority not ready (state={state}): {detail}"),
                    Some("tofu ctl logs -n 200"),
                );
            }
            if !manager_online {
                push_finding(
                    &mut findings,
                    "manager_offline",
                    "warning",
                    format!(
                        "project lifecycle manager is not reachable on {}:{}",
                        opts.supervisor_host, opts.supervisor_port
                    ),
                    Some("tofu manager"),
                );
            }
        }
        DoctorMode::Doctor => {
            if let Some(status) = manager_status.as_ref().and_then(Value::as_object) {
                if !drift_explains {
                    let observed = status.str_of("observed");
                    let desired = status.str_of("desired");
                    let last_error = status.str_of("lastError").trim();
                    match observed {
                        "maintenance" => {
                            push_finding(
                                &mut findings,
                                "storage_maintenance_active",
                                "warning",
                                if last_error.is_empty() {
                                    "offline storage maintenance is active; startup is queued"
                                } else {
                                    last_error
                                },
                                Some("tofu ctl status"),
                            );
                        }
                        "conflict" | "crashloop" | "degraded" => {
                            push_finding(
                                &mut findings,
                                &format!("worker_{observed}"),
                                "error",
                                if last_error.is_empty() {
                                    observed.to_owned()
                                } else {
                                    last_error.to_owned()
                                },
                                Some("tofu ctl logs -n 200"),
                            );
                        }
                        "stopped" if desired == "running" => {
                            push_finding(
                                &mut findings,
                                "worker_unexpectedly_stopped",
                                "error",
                                "manager wants Tofu running, but no worker is running",
                                Some("tofu ctl start"),
                            );
                        }
                        "running" if status.get("ready") != Some(&Value::Bool(true)) => {
                            push_finding(
                                &mut findings,
                                "worker_readiness_failed",
                                "error",
                                if last_error.is_empty() {
                                    "worker application readiness probe is failing"
                                } else {
                                    last_error
                                },
                                Some("tofu ctl logs -n 200"),
                            );
                        }
                        _ => {}
                    }
                }
                if !generation_current {
                    let short = loaded_fp
                        .as_deref()
                        .unwrap_or("unreported")
                        .chars()
                        .take(12)
                        .collect::<String>();
                    push_finding(
                        &mut findings,
                        "supervisor_source_stale",
                        "warning",
                        format!(
                            "lifecycle manager has not loaded the current source generation (loaded {short})"
                        ),
                        Some("tofu ctl reload"),
                    );
                }
                if manager_cron.is_empty() {
                    push_finding(
                        &mut findings,
                        "boot_recovery_missing",
                        "warning",
                        "manager will not recover after host/session restart",
                        Some("tofu ctl install-recovery"),
                    );
                }
            } else {
                push_finding(
                    &mut findings,
                    "manager_offline",
                    "error",
                    format!(
                        "project lifecycle manager is not running on {}:{}",
                        opts.supervisor_host, opts.supervisor_port
                    ),
                    Some("tofu ctl start"),
                );
            }

            if !guard_loops.is_empty() || !legacy_cron.is_empty() {
                push_finding(
                    &mut findings,
                    "competing_lifecycle_owner",
                    "error",
                    "legacy tofu_guard still competes with the lifecycle manager",
                    Some("tofu ctl install-recovery"),
                );
            }

            if storage_ready == Some(false) {
                let state = storage_reported
                    .and_then(|s| s.get("state"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                push_finding(
                    &mut findings,
                    "storage_not_ready",
                    "error",
                    format!("live /api/health reports storage not ready (state={state})"),
                    Some("tofu ctl logs -n 200"),
                );
            }

            if snapshot["required"].as_bool().unwrap_or(false)
                && !snapshot["fresh"].as_bool().unwrap_or(false)
            {
                let msg = if let Some(age) = snapshot["latestAgeHours"].as_f64() {
                    format!(
                        "SQLite snapshot is stale ({age:.1}h > {:.1}h)",
                        snapshot["maxAgeHours"].as_f64().unwrap_or(26.0)
                    )
                } else {
                    "no verified SQLite snapshot was found".into()
                };
                push_finding(
                    &mut findings,
                    "sqlite_snapshot_missing_or_stale",
                    "warning",
                    msg,
                    Some("run/repair the Database Backup schedule and verify its destination"),
                );
            } else if let Some(tdb) = &tofudb_backup {
                let tofudb_present = storage_authority["tofudbPresent"]
                    .as_bool()
                    .unwrap_or(false);
                if tofudb_present && !tdb["fresh"].as_bool().unwrap_or(false) {
                    let msg = if let Some(age) = tdb["latestAgeHours"].as_f64() {
                        format!(
                            "TofuDB online backup is stale ({age:.1}h > {:.1}h)",
                            tdb["maxAgeHours"].as_f64().unwrap_or(26.0)
                        )
                    } else {
                        "no verified TofuDB online backup was found".into()
                    };
                    push_finding(
                        &mut findings,
                        "tofudb_backup_missing_or_stale",
                        "warning",
                        msg,
                        Some("trigger/verify TofuDB online backup under data/backups/closed"),
                    );
                }
            }
        }
    }

    if lock.get("stale") == Some(&Value::Bool(true)) {
        push_finding(
            &mut findings,
            "stale_server_lock",
            "warning",
            format!(
                "stale .server.lock present in {} (holder process is no longer live)",
                worker_data_dir.display()
            ),
            Some("tofu ctl status"),
        );
    }

    if storage_lease.get("held") == Some(&Value::Bool(true))
        && storage_lease.str_of("kind") == "offline_maintenance"
    {
        let label = storage_lease.str_of("label");
        push_finding(
            &mut findings,
            "storage_lease_maintenance",
            "warning",
            format!("storage lease held by offline maintenance ({label})"),
            Some("tofu ctl status"),
        );
    }

    let lock_pid = lock.i64_of("pid");
    let foreign_listeners: Vec<i64> = listener_pids
        .iter()
        .copied()
        .filter(|pid| Some(*pid) != lock_pid)
        .collect();
    if !lock.truthy("running") && !foreign_listeners.is_empty() && !healthz_ok && !api_health_ok {
        push_finding(
            &mut findings,
            "port_conflict",
            "error",
            format!(
                "port {worker_port} is bound by foreign PID(s) {:?} with no live Tofu worker lock",
                foreign_listeners
            ),
            Some("tofu ctl status"),
        );
    }

    if git_worktrees.get("available") == Some(&Value::Bool(true)) {
        let linked = git_worktrees["linkedWorktrees"].as_u64().unwrap_or(0);
        let missing = git_worktrees["missingWorktrees"].as_u64().unwrap_or(0);
        let prunable = git_worktrees["prunableWorktrees"].as_u64().unwrap_or(0);
        let integration = git_worktrees["integrationWorktrees"].as_u64().unwrap_or(0);
        let merged = git_worktrees["mergedLinkedWorktrees"].as_u64().unwrap_or(0);
        if missing > 0 || prunable > 0 || merged > 0 {
            push_finding(
                &mut findings,
                "stale_git_worktrees",
                "warning",
                format!(
                    "Git repository has {linked} linked worktree(s) ({merged} already merged into HEAD, {missing} missing, {prunable} prunable, {integration} under data/integration/worktrees)"
                ),
                Some("tofu project prune-worktrees --dry-run"),
            );
        }
        let corrupt_refs = git_worktrees["corruptRefCount"].as_u64().unwrap_or(0);
        if corrupt_refs > 0 {
            push_finding(
                &mut findings,
                "corrupt_git_refs",
                "warning",
                format!(
                    "Git repository has {corrupt_refs} 0-byte corrupt loose ref(s)/reflog(s) that block `git gc`"
                ),
                Some("tofu project prune-worktrees --apply"),
            );
        }
    }

    if frontend_assets.get("available") == Some(&Value::Bool(true))
        && frontend_assets.get("manifestValid") == Some(&Value::Bool(true))
    {
        let unreferenced_files = frontend_assets["unreferencedFiles"].as_u64().unwrap_or(0);
        let unreferenced_bytes = frontend_assets["unreferencedBytes"].as_u64().unwrap_or(0);
        let total_bytes = frontend_assets["totalBytes"].as_u64().unwrap_or(0);
        if unreferenced_files > 0 {
            push_finding(
                &mut findings,
                "stale_frontend_assets",
                "warning",
                format!(
                    "static/vite/assets/ contains {unreferenced_files} unreferenced hashed asset file(s) ({} redundant of {} total)",
                    mib_text(unreferenced_bytes),
                    mib_text(total_bytes),
                ),
                Some("make ship"),
            );
        }
    }

    let errors: Vec<String> = findings
        .iter()
        .filter(|item| item.get("severity").and_then(Value::as_str) == Some("error"))
        .filter_map(|item| {
            item.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let warnings: Vec<String> = findings
        .iter()
        .filter(|item| item.get("severity").and_then(Value::as_str) == Some("warning"))
        .filter_map(|item| {
            item.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let problems: Vec<String> = findings
        .iter()
        .filter_map(|item| {
            item.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let mut fixes: Vec<String> = Vec::new();
    for item in &findings {
        if let Some(cmd) = item.get("command").and_then(Value::as_str) {
            if !fixes.iter().any(|existing| existing == cmd) {
                fixes.push(cmd.to_owned());
            }
        }
    }

    let healthy = errors.is_empty();
    let lifecycle_healthy = match opts.mode {
        DoctorMode::Doctor => healthy,
        DoctorMode::Health => manager_online && errors.is_empty(),
    };

    json!({
        "mode": opts.mode.as_str(),
        "version": crate::resolve_version(Some(&project)),
        "projectPath": project_text,
        "workerDataDir": worker_data_dir.to_string_lossy(),
        "storageDataDir": storage_data_dir.to_string_lossy(),
        "supervisorEndpoint": format!("http://{}:{}", opts.supervisor_host, opts.supervisor_port),
        "managerOnline": manager_online,
        "managerHealth": manager_health,
        "managerStatus": manager_status,
        "managerGeneration": manager_generation,
        "port": worker_port,
        "portConfiguration": port_config,
        "startupConfiguration": startup_config,
        "listenerPids": listener_pids,
        "portAccepting": port_accepting,
        "portDrift": port_drift,
        "lock": Value::Object(lock),
        "storageLease": Value::Object(storage_lease),
        "storageAuthority": storage_authority,
        "activeStorageBackend": active_storage_backend,
        "memory": memory,
        "disk": disk,
        "snapshot": snapshot,
        "tofudbBackup": tofudb_backup,
        "gitWorktrees": git_worktrees,
        "frontendAssets": frontend_assets,
        "legacyGuardDisabled": guard_flag_disabled,
        "legacyGuardLoops": guard_loops,
        "legacyGuardCron": legacy_cron,
        "managerRecoveryCron": manager_cron,
        "managerBootRecoveryInstalled": !manager_cron.is_empty(),
        "server": {
            "port": worker_port,
            "reachable": server_reachable,
            "ready": api_ready_ok,
            "storageReady": storage_ready,
            "url": application_url,
            "apiHealth": api_health,
            "apiReady": api_ready,
            "healthz": healthz,
        },
        "binaries": binaries,
        "binariesFound": binaries_found,
        "binariesTotal": binaries_total,
        "ready": manager_ready,
        "applicationReachable": server_reachable,
        "applicationUrl": application_url,
        "serverHealthy": server_healthy,
        "lifecycleHealthy": lifecycle_healthy,
        "healthy": healthy,
        "findings": findings,
        "errors": errors,
        "warnings": warnings,
        "problems": problems,
        "fixes": fixes,
    })
}

pub fn print_doctor_human(report: &Value) {
    let project = report["projectPath"].as_str().unwrap_or("");
    let version = report["version"].as_str().unwrap_or("unknown");
    let manager_online = report["managerOnline"].as_bool().unwrap_or(false);
    let port = report["port"].as_u64().unwrap_or(15000);

    println!("Tofu    : v{version}");
    println!("Project : {project}");
    println!(
        "Manager : {} ({})",
        if manager_online { "OK" } else { "OFFLINE" },
        report["supervisorEndpoint"].as_str().unwrap_or("")
    );
    if manager_online {
        let gen_current = report["managerGeneration"]["current"]
            .as_bool()
            .unwrap_or(false);
        let loaded = report["managerGeneration"]["loadedFingerprint"]
            .as_str()
            .unwrap_or("unreported");
        let expected = report["managerGeneration"]["expectedFingerprint"]
            .as_str()
            .unwrap_or("");
        println!(
            "Gen     : {} ({} -> {})",
            if gen_current { "current" } else { "STALE" },
            &loaded[..loaded.len().min(12)],
            &expected[..expected.len().min(12)],
        );
    }

    let api_health_ok = report["server"]["apiHealth"]["ok"]
        .as_bool()
        .unwrap_or(false);
    let healthz_ok = report["server"]["healthz"]["ok"].as_bool().unwrap_or(false);
    println!(
        "Server  : port {port} | /api/health={} | /healthz={}",
        if api_health_ok { "OK" } else { "unreachable" },
        if healthz_ok { "OK" } else { "unreachable" },
    );
    if let Some(url) = report["applicationUrl"].as_str() {
        println!("URL     : {url}");
    }

    let lock = &report["lock"];
    let lock_desc = if lock["running"].as_bool().unwrap_or(false) {
        format!("live PID {}", lock["pid"].as_i64().unwrap_or(0))
    } else if lock["stale"].as_bool().unwrap_or(false) {
        format!("STALE (pid {:?})", lock["pid"].as_i64())
    } else {
        "no live worker".into()
    };
    println!("Lock    : {lock_desc}");

    let lease = &report["storageLease"];
    let lease_desc = if lease["held"].as_bool().unwrap_or(false) {
        format!(
            "held ({}, pid={:?})",
            lease["label"].as_str().unwrap_or("unknown"),
            lease["pid"].as_i64()
        )
    } else {
        "free".into()
    };
    let backend = report["storageAuthority"]["detectedBackend"]
        .as_str()
        .unwrap_or("unknown");
    println!("Storage : backend={backend} | lease {lease_desc}");

    let mem = &report["memory"];
    println!(
        "Memory  : {} / {} (worker RSS={})",
        gib_text(mem["usageBytes"].as_u64()),
        gib_text(mem["limitBytes"].as_u64()),
        gib_text(mem["workerRssBytes"].as_u64()),
    );
    let disk = &report["disk"];
    if let Some(free) = disk["freeBytes"].as_u64() {
        println!(
            "Disk    : {} free / {} total",
            gib_text(Some(free)),
            gib_text(disk["totalBytes"].as_u64()),
        );
    }
    let wt = &report["gitWorktrees"];
    if wt["available"].as_bool().unwrap_or(false) {
        println!(
            "Worktree: {} total ({} linked, {} merged, {} missing, {} integration)",
            wt["totalWorktrees"].as_u64().unwrap_or(0),
            wt["linkedWorktrees"].as_u64().unwrap_or(0),
            wt["mergedLinkedWorktrees"].as_u64().unwrap_or(0),
            wt["missingWorktrees"].as_u64().unwrap_or(0),
            wt["integrationWorktrees"].as_u64().unwrap_or(0),
        );
    }
    let assets = &report["frontendAssets"];
    if assets["available"].as_bool().unwrap_or(false) {
        let total_files = assets["totalFiles"].as_u64().unwrap_or(0);
        let total_bytes = assets["totalBytes"].as_u64().unwrap_or(0);
        let unref_files = assets["unreferencedFiles"].as_u64().unwrap_or(0);
        let unref_bytes = assets["unreferencedBytes"].as_u64().unwrap_or(0);
        println!(
            "Assets  : {} files ({}) | {} unreferenced ({})",
            total_files,
            mib_text(total_bytes),
            unref_files,
            mib_text(unref_bytes),
        );
    }

    let found = report["binariesFound"].as_u64().unwrap_or(0);
    let total = report["binariesTotal"].as_u64().unwrap_or(0);
    println!("Binaries: {found}/{total} compiled Rust binaries available");
    if let Some(items) = report["binaries"].as_array() {
        for item in items {
            let name = item["name"].as_str().unwrap_or("");
            let present = item["found"].as_bool().unwrap_or(false);
            let marker = if present { "ok" } else { "missing" };
            let detail = item["path"]
                .as_str()
                .map(|p| format!(" ({p})"))
                .unwrap_or_default();
            println!("  [{marker:7}] {name}{detail}");
        }
    }

    if let Some(findings) = report["findings"].as_array() {
        for finding in findings {
            let sev = finding["severity"].as_str().unwrap_or("info");
            let label = match sev {
                "error" => "Error",
                "warning" => "Warning",
                _ => "Info",
            };
            let code = finding["code"].as_str().unwrap_or("");
            let msg = finding["message"].as_str().unwrap_or("");
            println!("{label:<8}: [{code}] {msg}");
            if let Some(cmd) = finding["command"].as_str() {
                println!("Next    : {cmd}");
            }
        }
    }

    let healthy = report["healthy"].as_bool().unwrap_or(false);
    let err_count = report["errors"].as_array().map(Vec::len).unwrap_or(0);
    let warn_count = report["warnings"].as_array().map(Vec::len).unwrap_or(0);
    if healthy {
        if warn_count > 0 {
            println!("Result  : OK ({warn_count} warning(s))");
        } else {
            println!("Result  : OK");
        }
    } else {
        println!("Result  : FAILED ({err_count} error(s), {warn_count} warning(s))");
    }
}

pub fn run_doctor(opts: &DoctorOptions) -> i32 {
    let report = build_doctor_report(opts);
    if opts.json {
        println!("{}", python_pretty(&report));
    } else {
        print_doctor_human(&report);
    }
    if report["healthy"].as_bool().unwrap_or(false) {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_classification_recognizes_both_serverctl_and_tofu_ctl() {
        let text = "\
# comment
* * * * * /srv/tofu/deploy/tofu_guard.sh --check # tofu_guard
@reboot cd /srv/tofu && python serverctl.py ensure >/dev/null 2>&1 # tofu_manager
* * * * * cd /srv/tofu && /usr/local/bin/tofu ctl ensure --project /srv/tofu >/dev/null 2>&1 # tofu_manager
0 4 * * * /usr/local/bin/backup.sh
";
        let (legacy, manager) = classify_recovery_cron(text);
        assert_eq!(legacy.len(), 1);
        assert_eq!(manager.len(), 2);
    }

    #[test]
    fn forwarded_options_validator_catches_invalid_flags_and_ports() {
        let root = Path::new("/tmp");
        let empty = Env::new();
        assert!(validate_forwarded_server_options(
            root,
            &["--port".into(), "70000".into()],
            &empty
        )
        .is_some());
        assert!(
            validate_forwarded_server_options(root, &["--workers".into(), "2".into()], &empty)
                .is_some()
        );
        assert!(validate_forwarded_server_options(root, &["--unknown".into()], &empty).is_some());
        assert!(validate_forwarded_server_options(root, &["positional".into()], &empty).is_some());
        assert!(validate_forwarded_server_options(
            root,
            &["--port".into(), "15000".into(), "--no-tls".into()],
            &empty
        )
        .is_none());
    }

    #[test]
    fn frontend_assets_hygiene_detects_unreferenced_assets_and_respects_previous_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let vite = dir.path().join("static/vite");
        let assets = vite.join("assets");
        fs::create_dir_all(&assets).unwrap();

        fs::write(assets.join("cur.js"), b"0123456789").unwrap();
        fs::write(assets.join("cur.css"), b"01234").unwrap();
        fs::write(assets.join("prev.js"), b"abcdef").unwrap();
        fs::write(assets.join("stale.js"), vec![b'x'; 100]).unwrap();
        fs::write(assets.join(".publish-1234-tmp"), b"temp").unwrap();

        fs::write(
            vite.join("manifest.json"),
            r#"{"src/main.ts":{"file":"assets/cur.js","css":["assets/cur.css"]}}"#,
        )
        .unwrap();
        fs::write(
            vite.join("previous-manifest.json"),
            r#"{"src/main.ts":{"file":"assets/prev.js"}}"#,
        )
        .unwrap();

        let snap = frontend_assets_hygiene_snapshot(dir.path());
        assert_eq!(snap["available"], true);
        assert_eq!(snap["manifestValid"], true);
        assert_eq!(snap["totalFiles"], 4);
        assert_eq!(snap["referencedFiles"], 3);
        assert_eq!(snap["referencedBytes"], 21);
        assert_eq!(snap["unreferencedFiles"], 1);
        assert_eq!(snap["unreferencedBytes"], 100);
    }

    #[test]
    fn git_worktree_hygiene_counts_merged_missing_and_integration_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args([
                    "-c",
                    "user.name=Doctor Test",
                    "-c",
                    "user.email=doc@test.local",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run(root, &["init", "-b", "main"]);
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        run(root, &["add", "a.txt"]);
        run(root, &["commit", "-m", "init"]);
        let head = run(root, &["rev-parse", "HEAD"]);

        let merged_wt = root.join("data/integration/worktrees/merged-wt");
        fs::create_dir_all(merged_wt.parent().unwrap()).unwrap();
        run(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                merged_wt.to_str().unwrap(),
                &head,
            ],
        );

        let missing_wt = dir.path().join("vanished-wt");
        run(
            root,
            &[
                "worktree",
                "add",
                "--detach",
                missing_wt.to_str().unwrap(),
                &head,
            ],
        );
        fs::remove_dir_all(&missing_wt).unwrap();

        let unmerged_wt = dir.path().join("unmerged-wt");
        run(
            root,
            &[
                "worktree",
                "add",
                "-b",
                "feat-unmerged",
                unmerged_wt.to_str().unwrap(),
                &head,
            ],
        );
        fs::write(unmerged_wt.join("b.txt"), "wip\n").unwrap();
        run(&unmerged_wt, &["add", "b.txt"]);
        run(&unmerged_wt, &["commit", "-m", "unmerged"]);

        let snap = git_worktree_hygiene_snapshot(root);
        assert_eq!(snap["available"], true, "{snap}");
        assert_eq!(snap["totalWorktrees"], 4, "{snap}");
        assert_eq!(snap["linkedWorktrees"], 3, "{snap}");
        assert_eq!(snap["missingWorktrees"], 1, "{snap}");
        assert_eq!(snap["integrationWorktrees"], 1, "{snap}");
        assert_eq!(snap["mergedLinkedWorktrees"], 1, "{snap}");
        assert_eq!(snap["corruptRefCount"], 0, "{snap}");

        // Plant a 0-byte corrupt loose ref and verify doctor detects it.
        let corrupt_ref = root.join(".git/refs/heads/worker/asgn-zero");
        fs::create_dir_all(corrupt_ref.parent().unwrap()).unwrap();
        fs::write(&corrupt_ref, b"").unwrap();
        let snap2 = git_worktree_hygiene_snapshot(root);
        assert_eq!(snap2["corruptRefCount"], 1, "{snap2}");
        assert_eq!(
            snap2["corruptRefs"],
            json!(["refs/heads/worker/asgn-zero"]),
            "{snap2}"
        );
    }

    #[test]
    fn sqlite_snapshot_status_is_storage_backend_aware_and_tracks_tofudb_backup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let data_dir = root.join("data");
        fs::create_dir_all(data_dir.join("tofudb-authority")).unwrap();
        fs::write(data_dir.join("tofudb-authority/CONTROL"), b"ok").unwrap();
        // Leftover legacy SQLite file from before cutover:
        fs::write(data_dir.join("tofu.db"), b"legacy-sqlite").unwrap();

        let empty = Env::new();
        let auth = storage_authority_probe(root, &data_dir);
        assert_eq!(auth["detectedBackend"], "tofudb");

        let active = resolve_active_storage_backend(None, &empty, &empty, &auth);
        assert_eq!(active, "tofudb");

        // When tofudb is active, SQLite snapshot must NOT be required.
        let sqlite_snap = sqlite_snapshot_status_for_backend(root, &empty, &empty, Some(&active));
        assert_eq!(sqlite_snap["required"], false, "{sqlite_snap}");
        assert_eq!(sqlite_snap["activeBackend"], "tofudb", "{sqlite_snap}");

        // When sqlite is explicitly active, SQLite snapshot IS required.
        let sqlite_active_snap =
            sqlite_snapshot_status_for_backend(root, &empty, &empty, Some("sqlite"));
        assert_eq!(sqlite_active_snap["required"], true, "{sqlite_active_snap}");

        // Fresh TofuDB closed-store LAST_EPOCH + manifest reports fresh=true.
        let closed = data_dir.join("backups/closed");
        let snaps = closed.join("snapshots");
        fs::create_dir_all(&snaps).unwrap();
        let manifest_path = snaps.join("snapshot-0000000000000001-aaaa.manifest");
        fs::write(&manifest_path, b"{}\n").unwrap();
        let now_ms = (timing::now() * 1000.0) as u64;
        fs::write(
            closed.join("LAST_EPOCH"),
            json!({
                "outcome": "published",
                "finished_unix_ms": now_ms,
                "durable_sequence": 42,
                "manifest": manifest_path.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        let tdb = tofudb_backup_status(root, &data_dir, &empty, &empty);
        assert_eq!(tdb["fresh"], true, "{tdb}");
        assert_eq!(tdb["durableSequence"], 42, "{tdb}");
    }

    #[cfg(unix)]
    #[test]
    fn w28_client_ui_load_state_rejects_symlink_and_fifo_and_caps_tail() {
        use std::io::Write;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;

        let clf = "127.0.0.1 - - [17/Dec/2026:12:00:00 +0000] \"GET / HTTP/1.1\" 200 10 \"-\" \"Mozilla/5.0\"\n";

        // 1. Symlink access.log is rejected.
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let outside = dir.path().join("outside.log");
        fs::write(&outside, clf).unwrap();
        symlink(&outside, logs.join("access.log")).unwrap();
        assert_eq!(client_ui_load_state(dir.path(), None), (None, false));

        // 2. FIFO access.log does not block and returns (None, false).
        let fifo_dir = tempfile::tempdir().unwrap();
        let fifo_logs = fifo_dir.path().join("logs");
        fs::create_dir_all(&fifo_logs).unwrap();
        let fifo = fifo_logs.join("access.log");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed: {status}");
        let fifo_root = fifo_dir.path().to_path_buf();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(client_ui_load_state(&fifo_root, None));
        });
        let state = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => val,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("client_ui_load_state blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert_eq!(state, (None, false));

        // 3. Regular file larger than 2 MiB only inspects the trailing 2 MiB.
        let big_dir = tempfile::tempdir().unwrap();
        let big_logs = big_dir.path().join("logs");
        fs::create_dir_all(&big_logs).unwrap();
        let mut f = fs::File::create(big_logs.join("access.log")).unwrap();
        f.write_all(clf.as_bytes()).unwrap();
        f.write_all(&vec![b'x'; ACCESS_LOG_TAIL_BYTES as usize + 1024])
            .unwrap();
        f.write_all(b"\n").unwrap();
        drop(f);
        assert_eq!(client_ui_load_state(big_dir.path(), None), (None, false));
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(big_logs.join("access.log"))
            .unwrap();
        f.write_all(clf.as_bytes()).unwrap();
        drop(f);
        assert!(client_ui_load_state(big_dir.path(), None).0.is_some());
    }

    #[test]
    fn w28_read_access_log_tail_caps_growing_reader() {
        let mut cursor = std::io::Cursor::new(vec![b'x'; ACCESS_LOG_TAIL_BYTES as usize + 512]);
        let (start, buf) = read_access_log_tail(&mut cursor, 0).expect("read tail");
        assert_eq!(start, 0);
        assert_eq!(buf.len(), ACCESS_LOG_TAIL_BYTES as usize);
    }
}
