//! Durable lead-audit telemetry (`logs/lead-audit/lead-audit-YYYY-MM-DD.jsonl`).
//!
//! Responsibility: append compact UTF-8 JSONL records (`{"ts", "kind", **fields}`)
//! to `<logs_dir>/lead-audit/lead-audit-YYYY-MM-DD.jsonl` under an exclusive file
//! lock with 0700 directory / 0600 file modes (never following symlinks), and
//! prune daily files older than [`LEAD_AUDIT_RETENTION_DAYS`] (7) full local
//! days once per `(directory, day)`.
//!
//! Shared leaf owner used by both `tofu-manager` and `tofu-front-host` so the
//! HTTP front door never depends on the lifecycle supervisor crate.

use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};

pub const LEAD_AUDIT_DIRNAME: &str = "lead-audit";
pub const LEAD_AUDIT_RETENTION_DAYS: i64 = 7;

const LOG_FILE_MODE: u32 = 0o600;
const LOG_DIRECTORY_MODE: u32 = 0o700;

static PRUNED_DAYS: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

pub fn stream_directory(logs_dir: &Path) -> PathBuf {
    logs_dir.join(LEAD_AUDIT_DIRNAME)
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

fn local_date(epoch: f64) -> String {
    let seconds = epoch.floor() as i64;
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let time = seconds as libc::time_t;
        if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
            return "1970-01-01".to_owned();
        }
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            (tm.tm_mon + 1) as u32,
            tm.tm_mday as u32
        )
    }
    #[cfg(not(unix))]
    {
        // Civil-from-days (Howard Hinnant algorithm) in UTC when Unix localtime_r is absent.
        let z = seconds.div_euclid(86_400) + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + if m <= 2 { 1 } else { 0 };
        format!("{year:04}-{m:02}-{d:02}")
    }
}

