//! Kernel-proved process-incarnation exit evidence (`packages/tofu-process-identity/src`).
//!
//! Responsibility: verify that a reported process incarnation in the local
//! `(host, boot, pid_namespace)` era has exited according to `/proc/<pid>/stat`,
//! and atomically write its content-addressed `tofu.process-exit/v1` record
//! (0700 directory, 0600 file) so successors on another host or era can prove
//! the exit.
//!
//! Entry points: [`record_exit`], [`current_process_owner`], [`well_formed`],
//! [`exit_record_path`]. Dependencies: stdlib, `libc`, `serde_json`, `sha2`,
//! [`crate::json`].

use crate::json::Object;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const EXIT_RECORD_FORMAT: &str = "tofu.process-exit/v1";
const OWNER_FIELDS: [&str; 5] = ["host", "boot", "pid_namespace", "pid", "started"];
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelState {
    Alive,
    Dead,
    Unknown,
}

#[derive(Debug)]
pub enum RecordExitError {
    NotProved,
    Io(io::Error),
}

impl std::fmt::Display for RecordExitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecordExitError::NotProved => {
                write!(f, "process exit is not proved by local kernel evidence")
            }
            RecordExitError::Io(err) => write!(f, "{err}"),
        }
    }
}

/// Exact port of `lib.process_owner._process_stat`: parses `/proc/<pid>/stat`
/// into `(started, state, threads)` and rejects malformed states/counts.
fn parse_process_stat(raw: &str) -> Result<(String, String, i64), ()> {
    let close = raw.rfind(')').ok_or(())?;
    let fields: Vec<&str> = raw[close + 1..].split_whitespace().collect();
    if fields.len() <= 19 {
        return Err(());
    }
    let state = fields[0];
    let threads_raw = fields[17];
    let started = fields[19];
    let valid_state = matches!(
        state,
        "R" | "S" | "D" | "Z" | "T" | "t" | "X" | "x" | "K" | "W" | "P" | "I"
    );
    if !valid_state
        || started.is_empty()
        || !started.bytes().all(|b| b.is_ascii_digit())
        || threads_raw.is_empty()
        || !threads_raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(());
    }
    let threads: i64 = threads_raw.parse().map_err(|_| ())?;
    if threads < 1 {
        return Err(());
    }
    Ok((started.to_owned(), state.to_owned(), threads))
}

fn read_process_stat(pid: i64) -> Result<(String, String, i64), io::Error> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    parse_process_stat(&text).map_err(|()| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid local process state or start time",
        )
    })
}

fn current_hostname() -> Option<String> {
    let host = crate::procfs::hostname();
    (!host.is_empty()).then_some(host)
}

/// Exact port of `lib.process_owner.process_owner`.
pub fn current_process_owner() -> Option<Object> {
    #[cfg(unix)]
    {
        let host = current_hostname()?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .to_owned();
        let pid_namespace = fs::metadata("/proc/self/ns/pid").ok()?.ino().to_string();
        let pid = std::process::id() as i64;
        let (started, _, _) = read_process_stat(pid).ok()?;
        let mut map = Object::new();
        map.insert("host".into(), Value::String(host));
        map.insert("boot".into(), Value::String(boot));
        map.insert("pid_namespace".into(), Value::String(pid_namespace));
        map.insert("pid".into(), json!(pid));
        map.insert("started".into(), Value::String(started));
        Some(map)
    }
    #[cfg(not(unix))]
    {
        let _ = current_hostname();
        None
    }
}

/// Exact port of `lib.process_owner._well_formed`.
pub fn well_formed(owner: &Value) -> bool {
    let Some(map) = owner.as_object() else {
        return false;
    };
    for key in ["host", "boot", "pid_namespace"] {
        if !matches!(map.get(key), Some(Value::String(_))) {
            return false;
        }
    }
    let valid_pid = matches!(
        map.get("pid"),
        Some(Value::Number(number)) if number.as_i64().is_some_and(|pid| pid >= 1)
    );
    if !valid_pid {
        return false;
    }
    matches!(
        map.get("started"),
        Some(Value::String(started))
            if !started.is_empty() && started.bytes().all(|byte| byte.is_ascii_digit())
    )
}

