#![forbid(unsafe_code)]
//! Bounded log retention, permission hardening, complete-line compaction,
//! POSIX copy-truncate rotation, fault dump pruning, and global budget engine
//! (`lib/logging_pkg/log_retention.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::{
    io_error_class_name, o_directory_flag, o_nofollow_flag, pid_is_alive_native,
    LOG_DIRECTORY_MODE, LOG_FILE_MODE,
};
use crate::logging_pkg::policy::POLICIES;
use fs2::FileExt;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: i64 = 1;
const RECENT_UNKNOWN_SECONDS: f64 = 24.0 * 60.0 * 60.0;
const COPY_CHUNK_BYTES: usize = 1024 * 1024;

const COPYTRUNCATE_STREAMS: &[&str] = &[
    "audit",
    "cgroup_pressure",
    "desktop_client_diag",
    "faulthandler_legacy",
    "raw_sse",
    "raw_sse_anomaly",
    "server_console",
    "server_manager",
    "storage_postgres",
    "supervisor_tofu",
    "supervisor_watchdog",
    "watchdog",
];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn fault_process_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^tofu_faulthandler_(\d+)\.log$").expect("fault_process_re"))
}

fn fault_process_pid(name: &str) -> Option<i64> {
    fault_process_re()
        .captures(name)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
}

fn is_faulthandler_glob(name: &str) -> bool {
    name.starts_with("tofu_faulthandler_") && name.ends_with(".log")
}

fn mtime_f64(meta: &fs::Metadata) -> f64 {
    meta.mtime() as f64 + (meta.mtime_nsec() as f64 / 1e9)
}

fn epoch_to_system_time(sec: i64, nsec: i64) -> SystemTime {
    let clamped_nsec = nsec.clamp(0, 999_999_999) as u32;
    if sec >= 0 {
        UNIX_EPOCH + Duration::new(sec as u64, clamped_nsec)
    } else {
        let neg_secs = sec.unsigned_abs();
        if clamped_nsec == 0 {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(neg_secs))
                .unwrap_or(UNIX_EPOCH)
        } else {
            let sub = Duration::new(neg_secs - 1, 1_000_000_000 - clamped_nsec);
            UNIX_EPOCH.checked_sub(sub).unwrap_or(UNIX_EPOCH)
        }
    }
}

fn regular_file(path: &Path, directory: &Path) -> Option<fs::Metadata> {
    let parent = path.parent()?;
    let canon_parent = fs::canonicalize(parent).ok()?;
    let canon_dir = fs::canonicalize(directory).ok()?;
    if canon_parent != canon_dir {
        return None;
    }
    let info = fs::symlink_metadata(path).ok()?;
    if info.file_type().is_symlink() || !info.file_type().is_file() {
        return None;
    }
    Some(info)
}

fn direct_regular_file(path: &Path) -> Option<fs::Metadata> {
    let info = fs::symlink_metadata(path).ok()?;
    if info.file_type().is_symlink() || !info.file_type().is_file() {
        return None;
    }
    Some(info)
}

#[derive(Debug, Clone)]
struct ResolvedPolicy {
    name: String,
    filename: String,
    max_bytes: u64,
    backup_count: usize,
    family_budget_bytes: u64,
    retention_days: u64,
    priority: i64,
}

fn default_resolved_policies() -> Vec<ResolvedPolicy> {
    POLICIES
        .iter()
        .map(|p| ResolvedPolicy {
            name: p.name.to_string(),
            filename: p.filename.to_string(),
            max_bytes: p.max_bytes,
            backup_count: p.backup_count as usize,
            family_budget_bytes: p.family_budget_bytes,
            retention_days: p.retention_days,
            priority: p.priority,
        })
        .collect()
}