#[cfg(unix)]
fn open_raw(path: &Path, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    loop {
        let fd = unsafe { libc::open(cpath.as_ptr(), flags, mode as libc::c_uint) };
        if fd >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn fstat_raw(fd: RawFd) -> io::Result<libc::stat> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } == 0 {
        Ok(stat)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn fchmod_raw(fd: RawFd, mode: u32) -> io::Result<()> {
    loop {
        if unsafe { libc::fchmod(fd, mode as libc::mode_t) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn flock_best_effort(fd: RawFd, op: libc::c_int) {
    loop {
        if unsafe { libc::flock(fd, op) } == 0 {
            return;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

#[cfg(unix)]
struct FlockGuard(RawFd);

#[cfg(unix)]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        flock_best_effort(self.0, libc::LOCK_UN);
    }
}

#[cfg(unix)]
fn write_all_raw(fd: RawFd, mut payload: &[u8]) -> io::Result<()> {
    while !payload.is_empty() {
        let n = unsafe { libc::write(fd, payload.as_ptr().cast(), payload.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::other("zero-length append to diagnostic log"));
        }
        payload = &payload[n as usize..];
    }
    Ok(())
}

fn ensure_private_log_directory(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(LOG_DIRECTORY_MODE);
    builder.create(path)?;

    let info = fs::symlink_metadata(path)?;
    if info.file_type().is_symlink() || !info.file_type().is_dir() {
        return Err(io::Error::other(format!(
            "log root is not a direct directory: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        if (info.mode() & 0o7777) == LOG_DIRECTORY_MODE {
            return Ok(());
        }
        let fd = open_raw(
            path,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
            0,
        )?;
        let opened = fstat_raw(fd.as_raw_fd())?;
        if (opened.st_dev, opened.st_ino) != (info.dev(), info.ino()) {
            return Err(io::Error::other(format!(
                "log root changed while securing it: {}",
                path.display()
            )));
        }
        fchmod_raw(fd.as_raw_fd(), LOG_DIRECTORY_MODE)?;
    }
    Ok(())
}

fn append_bytes_locked(path: &Path, payload: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        let flags =
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        let fd = open_raw(path, flags, LOG_FILE_MODE)?;
        let opened = fstat_raw(fd.as_raw_fd())?;
        if (opened.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::other(format!(
                "diagnostic target is not a regular file: {}",
                path.display()
            )));
        }
        fchmod_raw(fd.as_raw_fd(), LOG_FILE_MODE)?;
        flock_best_effort(fd.as_raw_fd(), libc::LOCK_EX);
        let _unlock = FlockGuard(fd.as_raw_fd());
        write_all_raw(fd.as_raw_fd(), payload)
    }
    #[cfg(not(unix))]
    {
        use std::io::Write as _;
        if let Ok(info) = fs::symlink_metadata(path) {
            if info.file_type().is_symlink() || !info.file_type().is_file() {
                return Err(io::Error::other(format!(
                    "diagnostic target is not a regular file: {}",
                    path.display()
                )));
            }
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(payload)
    }
}

/// Extract the `YYYY-MM-DD` date from a filename matching `^lead-audit-(\d{4}-\d{2}-\d{2})\.jsonl$`.
fn parse_audit_filename(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("lead-audit-")?;
    let date = rest.strip_suffix(".jsonl")?;
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    Some(date)
}

fn prune(directory: &Path, today: &str, now: f64) -> io::Result<()> {
    let oldest = local_date(now - (LEAD_AUDIT_RETENTION_DAYS as f64) * 86_400.0);
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(day) = parse_audit_filename(name_str) {
            if day < oldest.as_str() && day != today {
                let path = entry.path();
                if path.is_file() {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    Ok(())
}

fn record_inner(
    kind: &str,
    fields: &Map<String, Value>,
    logs_dir: &Path,
    moment: f64,
) -> io::Result<()> {
    let directory = stream_directory(logs_dir);
    ensure_private_log_directory(&directory)?;
    let day = local_date(moment);

    let mut entry = Map::new();
    entry.insert("ts".into(), json!((moment * 1000.0) as i64));
    entry.insert("kind".into(), Value::String(kind.to_owned()));
    for (key, value) in fields {
        entry.insert(key.clone(), value.clone());
    }
    let mut line = serde_json::to_string(&Value::Object(entry))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    line.push('\n');

    let target = directory.join(format!("lead-audit-{day}.jsonl"));
    append_bytes_locked(&target, line.as_bytes())?;

    let cache = PRUNED_DAYS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.get(&directory).map(String::as_str) != Some(day.as_str()) {
        guard.insert(directory.clone(), day.clone());
        prune(&directory, &day, moment)?;
    }
    Ok(())
}

/// Best-effort telemetry at explicit wall-clock seconds: never panics; returns `false` on error.
pub fn record_at(kind: &str, fields: &Map<String, Value>, logs_dir: &Path, now: f64) -> bool {
    record_inner(kind, fields, logs_dir, now).is_ok()
}

/// Append one record at the current wall-clock time.
pub fn record(kind: &str, fields: &Map<String, Value>, logs_dir: &Path) -> bool {
    record_at(kind, fields, logs_dir, now_epoch())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-lead-audit-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn local_epoch(year: i32, month: i32, day: i32, hour: i32) -> f64 {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        tm.tm_hour = hour;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        unsafe { libc::mktime(&mut tm) as f64 }
    }

    #[test]
    fn appends_compact_utf8_jsonl_with_private_modes_and_exact_schema() {
        let dir = temp_dir("schema");
        let logs = dir.join("logs");
        let moment = local_epoch(2026, 11, 18, 12) + 0.456;

        let mut fields = Map::new();
        fields.insert("outcome".into(), json!("refused"));
        fields.insert("stage".into(), json!("frontend preflight"));
        fields.insert("source".into(), json!("owner-delegation"));
        fields.insert("message".into(), json!("豆腐 stale"));

        assert!(record_at("restart_outcome", &fields, &logs, moment));

        let audit_dir = stream_directory(&logs);
        assert_eq!(
            fs::metadata(&audit_dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        let file = audit_dir.join("lead-audit-2026-11-18.jsonl");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        let raw = fs::read_to_string(&file).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(raw.contains("豆腐 stale"));
        assert!(!raw.contains(", \""));
        assert!(!raw.contains("\": "));

        let parsed: Value = serde_json::from_str(raw.trim_end()).unwrap();
        assert_eq!(parsed["ts"], json!((moment * 1000.0) as i64));
        assert_eq!(parsed["kind"], json!("restart_outcome"));
        assert_eq!(parsed["outcome"], json!("refused"));
        assert_eq!(parsed["stage"], json!("frontend preflight"));
        assert_eq!(parsed["source"], json!("owner-delegation"));
        assert_eq!(parsed["message"], json!("豆腐 stale"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_today_and_previous_seven_days_and_prunes_older_files() {
        let dir = temp_dir("retention");
        let logs = dir.join("logs");
        let audit_dir = stream_directory(&logs);
        fs::create_dir_all(&audit_dir).unwrap();
        let moment = local_epoch(2026, 11, 18, 12);

        for day in ["2026-11-09", "2026-11-10", "2026-11-11", "2026-11-17"] {
            fs::write(audit_dir.join(format!("lead-audit-{day}.jsonl")), "{}\n").unwrap();
        }
        fs::write(audit_dir.join("unrelated.txt"), "kept").unwrap();

        let mut fields = Map::new();
        fields.insert("outcome".into(), json!("ready"));
        assert!(record_at("restart_outcome", &fields, &logs, moment));

        let mut names: Vec<String> = fs::read_dir(&audit_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "lead-audit-2026-11-11.jsonl",
                "lead-audit-2026-11-17.jsonl",
                "lead-audit-2026-11-18.jsonl",
                "unrelated.txt",
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwritable_or_symlinked_stream_returns_false_without_panicking() {
        let dir = temp_dir("errors");
        let blocker = dir.join("logs");
        fs::write(&blocker, "not a directory").unwrap();
        assert!(!record("restart_outcome", &Map::new(), &blocker));

        let logs2 = dir.join("logs2");
        let audit_dir = stream_directory(&logs2);
        fs::create_dir_all(&audit_dir).unwrap();
        let outside = dir.join("outside.jsonl");
        fs::write(&outside, "").unwrap();
        let moment = local_epoch(2026, 11, 18, 12);
        symlink(&outside, audit_dir.join("lead-audit-2026-11-18.jsonl")).unwrap();
        assert!(!record_at("restart_outcome", &Map::new(), &logs2, moment));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "");

        let _ = fs::remove_dir_all(&dir);
    }
}