fn kernel_state_with<F>(owner: &Object, current: Option<&Object>, read_stat: F) -> KernelState
where
    F: FnOnce(i64) -> Result<(String, String, i64), io::Error>,
{
    let Some(current) = current else {
        return KernelState::Unknown;
    };
    if ["host", "boot", "pid_namespace"]
        .iter()
        .any(|key| owner.get(*key) != current.get(*key))
    {
        return KernelState::Unknown;
    }
    let Some(pid) = owner.get("pid").and_then(|v| v.as_i64()) else {
        return KernelState::Unknown;
    };
    let Some(expected_started) = owner.get("started").and_then(Value::as_str) else {
        return KernelState::Unknown;
    };
    match read_stat(pid) {
        Ok((started, state, threads)) => {
            if started != expected_started
                || (matches!(state.as_str(), "Z" | "X" | "x") && threads == 1)
            {
                KernelState::Dead
            } else {
                KernelState::Alive
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => KernelState::Dead,
        Err(_) => KernelState::Unknown,
    }
}

/// Exact port of `lib.process_owner._kernel_state`.
pub fn kernel_state(owner: &Object) -> KernelState {
    let current = current_process_owner();
    kernel_state_with(owner, current.as_ref(), read_process_stat)
}

/// Escape one string identically to Python's `json.dumps(..., ensure_ascii=True)`.
fn escape_json_ascii(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) <= 0x7e => out.push(c),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let code = (c as u32) - 0x10000;
                let high = 0xd800 | (code >> 10);
                let low = 0xdc00 | (code & 0x3ff);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
    out.push('"');
}

/// Exact `json.dumps(identity, sort_keys=True, separators=(',', ':'))` for the
/// five identity fields (`boot`, `host`, `pid`, `pid_namespace`, `started`).
fn canonical_identity_json(identity: &Object) -> String {
    let mut keys: Vec<&String> = identity.keys().collect();
    keys.sort();
    let mut out = String::new();
    out.push('{');
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        escape_json_ascii(&mut out, key);
        out.push(':');
        match &identity[*key] {
            Value::String(text) => escape_json_ascii(&mut out, text),
            Value::Number(number) => out.push_str(&number.to_string()),
            Value::Null => out.push_str("null"),
            Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
            other => out.push_str(&other.to_string()),
        }
    }
    out.push('}');
    out
}

/// Exact port of `lib.process_owner._exit_record_path`.
pub fn exit_record_path(owner: &Object, directory: &Path) -> (PathBuf, Object) {
    let mut identity = Object::new();
    for key in OWNER_FIELDS {
        if let Some(value) = owner.get(key) {
            identity.insert(key.into(), value.clone());
        }
    }
    let encoded = canonical_identity_json(&identity);
    let mut digest = Sha256::new();
    digest.update(encoded.as_bytes());
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    (directory.join(format!("{hex}.json")), identity)
}

