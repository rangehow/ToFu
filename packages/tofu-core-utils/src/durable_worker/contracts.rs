//! Pure validation and normalization contracts for `durable_worker`.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

const RUNTIME_CONTRACT: &str = "tofu.durable-worker-runtime/v1";
const RUNTIME_TIMING_KEYS: &[&str] = &[
    "workerLeaseMilliseconds",
    "heartbeatIntervalMilliseconds",
    "failureBackoffMilliseconds",
    "actionWaitMilliseconds",
    "horizonReanchorMilliseconds",
];

const SAFETY_FIELDS: &[&str] = &[
    "durable_event_replay",
    "terminal_accounting_settlement",
    "cooperative_cancellation",
    "externally_visible_side_effect_fencing",
];

const ACTIVITY_FIELDS: &[&str] = &[
    "taskId",
    "userId",
    "taskKind",
    "conversationId",
    "status",
    "createdAtMs",
];

const WORKER_PROCESS_OWNER_PREFIX: &str = "tofu.worker-process/v1:";

/// Match Python's `str(value or '')` semantics for JSON values.
pub(crate) fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(m)) if m.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Strict Python `type(x) is int`: rejects booleans, floats (e.g. `1.0`), strings, and null.
pub(crate) fn strict_i64(value: &Value) -> Option<i64> {
    value.as_i64()
}

/// Strict Python `type(x) is int and x >= 0`.
pub(crate) fn strict_nonneg_i64(value: &Value) -> Option<i64> {
    strict_i64(value).filter(|&n| n >= 0)
}

/// Match Python's `int(value)` coercion for JSON values.
pub(crate) fn py_int(value: Option<&Value>) -> Result<i64, ()> {
    match value {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    let trunc = f.trunc();
                    if ((i64::MIN as f64)..-(i64::MIN as f64)).contains(&trunc) {
                        Ok(trunc as i64)
                    } else {
                        Err(())
                    }
                } else {
                    Err(())
                }
            } else {
                Err(())
            }
        }
        Some(Value::Bool(b)) => Ok(if *b { 1 } else { 0 }),
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| ()),
        _ => Err(()),
    }
}

/// Match Python's `int(value or 0)` coercion for JSON values.
pub(crate) fn py_int_or_zero(value: Option<&Value>) -> Result<i64, ()> {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(0),
        Some(Value::String(s)) if s.is_empty() => Ok(0),
        Some(Value::Array(a)) if a.is_empty() => Ok(0),
        Some(Value::Object(m)) if m.is_empty() => Ok(0),
        Some(Value::Number(n))
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0) =>
        {
            Ok(0)
        }
        other => py_int(other),
    }
}

/// Match `lib.identity.require_user_id` for JSON values.
pub(crate) fn require_user_id_val(value: Option<&Value>, context: &str) -> CoreUtilsResult<i64> {
    let uid = match value {
        Some(Value::Number(n)) => n.as_i64().ok_or_else(|| {
            CoreUtilsError::value_error(format!("{context} requires a numeric user_id"))
        })?,
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| {
            CoreUtilsError::value_error(format!("{context} requires a numeric user_id"))
        })?,
        _ => {
            return Err(CoreUtilsError::value_error(format!(
                "{context} requires a numeric user_id"
            )));
        }
    };
    if uid <= 0 {
        return Err(CoreUtilsError::value_error(format!(
            "{context} requires a positive user_id"
        )));
    }
    Ok(uid)
}

fn is_lower_hex(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f')
}

fn is_lower_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !is_lower_hex(b) {
            return false;
        }
    }
    true
}

