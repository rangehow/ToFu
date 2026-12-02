//! Compact pure-Rust domain ops for small top-level `lib/storage/` modules:
//! startup_control, model_replay_cache, startup_budget, volume_class, worker_process,
//! checkpoint_control, worker_wake, worker_execution, event_composition, native_fastpath_settings.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::codecs::sha256_hex;
use crate::rpc::{RpcError, RpcResult};

// ── startup_control ──────────────────────────────────────────────────────────

const STARTUP_PROGRESS_TYPE: &str = "storage.startup_progress";
const MAX_STARTUP_CONTROL_LINE_CHARS: usize = 4096;

fn phase_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9_.-]{0,95}$").expect("valid phase regex"))
}

fn validate_progress_fields(payload: &Value) -> RpcResult<(String, i64, i64, bool)> {
    let phase = match payload.get("phase") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    if !phase_re().is_match(&phase) {
        return Err(RpcError::value("invalid storage startup progress phase"));
    }
    let Some(completed) = payload.get("completed_bytes").and_then(Value::as_i64) else {
        return Err(RpcError::value("invalid storage startup progress counters"));
    };
    let Some(total) = payload.get("total_bytes").and_then(Value::as_i64) else {
        return Err(RpcError::value("invalid storage startup progress counters"));
    };
    if total < 0 || completed < 0 || completed > total {
        return Err(RpcError::value("invalid storage startup progress range"));
    }
    let Some(heartbeat) = payload.get("heartbeat").and_then(Value::as_bool) else {
        return Err(RpcError::value("invalid storage startup heartbeat flag"));
    };
    Ok((phase, completed, total, heartbeat))
}

pub fn op_startup_control_encode(payload: &Value) -> RpcResult<Value> {
    let (phase, completed, total, heartbeat) = validate_progress_fields(payload)?;
    let protocol = payload.get("protocol").cloned().unwrap_or(Value::Null);
    let encoded = serde_json::to_string(&json!({
        "type": STARTUP_PROGRESS_TYPE,
        "protocol": protocol,
        "phase": phase,
        "completed_bytes": completed,
        "total_bytes": total,
        "heartbeat": heartbeat,
    }))
    .map_err(|e| RpcError::value(e.to_string()))?;
    if encoded.chars().count() > MAX_STARTUP_CONTROL_LINE_CHARS {
        return Err(RpcError::value(
            "storage startup progress envelope is too large",
        ));
    }
    Ok(Value::String(encoded))
}

pub fn op_startup_control_parse(payload: &Value) -> RpcResult<Value> {
    let Some(msg) = payload.get("message").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    if msg.get("type").and_then(Value::as_str) != Some(STARTUP_PROGRESS_TYPE) {
        return Ok(Value::Null);
    }
    let expected_proto = payload.get("protocol").unwrap_or(&Value::Null);
    if msg.get("protocol").unwrap_or(&Value::Null) != expected_proto {
        return Err(RpcError::value(
            "storage startup progress protocol mismatch",
        ));
    }
    let (phase, completed, total, heartbeat) =
        validate_progress_fields(&Value::Object(msg.clone()))?;
    Ok(json!({
        "phase": phase,
        "completed_bytes": completed,
        "total_bytes": total,
        "heartbeat": heartbeat,
    }))
}

// ── model_replay_cache ───────────────────────────────────────────────────────

const CACHE_HEADER_PREFIX: &[u8] = b"{\"sha256\":\"";
const CACHE_HEADER_SUFFIX: &[u8] = b"\",\"payload\":";
const CACHE_PAYLOAD_OFFSET: usize = CACHE_HEADER_PREFIX.len() + 64 + CACHE_HEADER_SUFFIX.len();
const CACHE_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const CACHE_MAX_ENTRIES: usize = 256;
const CACHE_TTL_SECONDS: f64 = 86400.0;

