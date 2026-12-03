//! Pure-Rust admission token ledger, TaskRuntime poll/reap/retention helpers,
//! and native stdio round/progress/checkpoint frame validators.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::limits::parse_exact_u64;
use crate::task_runtime::epoch_ms;
use crate::CoreError;

// ── AdmissionController token ownership ledger (Design Principle 3: uncapped) ──

#[derive(Debug, Default)]
pub struct AdmissionLedger {
    held: Vec<String>,
    held_set: HashSet<String>,
}

impl AdmissionLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn acquire(&mut self, token: String) -> String {
        if self.held_set.insert(token.clone()) {
            self.held.push(token.clone());
        }
        token
    }

    pub fn release(&mut self, lease_id: Option<&str>) -> bool {
        let token = match lease_id {
            None => match self.held.last() {
                Some(t) => t.clone(),
                None => return false,
            },
            Some(s) => s.to_owned(),
        };
        if !self.held_set.remove(&token) {
            return false;
        }
        if let Some(pos) = self.held.iter().rposition(|t| t == &token) {
            self.held.remove(pos);
        }
        true
    }

    pub fn validate_resize(capacity: &Value) -> Result<(), CoreError> {
        match parse_exact_u64(capacity) {
            Some(n) if n >= 1 => Ok(()),
            _ => Err(CoreError::value("capacity must be a positive integer")),
        }
    }

    pub fn in_flight(&self) -> usize {
        self.held.len()
    }

    pub fn resource_snapshot(&self) -> Value {
        json!({
            "capacity": 0,
            "used": self.held.len(),
            "blocked": 0,
            "pressure": false,
        })
    }

    pub fn stats(&self) -> Value {
        json!({
            "in_flight": self.held.len(),
            "capacity": 0,
            "available": -1,
            "last_refusal_reason": "",
        })
    }
}

// ── TaskRuntime stall reaping & retention stats ─────────────────────────────

