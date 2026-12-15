//! Native Rust human-approval gate for live lifecycle actions (`stop`, `restart`).
//!
//! Shares the exact on-disk JSON store (`<data_dir>/lifecycle_approvals.json`
//! under `<path>.lock`) with `packages/tofu-front-rs/host/src/routes/router.rs` so UI approvals,
//! interactive-terminal confirmations, and `TOFU_LIFECYCLE_GATE_PASSED` /
//! `TOFU_RESTART_GATE_PASSED` handoffs interoperate seamlessly.

use serde_json::{json, Map, Value};
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io::Read;
use std::io::{self, BufRead, IsTerminal, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use tofu_manager::envpolicy::Env;
use tofu_manager::json::python_pretty;
use tofu_manager::procfs;
use tofu_manager::timing;

const KEEP_RECORDS: usize = 50;
const DEFAULT_PENDING_TTL_SECS: f64 = 1800.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalAction {
    Restart,
    Shutdown,
}

impl ApprovalAction {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalAction::Restart => "restart",
            ApprovalAction::Shutdown => "shutdown",
        }
    }

    pub fn prompt(self) -> &'static str {
        match self {
            ApprovalAction::Restart => "Restart the running Tofu server? [y/N] ",
            ApprovalAction::Shutdown => "Stop the running Tofu server? [y/N] ",
        }
    }

    pub fn capitalized(self) -> &'static str {
        match self {
            ApprovalAction::Restart => "Restart",
            ApprovalAction::Shutdown => "Shutdown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved {
        approval_id: Option<String>,
        provenance: String,
    },
    Declined,
    PendingRequired {
        request_id: String,
        reason: String,
    },
    StoreError(String),
}

pub fn stdin_is_tty() -> bool {
    io::stdin().is_terminal()
}

fn stdin_tty_name() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        let rc = unsafe {
            libc::ttyname_r(
                libc::STDIN_FILENO,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
            )
        };
        if rc != 0 {
            return String::new();
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..len]).into_owned()
    }
    #[cfg(not(unix))]
    {
        if stdin_is_tty() {
            "console".to_owned()
        } else {
            String::new()
        }
    }
}

fn random_token_id() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let filled = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    #[cfg(windows)]
    let filled = tofu_manager::win32::fill_random_bytes(&mut bytes).is_ok();
    #[cfg(not(any(unix, windows)))]
    let filled = false;
    if !filled {
        let nanos = (timing::now() * 1e9) as u128;
        let pid = std::process::id() as u128;
        let seed = nanos ^ (pid << 64);
        bytes.copy_from_slice(&seed.to_le_bytes());
    }
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(22);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn approvals_file(data_dir: &Path) -> PathBuf {
    data_dir.join("lifecycle_approvals.json")
}

fn lock_file_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_owned();
    os.push(".lock");
    PathBuf::from(os)
}

struct FileLock {
    _file: Option<File>,
}

impl FileLock {
    fn acquire_exclusive(path: &Path) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        opts.mode(0o644);
        let Ok(file) = opts.open(lock_file_for(path)) else {
            return Self { _file: None };
        };
        #[cfg(unix)]
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_EX);
        }
        #[cfg(windows)]
        let _ = tofu_manager::win32::lock_file(&file, true, false);
        Self { _file: Some(file) }
    }
}