fn write_private_json_atomic(path: &Path, payload: &Value) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(parent)?;

    let pid = std::process::id();
    let (mut file, temporary) = loop {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".process-exit-{pid}-{seq}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&candidate) {
            Ok(file) => break (file, candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let result = (|| {
        #[cfg(unix)]
        {
            let fd = file.as_raw_fd();
            loop {
                let rc = unsafe { libc::fchmod(fd, 0o600) };
                if rc == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
        let mut text = crate::json::python_pretty(payload);
        text.push('\n');
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Exact port of `lib.process_owner.record_exit`.
///
/// Only local kernel evidence in this process's `(host, boot, pid_namespace)`
/// era admits a record.
pub fn record_exit(owner: &Value, directory: &Path) -> Result<PathBuf, RecordExitError> {
    if !well_formed(owner) {
        return Err(RecordExitError::NotProved);
    }
    let map = owner.as_object().ok_or(RecordExitError::NotProved)?;
    if kernel_state(map) != KernelState::Dead {
        return Err(RecordExitError::NotProved);
    }
    let (path, identity) = exit_record_path(map, directory);
    let payload = json!({
        "format": EXIT_RECORD_FORMAT,
        "owner": Value::Object(identity),
        "observer": current_process_owner()
            .map(Value::Object)
            .unwrap_or(Value::Null),
    });
    write_private_json_atomic(&path, &payload).map_err(RecordExitError::Io)?;
    Ok(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-manager-process-owner-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn stat_line(state: &str, threads: &str, started: &str) -> String {
        let mut fields = vec!["0"; 20];
        fields[0] = state;
        fields[17] = threads;
        fields[19] = started;
        format!("31 (worker ) name) {}", fields.join(" "))
    }

    #[test]
    fn canonical_identity_and_filename_match_python_digest() {
        let mut owner = Object::new();
        owner.insert("host".into(), json!("alpha"));
        owner.insert("boot".into(), json!("boot-1"));
        owner.insert("pid_namespace".into(), json!("4026531836"));
        owner.insert("pid".into(), json!(42));
        owner.insert("started".into(), json!("123456"));
        owner.insert("extraIgnored".into(), json!("must-not-enter-hash"));

        let (path, identity) = exit_record_path(&owner, Path::new("/tmp/exits"));
        assert_eq!(identity.len(), 5);
        assert!(!identity.contains_key("extraIgnored"));
        let canonical = canonical_identity_json(&identity);
        assert_eq!(
            canonical,
            r#"{"boot":"boot-1","host":"alpha","pid":42,"pid_namespace":"4026531836","started":"123456"}"#
        );
        // Exact SHA-256 of Python's `lib.process_owner._exit_record_path` for this identity.
        assert_eq!(
            path,
            PathBuf::from(
                "/tmp/exits/c39dd1a367b2d1e2c8c49b166ceb90ea1acb8093690f1f7d4e82c6119399e139.json"
            )
        );

        // Verify non-ASCII escaping matches Python's ensure_ascii=True (including surrogate pairs).
        let mut unicode_owner = identity.clone();
        unicode_owner.insert("host".into(), json!("café😀\x7f"));
        let encoded = canonical_identity_json(&unicode_owner);
        assert!(
            encoded.contains(r#""host":"caf\u00e9\ud83d\ude00\u007f""#),
            "encoded={encoded}"
        );
    }

    #[test]
    fn well_formed_rejects_bad_shapes_and_types() {
        let valid = json!({
            "host": "h",
            "boot": "b",
            "pid_namespace": "1",
            "pid": 1,
            "started": "99",
        });
        assert!(well_formed(&valid));

        for bad in [
            json!(null),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": 0, "started": "99"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": -5, "started": "99"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": 1.0, "started": "99"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": true, "started": "99"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": "1", "started": "99"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": 1, "started": ""}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": 1, "started": "-1"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": 1, "started": "12a"}),
            json!({"host": "h", "boot": "b", "pid_namespace": "1", "pid": 1, "started": 99}),
            json!({"host": 1, "boot": "b", "pid_namespace": "1", "pid": 1, "started": "99"}),
            json!({"host": "h", "pid_namespace": "1", "pid": 1, "started": "99"}),
        ] {
            assert!(!well_formed(&bad), "should reject {bad}");
        }
    }

    #[test]
    fn kernel_state_fences_states_threads_and_era_identity() {
        let stamp: Object = serde_json::from_value(json!({
            "host": "local",
            "boot": "boot",
            "pid_namespace": "ns",
            "pid": 31,
            "started": "555",
        }))
        .unwrap();

        for (state, expected) in [
            ("R", KernelState::Alive),
            ("S", KernelState::Alive),
            ("D", KernelState::Alive),
            ("T", KernelState::Alive),
            ("t", KernelState::Alive),
            ("I", KernelState::Alive),
            ("K", KernelState::Alive),
            ("W", KernelState::Alive),
            ("P", KernelState::Alive),
            ("Z", KernelState::Dead),
            ("X", KernelState::Dead),
            ("x", KernelState::Dead),
            ("?", KernelState::Unknown),
            ("ZZ", KernelState::Unknown),
        ] {
            let raw = stat_line(state, "1", "555");
            let actual = kernel_state_with(&stamp, Some(&stamp), |_| {
                parse_process_stat(&raw)
                    .map_err(|()| io::Error::new(io::ErrorKind::InvalidData, "bad"))
            });
            assert_eq!(actual, expected, "state={state}");
        }

        // Thread count fences whole-process exit.
        for (state, threads, expected) in [
            ("Z", "2", KernelState::Alive),
            ("X", "2", KernelState::Alive),
            ("x", "2", KernelState::Alive),
            ("R", "0", KernelState::Unknown),
            ("Z", "0", KernelState::Unknown),
            ("Z", "-1", KernelState::Unknown),
            ("R", "invalid", KernelState::Unknown),
        ] {
            let raw = stat_line(state, threads, "555");
            let actual = kernel_state_with(&stamp, Some(&stamp), |_| {
                parse_process_stat(&raw)
                    .map_err(|()| io::Error::new(io::ErrorKind::InvalidData, "bad"))
            });
            assert_eq!(actual, expected, "state={state} threads={threads}");
        }

        // PID reuse (different started ticks) proves death.
        let reused = stat_line("R", "1", "999");
        assert_eq!(
            kernel_state_with(&stamp, Some(&stamp), |_| parse_process_stat(&reused)
                .map_err(|()| io::Error::new(io::ErrorKind::InvalidData, "bad"))),
            KernelState::Dead
        );

        // Missing /proc/<pid>/stat proves death.
        assert_eq!(
            kernel_state_with(&stamp, Some(&stamp), |_| Err(io::Error::new(
                io::ErrorKind::NotFound,
                "gone"
            ))),
            KernelState::Dead
        );

        // Foreign host/boot/pid_namespace cannot be proved from local kernel.
        for field in ["host", "boot", "pid_namespace"] {
            let mut foreign = stamp.clone();
            foreign.insert(field.into(), json!("other"));
            assert_eq!(
                kernel_state_with(&foreign, Some(&stamp), |_| Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "gone"
                ))),
                KernelState::Unknown,
                "foreign {field}"
            );
        }
    }

    #[test]
    fn records_exit_only_after_kernel_proves_death_with_private_modes() {
        let dir = temp_dir("lifecycle");
        let here = current_process_owner().expect("Linux /proc process owner required");

        // Spawn a short-lived child that stays alive until stdin closes.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "read _"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i64;
        let (started, _, _) = read_process_stat(pid).unwrap();
        let mut owner = here.clone();
        owner.insert("pid".into(), json!(pid));
        owner.insert("started".into(), json!(started));
        let owner_val = Value::Object(owner.clone());

        // While alive, exit is NOT proved.
        assert!(matches!(
            record_exit(&owner_val, &dir),
            Err(RecordExitError::NotProved)
        ));
        assert!(!dir.exists());

        // Close stdin and wait until the child becomes an unreaped zombie.
        drop(child.stdin.take());
        let deadline = crate::timing::Deadline::after(10.0);
        while !deadline.expired() {
            if let Ok((_, state, threads)) = read_process_stat(pid) {
                if state == "Z" && threads == 1 {
                    break;
                }
            }
            crate::timing::sleep(0.01);
        }

        // Unreaped zombie proves death; record_exit creates 0700 dir and 0600 file.
        let recorded = record_exit(&owner_val, &dir).expect("zombie should prove death");
        assert_eq!(recorded, exit_record_path(&owner, &dir).0);
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            fs::metadata(&recorded).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        let text = fs::read_to_string(&recorded).unwrap();
        assert!(text.ends_with('\n'));
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["format"], json!(EXIT_RECORD_FORMAT));
        assert_eq!(parsed["owner"], owner_val);
        assert_eq!(parsed["observer"]["pid"], json!(std::process::id() as i64));

        // No stray .lock or .tmp files left behind.
        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![recorded.file_name().unwrap().to_string_lossy().into_owned()]
        );

        // Reaping the child keeps death proved (idempotent rewrite into existing dir).
        let _ = child.wait();
        let recorded_again = record_exit(&owner_val, &dir).expect("reaped child proves death");
        assert_eq!(recorded_again, recorded);

        // Foreign host cannot be recorded even when PID does not exist locally.
        let mut foreign = owner.clone();
        foreign.insert("host".into(), json!("another-host"));
        assert!(matches!(
            record_exit(&Value::Object(foreign), &dir),
            Err(RecordExitError::NotProved)
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