fn parse_resolved_policies(payload: &Value) -> Vec<ResolvedPolicy> {
    let Some(arr) = payload.get("resolved_policies").and_then(Value::as_array) else {
        return default_resolved_policies();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(filename) = obj.get("filename").and_then(Value::as_str) else {
            continue;
        };
        out.push(ResolvedPolicy {
            name: name.to_string(),
            filename: filename.to_string(),
            max_bytes: obj
                .get("max_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(1024 * 1024)
                .max(1),
            backup_count: obj
                .get("backup_count")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize,
            family_budget_bytes: obj
                .get("family_budget_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(1024 * 1024),
            retention_days: obj
                .get("retention_days")
                .and_then(Value::as_u64)
                .unwrap_or(14),
            priority: obj.get("priority").and_then(Value::as_i64).unwrap_or(50),
        });
    }
    if out.is_empty() {
        default_resolved_policies()
    } else {
        out
    }
}

fn parse_pid_overrides(payload: &Value) -> Option<HashMap<i64, bool>> {
    let map = payload.get("pid_liveness_overrides")?.as_object()?;
    let mut out = HashMap::with_capacity(map.len());
    for (k, v) in map {
        if let (Ok(pid), Some(alive)) = (k.parse::<i64>(), v.as_bool()) {
            out.insert(pid, alive);
        }
    }
    Some(out)
}

fn is_pid_alive(pid: i64, overrides: Option<&HashMap<i64, bool>>) -> bool {
    if let Some(map) = overrides {
        if let Some(&alive) = map.get(&pid) {
            return alive;
        }
    }
    pid_is_alive_native(pid)
}

#[derive(Debug, Default)]
struct ActionAccum {
    rotated: Vec<Value>,
    compacted: Vec<Value>,
    removed: Vec<Value>,
    permissions_hardened: Vec<Value>,
    errors: Vec<Value>,
    removals_to_log: Vec<Value>,
    faulthandler_process: Option<Value>,
}

impl ActionAccum {
    fn record_error(&mut self, operation: &str, path: &Path, err: &io::Error) {
        let cls = io_error_class_name(err);
        let msg = err.to_string();
        let bounded: String = msg.chars().take(300).collect();
        self.errors.push(json!({
            "operation": operation,
            "path": path.to_string_lossy(),
            "error": format!("{cls}: {bounded}"),
        }));
    }

    fn record_custom_error(&mut self, operation: &str, path: &Path, cls: &str, msg: &str) {
        let bounded: String = msg.chars().take(300).collect();
        self.errors.push(json!({
            "operation": operation,
            "path": path.to_string_lossy(),
            "error": format!("{cls}: {bounded}"),
        }));
    }

    fn remove_file(
        &mut self,
        path: &Path,
        reason: &str,
        dry_run: bool,
        evidence: Map<String, Value>,
    ) -> bool {
        let info = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err) => {
                self.record_error("remove", path, &err);
                return false;
            }
        };
        if info.file_type().is_symlink() || !info.file_type().is_file() {
            return false;
        }
        let size = info.len();
        let modified = mtime_f64(&info);
        if !dry_run {
            if let Err(err) = fs::remove_file(path) {
                self.record_error("remove", path, &err);
                return false;
            }
        }
        self.removed.push(json!({
            "path": path.to_string_lossy(),
            "bytes": size,
            "reason": reason,
            "dry_run": dry_run,
        }));
        if !dry_run {
            self.removals_to_log.push(json!({
                "path": path.to_string_lossy(),
                "size": size,
                "modified": modified,
                "reason": reason,
                "evidence": Value::Object(evidence),
            }));
        }
        true
    }

    fn remove_inventory_row(
        &mut self,
        path: &Path,
        size: u64,
        reason: &str,
        dry_run: bool,
    ) -> bool {
        if !dry_run {
            return self.remove_file(path, reason, false, Map::new());
        }
        self.removed.push(json!({
            "path": path.to_string_lossy(),
            "bytes": size,
            "reason": reason,
            "dry_run": true,
        }));
        true
    }
}

fn classify_direct_file(
    name: &str,
    policies: &[ResolvedPolicy],
    pid_overrides: Option<&HashMap<i64, bool>>,
) -> (i64, bool, String) {
    if let Some(p) = policies.iter().find(|p| p.filename == name) {
        return (p.priority, true, p.name.clone());
    }
    for p in policies {
        if !p.filename.contains('*') && name.starts_with(&format!("{}.", p.filename)) {
            return (p.priority, false, p.name.clone());
        }
    }
    if is_faulthandler_glob(name) {
        let pid = fault_process_pid(name);
        let priority = policies
            .iter()
            .find(|p| p.name == "faulthandler_process")
            .map(|p| p.priority)
            .unwrap_or(100);
        let alive = pid.is_some_and(|p| p != 0 && is_pid_alive(p, pid_overrides));
        return (priority, alive, "faulthandler_process".to_string());
    }
    (0, false, "unmanaged".to_string())
}

fn is_rotation(name: &str, family: &str, policies: &[ResolvedPolicy]) -> bool {
    policies
        .iter()
        .find(|p| p.name == family)
        .is_some_and(|p| !p.filename.contains('*') && name.starts_with(&format!("{}.", p.filename)))
}

fn harden_directory_permissions(
    path: &Path,
    accum: &mut ActionAccum,
    dry_run: bool,
    skip_chmod: bool,
) {
    if skip_chmod {
        return;
    }
    let Ok(info) = fs::symlink_metadata(path) else {
        return;
    };
    let mode = info.mode() & 0o7777;
    if info.file_type().is_symlink() || !info.file_type().is_dir() || mode == LOG_DIRECTORY_MODE {
        return;
    }
    let action = json!({
        "kind": "directory",
        "path": path.to_string_lossy(),
        "before_mode": format!("{mode:04o}"),
        "after_mode": format!("{LOG_DIRECTORY_MODE:04o}"),
        "dry_run": dry_run,
    });
    if dry_run {
        accum.permissions_hardened.push(action);
        return;
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(o_directory_flag() | o_nofollow_flag())
        .open(path);
    match opened {
        Ok(fd) => match fd.metadata() {
            Ok(meta) => {
                if (meta.dev(), meta.ino()) != (info.dev(), info.ino()) {
                    accum.record_custom_error(
                        "secure_directory_mode",
                        path,
                        "OSError",
                        &format!("log root changed while securing it: {}", path.display()),
                    );
                    return;
                }
                if let Err(err) = fd.set_permissions(fs::Permissions::from_mode(LOG_DIRECTORY_MODE))
                {
                    accum.record_error("secure_directory_mode", path, &err);
                    return;
                }
                accum.permissions_hardened.push(action);
            }
            Err(err) => accum.record_error("secure_directory_mode", path, &err),
        },
        Err(err) => accum.record_error("secure_directory_mode", path, &err),
    }
}

fn harden_file_permissions(
    path: &Path,
    directory: &Path,
    accum: &mut ActionAccum,
    dry_run: bool,
    skip_chmod: bool,
) {
    if skip_chmod {
        return;
    }
    let Some(info) = regular_file(path, directory) else {
        return;
    };
    let mode = info.mode() & 0o7777;
    if mode == LOG_FILE_MODE {
        return;
    }
    let action = json!({
        "kind": "file",
        "path": path.to_string_lossy(),
        "before_mode": format!("{mode:04o}"),
        "after_mode": format!("{LOG_FILE_MODE:04o}"),
        "dry_run": dry_run,
    });
    if dry_run {
        accum.permissions_hardened.push(action);
        return;
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(o_nofollow_flag())
        .open(path);
    match opened {
        Ok(fd) => match fd.metadata() {
            Ok(meta) => {
                if (meta.dev(), meta.ino()) != (info.dev(), info.ino()) {
                    return;
                }
                if let Err(err) = fd.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE)) {
                    accum.record_error("secure_file_mode", path, &err);
                    return;
                }
                accum.permissions_hardened.push(action);
            }
            Err(err) => accum.record_error("secure_file_mode", path, &err),
        },
        Err(err) => accum.record_error("secure_file_mode", path, &err),
    }
}