fn load_document(path: &Path) -> Result<Map<String, Value>, String> {
    match fs::read(path) {
        Ok(bytes) => {
            let parsed: Value = serde_json::from_slice(&bytes)
                .map_err(|err| format!("lifecycle approval store is invalid JSON: {err}"))?;
            let mut obj = parsed
                .as_object()
                .cloned()
                .ok_or_else(|| "lifecycle approval store has invalid shape".to_owned())?;
            let records = obj
                .get("records")
                .and_then(Value::as_array)
                .ok_or_else(|| "lifecycle approval store has invalid shape".to_owned())?;
            if records.iter().any(|item| !item.is_object()) {
                return Err("lifecycle approval store contains an invalid record".into());
            }
            obj.entry("records".to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            Ok(obj)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut obj = Map::new();
            obj.insert("records".into(), Value::Array(Vec::new()));
            Ok(obj)
        }
        Err(err) => Err(format!("cannot read lifecycle approval store: {err}")),
    }
}

fn save_document_atomic(path: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "lifecycle_approvals.json".into());
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut encoded = python_pretty(&Value::Object(doc.clone()));
    encoded.push('\n');
    let res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        opts.mode(0o600);
        {
            let mut f = opts.open(&tmp)?;
            f.write_all(encoded.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|err| err.to_string())
}

fn sweep_expired(records: &mut [Value], now: f64) {
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else {
            continue;
        };
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "pending" | "approved") {
            if let Some(exp) = obj.get("expires_at").and_then(Value::as_f64) {
                if now > exp {
                    obj.insert("status".into(), json!("expired"));
                }
            }
        }
    }
}

fn prune_records(records: &mut Vec<Value>) {
    if records.len() <= KEEP_RECORDS {
        return;
    }
    records.sort_by(|a, b| {
        let ta = a.get("requested_at").and_then(Value::as_f64).unwrap_or(0.0);
        let tb = b.get("requested_at").and_then(Value::as_f64).unwrap_or(0.0);
        tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
    });
    records.truncate(KEEP_RECORDS);
}

fn operator_provenance(kind: &str, source: &str, env: &Env, extra: Map<String, Value>) -> Value {
    #[cfg(unix)]
    let ppid = unsafe { libc::getppid() } as i64;
    #[cfg(not(unix))]
    let ppid = 0i64;
    let parent_command: String = procfs::cmdline(ppid)
        .unwrap_or_default()
        .trim()
        .chars()
        .take(300)
        .collect();
    let user = env
        .get("USER")
        .filter(|s| !s.is_empty())
        .or_else(|| env.get("LOGNAME").filter(|s| !s.is_empty()))
        .or_else(|| env.get("USERNAME").filter(|s| !s.is_empty()))
        .cloned()
        .unwrap_or_default();
    let mut map = Map::new();
    map.insert("kind".into(), json!(kind));
    map.insert("pid".into(), json!(std::process::id()));
    map.insert("ppid".into(), json!(ppid));
    map.insert("user".into(), json!(user));
    map.insert("parentCommand".into(), json!(parent_command));
    map.insert("source".into(), json!(source));
    for (k, v) in extra {
        map.insert(k, v);
    }
    Value::Object(map)
}

fn record_operator_pass(
    data_dir: &Path,
    action: ApprovalAction,
    kind: &str,
    provenance: Value,
) -> Result<String, String> {
    let path = approvals_file(data_dir);
    let _lock = FileLock::acquire_exclusive(&path);
    let mut doc = load_document(&path)?;
    let now = timing::now();
    let id = random_token_id();
    let rec = json!({
        "id": id,
        "action": action.as_str(),
        "status": "consumed",
        "requested_at": now,
        "decided_at": now,
        "consumed_at": now,
        "expires_at": null,
        "decided_by": kind,
        "origin": provenance,
    });
    let records = doc
        .entry("records".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| "records is not an array".to_owned())?;
    sweep_expired(records, now);
    records.push(rec);
    prune_records(records);
    save_document_atomic(&path, &doc)?;
    Ok(id)
}