fn is_pos_decimal(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && matches!(bytes[0], b'1'..=b'9')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

/// Match `lib.storage.worker_process.parse_worker_process(worker_id) is not None`.
pub(crate) fn is_process_bound_worker_id(worker_id: &str) -> bool {
    if worker_id.len() > 256 {
        return false;
    }
    let Some(rest) = worker_id.strip_prefix(WORKER_PROCESS_OWNER_PREFIX) else {
        return false;
    };
    let mut parts = rest.split(':');
    let (Some(boot), Some(namespace), Some(pid), Some(started), Some(instance), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    if !is_lower_uuid(boot)
        || !is_pos_decimal(namespace)
        || !is_pos_decimal(pid)
        || !is_pos_decimal(started)
        || instance.len() != 32
        || !instance.bytes().all(is_lower_hex)
    {
        return false;
    }
    pid.parse::<i32>().is_ok() && namespace.parse::<u64>().is_ok() && started.parse::<u64>().is_ok()
}

pub fn validate_runtime_policy_value(value: &Value) -> CoreUtilsResult<Value> {
    let obj = value
        .as_object()
        .ok_or_else(|| CoreUtilsError::value_error("Unknown automation runtime contract"))?;
    if obj.get("contract").and_then(Value::as_str) != Some(RUNTIME_CONTRACT) {
        return Err(CoreUtilsError::value_error(
            "Unknown automation runtime contract",
        ));
    }
    for &key in RUNTIME_TIMING_KEYS {
        let valid = obj.get(key).and_then(strict_i64).is_some_and(|n| n > 0);
        if !valid {
            return Err(CoreUtilsError::value_error(format!(
                "Durable worker runtime timing must be a positive integer: {key}"
            )));
        }
    }
    let heartbeat = obj["heartbeatIntervalMilliseconds"].as_i64().unwrap_or(0);
    let lease = obj["workerLeaseMilliseconds"].as_i64().unwrap_or(0);
    if heartbeat >= lease {
        return Err(CoreUtilsError::value_error(
            "Durable worker heartbeat must precede lease expiry",
        ));
    }
    let operations = obj
        .get("claimWakeOperations")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CoreUtilsError::value_error("Durable worker claim wake operations must be unique names")
        })?;
    if operations.is_empty() {
        return Err(CoreUtilsError::value_error(
            "Durable worker claim wake operations must be unique names",
        ));
    }
    let mut seen = HashSet::with_capacity(operations.len());
    for item in operations {
        let Some(name) = item.as_str() else {
            return Err(CoreUtilsError::value_error(
                "Durable worker claim wake operations must be unique names",
            ));
        };
        if name.is_empty() || !seen.insert(name) {
            return Err(CoreUtilsError::value_error(
                "Durable worker claim wake operations must be unique names",
            ));
        }
    }
    Ok(value.clone())
}

pub fn op_load_runtime_policy(payload: &Value) -> CoreUtilsResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CoreUtilsError::value_error("runtime policy path is required"))?;
    let text = fs::read_to_string(path).map_err(|err| match err.kind() {
        ErrorKind::NotFound => CoreUtilsError::file_not_found(format!("{err}: {path}")),
        _ => CoreUtilsError::os_error(format!("{err}: {path}")),
    })?;
    let parsed: Value = serde_json::from_str(&text).map_err(|err| {
        CoreUtilsError::value_error(format!("invalid runtime policy JSON: {err}"))
    })?;
    validate_runtime_policy_value(&parsed)
}

pub fn op_validate_runtime_policy(payload: &Value) -> CoreUtilsResult<Value> {
    let policy = payload.get("policy").unwrap_or(&Value::Null);
    validate_runtime_policy_value(policy)
}