pub fn op_replay_cache_key(payload: &Value) -> RpcResult<Value> {
    let user_id = payload
        .get("user_id")
        .and_then(Value::as_i64)
        .filter(|&v| v >= 1)
        .ok_or_else(|| RpcError::value("model replay cache requires an explicit owner"))?;
    let conv = payload
        .get("conversation_id")
        .cloned()
        .unwrap_or(Value::Null);
    let lane = payload.get("lane_id").cloned().unwrap_or(Value::Null);
    // Python default json.dumps([user_id, conv, lane], ensure_ascii=False) uses ", " separators.
    let s1 = serde_json::to_string(&user_id).unwrap();
    let s2 = serde_json::to_string(&conv).unwrap();
    let s3 = serde_json::to_string(&lane).unwrap();
    let key = format!("[{s1}, {s2}, {s3}]");
    Ok(Value::String(format!(
        "{}.json",
        sha256_hex(key.as_bytes())
    )))
}

pub fn op_replay_cache_read(payload: &Value) -> RpcResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(CACHE_MAX_ENTRY_BYTES as u64) as usize;
    let max_entry = payload
        .get("max_entry_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(CACHE_MAX_ENTRY_BYTES as u64) as usize;
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let path = Path::new(path_str);
    let limit = max_entry.min(max_bytes);
    let Ok(meta) = fs::metadata(path) else {
        return Ok(json!({"hit": false}));
    };
    if meta.len() as usize > limit {
        return Ok(json!({"hit": false}));
    }
    let Ok(raw) = fs::read(path) else {
        return Ok(json!({"hit": false}));
    };
    if raw.len() > max_entry
        || raw.len() <= CACHE_PAYLOAD_OFFSET
        || !raw.starts_with(CACHE_HEADER_PREFIX)
        || !raw.ends_with(b"}")
        || &raw[CACHE_HEADER_PREFIX.len() + 64..CACHE_PAYLOAD_OFFSET] != CACHE_HEADER_SUFFIX
    {
        return Ok(json!({"hit": false}));
    }
    let body = &raw[CACHE_PAYLOAD_OFFSET..raw.len() - 1];
    let expected_hex = sha256_hex(body);
    if expected_hex.as_bytes() != &raw[CACHE_HEADER_PREFIX.len()..CACHE_HEADER_PREFIX.len() + 64] {
        return Ok(json!({"hit": false}));
    }
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(body) else {
        return Ok(json!({"hit": false}));
    };
    if doc.get("owner").and_then(Value::as_i64) != Some(user_id) {
        return Ok(json!({"hit": false}));
    }
    let expires = doc.get("expires").and_then(Value::as_f64).unwrap_or(0.0);
    if expires <= now {
        return Ok(json!({"hit": false}));
    }
    Ok(json!({
        "hit": true,
        "projection": doc.get("projection").cloned().unwrap_or(Value::Null),
    }))
}

pub fn op_replay_cache_encode_and_evict(payload: &Value) -> RpcResult<Value> {
    let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(CACHE_MAX_ENTRY_BYTES as u64) as usize;
    let max_entry = payload
        .get("max_entry_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(CACHE_MAX_ENTRY_BYTES as u64) as usize;
    let max_entries = payload
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(CACHE_MAX_ENTRIES as u64) as usize;
    let ttl = payload
        .get("ttl_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(CACHE_TTL_SECONDS);
    let projection = payload.get("projection").cloned().unwrap_or(Value::Null);
    let root_str = payload.get("root").and_then(Value::as_str).unwrap_or("");
    let target_str = payload.get("target").and_then(Value::as_str).unwrap_or("");

    let cap = max_entry.min(max_bytes);
    if cap <= CACHE_PAYLOAD_OFFSET + 1 {
        return Ok(json!({"ok": false}));
    }
    let body_limit = cap - CACHE_PAYLOAD_OFFSET - 1;
    let body = serde_json::to_vec(&json!({
        "owner": user_id,
        "expires": now + ttl,
        "projection": projection,
    }))
    .map_err(|e| RpcError::value(e.to_string()))?;
    if body.len() > body_limit {
        return Ok(json!({"ok": false}));
    }
    let digest = sha256_hex(&body);
    let mut serialized = Vec::with_capacity(CACHE_PAYLOAD_OFFSET + body.len() + 1);
    serialized.extend_from_slice(CACHE_HEADER_PREFIX);
    serialized.extend_from_slice(digest.as_bytes());
    serialized.extend_from_slice(CACHE_HEADER_SUFFIX);
    serialized.extend_from_slice(&body);
    serialized.push(b'}');

    let root = Path::new(root_str);
    let target = Path::new(target_str);
    let mut entries: Vec<(f64, std::path::PathBuf, usize)> = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p == target || p.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(meta) = p.metadata() {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                if now - mtime >= ttl {
                    let _ = fs::remove_file(&p);
                } else {
                    entries.push((mtime, p, meta.len() as usize));
                }
            }
        }
    }
    let mut total: usize = entries.iter().map(|e| e.2).sum();
    entries.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut idx = 0;
    while idx < entries.len()
        && (total + serialized.len() > max_bytes || (entries.len() - idx) >= max_entries)
    {
        let _ = fs::remove_file(&entries[idx].1);
        total = total.saturating_sub(entries[idx].2);
        idx += 1;
    }

    use base64::Engine as _;
    Ok(json!({
        "ok": true,
        "serialized_b64": base64::engine::general_purpose::STANDARD.encode(&serialized),
    }))
}

