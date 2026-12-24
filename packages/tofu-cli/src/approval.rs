//! Native Rust human-approval gate for live lifecycle actions (`stop`, `restart`).
//!
//! Shares the exact on-disk JSON store (`<data_dir>/lifecycle_approvals.json`
//! under `<path>.lock`) with `packages/tofu-front-rs/host/src/routes/router.rs` so UI approvals,
//! interactive-terminal confirmations, and `TOFU_LIFECYCLE_GATE_PASSED` /
//! `TOFU_RESTART_GATE_PASSED` handoffs interoperate seamlessly.

#[cfg(unix)]
use rustix::fs::{flock, open, FlockOperation, Mode, OFlags};
use serde_json::{json, Map, Value};
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::fs::{self, File};
#[cfg(unix)]
use std::io::Read;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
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
    _file: File,
}

impl FileLock {
    fn acquire_exclusive(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let lock_path = lock_file_for(path);
        #[cfg(unix)]
        {
            let fd = open(
                &lock_path,
                OFlags::CREATE
                    | OFlags::RDWR
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(|err| {
                if err == rustix::io::Errno::LOOP {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing to follow symlink {}", lock_path.display()),
                    )
                } else {
                    io::Error::from(err)
                }
            })?;
            let file = File::from(fd);
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to lock non-regular file {}", lock_path.display()),
                ));
            }
            loop {
                match flock(&file, FlockOperation::LockExclusive) {
                    Ok(()) => return Ok(Self { _file: file }),
                    Err(err) if err == rustix::io::Errno::INTR => continue,
                    Err(err) => return Err(io::Error::from(err)),
                }
            }
        }
        #[cfg(not(unix))]
        {
            if let Ok(meta) = fs::symlink_metadata(&lock_path) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing to lock non-regular file {}", lock_path.display()),
                    ));
                }
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to lock non-regular file {}", lock_path.display()),
                ));
            }
            #[cfg(windows)]
            tofu_manager::win32::lock_file(&file, true, false)?;
            Ok(Self { _file: file })
        }
    }
}

fn load_document(path: &Path) -> Result<Map<String, Value>, String> {
    let file = match crate::companion::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut obj = Map::new();
            obj.insert("records".into(), Value::Array(Vec::new()));
            return Ok(obj);
        }
        Err(err) => return Err(format!("cannot read lifecycle approval store: {err}")),
    };
    let bytes = crate::companion::read_open_file_bounded(file, MAX_FRAME_BODY_BYTES)
        .map_err(|err| format!("cannot read lifecycle approval store: {err}"))?;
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