fn harden_managed_permissions(
    directory: &Path,
    policies: &[ResolvedPolicy],
    pid_overrides: Option<&HashMap<i64, bool>>,
    accum: &mut ActionAccum,
    dry_run: bool,
    skip_chmod: bool,
) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut paths: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_name()?.to_str()?.to_string();
            Some((name, p))
        })
        .collect();
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in paths {
        let (_, _, family) = classify_direct_file(&name, policies, pid_overrides);
        if family != "unmanaged" {
            harden_file_permissions(&path, directory, accum, dry_run, skip_chmod);
        }
    }
}

fn numbered_backup_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

pub fn numbered_backup_slots(path: &Path, backups: usize, today_start: f64) -> usize {
    let mut slots = backups.max(1);
    loop {
        let candidate = numbered_backup_path(path, slots);
        let Ok(info) = fs::symlink_metadata(&candidate) else {
            return slots;
        };
        if info.file_type().is_symlink()
            || !info.file_type().is_file()
            || mtime_f64(&info) < today_start
        {
            return slots;
        }
        slots += 1;
    }
}

fn shift_numbered_backups(
    path: &Path,
    backups: usize,
    accum: &mut ActionAccum,
    dry_run: bool,
    today_start: f64,
    existing_removed: &HashSet<String>,
) {
    let slots = numbered_backup_slots(path, backups, today_start);
    let oldest = numbered_backup_path(path, slots);
    let oldest_str = oldest.to_string_lossy().into_owned();
    let already_planned = existing_removed.contains(&oldest_str)
        || accum
            .removed
            .iter()
            .any(|item| item.get("path").and_then(Value::as_str) == Some(oldest_str.as_str()));
    if fs::symlink_metadata(&oldest).is_ok() && !already_planned {
        accum.remove_file(&oldest, "numbered_backup_limit", dry_run, Map::new());
    }
    if dry_run {
        return;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    for index in (1..slots).rev() {
        let source = numbered_backup_path(path, index);
        let target = numbered_backup_path(path, index + 1);
        if regular_file(&source, parent).is_some() {
            if let Err(err) = fs::rename(&source, &target) {
                accum.record_error("shift_backup", &source, &err);
            }
        }
    }
}

fn bounded_complete_tail_range(
    file: &mut File,
    file_size: u64,
    ceiling: u64,
) -> io::Result<(u64, u64)> {
    let keep = file_size.min(ceiling.max(1));
    let lower_bound = file_size - keep;
    if keep == 0 {
        return Ok((0, 0));
    }
    let starts_at_boundary = if lower_bound == 0 {
        true
    } else {
        file.seek(SeekFrom::Start(lower_bound - 1))?;
        let mut prev = [0u8; 1];
        file.read(&mut prev)? == 1 && prev[0] == b'\n'
    };

    file.seek(SeekFrom::Start(lower_bound))?;
    let mut cursor = lower_bound;
    let mut remaining = keep;
    let mut first_newline: Option<u64> = None;
    let mut last_newline: Option<u64> = None;
    let mut last_byte: Option<u8> = None;
    let mut buf = vec![0u8; (remaining as usize).min(COPY_CHUNK_BYTES)];

    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        if first_newline.is_none() {
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                first_newline = Some(cursor + pos as u64);
            }
        }
        if let Some(pos) = chunk.iter().rposition(|&b| b == b'\n') {
            last_newline = Some(cursor + pos as u64);
        }
        last_byte = chunk.last().copied();
        cursor += n as u64;
        remaining -= n as u64;
    }

    let observed_end = cursor;
    let end = if last_byte == Some(b'\n') && observed_end == file_size {
        file_size
    } else if let Some(last_nl) = last_newline {
        last_nl + 1
    } else {
        return Ok((file_size, file_size));
    };

    let start = if starts_at_boundary {
        lower_bound
    } else if let Some(first_nl) = first_newline {
        first_nl + 1
    } else {
        end
    };

    if start >= end {
        Ok((end, end))
    } else {
        Ok((start, end))
    }
}

fn planned_retained_tail_bytes(path: &Path, info: &fs::Metadata, ceiling: u64) -> u64 {
    let fallback = info.len().min(ceiling.max(1));
    let Ok(mut file) = OpenOptions::new()
        .read(true)
        .custom_flags(o_nofollow_flag())
        .open(path)
    else {
        return fallback;
    };
    let Ok(opened) = file.metadata() else {
        return fallback;
    };
    if (opened.dev(), opened.ino()) != (info.dev(), info.ino()) {
        return fallback;
    }
    match bounded_complete_tail_range(&mut file, opened.len(), ceiling) {
        Ok((start, end)) => end.saturating_sub(start),
        Err(_) => fallback,
    }
}