pub fn op_validate_activity_rows(payload: &Value) -> CoreUtilsResult<Value> {
    let invalid = || {
        CoreUtilsError::new(
            "DurableWorkerStorageProtocolError",
            "Invalid active conversation worker projection",
        )
        .with_code("database_protocol_error")
    };
    let owner = match payload.get("owner") {
        None | Some(Value::Null) => None,
        Some(v) => Some(strict_i64(v).ok_or_else(invalid)?),
    };
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;

    for row in rows {
        let obj = row.as_object().ok_or_else(invalid)?;
        if obj.len() != ACTIVITY_FIELDS.len()
            || !ACTIVITY_FIELDS.iter().all(|k| obj.contains_key(*k))
        {
            return Err(invalid());
        }
        let task_id = obj.get("taskId").and_then(Value::as_str).unwrap_or("");
        if task_id.is_empty() {
            return Err(invalid());
        }
        let row_uid = obj.get("userId").and_then(strict_i64).unwrap_or(0);
        if row_uid <= 0 || owner.is_some_and(|expected| row_uid != expected) {
            return Err(invalid());
        }
        if obj.get("taskKind").and_then(Value::as_str) != Some(kind) {
            return Err(invalid());
        }
        if obj.get("conversationId").and_then(Value::as_str).is_none() {
            return Err(invalid());
        }
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "queued" | "running" | "suspended") {
            return Err(invalid());
        }
        if obj.get("createdAtMs").and_then(strict_nonneg_i64).is_none() {
            return Err(invalid());
        }
    }
    Ok(Value::Array(rows.clone()))
}

pub(crate) fn eval_safety_blockers(obj: &Map<String, Value>) -> CoreUtilsResult<Vec<&'static str>> {
    let mut missing = Vec::new();
    for &field in SAFETY_FIELDS {
        let Some(flag) = obj.get(field).and_then(Value::as_bool) else {
            return Err(CoreUtilsError::type_error(format!(
                "worker safety {field} must be boolean"
            )));
        };
        if !flag {
            missing.push(field);
        }
    }
    Ok(missing)
}

pub fn op_validate_kind_safety(payload: &Value) -> CoreUtilsResult<Value> {
    let obj = payload.as_object().ok_or_else(|| {
        CoreUtilsError::type_error("worker safety durable_event_replay must be boolean")
    })?;
    let blockers = eval_safety_blockers(obj)?;
    Ok(json!({
        "blockers": blockers,
        "production_ready": blockers.is_empty(),
    }))
}

pub fn op_kind_safety_blockers(payload: &Value) -> CoreUtilsResult<Value> {
    op_validate_kind_safety(payload)
}

pub fn op_validate_job_outcome(payload: &Value) -> CoreUtilsResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "succeeded" | "failed" | "cancelled") {
        return Err(CoreUtilsError::value_error(
            "invalid worker terminal status",
        ));
    }
    match payload.get("result_ref") {
        Some(Value::String(s)) => {
            if s.chars().count() > 1024 {
                return Err(CoreUtilsError::value_error(
                    "worker result_ref exceeds 1024 characters",
                ));
            }
        }
        _ => {
            return Err(CoreUtilsError::type_error(
                "worker result_ref must be a string",
            ));
        }
    }
    if payload.get("error_is_mapping").and_then(Value::as_bool) != Some(true) {
        return Err(CoreUtilsError::type_error(
            "worker outcome error must be a mapping",
        ));
    }
    let cursor = payload.get("replay_cursor").and_then(strict_nonneg_i64);
    if cursor.is_none() {
        return Err(CoreUtilsError::value_error(
            "worker replay_cursor must be non-negative",
        ));
    }
    Ok(json!({"ok": true}))
}

pub fn op_validate_job_suspension(payload: &Value) -> CoreUtilsResult<Value> {
    for name in [
        "available_at_ms",
        "replay_cursor",
        "acknowledged_cancel_sequence",
    ] {
        if payload.get(name).and_then(strict_nonneg_i64).is_none() {
            return Err(CoreUtilsError::value_error(format!(
                "worker suspension {name} must be nonnegative"
            )));
        }
    }
    Ok(json!({"ok": true}))
}