fn consume_or_register_pending(
    data_dir: &Path,
    project: &Path,
    action: ApprovalAction,
    source: &str,
    env: &Env,
) -> ApprovalDecision {
    let path = approvals_file(data_dir);
    let _lock = FileLock::acquire_exclusive(&path);
    let mut doc = match load_document(&path) {
        Ok(doc) => doc,
        Err(err) => return ApprovalDecision::StoreError(err),
    };
    let now = timing::now();
    let pending_ttl = env
        .get("TOFU_LIFECYCLE_PENDING_TTL")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(DEFAULT_PENDING_TTL_SECS);
    let Some(records) = doc.get_mut("records").and_then(Value::as_array_mut) else {
        return ApprovalDecision::StoreError("lifecycle approval store has invalid records".into());
    };
    sweep_expired(records, now);

    // Find newest valid approved record for this action.
    let mut best_idx: Option<usize> = None;
    let mut best_ts = f64::NEG_INFINITY;
    for (idx, rec) in records.iter().enumerate() {
        let matches_action = rec.get("action").and_then(Value::as_str) == Some(action.as_str());
        let is_approved = rec.get("status").and_then(Value::as_str) == Some("approved");
        if matches_action && is_approved {
            let ts = rec
                .get("decided_at")
                .or_else(|| rec.get("requested_at"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if ts >= best_ts {
                best_ts = ts;
                best_idx = Some(idx);
            }
        }
    }

    if let Some(idx) = best_idx {
        let id = records[idx]
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(obj) = records[idx].as_object_mut() {
            obj.insert("status".into(), json!("consumed"));
            obj.insert("consumed_at".into(), json!(now));
        }
        if let Err(err) = save_document_atomic(&path, &doc) {
            return ApprovalDecision::StoreError(err);
        }
        return ApprovalDecision::Approved {
            approval_id: id,
            provenance: "human-ui".into(),
        };
    }

    // No approved token: reuse existing pending request or create a fresh one.
    if let Some(existing_id) = records
        .iter()
        .rev()
        .find(|rec| {
            rec.get("action").and_then(Value::as_str) == Some(action.as_str())
                && rec.get("status").and_then(Value::as_str) == Some("pending")
        })
        .and_then(|rec| rec.get("id").and_then(Value::as_str))
        .map(str::to_owned)
    {
        if let Err(err) = save_document_atomic(&path, &doc) {
            return ApprovalDecision::StoreError(err);
        }
        return ApprovalDecision::PendingRequired {
            request_id: existing_id,
            reason: format!("no approved {} request", action.as_str()),
        };
    }

    let request_id = random_token_id();
    let pending = json!({
        "id": request_id,
        "action": action.as_str(),
        "status": "pending",
        "requested_at": now,
        "decided_at": null,
        "consumed_at": null,
        "expires_at": now + pending_ttl,
        "decided_by": null,
        "origin": {
            "source": source,
            "pid": std::process::id(),
            "project_path": project.to_string_lossy(),
        },
    });
    records.push(pending);
    prune_records(records);
    if let Err(err) = save_document_atomic(&path, &doc) {
        return ApprovalDecision::StoreError(err);
    }
    ApprovalDecision::PendingRequired {
        request_id,
        reason: format!("no approved {} request", action.as_str()),
    }
}

/// Inputs for evaluating the human-approval gate (supports injectable TTY for tests).
pub struct ApprovalRequest<'a> {
    pub data_dir: &'a Path,
    pub project: &'a Path,
    pub action: ApprovalAction,
    pub yes_flag: bool,
    pub source: &'a str,
    pub env: &'a Env,
    pub is_tty: bool,
    pub tty_name: &'a str,
}

/// Evaluate the human-approval gate with injectable TTY/prompt reader for tests.
pub fn check_lifecycle_approval_with<R: BufRead>(
    req: &ApprovalRequest<'_>,
    mut reader: Option<&mut R>,
) -> ApprovalDecision {
    let data_dir = req.data_dir;
    let project = req.project;
    let action = req.action;
    let yes_flag = req.yes_flag;
    let source = req.source;
    let env = req.env;
    let is_tty = req.is_tty;
    let tty_name = req.tty_name;
    let handoff_var =
        if env.get("TOFU_LIFECYCLE_GATE_PASSED").map(String::as_str) == Some(action.as_str()) {
            Some("TOFU_LIFECYCLE_GATE_PASSED")
        } else if action == ApprovalAction::Restart
            && env.get("TOFU_RESTART_GATE_PASSED").map(String::as_str) == Some("1")
        {
            Some("TOFU_RESTART_GATE_PASSED")
        } else {
            None
        };

    if let Some(variable) = handoff_var {
        let mut extra = Map::new();
        extra.insert("variable".into(), json!(variable));
        let prov = operator_provenance("environment-override", source, env, extra);
        let id = match record_operator_pass(data_dir, action, "environment-override", prov) {
            Ok(id) => Some(id),
            Err(err) => {
                eprintln!(
                    "Warning: the {} approval record could not be written: {err}",
                    action.as_str()
                );
                None
            }
        };
        return ApprovalDecision::Approved {
            approval_id: id,
            provenance: "environment-override".into(),
        };
    }

    if is_tty {
        let confirmed = if yes_flag {
            true
        } else {
            eprint!("{}", action.prompt());
            let _ = io::stderr().flush();
            let mut line = String::new();
            let read_ok = if let Some(r) = reader.as_mut() {
                r.read_line(&mut line).is_ok()
            } else {
                io::stdin().read_line(&mut line).is_ok()
            };
            if read_ok {
                matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
            } else {
                false
            }
        };
        if !confirmed {
            return ApprovalDecision::Declined;
        }
        let mut extra = Map::new();
        extra.insert("tty".into(), json!(tty_name));
        extra.insert(
            "confirmation".into(),
            json!(if yes_flag { "yes-flag" } else { "typed" }),
        );
        let prov = operator_provenance("interactive-terminal", source, env, extra);
        let id = match record_operator_pass(data_dir, action, "interactive-terminal", prov) {
            Ok(id) => Some(id),
            Err(err) => {
                eprintln!(
                    "Warning: the {} approval record could not be written: {err}",
                    action.as_str()
                );
                None
            }
        };
        return ApprovalDecision::Approved {
            approval_id: id,
            provenance: "interactive-terminal".into(),
        };
    }

    consume_or_register_pending(data_dir, project, action, source, env)
}

/// Evaluate the human-approval gate against live process stdin/environment.
pub fn approve_lifecycle_if_needed(
    data_dir: &Path,
    project: &Path,
    action: ApprovalAction,
    yes_flag: bool,
    source: &str,
    env: &Env,
) -> ApprovalDecision {
    let tty = stdin_is_tty();
    let tty_name = if tty { stdin_tty_name() } else { String::new() };
    let req = ApprovalRequest {
        data_dir,
        project,
        action,
        yes_flag,
        source,
        env,
        is_tty: tty,
        tty_name: &tty_name,
    };
    check_lifecycle_approval_with::<io::Empty>(&req, None)
}

/// Best-effort audit line in `<project>/logs/server-manager.log` for CLI restarts.
pub fn append_restart_outcome_log(
    project: &Path,
    source: &str,
    ok: bool,
    stage: &str,
    reason: &str,
) {
    let log_dir = project.join("logs");
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    let level = if ok { "INFO" } else { "ERROR" };
    let words = if ok {
        "restart succeeded".to_owned()
    } else {
        let single_line = reason
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        format!("restart failed stage={stage} reason={single_line}")
    };
    let ts = format_local_timestamp();
    let line = format!(
        "{ts},000 {level} [tofu-ctl] {words} (pid={}, source={source})\n",
        std::process::id()
    );
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("server-manager.log"))
    {
        let _ = file.write_all(line.as_bytes());
    }
}

