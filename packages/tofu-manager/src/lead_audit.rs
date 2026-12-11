//! Durable lead-audit telemetry (`packages/tofu-front-rs/host/src/routes/logs`).
//!
//! Responsibility: append compact UTF-8 JSONL records (`{"ts", "kind", **fields}`)
//! to `<logs_dir>/lead-audit/lead-audit-YYYY-MM-DD.jsonl` under an exclusive file
//! lock with 0700 directory / 0600 file modes, and prune daily files older than
//! [`LEAD_AUDIT_RETENTION_DAYS`] (7) full local days once per `(directory, day)`.
//!
//! Entry points: [`record`], [`record_at`], [`stream_directory`].
//! Dependencies: stdlib, `libc`, `serde_json`, [`crate::json`],
//! [`crate::log_retention`], [`crate::timing`].

use crate::json::Object;
use crate::log_retention::{append_bytes_locked, ensure_private_log_directory, LOG_FILE_MODE};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const LEAD_AUDIT_DIRNAME: &str = "lead-audit";
pub const LEAD_AUDIT_RETENTION_DAYS: i64 = 7;

static PRUNED_DAYS: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

pub fn stream_directory(logs_dir: &Path) -> PathBuf {
    logs_dir.join(LEAD_AUDIT_DIRNAME)
}

fn local_date(epoch: f64) -> String {
    let seconds = epoch.floor() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&seconds, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    )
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

fn record_inner(kind: &str, fields: &Object, logs_dir: &Path, moment: f64) -> io::Result<()> {
    let directory = stream_directory(logs_dir);
    ensure_private_log_directory(&directory)?;
    let day = local_date(moment);

    // Match Python `{'ts': int(moment * 1000), 'kind': kind, **fields}`.
    let mut entry = Object::new();
    entry.insert("ts".into(), json!((moment * 1000.0) as i64));
    entry.insert("kind".into(), Value::String(kind.to_owned()));
    for (key, value) in fields {
        entry.insert(key.clone(), value.clone());
    }
    let mut line = serde_json::to_string(&Value::Object(entry))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    line.push('\n');

    let target = directory.join(format!("lead-audit-{day}.jsonl"));
    append_bytes_locked(&target, line.as_bytes(), LOG_FILE_MODE)?;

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

/// Exact port of `lib.logging_pkg.lead_audit.record(..., now=...)`.
/// Best-effort telemetry: never panics or raises; returns `false` on any error.
pub fn record_at(kind: &str, fields: &Object, logs_dir: &Path, now: f64) -> bool {
    record_inner(kind, fields, logs_dir, now).is_ok()
}

/// Append one record at the current wall-clock time (`lib.logging_pkg.lead_audit.record`).
pub fn record(kind: &str, fields: &Object, logs_dir: &Path) -> bool {
    record_at(kind, fields, logs_dir, crate::timing::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-manager-lead-audit-{label}-{}-{seq}",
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

        let mut fields = Object::new();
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
        // Compact JSONL (no spaces after ':' or ',') and unescaped UTF-8.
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

        let mut fields = Object::new();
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
        assert!(!record("restart_outcome", &Object::new(), &blocker));

        // Symlinked daily file is refused by O_NOFOLLOW.
        let logs2 = dir.join("logs2");
        let audit_dir = stream_directory(&logs2);
        fs::create_dir_all(&audit_dir).unwrap();
        let outside = dir.join("outside.jsonl");
        fs::write(&outside, "").unwrap();
        let moment = local_epoch(2026, 11, 18, 12);
        symlink(&outside, audit_dir.join("lead-audit-2026-11-18.jsonl")).unwrap();
        assert!(!record_at(
            "restart_outcome",
            &Object::new(),
            &logs2,
            moment
        ));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "");

        let _ = fs::remove_dir_all(&dir);
    }
}