fn create_temp_file(
    directory: &Path,
    prefix: &str,
    skip_chmod: bool,
) -> io::Result<(File, PathBuf)> {
    let pid = std::process::id();
    loop {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = directory.join(format!("{prefix}{pid}-{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        if !skip_chmod {
            opts.mode(LOG_FILE_MODE);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                if !skip_chmod {
                    let _ = file.set_permissions(fs::Permissions::from_mode(LOG_FILE_MODE));
                }
                return Ok((file, candidate));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

fn copy_tail_range(
    source: &mut File,
    dest: &mut File,
    tail_start: u64,
    tail_end: u64,
) -> io::Result<()> {
    source.seek(SeekFrom::Start(tail_start))?;
    let mut remaining = tail_end.saturating_sub(tail_start);
    let mut buf = vec![0u8; (remaining as usize).min(COPY_CHUNK_BYTES)];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = source.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        dest.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn copytruncate_if_oversize_impl(
    path: &Path,
    max_bytes: u64,
    backup_count: usize,
    trigger_bytes: u64,
    dry_run: bool,
    today_start: f64,
    skip_chmod: bool,
    expected_dev_ino: Option<(u64, u64)>,
    existing_removed: &HashSet<String>,
    accum: &mut ActionAccum,
) {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(info) = regular_file(path, directory).or_else(|| direct_regular_file(path)) else {
        return;
    };
    if let Some(exp) = expected_dev_ino {
        if (info.dev(), info.ino()) != exp {
            return;
        }
    }
    let ceiling = max_bytes.max(1);
    let trigger = trigger_bytes.max(1);
    let backups = backup_count.max(1);
    if info.len() <= trigger {
        return;
    }

    if dry_run {
        let retained = planned_retained_tail_bytes(path, &info, ceiling);
        shift_numbered_backups(path, backups, accum, true, today_start, existing_removed);
        accum.rotated.push(json!({
            "path": path.to_string_lossy(),
            "before_bytes": info.len(),
            "retained_bytes": retained,
            "reason": "active_file_ceiling",
            "dry_run": true,
        }));
        return;
    }

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "log".to_string());

    let mut source = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(o_nofollow_flag())
        .open(path)
    {
        Ok(f) => f,
        Err(err) => {
            accum.record_error("copytruncate", path, &err);
            return;
        }
    };
    let _ = FileExt::lock_exclusive(&source);

    let opened = match source.metadata() {
        Ok(m) => m,
        Err(err) => {
            let _ = FileExt::unlock(&source);
            accum.record_error("copytruncate", path, &err);
            return;
        }
    };
    if (opened.dev(), opened.ino()) != (info.dev(), info.ino()) || opened.len() <= trigger {
        let _ = FileExt::unlock(&source);
        return;
    }
    let before_bytes = opened.len();
    let (tail_start, tail_end) =
        match bounded_complete_tail_range(&mut source, before_bytes, ceiling) {
            Ok(r) => r,
            Err(err) => {
                let _ = FileExt::unlock(&source);
                accum.record_error("copytruncate", path, &err);
                return;
            }
        };

    shift_numbered_backups(path, backups, accum, false, today_start, existing_removed);

    let (mut temp_file, temp_path) =
        match create_temp_file(directory, &format!(".{file_name}.rotate-"), skip_chmod) {
            Ok(pair) => pair,
            Err(err) => {
                let _ = FileExt::unlock(&source);
                accum.record_error("copytruncate", path, &err);
                return;
            }
        };

    let copy_res = (|| -> io::Result<()> {
        copy_tail_range(&mut source, &mut temp_file, tail_start, tail_end)?;
        temp_file.sync_all()?;
        Ok(())
    })();
    drop(temp_file);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&temp_path);
        let _ = FileExt::unlock(&source);
        accum.record_error("copytruncate", path, &err);
        return;
    }

    let backup = numbered_backup_path(path, 1);
    if let Err(err) = fs::rename(&temp_path, &backup) {
        let _ = fs::remove_file(&temp_path);
        let _ = FileExt::unlock(&source);
        accum.record_error("copytruncate", path, &err);
        return;
    }

    // Re-check descriptor identity immediately before truncation.
    let current = regular_file(path, directory);
    if current
        .as_ref()
        .is_some_and(|cur| (cur.dev(), cur.ino()) == (opened.dev(), opened.ino()))
    {
        let trunc_res = source.set_len(0).and_then(|()| source.sync_all());
        let _ = FileExt::unlock(&source);
        if let Err(err) = trunc_res {
            accum.record_error("copytruncate", path, &err);
            return;
        }
    } else {
        let _ = FileExt::unlock(&source);
        accum.remove_file(&backup, "owner_rotated_concurrently", false, Map::new());
        return;
    }

    let retained_bytes = fs::metadata(&backup).map(|m| m.len()).unwrap_or(0);
    accum.rotated.push(json!({
        "path": path.to_string_lossy(),
        "before_bytes": before_bytes,
        "retained_bytes": retained_bytes,
        "reason": "active_file_ceiling",
        "dry_run": false,
    }));
}

fn compact_closed_file_if_oversize(
    path: &Path,
    max_bytes: u64,
    accum: &mut ActionAccum,
    dry_run: bool,
    skip_chmod: bool,
) {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let Some(info) = regular_file(path, directory) else {
        return;
    };
    let ceiling = max_bytes.max(1);
    if info.len() <= ceiling {
        return;
    }
    if dry_run {
        let retained = planned_retained_tail_bytes(path, &info, ceiling);
        accum.compacted.push(json!({
            "path": path.to_string_lossy(),
            "before_bytes": info.len(),
            "retained_bytes": retained,
            "reason": "rotated_file_ceiling",
            "dry_run": true,
        }));
        return;
    }

    let mut source = match OpenOptions::new()
        .read(true)
        .custom_flags(o_nofollow_flag())
        .open(path)
    {
        Ok(f) => f,
        Err(err) => {
            accum.record_error("compact_rotated_file", path, &err);
            return;
        }
    };
    let opened = match source.metadata() {
        Ok(m) => m,
        Err(err) => {
            accum.record_error("compact_rotated_file", path, &err);
            return;
        }
    };
    if (opened.dev(), opened.ino()) != (info.dev(), info.ino()) {
        return;
    }
    let before_bytes = opened.len();
    let (tail_start, tail_end) =
        match bounded_complete_tail_range(&mut source, before_bytes, ceiling) {
            Ok(r) => r,
            Err(err) => {
                accum.record_error("compact_rotated_file", path, &err);
                return;
            }
        };

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "log".to_string());
    let (mut temp_file, temp_path) =
        match create_temp_file(directory, &format!(".{file_name}.compact-"), skip_chmod) {
            Ok(pair) => pair,
            Err(err) => {
                accum.record_error("compact_rotated_file", path, &err);
                return;
            }
        };

    let atime = epoch_to_system_time(opened.atime(), opened.atime_nsec());
    let mtime = epoch_to_system_time(opened.mtime(), opened.mtime_nsec());
    let write_res = (|| -> io::Result<()> {
        copy_tail_range(&mut source, &mut temp_file, tail_start, tail_end)?;
        temp_file.set_times(FileTimes::new().set_accessed(atime).set_modified(mtime))?;
        temp_file.sync_all()?;
        Ok(())
    })();
    drop(temp_file);
    drop(source);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        accum.record_error("compact_rotated_file", path, &err);
        return;
    }

    let Some(current) = regular_file(path, directory) else {
        let _ = fs::remove_file(&temp_path);
        return;
    };
    if (current.dev(), current.ino()) != (opened.dev(), opened.ino())
        || current.len() != opened.len()
        || current.mtime() != opened.mtime()
        || current.mtime_nsec() != opened.mtime_nsec()
    {
        let _ = fs::remove_file(&temp_path);
        return;
    }

    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        accum.record_error("compact_rotated_file", path, &err);
        return;
    }
    let retained_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    accum.compacted.push(json!({
        "path": path.to_string_lossy(),
        "before_bytes": before_bytes,
        "retained_bytes": retained_bytes,
        "reason": "rotated_file_ceiling",
        "dry_run": false,
    }));
}