// ── startup_budget ───────────────────────────────────────────────────────────

const ORDINARY_TIMEOUT: f64 = 30.0;
const FASTPATH_SEED_TIMEOUT: f64 = 900.0;
const MAX_TIMEOUT: f64 = 3600.0;
const ORDINARY_LIFESPAN_TIMEOUT: f64 = 60.0;
const POST_STORAGE_RESERVE: f64 = 60.0;

pub fn op_startup_budget(payload: &Value) -> RpcResult<Value> {
    let fastpath_mode = payload
        .get("fastpath_mode")
        .and_then(Value::as_str)
        .unwrap_or("off")
        .trim()
        .to_lowercase();
    let fastpath_dir = payload
        .get("fastpath_dir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let raw_ordinary = payload
        .get("startup_timeout_s")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let raw_seed = payload
        .get("fastpath_startup_timeout_s")
        .and_then(Value::as_str)
        .unwrap_or("900.0")
        .trim();

    let seed_timeout = raw_seed
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .unwrap_or(FASTPATH_SEED_TIMEOUT)
        .clamp(ORDINARY_TIMEOUT, MAX_TIMEOUT);

    let storage_timeout =
        if !matches!(fastpath_mode.as_str(), "auto" | "required") && fastpath_dir.is_empty() {
            if raw_ordinary.is_empty() {
                ORDINARY_TIMEOUT
            } else {
                raw_ordinary
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(ORDINARY_TIMEOUT)
                    .clamp(ORDINARY_TIMEOUT, MAX_TIMEOUT)
            }
        } else {
            seed_timeout
        };

    let auto_may_seed = payload
        .get("auto_may_seed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let backup_timeout = payload
        .get("backup_timeout_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let total_storage = if auto_may_seed {
        storage_timeout + seed_timeout
    } else {
        storage_timeout
    };
    let lifespan =
        ORDINARY_LIFESPAN_TIMEOUT.max(total_storage.max(backup_timeout) + POST_STORAGE_RESERVE);

    Ok(json!({
        "storage_timeout": storage_timeout,
        "fastpath_seed_timeout": seed_timeout,
        "lifespan_timeout": lifespan,
    }))
}

// ── volume_class ─────────────────────────────────────────────────────────────

const VOL_NETWORK_EXACT: &[&str] = &[
    "nfs",
    "nfs4",
    "cifs",
    "smbfs",
    "smb3",
    "ceph",
    "glusterfs",
    "9p",
    "sshfs",
];

pub fn op_classify_mounts(payload: &Value) -> RpcResult<Value> {
    let mounts_text = payload
        .get("mounts_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let canonical = payload
        .get("canonical_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let canon_path = Path::new(canonical);
    let mut best: Option<(usize, &str)> = None;
    for line in mounts_text.lines() {
        let mut iter = line.split_whitespace();
        let Some(_dev) = iter.next() else { continue };
        let Some(target) = iter.next() else { continue };
        let Some(fstype) = iter.next() else { continue };
        if canon_path.starts_with(Path::new(target))
            && best.is_none_or(|(blen, _)| target.len() > blen)
        {
            best = Some((target.len(), fstype));
        }
    }
    let result = match best {
        None => "unknown",
        Some((_, fstype)) => {
            if fstype.starts_with("fuse") || VOL_NETWORK_EXACT.contains(&fstype) {
                "network"
            } else {
                "local"
            }
        }
    };
    Ok(Value::String(result.into()))
}

// ── worker_process ───────────────────────────────────────────────────────────

pub fn op_parse_worker_process(payload: &Value) -> RpcResult<Value> {
    let prefix = payload
        .get("prefix")
        .and_then(Value::as_str)
        .unwrap_or("proc:");
    let Some(worker_id) = payload.get("worker_id").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    if worker_id.len() > 256 {
        return Ok(Value::Null);
    }
    let Some(rest) = worker_id.strip_prefix(prefix) else {
        return Ok(Value::Null);
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 5 {
        return Ok(Value::Null);
    }
    let (boot, ns, pid_s, started, inst) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
    let boot_ok = boot.len() == 36
        && boot.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        });
    let pos_int =
        |s: &str| !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit());
    let inst_ok = inst.len() == 32 && inst.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !boot_ok || !pos_int(ns) || !pos_int(pid_s) || !pos_int(started) || !inst_ok {
        return Ok(Value::Null);
    }
    let Ok(pid) = pid_s.parse::<u64>() else {
        return Ok(Value::Null);
    };
    let Ok(ns_u) = ns.parse::<u128>() else {
        return Ok(Value::Null);
    };
    let Ok(st_u) = started.parse::<u128>() else {
        return Ok(Value::Null);
    };
    if pid > i32::MAX as u64 || ns_u > u64::MAX as u128 || st_u > u64::MAX as u128 {
        return Ok(Value::Null);
    }
    Ok(json!({
        "boot": boot,
        "pid_namespace": ns,
        "pid": pid as i64,
        "started": started,
    }))
}

// ── checkpoint_control ───────────────────────────────────────────────────────

pub fn op_checkpoint_validate_capabilities(payload: &Value) -> RpcResult<Value> {
    let result = payload.get("result").unwrap_or(&Value::Null);
    let transport_format = payload
        .get("transport_format")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(obj) = result.as_object() else {
        return Err(RpcError::storage(
            "database_protocol_error",
            "invalid checkpoint capability response",
        ));
    };
    let keys_ok = obj.len() == 4
        && obj.contains_key("format")
        && obj.contains_key("available")
        && obj.contains_key("runtime_id")
        && obj.contains_key("maximum_response_bytes");
    let fmt_ok = obj.get("format").and_then(Value::as_str) == Some(transport_format);
    let avail = obj.get("available").and_then(Value::as_bool);
    let max_resp = obj.get("maximum_response_bytes").and_then(Value::as_i64);
    let rid = obj.get("runtime_id").and_then(Value::as_str);
    if !keys_ok || !fmt_ok || avail.is_none() || !max_resp.is_some_and(|v| v > 0) || rid.is_none() {
        return Err(RpcError::storage(
            "database_protocol_error",
            "invalid checkpoint capability response",
        ));
    }
    let rid_s = rid.unwrap();
    let parsed = Uuid::parse_str(rid_s).map_err(|_| {
        RpcError::storage(
            "database_protocol_error",
            "invalid checkpoint runtime identity",
        )
    })?;
    if parsed.to_string() != rid_s {
        return Err(RpcError::storage(
            "database_protocol_error",
            "invalid checkpoint runtime identity",
        ));
    }
    Ok(json!({
        "runtime_id": rid_s,
        "maximum_response_bytes": max_resp.unwrap(),
        "available": avail.unwrap(),
    }))
}

pub fn op_checkpoint_validate_control(payload: &Value) -> RpcResult<Value> {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("admission");
    if stage == "admission" {
        let op = payload.get("operation").and_then(Value::as_str);
        let ops = payload
            .get("operations")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let op_ok = op.is_some_and(|o| ops.iter().any(|v| v.as_str() == Some(o)));
        let pay_ok = payload.get("payload").is_some_and(Value::is_object);
        let resp_bytes = payload.get("response_bytes").and_then(Value::as_i64);
        let deadline = payload.get("deadline_unix_ms").and_then(Value::as_u64);
        if !op_ok
            || !pay_ok
            || !resp_bytes.is_some_and(|v| v > 0)
            || !deadline.is_some_and(|v| v > 0)
        {
            return Err(RpcError::storage(
                "database_protocol_error",
                "invalid checkpoint control admission",
            ));
        }
        Ok(json!({"ok": true}))
    } else {
        let result = payload.get("result").unwrap_or(&Value::Null);
        let fmt = payload.get("format").and_then(Value::as_str).unwrap_or("");
        let ok = result.as_object().is_some_and(|obj| {
            obj.get("format").and_then(Value::as_str) == Some(fmt)
                && obj.get("accepted").is_some_and(Value::is_boolean)
        });
        if !ok {
            return Err(RpcError::storage(
                "database_protocol_error",
                "invalid checkpoint control response",
            ));
        }
        Ok(json!({"ok": true}))
    }
}

// ── worker_wake ──────────────────────────────────────────────────────────────

pub fn op_worker_wake_validate(payload: &Value) -> RpcResult<Value> {
    let response = payload.get("response").unwrap_or(&Value::Null);
    let fmt = payload.get("format").and_then(Value::as_str).unwrap_or("");
    let bad = || RpcError::storage("database_protocol_error", "Invalid worker watch response");
    let Some(obj) = response.as_object() else {
        return Err(bad());
    };
    if obj.len() != 3
        || !obj.contains_key("format")
        || !obj.contains_key("cursor")
        || !obj.contains_key("cancelTasks")
        || obj.get("format").and_then(Value::as_str) != Some(fmt)
    {
        return Err(bad());
    }
    let Some(cursor) = obj.get("cursor").and_then(Value::as_object) else {
        return Err(bad());
    };
    if cursor.len() != 3
        || !cursor.contains_key("epoch")
        || !cursor.contains_key("queue")
        || !cursor.contains_key("cancel")
        || !cursor["epoch"].is_string()
        || cursor["queue"].as_u64().is_none()
        || cursor["cancel"].as_u64().is_none()
    {
        return Err(bad());
    }
    let ct = &obj["cancelTasks"];
    if !ct.is_null() {
        let Some(arr) = ct.as_array() else {
            return Err(bad());
        };
        if arr
            .iter()
            .any(|v| !v.as_str().is_some_and(|s| !s.is_empty()))
        {
            return Err(bad());
        }
    }
    Ok(json!({"ok": true}))
}

// ── worker_execution ─────────────────────────────────────────────────────────

pub fn op_worker_execution_witness(payload: &Value) -> RpcResult<Value> {
    let claim = payload.get("claim").unwrap_or(&Value::Null);
    let process = payload.get("process").unwrap_or(&Value::Null);
    let fmt = payload.get("format").and_then(Value::as_str).unwrap_or("");
    let req_fields: Vec<&str> = payload
        .get("process_fields")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let Some(cobj) = claim.as_object() else {
        return Err(RpcError::storage(
            "database_protocol_error",
            "Worker entry requires its exact claim",
        ));
    };
    let wid = cobj.get("worker_id").and_then(Value::as_str);
    let ftok = cobj.get("fencing_token").and_then(Value::as_i64);
    if cobj.len() != 2
        || !wid.is_some_and(|s| !s.is_empty() && s.chars().count() <= 256)
        || !ftok.is_some_and(|v| v > 0)
    {
        return Err(RpcError::storage(
            "database_protocol_error",
            "Worker entry requires its exact claim",
        ));
    }

    if !process.is_null() {
        let Some(pobj) = process.as_object() else {
            return Err(RpcError::storage(
                "database_protocol_error",
                "Invalid worker process identity",
            ));
        };
        if pobj.len() != req_fields.len() || !req_fields.iter().all(|f| pobj.contains_key(*f)) {
            return Err(RpcError::storage(
                "database_protocol_error",
                "Invalid worker process identity",
            ));
        }
        if !pobj
            .get("pid")
            .and_then(Value::as_i64)
            .is_some_and(|v| v >= 1)
        {
            return Err(RpcError::storage(
                "database_protocol_error",
                "Invalid worker process identity",
            ));
        }
        for &f in &req_fields {
            if f == "pid" {
                continue;
            }
            let Some(s) = pobj.get(f).and_then(Value::as_str) else {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "Invalid worker process identity",
                ));
            };
            if s.is_empty() {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "Invalid worker process identity",
                ));
            }
            if matches!(f, "started" | "pid_namespace") && !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(RpcError::storage(
                    "database_protocol_error",
                    "Invalid worker process identity",
                ));
            }
        }
    }

    Ok(json!({
        "format": fmt,
        "claim": claim,
        "process": process,
    }))
}