pub fn evaluate_stall_reap(
    stall_timeout: f64,
    status: &str,
    updated_at: f64,
    created_at: f64,
    now: f64,
    kind: &str,
    error_source: &str,
) -> Value {
    if stall_timeout <= 0.0 || !matches!(status, "pending" | "running") {
        return json!({ "should_reap": false });
    }
    let last = if updated_at != 0.0 {
        updated_at
    } else {
        created_at
    };
    let elapsed = now - last;
    if elapsed <= stall_timeout {
        return json!({ "should_reap": false });
    }
    json!({
        "should_reap": true,
        "elapsed": elapsed,
        "error": {
            "kind": "worker_lost",
            "detail": format!(
                "no progress events for {:.0}s — the worker process is presumed dead; safe to retry",
                stall_timeout
            ),
            "source": error_source,
        },
        "error_context": format!("{kind}:stall"),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_retention_stats(
    tasks_count: usize,
    max_tasks: usize,
    ttl_seconds: i64,
    event_count: usize,
    event_retained_bytes: i64,
    max_events: usize,
    max_event_buffer_bytes: i64,
    max_event_bytes: i64,
) -> Value {
    json!({
        "tasks": tasks_count,
        "max_tasks": max_tasks,
        "ttl_seconds": ttl_seconds,
        "events": event_count,
        "event_retained_bytes": event_retained_bytes,
        "max_events_per_task": max_events,
        "event_buffer_byte_capacity_per_task": max_event_buffer_bytes,
        "event_max_bytes": max_event_bytes,
        "event_retention_hard_capacity_per_task": max_event_buffer_bytes.max(max_event_bytes),
        "over_capacity": tasks_count.saturating_sub(max_tasks),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_poll_extras(
    task_id: &str,
    worker_observation: Option<&Map<String, Value>>,
    created_at: Option<&Value>,
    updated_at: Option<&Value>,
    finished_at: Option<&Value>,
    request_id: Option<&str>,
    terminal: bool,
    artifact_quality: Option<&Value>,
) -> Map<String, Value> {
    let mut extras = Map::new();
    if let Some(wo) = worker_observation {
        for (k, v) in wo {
            extras.insert(k.clone(), v.clone());
        }
    }
    extras.insert("taskId".into(), Value::String(task_id.to_owned()));
    extras.insert(
        "createdAt".into(),
        epoch_ms(created_at).map(Value::from).unwrap_or(Value::Null),
    );
    let effective_updated = match updated_at {
        Some(v) if !v.is_null() && v != &json!(0) && v != &json!(0.0) => Some(v),
        _ => created_at,
    };
    extras.insert(
        "updatedAt".into(),
        epoch_ms(effective_updated)
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    if let Some(rid) = request_id.filter(|s| !s.is_empty()) {
        extras.insert("requestId".into(), Value::String(rid.to_owned()));
    }
    if terminal {
        extras.insert(
            "finishedAt".into(),
            epoch_ms(finished_at)
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        if let Some(aq) = artifact_quality {
            if !aq.is_null() && aq != &json!({}) {
                extras.insert("artifact_quality".into(), aq.clone());
            }
        }
    }
    extras
}

// ── Native stdio round / progress / checkpoint frame validators ─────────────

fn proc_err(msg: &str) -> CoreError {
    CoreError::typed("NativeProcessError", msg)
}

pub fn validate_progress_request_frame(
    value: &Value,
    has_pending_round: bool,
    settled_progress_ready: bool,
    next_round: i64,
    settled_round: Option<i64>,
    last_progress_round: i64,
) -> Result<(), CoreError> {
    let err = || proc_err("native progress preceded settlement or repeated");
    let obj = value.as_object().ok_or_else(err)?;
    const KEYS: &[&str] = &[
        "version",
        "type",
        "request_id",
        "owner_user_id",
        "task_id",
        "round",
        "tool_calls",
    ];
    if obj.len() != KEYS.len() || !KEYS.iter().all(|k| obj.contains_key(*k)) {
        return Err(err());
    }
    let req_id_ok = obj
        .get("request_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let tc_ok = obj
        .get("tool_calls")
        .and_then(parse_exact_u64)
        .is_some_and(|n| n > 0);
    let round = obj
        .get("round")
        .and_then(parse_exact_u64)
        .map(|u| u as i64)
        .ok_or_else(err)?;
    if !req_id_ok
        || !tc_ok
        || has_pending_round
        || !settled_progress_ready
        || round != next_round - 1
        || settled_round != Some(round)
        || round <= last_progress_round
    {
        return Err(err());
    }
    Ok(())
}

pub fn validate_progress_observation(result: &Value) -> Result<Map<String, Value>, CoreError> {
    let err = || CoreError::type_err("native progress observation shape invalid");
    let obj = result.as_object().ok_or_else(err)?;
    const KEYS: &[&str] = &[
        "worldVersion",
        "evidenceIds",
        "resultEvidenceComplete",
        "verification",
        "nonretryableFailureSignatures",
    ];
    if obj.len() != KEYS.len() || !KEYS.iter().all(|k| obj.contains_key(*k)) {
        return Err(err());
    }
    let rec_ok = obj
        .get("resultEvidenceComplete")
        .is_some_and(Value::is_boolean);
    let str_ok = ["worldVersion", "verification"]
        .iter()
        .all(|k| obj.get(*k).is_some_and(Value::is_string));
    let arr_ok = ["evidenceIds", "nonretryableFailureSignatures"]
        .iter()
        .all(|k| {
            obj.get(*k)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().all(Value::is_string))
        });
    if !rec_ok || !str_ok || !arr_ok {
        return Err(err());
    }
    Ok(obj.clone())
}

pub fn validate_round_request_frame(
    value: &Value,
    has_pending: bool,
    next_round: u64,
    prepare_history: bool,
) -> Result<(), CoreError> {
    let obj = value
        .as_object()
        .ok_or_else(|| proc_err("native round reservation order differs"))?;
    let hist = obj.get("history_messages").and_then(parse_exact_u64);
    let round = obj.get("round").and_then(parse_exact_u64);
    if has_pending || hist.is_none() || round != Some(next_round) {
        return Err(proc_err("native round reservation order differs"));
    }
    if let Some(dl) = obj.get("deadline_monotonic_ns") {
        if !dl.is_null() && parse_exact_u64(dl).is_none() {
            return Err(proc_err("native preparation deadline invalid"));
        }
    }
    let has_msgs = obj.contains_key("messages");
    if prepare_history != has_msgs {
        return Err(proc_err("native preparation history differs"));
    }
    if prepare_history {
        let msgs_ok = obj
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.len() as u64 == hist.unwrap() && arr.iter().all(Value::is_object)
            });
        if !msgs_ok {
            return Err(proc_err("native preparation history differs"));
        }
    }
    Ok(())
}

pub fn validate_round_settlement_frame(
    value: &Value,
    pending_request_id: Option<&str>,
    pending_round: Option<u64>,
) -> Result<(), CoreError> {
    let obj = value
        .as_object()
        .ok_or_else(|| proc_err("native round settlement identity differs"))?;
    let (Some(preq), Some(prnd)) = (pending_request_id, pending_round) else {
        return Err(proc_err("native round settlement identity differs"));
    };
    let expected_req = format!("{preq}-settle");
    let evidence = obj.get("evidence").and_then(Value::as_object);
    if obj.get("request_id").and_then(Value::as_str) != Some(expected_req.as_str())
        || obj.get("round").and_then(parse_exact_u64) != Some(prnd)
        || evidence.is_none()
    {
        return Err(proc_err("native round settlement identity differs"));
    }
    let kind = evidence
        .unwrap()
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(
        kind,
        "returned" | "failed" | "stopped" | "not_dispatched" | "abandoned"
    ) {
        return Err(proc_err("native round settlement evidence differs"));
    }
    Ok(())
}

/// Pure-Rust OpenAI-compatible SSE chunk / error payload framing helper (for `direct_stream.py`).
pub fn build_direct_stream_error_sse(envelope: &Value, failure_cause: &str) -> String {
    let message = envelope
        .as_object()
        .and_then(|o| o.get("message"))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let payload = json!({
        "error": {
            "message": message,
            "type": "server_error",
            "code": failure_cause,
        },
        "tofu_error": envelope,
    });
    let encoded = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
    format!("data: {encoded}\n\n")
}

/// Validate `_CheckpointControl.handle` action transitions, binding/epoch, and deadline.
pub fn validate_checkpoint_frame(p: &Map<String, Value>) -> Result<(), CoreError> {
    let binding = p.get("binding").and_then(Value::as_str).unwrap_or("");
    let epoch = p.get("epoch").and_then(Value::as_str).unwrap_or("");
    let expected_binding = p
        .get("expected_binding")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_epoch = p
        .get("expected_epoch")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_pending_round = p
        .get("has_pending_round")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if binding != expected_binding || epoch != expected_epoch || has_pending_round {
        return Err(proc_err("native checkpoint authority differs"));
    }
    let action = p.get("action").and_then(Value::as_str).unwrap_or("");
    let number = p.get("round").and_then(parse_exact_u64);
    let has_state = p.get("has_state").and_then(Value::as_bool).unwrap_or(false);
    let loaded = p.get("loaded").and_then(Value::as_bool).unwrap_or(false);
    let inflight = p.get("inflight").and_then(parse_exact_u64);
    let next_round = p.get("next_round").and_then(parse_exact_u64).unwrap_or(0);
    let pending_tools = p
        .get("pending_tools")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pending_round = p.get("pending_round").and_then(parse_exact_u64);
    let settled_round = p.get("settled_round").and_then(parse_exact_u64);
    let settled_progress_ready = p
        .get("settled_progress_ready")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_progress = p
        .get("has_progress")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let progress_last_round = p
        .get("progress_last_round")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let has_recovery_digest = p
        .get("has_recovery_digest")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(num) = number else {
        return Err(proc_err("native checkpoint action invalid"));
    };
    match action {
        "load" => {
            if loaded || num != 0 || has_state || next_round != 0 {
                return Err(proc_err("native checkpoint load order differs"));
            }
        }
        "begin" => {
            if !loaded || inflight.is_some() || num != next_round || has_state {
                return Err(proc_err("native checkpoint begin order differs"));
            }
        }
        "pending" => {
            if !pending_tools
                || !loaded
                || inflight != Some(num)
                || pending_round.is_some()
                || settled_round != Some(num)
                || next_round != num + 1
            {
                return Err(proc_err(
                    "native pending checkpoint preceded paid settlement",
                ));
            }
        }
        "reconcile" => {
            if !pending_tools
                || !has_recovery_digest
                || inflight != Some(num)
                || pending_round != Some(num)
                || next_round != num + 1
            {
                return Err(proc_err("native tool reconciliation has no restored batch"));
            }
        }
        "complete" => {
            if !loaded
                || inflight != Some(num)
                || settled_round != Some(num)
                || !settled_progress_ready
                || next_round != num + 1
                || (has_progress && progress_last_round != num as i64)
                || (pending_tools && pending_round != Some(num))
                || has_recovery_digest
            {
                return Err(proc_err("native checkpoint completion preceded settlement"));
            }
        }
        _ => return Err(proc_err("native checkpoint action invalid")),
    }
    if let Some(dl) = p.get("deadline_monotonic_ns") {
        if !dl.is_null() && parse_exact_u64(dl).is_none() {
            return Err(proc_err("native checkpoint deadline invalid"));
        }
    }
    Ok(())
}

/// Validate `_TerminalControl.handle` identity/order/attempt/disposition frame.
pub fn validate_terminal_frame(p: &Map<String, Value>) -> Result<(), CoreError> {
    let persist_err = |m: &str| CoreError::typed("NativePersistenceError", m);
    let frame = p
        .get("frame")
        .and_then(Value::as_object)
        .ok_or_else(|| persist_err("native persistence identity/order differs"))?;
    let protocol_version = p
        .get("protocol_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = p.get("owner").and_then(parse_exact_u64);
    let task_id = p.get("task_id").and_then(Value::as_str).unwrap_or("");
    let operation = p.get("operation").and_then(Value::as_str).unwrap_or("");
    let ordinal = p.get("ordinal").and_then(parse_exact_u64).unwrap_or(0);
    let limit = p.get("limit").and_then(parse_exact_u64).unwrap_or(0);
    let accepted = p.get("accepted").and_then(Value::as_bool).unwrap_or(false);
    let frame_type = frame.get("type").and_then(Value::as_str).unwrap_or("");
    let attempt = frame.get("attempt").and_then(parse_exact_u64);
    let has_event_obj = frame.get("event").is_some_and(Value::is_object);
    let has_receipt_obj = frame.get("receipt").is_some_and(Value::is_object);
    if frame.get("version").and_then(Value::as_str) != Some(protocol_version)
        || owner.is_none()
        || frame.get("owner_user_id").and_then(parse_exact_u64) != owner
        || frame.get("task_id").and_then(Value::as_str) != Some(task_id)
        || frame.get("request_id").and_then(Value::as_str) != Some(operation)
        || attempt != Some(ordinal + 1)
        || attempt.is_some_and(|a| a > limit)
        || accepted
        || (frame_type != "terminal_retry" && (!has_event_obj || !has_receipt_obj))
    {
        return Err(persist_err("native persistence identity/order differs"));
    }
    Ok(())
}

/// Validate `_TerminalControl._check_checkpoint_disposition`.
pub fn validate_checkpoint_disposition(
    has_checkpoint: bool,
    checkpoint_suspended: bool,
    suspended: Option<&Value>,
    status: Option<&str>,
) -> Result<(), CoreError> {
    let persist_err = |m: &str| CoreError::typed("NativePersistenceError", m);
    if has_checkpoint {
        let Some(s) = suspended.and_then(Value::as_bool) else {
            return Err(persist_err(
                "native checkpoint terminal disposition differs",
            ));
        };
        if s && (!checkpoint_suspended || status != Some("aborted")) {
            return Err(persist_err(
                "native checkpoint terminal disposition differs",
            ));
        }
    } else if suspended.is_some_and(|v| !v.is_null()) {
        return Err(persist_err(
            "native checkpoint terminal fence requires a policy",
        ));
    }
    Ok(())
}

/// Validate `NativeProcessClient.__init__` config primitives.
pub fn validate_client_init(
    platform: &str,
    binary_is_abs: bool,
    sha256: &Value,
    protocol_version: &Value,
) -> Result<(), CoreError> {
    let cfg_err = |m: &str| CoreError::typed("NativeConfigurationError", m);
    if platform != "linux" {
        return Err(cfg_err(
            "native host adapter requires Linux memfd execution",
        ));
    }
    if !binary_is_abs {
        return Err(cfg_err("native executable path must be absolute"));
    }
    let sha_ok = sha256.as_str().is_some_and(|s| {
        s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !sha_ok {
        return Err(cfg_err("native executable checksum must be SHA-256"));
    }
    if protocol_version.as_str().is_none_or(str::is_empty) {
        return Err(cfg_err("native protocol identity is required"));
    }
    Ok(())
}

/// Validate positive `user_id` for `TaskRuntime` owned operations.
pub fn validate_positive_user_id(user_id: &Value, method_name: &str) -> Result<i64, CoreError> {
    if !user_id.is_boolean() {
        if let Some(n) = user_id.as_i64() {
            if n >= 1 {
                return Ok(n);
            }
        }
    }
    Err(CoreError::value(format!(
        "TaskRuntime.{method_name} requires a positive user_id"
    )))
}

/// Track `AdmissionLedger` instances by handle.
pub type AdmissionLedgerMap = HashMap<u64, AdmissionLedger>;

// ── Cross-replica durable abort/interrupt signal planning ────────────

pub fn abort_signal_plan_plant(
    kind: &str,
    task_id: &str,
    user_id: i64,
    distributed: bool,
) -> Value {
    if task_id.is_empty() || !distributed {
        return json!({ "plant": false });
    }
    if kind == "interrupt" {
        json!({
            "plant": true,
            "flag_kind": "cmd-interrupt",
            "ttl_s": 60.0,
            "key": task_id,
            "value": user_id.to_string(),
            "audit_event": "task_durable_interrupt_planted",
        })
    } else {
        json!({
            "plant": true,
            "flag_kind": "task-abort",
            "ttl_s": 900.0,
            "key": task_id,
            "value": user_id.to_string(),
            "audit_event": "task_durable_abort_planted",
        })
    }
}

pub fn abort_signal_evaluate_sweep(kind: &str, entries: &[Value], now: f64) -> Value {
    let mut delete_keys: Vec<String> = Vec::new();
    let mut actions: Vec<Value> = Vec::new();
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let task_id = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
        if task_id.is_empty() {
            continue;
        }
        let Some(flag_val) = obj.get("flag_value").and_then(Value::as_str) else {
            continue;
        };
        let owner = obj.get("owner").and_then(Value::as_i64).unwrap_or(0);
        if owner < 1 || flag_val != owner.to_string() {
            continue;
        }
        delete_keys.push(task_id.to_owned());
        if kind == "interrupt" {
            let pid = obj.get("subprocess_pid");
            let has_pid = match pid {
                None | Some(Value::Null) | Some(Value::Bool(false)) => false,
                Some(Value::Number(n)) => n.as_i64().is_none_or(|i| i != 0),
                Some(Value::String(s)) => !s.is_empty(),
                _ => true,
            };
            if has_pid {
                actions.push(json!({
                    "task_id": task_id,
                    "fields": {
                        "_cmd_interrupt": {
                            "source": "user",
                            "ts": now,
                            "note": "",
                            "pid": pid.cloned().unwrap_or(Value::Null),
                        }
                    },
                }));
            }
        } else {
            actions.push(json!({
                "task_id": task_id,
                "user_id": owner,
                "source": "durable_abort_signal",
            }));
        }
    }
    json!({
        "delete_keys": delete_keys,
        "actions": actions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_ledger_acquire_release_and_stats() {
        let mut ledger = AdmissionLedger::new();
        let t1 = ledger.acquire("tok-1".into());
        let t2 = ledger.acquire("tok-2".into());
        assert_eq!(ledger.in_flight(), 2);
        assert!(ledger.release(None)); // LIFO pop t2
        assert!(!ledger.release(Some(&t2)));
        assert!(ledger.release(Some(&t1)));
        assert_eq!(ledger.in_flight(), 0);
        assert!(AdmissionLedger::validate_resize(&json!(4)).is_ok());
        assert!(AdmissionLedger::validate_resize(&json!(0)).is_err());
        assert!(AdmissionLedger::validate_resize(&json!(true)).is_err());
    }
}