pub fn format_local_timestamp() -> String {
    let Some(c) = timing::local_civil(timing::now() as i64) else {
        return "1970-01-01 00:00:00".to_owned();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        c.year, c.month, c.day, c.hour, c.minute, c.second
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(label: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-cli-approval-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn env_handoff_records_audited_pass() {
        let dir = scratch("handoff");
        let mut env = Env::new();
        env.insert("TOFU_RESTART_GATE_PASSED".into(), "1".into());
        env.insert("USER".into(), "alice".into());
        let req = ApprovalRequest {
            data_dir: &dir,
            project: &dir,
            action: ApprovalAction::Restart,
            yes_flag: false,
            source: "tofu-ctl",
            env: &env,
            is_tty: false,
            tty_name: "",
        };
        let decision = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req, None);
        assert!(matches!(
            decision,
            ApprovalDecision::Approved {
                approval_id: Some(_),
                ..
            }
        ));
        let doc = load_document(&approvals_file(&dir)).unwrap();
        let records = doc["records"].as_array().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["decided_by"], json!("environment-override"));
        assert_eq!(records[0]["status"], json!("consumed"));
        assert_eq!(
            records[0]["origin"]["variable"],
            json!("TOFU_RESTART_GATE_PASSED")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tty_confirmation_typed_and_yes_flag_and_decline() {
        let dir = scratch("tty");
        let env = Env::new();
        let mut yes_in = Cursor::new(b"y\n".as_slice());
        let req_restart = ApprovalRequest {
            data_dir: &dir,
            project: &dir,
            action: ApprovalAction::Restart,
            yes_flag: false,
            source: "tofu-ctl",
            env: &env,
            is_tty: true,
            tty_name: "/dev/pts/4",
        };
        let d1 = check_lifecycle_approval_with(&req_restart, Some(&mut yes_in));
        assert!(matches!(d1, ApprovalDecision::Approved { .. }));

        let mut no_in = Cursor::new(b"n\n".as_slice());
        let d2 = check_lifecycle_approval_with(&req_restart, Some(&mut no_in));
        assert_eq!(d2, ApprovalDecision::Declined);

        let req_stop_yes = ApprovalRequest {
            data_dir: &dir,
            project: &dir,
            action: ApprovalAction::Shutdown,
            yes_flag: true,
            source: "tofu-ctl",
            env: &env,
            is_tty: true,
            tty_name: "/dev/pts/4",
        };
        let d3 = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req_stop_yes, None);
        assert!(matches!(d3, ApprovalDecision::Approved { .. }));

        let doc = load_document(&approvals_file(&dir)).unwrap();
        let records = doc["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["origin"]["confirmation"], json!("typed"));
        assert_eq!(records[1]["origin"]["confirmation"], json!("yes-flag"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_interactive_creates_pending_and_consumes_approved_token() {
        let dir = scratch("noninteractive");
        let env = Env::new();
        let req_yes = ApprovalRequest {
            data_dir: &dir,
            project: &dir,
            action: ApprovalAction::Shutdown,
            yes_flag: true,
            source: "tofu-ctl",
            env: &env,
            is_tty: false,
            tty_name: "",
        };
        // Even with --yes, non-interactive cannot bypass the human approval gate.
        let d1 = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req_yes, None);
        let req_id = match d1 {
            ApprovalDecision::PendingRequired { request_id, .. } => request_id,
            other => panic!("expected PendingRequired, got {other:?}"),
        };
        // Second call reuses the same pending record rather than spamming new ones.
        let d2 = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req_yes, None);
        match d2 {
            ApprovalDecision::PendingRequired { request_id, .. } => assert_eq!(request_id, req_id),
            other => panic!("expected reused PendingRequired, got {other:?}"),
        }

        // Simulate human approval in the UI.
        let path = approvals_file(&dir);
        let mut doc = load_document(&path).unwrap();
        let recs = doc["records"].as_array_mut().unwrap();
        assert_eq!(recs.len(), 1);
        recs[0]["status"] = json!("approved");
        recs[0]["decided_at"] = json!(timing::now());
        recs[0]["expires_at"] = json!(timing::now() + 600.0);
        save_document_atomic(&path, &doc).unwrap();

        // Now non-interactive call consumes the approved token once.
        let req_no_yes = ApprovalRequest {
            yes_flag: false,
            ..req_yes
        };
        let d3 = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req_no_yes, None);
        assert_eq!(
            d3,
            ApprovalDecision::Approved {
                approval_id: Some(req_id),
                provenance: "human-ui".into(),
            }
        );

        // Re-running after consumption is blocked again (one-time token).
        let d4 = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req_no_yes, None);
        assert!(matches!(d4, ApprovalDecision::PendingRequired { .. }));
        let _ = fs::remove_dir_all(&dir);
    }
}