// ── event_composition ────────────────────────────────────────────────────────

pub fn op_event_composition_budget(payload: &Value) -> RpcResult<Value> {
    let val = payload.get("value").unwrap_or(&Value::Null);
    let contract = payload
        .get("contract")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(obj) = val.as_object() else {
        return Ok(Value::Null);
    };
    if obj.get("contract").and_then(Value::as_str) != Some(contract) {
        return Ok(Value::Null);
    }
    let fields = [
        "maximumCarriedPayloadBytes",
        "transactionHeadroomBytes",
        "streamSegmentHeaderBytes",
        "streamEventHeaderBytes",
        "eventEnvelopeBytes",
        "metadataBaseBytes",
        "metadataTaskIdCopies",
        "metadataTypeCopies",
    ];
    let mut nums = [0i64; 8];
    for (i, f) in fields.iter().enumerate() {
        let Some(v) = obj.get(*f).and_then(Value::as_i64) else {
            return Ok(Value::Null);
        };
        if v < 0 {
            return Ok(Value::Null);
        }
        nums[i] = v;
    }
    if nums[0] <= nums[1] || nums[2] == 0 || nums[3] == 0 || nums[5] == 0 {
        return Ok(Value::Null);
    }
    Ok(json!(nums))
}

// ── native_fastpath_settings ─────────────────────────────────────────────────