pub fn op_validate_kind_registration(payload: &Value) -> CoreUtilsResult<Value> {
    let task_kind = payload
        .get("task_kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    if task_kind.is_empty() || task_kind.chars().count() > 128 {
        return Err(CoreUtilsError::value_error(
            "worker task kind must be 1..128 characters",
        ));
    }
    if payload.get("handler_callable").and_then(Value::as_bool) != Some(true) {
        return Err(CoreUtilsError::type_error(
            "worker kind handler must be callable",
        ));
    }
    if payload.get("safety_valid").and_then(Value::as_bool) != Some(true) {
        return Err(CoreUtilsError::type_error(
            "worker kind safety must be WorkerKindSafety",
        ));
    }
    if payload.get("callbacks_valid").and_then(Value::as_bool) != Some(true) {
        return Err(CoreUtilsError::type_error(
            "worker settlement callback must be callable",
        ));
    }
    Ok(json!({"ok": true}))
}

fn normalize_principal_scopes(raw: Option<&Value>) -> Result<Vec<String>, ()> {
    let mut set = BTreeSet::new();
    match raw {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let s = py_str_or_empty(Some(item));
                let trimmed = s.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 128 {
                    return Err(());
                }
                set.insert(trimmed.to_string());
            }
        }
        Some(Value::String(s)) => {
            for ch in s.chars() {
                let st = ch.to_string();
                let trimmed = st.trim();
                if trimmed.is_empty() {
                    return Err(());
                }
                set.insert(trimmed.to_string());
            }
        }
        Some(Value::Object(map)) => {
            for k in map.keys() {
                let trimmed = k.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 128 {
                    return Err(());
                }
                set.insert(trimmed.to_string());
            }
        }
        Some(Value::Bool(false)) => {}
        Some(Value::Number(n))
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0) => {}
        _ => return Err(()),
    }
    Ok(set.into_iter().collect())
}

fn maps_equal_unordered(a: &Map<String, Value>, b: &Map<String, Value>) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k) == Some(v))
}