fn family_files(directory: &Path, policy: &ResolvedPolicy) -> (PathBuf, Vec<PathBuf>) {
    let active = directory.join(&policy.filename);
    let mut rotated = Vec::new();
    let Ok(entries) = fs::read_dir(directory) else {
        return (active, rotated);
    };
    let prefix = format!("{}.", policy.filename);
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with(&prefix) && regular_file(&path, directory).is_some() {
                rotated.push(path);
            }
        }
    }
    (active, rotated)
}

#[allow(clippy::too_many_arguments)]
fn prune_family(
    directory: &Path,
    policy: &ResolvedPolicy,
    accum: &mut ActionAccum,
    now: f64,
    today_start: f64,
    dry_run: bool,
    skip_chmod: bool,
) {
    if policy.filename.contains('*') {
        return;
    }
    let (active, rotated) = family_files(directory, policy);
    let mut rows: Vec<(f64, String, PathBuf, u64)> = Vec::new();
    for path in rotated {
        if let Some(info) = regular_file(&path, directory) {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            rows.push((mtime_f64(&info), name, path, info.len()));
        }
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let cutoff = now - (policy.retention_days.max(1) as f64) * 86_400.0;
    let mut kept = Vec::new();
    for row in rows {
        if row.0 < cutoff && row.0 < today_start {
            accum.remove_file(&row.2, "retention_days", dry_run, Map::new());
        } else {
            kept.push(row);
        }
    }

    let overflow = kept.len().saturating_sub(policy.backup_count);
    let mut survivors = Vec::new();
    for (index, row) in kept.into_iter().enumerate() {
        if index < overflow && row.0 < today_start {
            accum.remove_file(&row.2, "backup_count", dry_run, Map::new());
        } else {
            survivors.push(row);
        }
    }
    kept = survivors;

    let compaction_start = accum.compacted.len();
    for row in &kept {
        compact_closed_file_if_oversize(&row.2, policy.max_bytes, accum, dry_run, skip_chmod);
    }
    let mut compacted_sizes: HashMap<String, u64> = HashMap::new();
    for item in &accum.compacted[compaction_start..] {
        if let Some(p) = item.get("path").and_then(Value::as_str) {
            let sz = item
                .get("retained_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            compacted_sizes.insert(p.to_string(), sz);
        }
    }
    for row in &mut kept {
        let key = row.2.to_string_lossy();
        if let Some(&new_sz) = compacted_sizes.get(key.as_ref()) {
            row.3 = new_sz;
        }
    }

    let active_size = regular_file(&active, directory)
        .map(|i| i.len())
        .unwrap_or(0);
    let budget = policy.family_budget_bytes;
    let mut total: u64 = active_size + kept.iter().map(|r| r.3).sum::<u64>();
    for row in kept {
        if total <= budget || row.0 >= today_start {
            break;
        }
        if accum.remove_file(&row.2, "family_budget", dry_run, Map::new()) {
            total = total.saturating_sub(row.3);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prune_process_fault_dumps(
    directory: &Path,
    policies: &[ResolvedPolicy],
    pid_overrides: Option<&HashMap<i64, bool>>,
    accum: &mut ActionAccum,
    now: f64,
    dry_run: bool,
    skip_chmod: bool,
) {
    let Some(policy) = policies.iter().find(|p| p.name == "faulthandler_process") else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut live_rows: Vec<(f64, String, PathBuf, u64)> = Vec::new();
    let mut dead_rows: Vec<(f64, String, PathBuf, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(pid) = fault_process_pid(name) else {
            continue;
        };
        let Some(info) = regular_file(&path, directory) else {
            continue;
        };
        let row = (mtime_f64(&info), name.to_string(), path, info.len());
        if is_pid_alive(pid, pid_overrides) {
            live_rows.push(row);
        } else {
            dead_rows.push(row);
        }
    }
    dead_rows.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let cutoff = now - (policy.retention_days as f64) * 86_400.0;
    let mut retained_dead = Vec::new();
    for row in dead_rows {
        if row.0 < cutoff {
            accum.remove_inventory_row(&row.2, row.3, "fault_retention_days", dry_run);
        } else {
            retained_dead.push(row);
        }
    }

    let overflow = retained_dead.len().saturating_sub(policy.backup_count);
    for row in retained_dead.iter().take(overflow) {
        accum.remove_inventory_row(&row.2, row.3, "fault_file_count", dry_run);
    }
    let mut retained_dead: Vec<_> = retained_dead.into_iter().skip(overflow).collect();

    let compaction_start = accum.compacted.len();
    for row in &retained_dead {
        compact_closed_file_if_oversize(&row.2, policy.max_bytes, accum, dry_run, skip_chmod);
    }
    let mut compacted_sizes: HashMap<String, u64> = HashMap::new();
    for item in &accum.compacted[compaction_start..] {
        if let Some(p) = item.get("path").and_then(Value::as_str) {
            let sz = item
                .get("retained_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            compacted_sizes.insert(p.to_string(), sz);
        }
    }
    for row in &mut retained_dead {
        let key = row.2.to_string_lossy();
        if let Some(&new_sz) = compacted_sizes.get(key.as_ref()) {
            row.3 = new_sz;
        }
    }

    let budget = policy.family_budget_bytes;
    let mut total: u64 =
        live_rows.iter().map(|r| r.3).sum::<u64>() + retained_dead.iter().map(|r| r.3).sum::<u64>();
    let last_idx = retained_dead.len().checked_sub(1);
    let mut survivors_count = 0usize;
    for (idx, row) in retained_dead.iter().enumerate() {
        if Some(idx) == last_idx {
            survivors_count += 1;
            continue;
        }
        if total > budget
            && accum.remove_inventory_row(&row.2, row.3, "fault_family_budget", dry_run)
        {
            total = total.saturating_sub(row.3);
            continue;
        }
        survivors_count += 1;
    }

    accum.faulthandler_process = Some(json!({
        "live_files": live_rows.len(),
        "retained_dead_files": survivors_count,
        "after_bytes_estimate": total,
        "budget_bytes": budget,
        "over_budget_bytes": total.saturating_sub(budget),
    }));
}

struct InventoryRow {
    path: PathBuf,
    path_str: String,
    name: String,
    bytes: u64,
    mtime: f64,
    priority: i64,
    family: String,
    protected: bool,
}

fn directory_inventory(
    log_dir: &Path,
    now: f64,
    today_start: f64,
    policies: &[ResolvedPolicy],
    pid_overrides: Option<&HashMap<i64, bool>>,
) -> Vec<InventoryRow> {
    let mut rows = Vec::new();
    let Ok(entries) = fs::read_dir(log_dir) else {
        return rows;
    };
    let mut newest_dead_idx: Option<usize> = None;
    let mut newest_dead_mtime: f64 = f64::NEG_INFINITY;

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(info) = regular_file(&path, log_dir) else {
            continue;
        };
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToString::to_string)
        else {
            continue;
        };
        let (priority, protected_active, family) =
            classify_direct_file(&name, policies, pid_overrides);
        let mtime = mtime_f64(&info);
        let recent_unmanaged = family == "unmanaged" && (now - mtime < RECENT_UNKNOWN_SECONDS);
        let is_crash = family == "faulthandler_process";
        let current_rotation =
            mtime >= today_start && (is_rotation(&name, &family, policies) || is_crash);
        let path_str = path.to_string_lossy().into_owned();
        let row_idx = rows.len();
        rows.push(InventoryRow {
            path,
            path_str,
            name,
            bytes: info.len(),
            mtime,
            priority,
            family,
            protected: protected_active || recent_unmanaged || current_rotation,
        });
        if is_crash && !protected_active && (newest_dead_idx.is_none() || mtime > newest_dead_mtime)
        {
            newest_dead_idx = Some(row_idx);
            newest_dead_mtime = mtime;
        }
    }
    if let Some(idx) = newest_dead_idx {
        rows[idx].protected = true;
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn enforce_global_budget(
    log_dir: &Path,
    policies: &[ResolvedPolicy],
    pid_overrides: Option<&HashMap<i64, bool>>,
    budget: u64,
    now: f64,
    today_start: f64,
    prev_day_start: f64,
    dry_run: bool,
    accum: &mut ActionAccum,
) -> (u64, u64, Vec<Value>) {
    let rows = directory_inventory(log_dir, now, today_start, policies, pid_overrides);
    let planned_removed: HashSet<String> = if dry_run {
        accum
            .removed
            .iter()
            .filter_map(|item| {
                item.get("path")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect()
    } else {
        HashSet::new()
    };
    let mut virtual_sizes: HashMap<String, u64> =
        rows.iter().map(|r| (r.path_str.clone(), r.bytes)).collect();
    if dry_run {
        for action in &accum.compacted {
            if let Some(p) = action.get("path").and_then(Value::as_str) {
                if let Some(entry) = virtual_sizes.get_mut(p) {
                    *entry = action
                        .get("retained_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
        }
        for action in &accum.rotated {
            if let Some(p) = action.get("path").and_then(Value::as_str) {
                if let Some(entry) = virtual_sizes.get_mut(p) {
                    *entry = action
                        .get("retained_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
        }
    }
    let mut total: u64 = rows
        .iter()
        .filter(|r| !planned_removed.contains(&r.path_str))
        .map(|r| virtual_sizes[&r.path_str])
        .sum();

    let mut candidates: Vec<&InventoryRow> = rows
        .iter()
        .filter(|r| !r.protected && !planned_removed.contains(&r.path_str))
        .collect();
    candidates.sort_by(|a, b| {
        let tier_a = a.family != "unmanaged" && a.mtime >= prev_day_start;
        let tier_b = b.family != "unmanaged" && b.mtime >= prev_day_start;
        tier_a
            .cmp(&tier_b)
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.mtime.total_cmp(&b.mtime))
            .then_with(|| a.name.cmp(&b.name))
    });

    for row in candidates {
        if total <= budget {
            break;
        }
        let mut evidence = Map::new();
        evidence.insert("budget_bytes".to_string(), json!(budget));
        evidence.insert("directory_bytes".to_string(), json!(total));
        if accum.remove_file(&row.path, "global_budget", dry_run, evidence) {
            total = total.saturating_sub(virtual_sizes[&row.path_str]);
        }
    }

    let unmanaged: Vec<Value> = rows
        .iter()
        .filter(|r| r.family == "unmanaged")
        .map(|r| {
            json!({
                "path": r.path_str,
                "bytes": r.bytes,
                "recent_protected": r.protected,
            })
        })
        .collect();
    (total, total.saturating_sub(budget), unmanaged)
}

fn write_report(data_dir: &Path, report: &Value) -> io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let (mut tmp_file, tmp_path) = create_temp_file(data_dir, ".log-maintenance-", true)?;
    let mut encoded =
        serde_json::to_string(report).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push('\n');
    let write_res = tmp_file
        .write_all(encoded.as_bytes())
        .and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    let dest = data_dir.join("log-maintenance-last.json");
    if let Err(err) = fs::rename(&tmp_path, &dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn maintain_logs_op(payload: &Value) -> RpcResult<Value> {
    let log_dir_str = payload
        .get("log_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing log_dir"))?;
    let data_dir_str = payload.get("data_dir").and_then(Value::as_str);
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let skip_chmod = payload
        .get("skip_chmod")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value_error("missing now"))?;
    let today_start = payload
        .get("today_start")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value_error("missing today_start"))?;
    let prev_day_start = payload
        .get("prev_day_start")
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value_error("missing prev_day_start"))?;
    let total_budget_bytes = payload
        .get("total_budget_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(1024 * 1024 * 1024);
    let policy_manifest = payload
        .get("policy_manifest")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let policies = parse_resolved_policies(payload);
    let pid_overrides = parse_pid_overrides(payload);
    let root = Path::new(log_dir_str);

    let before_bytes: u64 =
        directory_inventory(root, now, today_start, &policies, pid_overrides.as_ref())
            .iter()
            .map(|r| r.bytes)
            .sum();

    let mut accum = ActionAccum::default();

    harden_directory_permissions(root, &mut accum, dry_run, skip_chmod);
    harden_managed_permissions(
        root,
        &policies,
        pid_overrides.as_ref(),
        &mut accum,
        dry_run,
        skip_chmod,
    );

    for policy in &policies {
        prune_family(
            root,
            policy,
            &mut accum,
            now,
            today_start,
            dry_run,
            skip_chmod,
        );
    }
    prune_process_fault_dumps(
        root,
        &policies,
        pid_overrides.as_ref(),
        &mut accum,
        now,
        dry_run,
        skip_chmod,
    );

    let empty_existing = HashSet::new();
    for &stream_name in COPYTRUNCATE_STREAMS {
        if let Some(policy) = policies.iter().find(|p| p.name == stream_name) {
            let target = root.join(&policy.filename);
            copytruncate_if_oversize_impl(
                &target,
                policy.max_bytes,
                policy.backup_count,
                policy.max_bytes,
                dry_run,
                today_start,
                skip_chmod,
                None,
                &empty_existing,
                &mut accum,
            );
        }
    }

    let (after_bytes_estimate, over_budget_bytes, unmanaged) = enforce_global_budget(
        root,
        &policies,
        pid_overrides.as_ref(),
        total_budget_bytes,
        now,
        today_start,
        prev_day_start,
        dry_run,
        &mut accum,
    );

    let reclaimed_bytes_estimate = before_bytes.saturating_sub(after_bytes_estimate);

    let mut result = Map::new();
    result.insert("schema_version".to_string(), json!(SCHEMA_VERSION));
    result.insert("timestamp".to_string(), json!(now));
    result.insert("log_dir".to_string(), json!(log_dir_str));
    result.insert("dry_run".to_string(), json!(dry_run));
    result.insert("skipped".to_string(), json!(false));
    result.insert("before_bytes".to_string(), json!(before_bytes));
    result.insert(
        "after_bytes_estimate".to_string(),
        json!(after_bytes_estimate),
    );
    result.insert("budget_bytes".to_string(), json!(total_budget_bytes));
    result.insert("over_budget_bytes".to_string(), json!(over_budget_bytes));
    result.insert("rotated".to_string(), Value::Array(accum.rotated));
    result.insert("compacted".to_string(), Value::Array(accum.compacted));
    result.insert("removed".to_string(), Value::Array(accum.removed));
    result.insert(
        "permissions_hardened".to_string(),
        Value::Array(accum.permissions_hardened),
    );
    result.insert("unmanaged".to_string(), Value::Array(unmanaged));
    result.insert("errors".to_string(), Value::Array(accum.errors));
    result.insert("policy".to_string(), policy_manifest);
    if let Some(fault) = accum.faulthandler_process {
        result.insert("faulthandler_process".to_string(), fault);
    }
    result.insert(
        "reclaimed_bytes_estimate".to_string(),
        json!(reclaimed_bytes_estimate),
    );

    let mut result_val = Value::Object(result);
    if let Some(data_dir) = data_dir_str {
        if !dry_run {
            let data_path = Path::new(data_dir);
            if let Err(err) = write_report(data_path, &result_val) {
                let mut err_accum = ActionAccum::default();
                err_accum.record_error("write_report", data_path, &err);
                if let Some(Value::Array(errors)) =
                    result_val.as_object_mut().and_then(|o| o.get_mut("errors"))
                {
                    errors.extend(err_accum.errors);
                }
            }
        }
    }

    Ok(json!({
        "result": result_val,
        "removals_to_log": accum.removals_to_log,
    }))
}

fn copytruncate_op(payload: &Value) -> RpcResult<Value> {
    let path_str = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing path"))?;
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let trigger_bytes = payload
        .get("trigger_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(max_bytes)
        .max(1);
    let backup_count = payload
        .get("backup_count")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let today_start = payload
        .get("today_start")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let skip_chmod = payload
        .get("skip_chmod")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let expected_dev_ino = payload
        .get("expected_dev_ino")
        .and_then(Value::as_array)
        .and_then(|arr| {
            if arr.len() == 2 {
                Some((arr[0].as_u64()?, arr[1].as_u64()?))
            } else {
                None
            }
        });
    let existing_removed: HashSet<String> = payload
        .get("existing_removed")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut accum = ActionAccum::default();
    copytruncate_if_oversize_impl(
        Path::new(path_str),
        max_bytes,
        backup_count,
        trigger_bytes,
        dry_run,
        today_start,
        skip_chmod,
        expected_dev_ino,
        &existing_removed,
        &mut accum,
    );
    Ok(json!({
        "rotated": accum.rotated,
        "removed": accum.removed,
        "errors": accum.errors,
        "removals_to_log": accum.removals_to_log,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.retention_maintain" => maintain_logs_op(payload),
        "logging_pkg.retention_copytruncate" => copytruncate_op(payload),
        "logging_pkg.retention_numbered_backup_slots" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing path"))?;
            let backups = payload
                .get("backups")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            let today_start = payload
                .get("today_start")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(json!(numbered_backup_slots(
                Path::new(path),
                backups,
                today_start
            )))
        }
        "logging_pkg.retention_directory_bytes" => {
            let log_dir = payload
                .get("log_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing log_dir"))?;
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let today_start = payload
                .get("today_start")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let policies = parse_resolved_policies(payload);
            let pid_overrides = parse_pid_overrides(payload);
            let total: u64 = directory_inventory(
                Path::new(log_dir),
                now,
                today_start,
                &policies,
                pid_overrides.as_ref(),
            )
            .iter()
            .map(|r| r.bytes)
            .sum();
            Ok(json!(total))
        }
        "logging_pkg.retention_harden_file" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing path"))?;
            let directory = payload
                .get("directory")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing directory"))?;
            let dry_run = payload
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut accum = ActionAccum::default();
            harden_file_permissions(
                Path::new(path),
                Path::new(directory),
                &mut accum,
                dry_run,
                false,
            );
            Ok(json!({
                "permissions_hardened": accum.permissions_hardened,
                "errors": accum.errors,
            }))
        }
        "logging_pkg.retention_harden_directory" => {
            let path = payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("missing path"))?;
            let dry_run = payload
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut accum = ActionAccum::default();
            harden_directory_permissions(Path::new(path), &mut accum, dry_run, false);
            Ok(json!({
                "permissions_hardened": accum.permissions_hardened,
                "errors": accum.errors,
            }))
        }
        _ => Err(RpcError::value_error(format!("unknown retention op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-sp-retention-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copytruncate_preserves_complete_lines_and_inode() {
        let dir = temp_dir("ct");
        let path = dir.join("watchdog.log");
        fs::write(&path, b"old-line\nkeep-one\nkeep-two\n").unwrap();
        let before_ino = fs::metadata(&path).unwrap().ino();
        let mut accum = ActionAccum::default();
        copytruncate_if_oversize_impl(
            &path,
            18,
            1,
            1,
            false,
            0.0,
            false,
            None,
            &HashSet::new(),
            &mut accum,
        );
        assert_eq!(accum.errors.len(), 0);
        assert_eq!(accum.rotated.len(), 1);
        assert_eq!(fs::metadata(&path).unwrap().ino(), before_ino);
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert_eq!(
            fs::read(dir.join("watchdog.log.1")).unwrap(),
            b"keep-one\nkeep-two\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_preserves_exact_mtime_nsec() {
        let dir = temp_dir("compact");
        let path = dir.join("app.log.new");
        let payload: String = (0..100).map(|i| format!("line-{i:04}\n")).collect();
        fs::write(&path, payload.as_bytes()).unwrap();
        let target_time = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
        {
            let f = OpenOptions::new().write(true).open(&path).unwrap();
            f.set_times(
                FileTimes::new()
                    .set_accessed(target_time)
                    .set_modified(target_time),
            )
            .unwrap();
        }
        let before = fs::metadata(&path).unwrap();
        let mut accum = ActionAccum::default();
        compact_closed_file_if_oversize(&path, 200, &mut accum, false, false);
        assert_eq!(accum.compacted.len(), 1);
        let after = fs::metadata(&path).unwrap();
        assert!(after.len() > 0 && after.len() <= 200);
        assert_eq!(after.mtime(), before.mtime());
        assert_eq!(after.mtime_nsec(), before.mtime_nsec());
        let _ = fs::remove_dir_all(&dir);
    }
}