pub fn op_fastpath_retained_front(payload: &Value) -> RpcResult<Value> {
    let auth_str = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    let auth = Path::new(auth_str);
    for name in ["FASTPATH", "FASTPATH_PENDING"] {
        let marker = auth.join(name);
        if fs::symlink_metadata(&marker).is_ok() {
            // O_NOFOLLOW | O_NONBLOCK prevents symlink/FIFO races.
            let opened = OpenOptions::new()
                .read(true)
                .custom_flags(0x20000 | 0x800) // O_NOFOLLOW (0o400000) | O_NONBLOCK (0o4000) on Linux
                .open(&marker);
            let Ok(mut f) = opened else {
                return Ok(Value::String(String::new()));
            };
            let Ok(meta) = f.metadata() else {
                return Ok(Value::String(String::new()));
            };
            if !meta.file_type().is_file() || meta.file_type().is_fifo() {
                return Ok(Value::String(String::new()));
            }
            let mut buf = vec![0u8; 16385];
            let Ok(n) = f.read(&mut buf) else {
                return Ok(Value::String(String::new()));
            };
            if n > 16384 {
                return Ok(Value::String(String::new()));
            }
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&buf[..n]) {
                let front = obj
                    .get("local_authority")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return Ok(Value::String(front.to_owned()));
            }
            return Ok(Value::String(String::new()));
        }
    }
    Ok(Value::String(String::new()))
}