pub fn op_parse_job_claim(payload: &Value) -> CoreUtilsResult<Value> {
    let proto = |msg: &str| CoreUtilsError::new("WorkerProtocolError", msg);
    let doc = payload
        .get("document")
        .and_then(Value::as_object)
        .ok_or_else(|| proto("claimed worker job has invalid taskId"))?;
    let expected_worker_id = payload
        .get("expected_worker_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let task_id = py_str_or_empty(doc.get("taskId"));
    let task_kind = py_str_or_empty(doc.get("taskKind"));
    let claim_owner = py_str_or_empty(doc.get("claimOwner"));
    let status = py_str_or_empty(doc.get("status"));

    if task_id.is_empty() || task_id.chars().count() > 256 {
        return Err(proto("claimed worker job has invalid taskId"));
    }
    if task_kind.is_empty() || task_kind.chars().count() > 128 {
        return Err(proto("claimed worker job has invalid taskKind"));
    }
    if claim_owner != expected_worker_id || status != "running" {
        return Err(proto(
            "claimed worker job does not belong to this live worker",
        ));
    }
    let job_payload = doc
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| proto("claimed worker job payload is invalid"))?;
    let contract = py_str_or_empty(job_payload.get("contract"));
    let Some(raw_principal) = job_payload.get("principal").and_then(Value::as_object) else {
        return Err(proto("claimed worker job lacks contract or principal"));
    };
    if contract.is_empty() {
        return Err(proto("claimed worker job lacks contract or principal"));
    }

    // Phase 1: parse PrincipalContext.from_payload + require_owner + require_user_id(userId)
    let p_kind = py_str_or_empty(raw_principal.get("kind"));
    if !matches!(p_kind.as_str(), "user" | "system") {
        return Err(proto("claimed worker job principal is invalid"));
    }
    let p_subject_raw = py_str_or_empty(raw_principal.get("subject_id"));
    let p_subject = p_subject_raw.trim().to_string();
    if p_subject.is_empty() || p_subject.chars().count() > 256 {
        return Err(proto("claimed worker job principal is invalid"));
    }
    let raw_owner = raw_principal.get("owner_user_id");
    if matches!(raw_owner, None | Some(Value::Null)) {
        return Err(proto("claimed worker job principal is invalid"));
    }
    let owner_user_id = require_user_id_val(raw_owner, "durable worker job")
        .map_err(|_| proto("claimed worker job principal is invalid"))?;
    let p_tenant_raw = py_str_or_empty(raw_principal.get("tenant_id"));
    let p_tenant_trimmed = p_tenant_raw.trim();
    if p_tenant_trimmed.chars().count() > 256 {
        return Err(proto("claimed worker job principal is invalid"));
    }
    let p_tenant: Option<String> = if p_tenant_trimmed.is_empty() {
        None
    } else {
        Some(p_tenant_trimmed.to_string())
    };
    let p_scopes = normalize_principal_scopes(raw_principal.get("scopes"))
        .map_err(|_| proto("claimed worker job principal is invalid"))?;
    let document_owner = require_user_id_val(doc.get("userId"), "durable worker job")
        .map_err(|_| proto("claimed worker job principal is invalid"))?;

    // Phase 2: canonical principal equality check
    let mut canonical = Map::new();
    canonical.insert("kind".into(), Value::String(p_kind));
    canonical.insert("subject_id".into(), Value::String(p_subject));
    canonical.insert("owner_user_id".into(), json!(owner_user_id));
    canonical.insert(
        "tenant_id".into(),
        p_tenant
            .as_ref()
            .map_or(Value::Null, |t| Value::String(t.clone())),
    );
    canonical.insert(
        "scopes".into(),
        Value::Array(p_scopes.into_iter().map(Value::String).collect()),
    );
    let scopes_non_list = payload
        .get("principal_scopes_non_list")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if scopes_non_list || !maps_equal_unordered(raw_principal, &canonical) {
        return Err(proto("claimed worker job principal is not canonical"));
    }
    if owner_user_id != document_owner {
        return Err(proto(
            "claimed worker job principal does not match job owner",
        ));
    }
    let doc_tenant = py_str_or_empty(doc.get("tenantId"));
    if p_tenant.as_deref().unwrap_or("") != doc_tenant {
        return Err(proto(
            "claimed worker job principal does not match job tenant",
        ));
    }

    // Phase 3: lease and cursor fields
    let fencing_token = py_int(doc.get("fencingToken"))
        .map_err(|_| proto("claimed worker job lease fields are invalid"))?;
    let lease_deadline_ms = py_int(doc.get("leaseDeadlineMs"))
        .map_err(|_| proto("claimed worker job lease fields are invalid"))?;
    let replay_cursor = py_int_or_zero(doc.get("replayCursor"))
        .map_err(|_| proto("claimed worker job lease fields are invalid"))?;
    let cancel_sequence = py_int_or_zero(doc.get("cancelSequence"))
        .map_err(|_| proto("claimed worker job lease fields are invalid"))?;
    let wake_sequence = match doc.get("wakeSequence") {
        None => 0,
        Some(v) => {
            strict_i64(v).ok_or_else(|| proto("claimed worker job lease fields are invalid"))?
        }
    };
    if fencing_token <= 0 || lease_deadline_ms <= 0 {
        return Err(proto("claimed worker job has no live fence"));
    }
    if replay_cursor < 0 || cancel_sequence < 0 || wake_sequence < 0 {
        return Err(proto("claimed worker job cursor fields are invalid"));
    }

    Ok(json!({
        "task_id": task_id,
        "task_kind": task_kind,
        "worker_id": expected_worker_id,
        "fencing_token": fencing_token,
        "lease_deadline_ms": lease_deadline_ms,
        "principal": Value::Object(canonical),
        "replay_cursor": replay_cursor,
        "cancel_sequence": cancel_sequence,
        "cancel_reason": py_str_or_empty(doc.get("cancelReason")),
        "wake_sequence": wake_sequence,
    }))
}

pub fn op_is_process_bound_worker(payload: &Value) -> CoreUtilsResult<Value> {
    let valid = payload
        .get("worker_id")
        .and_then(Value::as_str)
        .is_some_and(is_process_bound_worker_id);
    Ok(Value::Bool(valid))
}