fn save_document_atomic(path: &Path, doc: &Map<String, Value>) -> Result<(), String> {
    let mut encoded = python_pretty(&Value::Object(doc.clone()));
    encoded.push('\n');
    tofu_core_utils::json_store::write_private_bytes_atomic(path, encoded.as_bytes())
        .map_err(|err| err.to_string())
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
    let _lock = FileLock::acquire_exclusive(&path)
        .map_err(|err| format!("cannot lock lifecycle approval store: {err}"))?;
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
    let _lock = match FileLock::acquire_exclusive(&path) {
        Ok(lock) => lock,
        Err(err) => {
            return ApprovalDecision::StoreError(format!(
                "cannot lock lifecycle approval store: {err}"
            ));
        }
    };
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
    reader: Option<&mut R>,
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
            let read_ok = if let Some(r) = reader {
                crate::http_client::read_line_bounded(
                    r,
                    &mut line,
                    crate::bounded_exec::OUTPUT_LIMIT,
                )
                .is_ok()
            } else {
                let mut stdin = io::stdin().lock();
                crate::http_client::read_line_bounded(
                    &mut stdin,
                    &mut line,
                    crate::bounded_exec::OUTPUT_LIMIT,
                )
                .is_ok()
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

fn open_append_regular_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        let fd = open(
            path,
            OFlags::CREATE
                | OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to append to non-regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to append to non-regular file",
                ));
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to append to non-regular file",
            ));
        }
        Ok(file)
    }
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
    let words = if ok && stage == "accepted" {
        "restart accepted".to_owned()
    } else if ok {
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
    if let Ok(mut file) = open_append_regular_nofollow(&log_dir.join("server-manager.log")) {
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
    #[cfg(unix)]
    use std::fs::OpenOptions;
    use std::io::Cursor;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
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

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
    }

    #[cfg(unix)]
    #[test]
    fn w30_approval_lockfile_rejects_symlink_and_fifo() {
        let dir = scratch("lock-reject");
        let path = approvals_file(&dir);
        let lock = lock_file_for(&path);
        let env = Env::new();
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

        // Dangling symlink at lock path must not be created or accepted.
        let dangling = dir.join("should-not-exist");
        std::os::unix::fs::symlink(&dangling, &lock).unwrap();
        let decision = check_lifecycle_approval_with::<Cursor<&[u8]>>(&req, None);
        assert!(
            matches!(decision, ApprovalDecision::StoreError(_)),
            "expected StoreError on symlink lockfile, got {decision:?}"
        );
        assert!(!dangling.exists(), "lockfile symlink target was created");
        assert!(FileLock::acquire_exclusive(&path).is_err());
        assert!(record_operator_pass(&dir, ApprovalAction::Restart, "test", json!({})).is_err());
        fs::remove_file(&lock).unwrap();

        // FIFO at lock path must be rejected without locking or blocking.
        make_fifo(&lock);
        let dir_clone = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let env = Env::new();
            let req = ApprovalRequest {
                data_dir: &dir_clone,
                project: &dir_clone,
                action: ApprovalAction::Restart,
                yes_flag: false,
                source: "tofu-ctl",
                env: &env,
                is_tty: false,
                tty_name: "",
            };
            let _ = tx.send(check_lifecycle_approval_with::<Cursor<&[u8]>>(&req, None));
        });
        let decision = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("lock acquisition blocked on FIFO");
        handle.join().unwrap();
        assert!(
            matches!(decision, ApprovalDecision::StoreError(_)),
            "expected StoreError on FIFO lockfile, got {decision:?}"
        );
        assert!(FileLock::acquire_exclusive(&path).is_err());
        fs::remove_file(&lock).unwrap();
        let _held = FileLock::acquire_exclusive(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn w30_load_document_rejects_symlink_fifo_and_oversized() {
        let dir = scratch("load-reject");
        let real = dir.join("real.json");
        fs::write(&real, br#"{"records":[]}"#).unwrap();

        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let sym_err = load_document(&link).unwrap_err();
        assert!(sym_err.contains("symlink"), "{sym_err}");

        let fifo = dir.join("store.fifo");
        make_fifo(&fifo);
        let fifo_clone = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(load_document(&fifo_clone));
        });
        let fifo_res = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("load_document blocked on FIFO");
            }
        };
        handle.join().unwrap();
        let fifo_err = fifo_res.unwrap_err();
        assert!(fifo_err.contains("non-regular"), "{fifo_err}");

        let huge = dir.join("huge.json");
        let f = File::create(&huge).unwrap();
        f.set_len(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES as u64 + 1)
            .unwrap();
        drop(f);
        let huge_err = load_document(&huge).unwrap_err();
        assert!(huge_err.contains("exceeds"), "{huge_err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn w30_save_document_atomic_ignores_predictable_tmp_symlink() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("save-tmp-symlink");
        let path = approvals_file(&dir);
        let victim = dir.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        let predictable_tmp = dir.join(format!(
            ".lifecycle_approvals.json.{}.tmp",
            std::process::id()
        ));
        std::os::unix::fs::symlink(&victim, &predictable_tmp).unwrap();

        let mut doc = Map::new();
        doc.insert("records".into(), Value::Array(Vec::new()));
        save_document_atomic(&path, &doc).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let target_link = dir.join("linked_approvals.json");
        std::os::unix::fs::symlink(&victim, &target_link).unwrap();
        assert!(save_document_atomic(&target_link, &doc).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w30_tty_prompt_rejects_line_exceeding_output_limit() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        struct RepeatBufReader {
            prefix: &'static [u8],
            fill_len: usize,
            suffix: &'static [u8],
            pos: usize,
            consumed: Arc<AtomicUsize>,
            chunk: [u8; 4096],
        }

        impl std::io::Read for RepeatBufReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let avail = self.fill_buf()?;
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                self.consume(n);
                Ok(n)
            }
        }

        impl BufRead for RepeatBufReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.pos < self.prefix.len() {
                    return Ok(&self.prefix[self.pos..]);
                }
                let fill_pos = self.pos - self.prefix.len();
                if fill_pos < self.fill_len {
                    let rem = (self.fill_len - fill_pos).min(self.chunk.len());
                    return Ok(&self.chunk[..rem]);
                }
                let suf_pos = fill_pos - self.fill_len;
                if suf_pos < self.suffix.len() {
                    return Ok(&self.suffix[suf_pos..]);
                }
                Ok(&[])
            }

            fn consume(&mut self, amt: usize) {
                self.pos += amt;
                self.consumed.fetch_add(amt, Ordering::Relaxed);
            }
        }

        let dir = scratch("tty-oversize");
        let env = Env::new();
        let consumed = Arc::new(AtomicUsize::new(0));
        let mut reader = RepeatBufReader {
            prefix: b"y",
            fill_len: crate::bounded_exec::OUTPUT_LIMIT + 16_384,
            suffix: b"\n",
            pos: 0,
            consumed: Arc::clone(&consumed),
            chunk: [b' '; 4096],
        };
        let req = ApprovalRequest {
            data_dir: &dir,
            project: &dir,
            action: ApprovalAction::Restart,
            yes_flag: false,
            source: "tofu-ctl",
            env: &env,
            is_tty: true,
            tty_name: "/dev/pts/4",
        };
        let decision = check_lifecycle_approval_with(&req, Some(&mut reader));
        assert_eq!(decision, ApprovalDecision::Declined);
        assert!(
            consumed.load(Ordering::Relaxed) <= crate::bounded_exec::OUTPUT_LIMIT + 1,
            "consumed {} bytes past OUTPUT_LIMIT",
            consumed.load(Ordering::Relaxed)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_audit_distinguishes_admission_from_readiness() {
        let dir = scratch("restart-audit-stage");
        append_restart_outcome_log(&dir, "tofu-ctl", true, "accepted", "");
        append_restart_outcome_log(&dir, "tofu-ctl", true, "ready", "");
        let log = fs::read_to_string(dir.join("logs/server-manager.log")).unwrap();
        let entries: Vec<_> = log.lines().collect();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].contains("restart accepted"), "{log}");
        assert!(entries[1].contains("restart succeeded"), "{log}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn w30_append_restart_outcome_log_rejects_symlink_and_fifo() {
        let dir = scratch("log-reject");
        let logs = dir.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let log_path = logs.join("server-manager.log");

        let victim = dir.join("victim.log");
        fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, &log_path).unwrap();
        append_restart_outcome_log(&dir, "tofu-ctl", true, "ready", "");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        fs::remove_file(&log_path).unwrap();

        // FIFO without reader must not block.
        make_fifo(&log_path);
        let dir_clone = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            append_restart_outcome_log(&dir_clone, "tofu-ctl", true, "ready", "");
            let _ = tx.send(());
        });
        if rx.recv_timeout(std::time::Duration::from_secs(2)).is_err() {
            let _unblock = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&log_path);
            let _ = handle.join();
            panic!("append_restart_outcome_log blocked on FIFO");
        }
        handle.join().unwrap();

        // FIFO with an active reader must still receive zero bytes.
        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&log_path)
            .unwrap();
        append_restart_outcome_log(&dir, "tofu-ctl", false, "stage", "reason");
        let mut buf = [0u8; 64];
        match reader.read(&mut buf) {
            Ok(0) => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            other => panic!("expected no bytes written to FIFO, got {other:?}"),
        }
        drop(reader);
        fs::remove_file(&log_path).unwrap();
        append_restart_outcome_log(&dir, "tofu-ctl", true, "ready", "");
        assert!(fs::read_to_string(&log_path)
            .unwrap()
            .contains("restart succeeded"));
        let _ = fs::remove_dir_all(&dir);
    }
}