pub fn op_fastpath_validate_launch_constraints(payload: &Value) -> RpcResult<Value> {
    let transport = payload
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .trim()
        .to_lowercase();
    if transport == "embedded" {
        return Err(RpcError::new(
            "BadRequest",
            "Native fastpath requires daemon transport; explicit embedded mode cannot enable it",
        ));
    }
    let durability = payload
        .get("durability")
        .and_then(Value::as_str)
        .unwrap_or("strict")
        .trim()
        .to_lowercase();
    let wal_flush = payload
        .get("wal_flush_interval_ms")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if (!durability.is_empty() && durability != "strict") || !wal_flush.is_empty() {
        return Err(RpcError::new(
            "BadRequest",
            "Native fastpath requires Strict WAL durability without a flush interval",
        ));
    }
    let interval = payload
        .get("sync_interval_ms")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !interval.is_empty() {
        let min_ms = payload
            .get("min_sync_ms")
            .and_then(Value::as_i64)
            .unwrap_or(100);
        let max_ms = payload
            .get("max_sync_ms")
            .and_then(Value::as_i64)
            .unwrap_or(3_600_000);
        let cadence = interval
            .parse::<i64>()
            .map_err(|_| RpcError::value("TOFU_DB_FASTPATH_SYNC_INTERVAL_MS must be an integer"))?;
        if cadence < min_ms || cadence > max_ms {
            return Err(RpcError::value(
                "TOFU_DB_FASTPATH_SYNC_INTERVAL_MS is outside native contract bounds",
            ));
        }
    }
    Ok(json!({"ok": true}))
}
