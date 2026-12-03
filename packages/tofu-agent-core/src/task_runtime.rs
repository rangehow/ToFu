//! Pure-Rust TaskRuntime policies, retention accounting, event window trimming,
//! terminal event assembly, poll projection, and eviction selection.
//!
//! Mirrors `lib/agent_core/task_runtime_policy.py` and pure domain logic in
//! `lib/agent_core/task_runtime.py`.

use std::collections::{BTreeSet, HashSet};

use serde_json::{json, Map, Value};

use crate::clock_delivery::is_terminal_status;
use crate::runtime_helpers::{build_poll_extras, evaluate_stall_reap, validate_positive_user_id};
use crate::CoreError;

pub const MIB: i64 = 1024 * 1024;

pub const RUNTIME_OWNED_TASK_FIELDS: &[&str] = &[
    "id",
    "_userId",
    "_principalContext",
    "_requestId",
    "_executionSession",
    "_executionTerminalizing",
    "_activeWorkerCount",
    "_workerFinishedAt",
    "kind",
    "status",
    "artifact_quality",
    "events",
    "_eventBaseSeq",
    "_eventNextSeq",
    "_eventRetainedBytes",
    "_eventRetainedSizes",
    "_eventOversizeWarned",
    "events_lock",
    "abort_event",
    "result",
    "error",
    "created_at",
    "updated_at",
    "finished_at",
    "meta",
];

const TERMINAL_EVENT_RUNTIME_FIELDS: &[&str] = &[
    "type",
    "seq",
    "taskId",
    "status",
    "result",
    "error",
    "artifact_quality",
    "workerActive",
];

// ── Retention policy ─────────────────────────────────────────────────

pub fn bounded_override(raw: Option<&str>, default: i64, minimum: i64, maximum: i64) -> i64 {
    let parsed = match raw {
        Some(s) if !s.is_empty() => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    };
    let effective = if parsed <= 0 { default } else { parsed };
    effective.clamp(minimum, maximum)
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_retention_budget(
    registry_capacity: i64,
    active_task_capacity: i64,
    task_cap_env: Option<&str>,
    event_cap_env: Option<&str>,
    replay_mib_env: Option<&str>,
    event_max_mib_env: Option<&str>,
) -> Value {
    let task_capacity = bounded_override(task_cap_env, registry_capacity.clamp(32, 512), 8, 1024);
    let event_capacity = bounded_override(
        event_cap_env,
        (registry_capacity * 16).clamp(512, 4096),
        64,
        8192,
    );
    let replay_mib = bounded_override(replay_mib_env, active_task_capacity.clamp(2, 8), 1, 16);
    let event_max_mib = bounded_override(event_max_mib_env, (replay_mib * 2).clamp(4, 16), 1, 16);
    json!({
        "task_capacity": task_capacity,
        "event_capacity": event_capacity,
        "replay_byte_capacity": replay_mib * MIB,
        "event_max_bytes": event_max_mib * MIB,
    })
}

pub fn bounded_runtime_limit(value: Option<&Value>, policy_limit: i64) -> i64 {
    let Some(v) = value else {
        return policy_limit;
    };
    if v.is_null() {
        return policy_limit;
    }
    let requested = if let Some(b) = v.as_bool() {
        if b {
            1
        } else {
            0
        }
    } else if let Some(i) = v.as_i64() {
        i
    } else if let Some(f) = v.as_f64() {
        if !f.is_finite() {
            return policy_limit;
        }
        f as i64
    } else if let Some(s) = v.as_str() {
        match s.trim().parse::<i64>() {
            Ok(n) => n,
            Err(_) => return policy_limit,
        }
    } else {
        return policy_limit;
    };
    requested.min(policy_limit).max(1)
}

// ── Field & ownership validation ─────────────────────────────────────

pub fn validate_custom_fields(
    fields: &[String],
    remove_fields: &[String],
) -> Result<(), CoreError> {
    let mut forbidden = BTreeSet::new();
    for f in fields.iter().chain(remove_fields.iter()) {
        if RUNTIME_OWNED_TASK_FIELDS.contains(&f.as_str()) {
            forbidden.insert(f.as_str());
        }
    }
    if !forbidden.is_empty() {
        let joined: Vec<&str> = forbidden.into_iter().collect();
        return Err(CoreError::value(format!(
            "TaskRuntime custom-field mutation cannot write runtime-owned fields: {}",
            joined.join(", ")
        )));
    }
    Ok(())
}

pub fn epoch_ms(seconds: Option<&Value>) -> Option<i64> {
    let v = seconds?;
    if v.is_null() {
        return None;
    }
    let f = if let Some(b) = v.as_bool() {
        if b {
            1.0
        } else {
            0.0
        }
    } else if let Some(n) = v.as_f64() {
        n
    } else {
        let s = v.as_str()?;
        s.trim().parse::<f64>().ok()?
    };
    if !f.is_finite() {
        return None;
    }
    Some((f * 1000.0) as i64)
}

pub fn persistence_failure_detail(
    exc_type: &str,
    exc_str: &str,
    code: Option<&str>,
    retryable: Option<&Value>,
    retry_after_ms: Option<&Value>,
    operation_id: Option<&str>,
) -> String {
    let Some(c) = code.filter(|s| !s.is_empty()) else {
        return format!("{exc_type}: {exc_str}");
    };
    let fmt_opt = |v: Option<&Value>| -> String {
        match v {
            None | Some(Value::Null) => "None".to_owned(),
            Some(Value::Bool(true)) => "True".to_owned(),
            Some(Value::Bool(false)) => "False".to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        }
    };
    let mut detail = format!(
        "code={c} message={} retryable={} retry_after_ms={}",
        crate::events::py_repr_str(exc_str),
        fmt_opt(retryable),
        fmt_opt(retry_after_ms),
    );
    if let Some(op_id) = operation_id.filter(|s| !s.is_empty()) {
        detail.push_str(&format!(" operation_id={op_id}"));
    }
    detail
}

// ── Reclaimability & eviction selection ──────────────────────────────

pub fn is_terminal_reclaimable(
    status: &str,
    terminal_statuses: &[String],
    execution_terminalizing: bool,
    finalize_started_at: bool,
    terminal_persistence_pending: bool,
    exit_receipt_pending: bool,
    active_worker_count: i64,
) -> bool {
    terminal_statuses.iter().any(|s| s == status)
        && !execution_terminalizing
        && !finalize_started_at
        && !terminal_persistence_pending
        && !exit_receipt_pending
        && active_worker_count == 0
}

pub fn retained_since(finished_at: f64, created_at: f64, worker_finished_at: f64) -> f64 {
    let primary = if finished_at != 0.0 {
        finished_at
    } else {
        created_at
    };
    primary.max(worker_finished_at)
}

/// Select oldest reclaimable task IDs to evict on capacity pressure.
pub fn select_capacity_victims(
    candidates: &[(String, bool, f64)],
    current_count: usize,
    max_tasks: usize,
) -> (Vec<String>, bool) {
    if current_count < max_tasks {
        return (Vec::new(), false);
    }
    let mut reclaimable: Vec<(&str, f64)> = candidates
        .iter()
        .filter(|(_, ok, _)| *ok)
        .map(|(id, _, since)| (id.as_str(), *since))
        .collect();
    reclaimable.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut victims = Vec::new();
    let mut remaining = current_count;
    for (id, _) in reclaimable {
        if remaining < max_tasks {
            break;
        }
        if !id.is_empty() {
            victims.push(id.to_owned());
            remaining -= 1;
        }
    }
    let over_capacity = remaining >= max_tasks;
    (victims, over_capacity)
}

/// Select expired task IDs for TTL sweep.
pub fn select_ttl_expired(candidates: &[(String, bool, f64)], now: f64, ttl: f64) -> Vec<String> {
    candidates
        .iter()
        .filter(|(_, ok, since)| *ok && (now - *since) > ttl)
        .map(|(id, _, _)| id.clone())
        .collect()
}

// ── Rolling event window trimming ────────────────────────────────────

/// Compute exact next sequence number and rolling retention window trim count.
#[allow(clippy::too_many_arguments)]
pub fn compute_event_window_update(
    existing_len: usize,
    last_event_seq: Option<i64>,
    base_seq: i64,
    hinted_next_seq: i64,
    retained_sizes: &[i64],
    new_event_bytes: i64,
    max_events: usize,
    max_event_buffer_bytes: i64,
    max_event_bytes: i64,
) -> Value {
    let next_seq = if existing_len > 0 {
        match last_event_seq {
            Some(last) => last + 1,
            None => base_seq.max(0) + (existing_len as i64),
        }
    } else if hinted_next_seq >= 0 {
        hinted_next_seq
    } else {
        0
    };

    let new_len = existing_len + 1;
    let total_before: i64 = retained_sizes.iter().copied().sum::<i64>() + new_event_bytes;

    if new_event_bytes > max_event_bytes {
        return json!({
            "seq": next_seq,
            "next_seq": next_seq + 1,
            "oversized": true,
            "clear_all": true,
            "trimmed": new_len,
            "retained_bytes": 0,
            "new_base_seq": next_seq + 1,
        });
    }

    let mut trimmed = new_len.saturating_sub(max_events);
    let mut dropped_bytes: i64 = 0;
    for i in 0..trimmed {
        dropped_bytes += if i < retained_sizes.len() {
            retained_sizes[i]
        } else {
            new_event_bytes
        };
    }
    let mut retained_after = total_before - dropped_bytes;
    while retained_after > max_event_buffer_bytes && trimmed < new_len.saturating_sub(1) {
        let item_bytes = if trimmed < retained_sizes.len() {
            retained_sizes[trimmed]
        } else {
            new_event_bytes
        };
        retained_after -= item_bytes;
        trimmed += 1;
    }

    json!({
        "seq": next_seq,
        "next_seq": next_seq + 1,
        "oversized": false,
        "clear_all": false,
        "trimmed": trimmed,
        "retained_bytes": retained_after,
    })
}

// ── Terminal candidate & event assembly ──────────────────────────────

pub fn resolve_terminal_status(
    abort_requested: bool,
    settled_cancelled: bool,
    has_envelope: bool,
) -> &'static str {
    if (abort_requested || settled_cancelled) && !has_envelope {
        "aborted"
    } else if has_envelope {
        "error"
    } else {
        "done"
    }
}

pub fn build_terminal_event(
    terminal_event_fields: Option<&Map<String, Value>>,
    terminal_event_type: &str,
    final_status: &str,
    worker_observation: Option<&Map<String, Value>>,
    envelope: Option<&Value>,
    quality: Option<&Value>,
    result: Option<&Value>,
) -> Map<String, Value> {
    let mut event = Map::new();
    if let Some(fields) = terminal_event_fields {
        for (k, v) in fields {
            if !TERMINAL_EVENT_RUNTIME_FIELDS.contains(&k.as_str()) {
                event.insert(k.clone(), v.clone());
            }
        }
    }
    event.insert("type".into(), Value::String(terminal_event_type.to_owned()));
    event.insert("status".into(), Value::String(final_status.to_owned()));
    if let Some(wo) = worker_observation {
        for (k, v) in wo {
            event.insert(k.clone(), v.clone());
        }
    }
    if let Some(env) = envelope {
        if !env.is_null() && env.as_object().is_none_or(|o| !o.is_empty()) {
            event.insert("error".into(), env.clone());
        }
    }
    if let Some(q) = quality {
        if !q.is_null() && q.as_object().is_none_or(|o| !o.is_empty()) {
            event.insert("artifact_quality".into(), q.clone());
        }
    }
    if let Some(r) = result {
        if !r.is_null() && final_status == "done" {
            event.insert("result".into(), r.clone());
        }
    }
    event
}

pub fn aggregate_runtime_stats(kind: &str, statuses: &[String]) -> Value {
    let mut counts: Map<String, Value> = Map::new();
    for s in ["pending", "running", "done", "error", "aborted"] {
        counts.insert(s.into(), Value::Number(0.into()));
    }
    for st in statuses {
        let cur = counts.get(st).and_then(Value::as_u64).unwrap_or(0);
        counts.insert(st.clone(), Value::Number((cur + 1).into()));
    }
    let mut out = Map::new();
    out.insert("kind".into(), Value::String(kind.to_owned()));
    out.insert(
        "total".into(),
        Value::Number((statuses.len() as u64).into()),
    );
    for (k, v) in counts {
        out.insert(k, v);
    }
    Value::Object(out)
}

// ── Stateful TaskRuntimeIndex handle ─────────────────────────────────

const STALE_ATTEMPT_REJECTION_SUFFIX: &str =
    "event rejected: attempt is stale or no longer current";

fn tr_str<'a>(p: &'a Map<String, Value>, k: &str) -> &'a str {
    p.get(k).and_then(Value::as_str).unwrap_or("")
}

fn tr_opt_str<'a>(p: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str)
}

fn tr_bool(p: &Map<String, Value>, k: &str, default: bool) -> bool {
    p.get(k).and_then(Value::as_bool).unwrap_or(default)
}

fn tr_i64(p: &Map<String, Value>, k: &str, default: i64) -> i64 {
    p.get(k).and_then(Value::as_i64).unwrap_or(default)
}

fn tr_f64(p: &Map<String, Value>, k: &str, default: f64) -> f64 {
    p.get(k).and_then(Value::as_f64).unwrap_or(default)
}

fn tr_string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_candidates(val: Option<&Value>) -> Vec<(String, bool, f64)> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|row| {
                    let a = row.as_array()?;
                    if a.len() >= 3 {
                        Some((
                            a[0].as_str().unwrap_or("").to_owned(),
                            a[1].as_bool().unwrap_or(false),
                            a[2].as_f64().unwrap_or(0.0),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn is_replay_terminal(status: &str) -> bool {
    is_terminal_status(status)
}

/// Stateful per-TaskRuntime policy & index handle stored in `RpcState.task_runtimes`.
#[derive(Debug, Clone)]
pub struct TaskRuntimeIndex {
    pub kind: String,
    pub ttl: f64,
    pub max_tasks: usize,
    pub max_events: usize,
    pub max_event_buffer_bytes: i64,
    pub max_event_bytes: i64,
    pub stall_timeout: f64,
    pub push_channel: String,
    pub error_source: String,
    pub tracked_ids: HashSet<String>,
}

impl TaskRuntimeIndex {
    pub fn new(p: &Map<String, Value>) -> Self {
        let kind = tr_str(p, "kind").to_owned();
        let ttl = tr_f64(p, "ttl", 3600.0);
        let max_tasks =
            bounded_runtime_limit(p.get("max_tasks"), tr_i64(p, "policy_task_capacity", 64))
                as usize;
        let max_events = bounded_runtime_limit(
            p.get("max_events"),
            tr_i64(p, "policy_event_capacity", 1024),
        ) as usize;
        let max_event_buffer_bytes = bounded_runtime_limit(
            p.get("max_event_buffer_bytes"),
            tr_i64(p, "policy_replay_byte_capacity", 2 * MIB),
        );
        let max_event_bytes = bounded_runtime_limit(
            p.get("max_event_bytes"),
            tr_i64(p, "policy_event_max_bytes", 4 * MIB),
        );
        let stall_timeout = tr_f64(p, "stall_timeout", 0.0);
        let push_channel = match p.get("push_channel") {
            Some(Value::String(s)) => s.clone(),
            _ => kind.clone(),
        };
        let raw_source = tr_str(p, "error_source");
        let error_source = if raw_source.is_empty() {
            format!("task_runtime.{kind}")
        } else {
            raw_source.to_owned()
        };
        Self {
            kind,
            ttl,
            max_tasks,
            max_events,
            max_event_buffer_bytes,
            max_event_bytes,
            stall_timeout,
            push_channel,
            error_source,
            tracked_ids: HashSet::new(),
        }
    }

    pub fn config_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "ttl": self.ttl,
            "max_tasks": self.max_tasks,
            "max_events": self.max_events,
            "max_event_buffer_bytes": self.max_event_buffer_bytes,
            "max_event_bytes": self.max_event_bytes,
            "stall_timeout": self.stall_timeout,
            "push_channel": self.push_channel,
            "error_source": self.error_source,
        })
    }

    fn sync_live_ids(&mut self, live: Option<&Value>) {
        if let Some(arr) = live.and_then(Value::as_array) {
            self.tracked_ids = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
    }

    pub fn prepare_create(&mut self, p: &Map<String, Value>) -> Value {
        self.sync_live_ids(p.get("live_task_ids"));
        let task_id = tr_str(p, "task_id").to_owned();
        let owner_user_id = tr_i64(p, "owner_user_id", 0);
        let request_id = tr_str(p, "request_id").to_owned();
        let now = tr_f64(p, "now", 0.0);
        let mut task_meta = p
            .get("meta")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        task_meta.insert("userId".into(), Value::from(owner_user_id));
        if !request_id.is_empty() && !task_meta.contains_key("requestId") {
            task_meta.insert("requestId".into(), Value::String(request_id.clone()));
        }

        let already_exists = tr_bool(p, "already_exists", self.tracked_ids.contains(&task_id));
        let current_count = p
            .get("current_count")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(self.tracked_ids.len());
        let (victims, over_capacity) = if !already_exists && current_count >= self.max_tasks {
            let candidates = parse_candidates(p.get("candidates"));
            select_capacity_victims(&candidates, current_count, self.max_tasks)
        } else {
            (Vec::new(), false)
        };
        for v in &victims {
            self.tracked_ids.remove(v);
        }
        self.tracked_ids.insert(task_id.clone());

        let task_fields = json!({
            "id": task_id,
            "_userId": owner_user_id,
            "kind": self.kind,
            "status": "pending",
            "artifact_quality": Value::Null,
            "_eventBaseSeq": 0,
            "_eventNextSeq": 0,
            "_eventRetainedBytes": 0,
            "_eventRetainedSizes": [],
            "result": Value::Null,
            "error": Value::Null,
            "created_at": now,
            "updated_at": now,
            "finished_at": Value::Null,
            "meta": Value::Object(task_meta),
            "_requestId": request_id,
            "_executionTerminalizing": false,
        });

        json!({
            "task_fields": task_fields,
            "victims": victims,
            "over_capacity": over_capacity,
        })
    }

    pub fn prepare_adopt(&mut self, p: &Map<String, Value>) -> Value {
        let task_id = tr_str(p, "task_id");
        if task_id.is_empty() {
            return json!({ "adopt": false });
        }
        let kind_ok = match p.get("task_kind") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty() || s == &self.kind,
            _ => false,
        };
        if !kind_ok {
            return json!({ "adopt": false });
        }
        let owner_val = p.get("owner_user_id").unwrap_or(&Value::Null);
        let owner_ok = !owner_val.is_boolean() && owner_val.as_i64().is_some_and(|n| n >= 1);
        if !owner_ok {
            return json!({ "adopt": false, "log_reason": "ownerless" });
        }
        if !tr_bool(p, "principal_valid", true) {
            return json!({ "adopt": false, "log_reason": "invalid_principal" });
        }
        let current_same = tr_bool(p, "current_same_obj", false);
        let current_other = tr_bool(p, "current_other_obj", false);
        let status = tr_str(p, "status");
        if current_other
            || is_replay_terminal(status)
            || tr_bool(p, "discarded_at", false)
            || tr_bool(p, "execution_terminalizing", false)
            || tr_bool(p, "has_terminal_candidate", false)
            || tr_bool(p, "terminal_persistence_pending", false)
        {
            return json!({ "adopt": false });
        }
        if current_same {
            return json!({ "adopt": true, "already_registered": true });
        }
        let existing: HashSet<String> = tr_string_vec(p.get("existing_keys")).into_iter().collect();
        let now = tr_f64(p, "now", 0.0);
        let mut defaults = Map::new();
        let entries: Vec<(&str, Value)> = vec![
            ("kind", Value::String(self.kind.clone())),
            ("events", Value::Array(Vec::new())),
            ("_eventBaseSeq", Value::from(0)),
            ("_eventNextSeq", Value::from(0)),
            ("status", Value::String("running".into())),
            ("result", Value::Null),
            ("error", Value::Null),
            ("artifact_quality", Value::Null),
            ("_executionTerminalizing", Value::Bool(false)),
            ("created_at", json!(now)),
            ("updated_at", json!(now)),
            ("finished_at", Value::Null),
            ("meta", Value::Object(Map::new())),
        ];
        for (k, v) in entries {
            if !existing.contains(k) {
                defaults.insert(k.to_owned(), v);
            }
        }
        self.tracked_ids.insert(task_id.to_owned());
        json!({
            "adopt": true,
            "already_registered": false,
            "defaults_patch": Value::Object(defaults),
            "reset_patch": {
                "_eventRetainedBytes": Value::Null,
                "_eventRetainedSizes": Value::Null,
            },
        })
    }

    pub fn plan_append(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let has_expected_task = tr_bool(p, "has_expected_task", false);
        let has_before_push = tr_bool(p, "has_before_push", false);
        let has_user_id = p.get("user_id").is_some_and(|v| !v.is_null());
        if has_expected_task && has_before_push {
            return Err(CoreError::value(
                "Owned replay append cannot run a persistence callback",
            ));
        }
        if !has_expected_task && has_user_id {
            return Err(CoreError::value(
                "Owned replay append requires the exact task carrier",
            ));
        }
        if has_expected_task {
            let uid = validate_positive_user_id(
                p.get("user_id").unwrap_or(&Value::Null),
                "append_event",
            )?;
            let task_uid = p.get("task_user_id").and_then(Value::as_i64);
            if !tr_bool(p, "task_matches_registered", false) || task_uid != Some(uid) {
                return Ok(json!({ "accepted": false }));
            }
        }
        let sizes: Vec<i64> = p
            .get("retained_sizes")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let existing_len = p.get("existing_len").and_then(Value::as_u64).unwrap_or(0) as usize;
        let last_event_seq = p.get("last_event_seq").and_then(Value::as_i64);
        let base_seq = tr_i64(p, "base_seq", 0);
        let hinted_next_seq = tr_i64(p, "hinted_next_seq", 0);
        let new_event_bytes = tr_i64(p, "new_event_bytes", 0);
        let win = compute_event_window_update(
            existing_len,
            last_event_seq,
            base_seq,
            hinted_next_seq,
            &sizes,
            new_event_bytes,
            self.max_events,
            self.max_event_buffer_bytes,
            self.max_event_bytes,
        );
        let clear_all = win["clear_all"].as_bool().unwrap_or(false);
        let warn_oversize = clear_all && !tr_bool(p, "event_oversize_warned", false);
        let mark_running = tr_str(p, "task_status") == "pending";
        Ok(json!({
            "accepted": true,
            "seq": win["seq"],
            "next_seq": win["next_seq"],
            "clear_all": clear_all,
            "trimmed": win["trimmed"],
            "retained_bytes": win["retained_bytes"],
            "warn_oversize": warn_oversize,
            "mark_running": mark_running,
            "updated_at": tr_f64(p, "now", 0.0),
        }))
    }

    pub fn classify_before_push_error(p: &Map<String, Value>) -> Value {
        let exc_type = tr_str(p, "exc_type");
        if exc_type == "EventDeliveryCancelled" {
            return json!({ "action": "cancelled" });
        }
        let event_type = tr_opt_str(p, "event_type").unwrap_or("");
        let is_term = is_replay_terminal(event_type);
        let has_attempt = tr_bool(p, "has_attempt_id", false);
        if is_term || has_attempt {
            let exc_str = tr_str(p, "exc_str");
            let is_stale = exc_type == "EventDeliveryRevoked"
                || exc_str.ends_with(STALE_ATTEMPT_REJECTION_SUFFIX);
            let detail = persistence_failure_detail(
                exc_type,
                exc_str,
                tr_opt_str(p, "code"),
                p.get("retryable"),
                p.get("retry_after_ms"),
                tr_opt_str(p, "operation_id"),
            );
            return json!({
                "action": "withhold",
                "is_stale": is_stale,
                "detail": detail,
                "withheld_at": tr_f64(p, "now", 0.0),
                "withheld_count": tr_i64(p, "prev_withheld_count", 0) + 1,
            });
        }
        json!({ "action": "continue_push" })
    }

    pub fn plan_finish_begin(&self, p: &Map<String, Value>) -> Value {
        let task_exists = tr_bool(p, "task_exists", false);
        let expected_matches = tr_bool(p, "expected_matches", true);
        let status = tr_str(p, "status");
        let terminalizing = tr_bool(p, "execution_terminalizing", false);
        if !task_exists || !expected_matches || is_replay_terminal(status) || terminalizing {
            return json!({ "claim": false });
        }
        let abort_requested = tr_bool(p, "abort_requested", false);
        let has_envelope = tr_bool(p, "has_envelope", false);
        let requested_outcome = if abort_requested && !has_envelope {
            "cancelled"
        } else if has_envelope {
            "failed"
        } else {
            "completed"
        };
        let run_commit = tr_bool(p, "has_commit_result", false)
            && requested_outcome == "completed"
            && !tr_bool(p, "has_pending_candidate", false);
        json!({
            "claim": true,
            "requested_outcome": requested_outcome,
            "run_commit": run_commit,
        })
    }

    pub fn plan_finish_commit(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let stage = tr_opt_str(p, "stage").unwrap_or("prepare");
        let registered = tr_bool(p, "task_registered", false);
        let status = tr_str(p, "status");
        if stage == "apply" {
            if is_replay_terminal(status) {
                return Ok(json!({ "apply": false, "emit_event": false }));
            }
            let pending_matches = tr_bool(p, "pending_matches", false);
            if !registered && !pending_matches {
                return Ok(json!({ "apply": false, "emit_event": false }));
            }
            return Ok(json!({ "apply": true, "emit_event": registered }));
        }
        if !registered || is_replay_terminal(status) {
            return Ok(json!({ "proceed": false }));
        }
        let has_pending = tr_bool(p, "has_pending_candidate", false);
        let has_persist = tr_bool(p, "has_terminal_persist", false);
        if has_pending && !has_persist {
            return Err(CoreError::runtime(
                "Pending terminal persistence requires its durability port",
            ));
        }
        if has_pending {
            return Ok(json!({ "proceed": true, "use_pending": true }));
        }
        let final_status = resolve_terminal_status(
            tr_bool(p, "abort_requested", false),
            tr_bool(p, "settled_cancelled", false),
            tr_bool(p, "has_envelope", false),
        );
        let quality = match p.get("degraded").and_then(Value::as_bool) {
            Some(d) => json!({
                "degraded": d,
                "reason": tr_str(p, "degraded_reason"),
            }),
            None => p.get("existing_quality").cloned().unwrap_or(Value::Null),
        };
        Ok(json!({
            "proceed": true,
            "use_pending": false,
            "final_status": final_status,
            "quality": quality,
            "finished_at": tr_f64(p, "now", 0.0),
        }))
    }

    pub fn plan_mark_running(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let fields = tr_string_vec(p.get("fields"));
        validate_custom_fields(&fields, &[])?;
        let status = tr_str(p, "status");
        let allow = tr_bool(p, "task_exists", false)
            && matches!(status, "pending" | "running")
            && !tr_bool(p, "execution_terminalizing", false);
        Ok(json!({
            "allow": allow,
            "updated_at": tr_f64(p, "now", 0.0),
        }))
    }

    pub fn plan_update_fields(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let fields = tr_string_vec(p.get("fields"));
        let remove_fields = tr_string_vec(p.get("remove_fields"));
        validate_custom_fields(&fields, &remove_fields)?;
        let status = tr_str(p, "status");
        let status_ok = match p.get("only_if_status") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s == status,
            Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(status)),
            _ => false,
        };
        let allow = tr_bool(p, "task_exists", false) && status_ok;
        Ok(json!({
            "allow": allow,
            "updated_at": tr_f64(p, "now", 0.0),
        }))
    }

    pub fn plan_abort_owned(&self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let uid =
            validate_positive_user_id(p.get("user_id").unwrap_or(&Value::Null), "abort_owned")?;
        let task_uid = p.get("task_user_id").and_then(Value::as_i64);
        let status = tr_str(p, "status");
        let allow = tr_bool(p, "task_exists", false)
            && task_uid == Some(uid)
            && tr_bool(p, "expected_matches", true)
            && !is_replay_terminal(status)
            && !tr_bool(p, "execution_terminalizing", false);
        if !allow {
            return Ok(json!({ "allow": false }));
        }
        let mut patch = Map::new();
        if let Some(src) = p.get("source").filter(|v| !v.is_null()) {
            let already_aborted = tr_bool(p, "already_aborted", false);
            let abort_event_set = tr_bool(p, "abort_event_set", false);
            if !already_aborted && !abort_event_set {
                if let Some(r) = tr_opt_str(p, "reason").filter(|s| !s.is_empty()) {
                    patch.insert("_abort_reason".into(), Value::String(r.to_owned()));
                    if let Some(rd) = tr_opt_str(p, "reason_detail").filter(|s| !s.is_empty()) {
                        patch.insert("_abortReasonDetail".into(), Value::String(rd.to_owned()));
                    }
                }
            }
            patch.insert("aborted".into(), Value::Bool(true));
            if !tr_bool(p, "has_abort_timestamp", false) {
                patch.insert("_abort_timestamp".into(), json!(tr_f64(p, "now", 0.0)));
            }
            if !tr_bool(p, "has_abort_source", false) {
                let s = src.as_str().filter(|s| !s.is_empty()).unwrap_or("unknown");
                patch.insert("_abortSource".into(), Value::String(s.to_owned()));
            }
        }
        Ok(json!({ "allow": true, "field_patch": Value::Object(patch) }))
    }

    pub fn plan_remove_owned(&mut self, p: &Map<String, Value>) -> Result<Value, CoreError> {
        let uid =
            validate_positive_user_id(p.get("user_id").unwrap_or(&Value::Null), "remove_owned")?;
        let task_uid = p.get("task_user_id").and_then(Value::as_i64);
        if !tr_bool(p, "task_exists", false)
            || task_uid != Some(uid)
            || tr_bool(p, "execution_terminalizing", false)
            || tr_bool(p, "finalize_started_at", false)
            || tr_bool(p, "terminal_persistence_pending", false)
        {
            return Ok(json!({ "action": "noop" }));
        }
        if tr_bool(p, "session_dispatch_started", false)
            && !tr_bool(p, "session_is_terminal", false)
        {
            return Ok(json!({ "action": "abort_only" }));
        }
        self.tracked_ids.remove(tr_str(p, "task_id"));
        Ok(json!({ "action": "remove" }))
    }

    pub fn plan_poll(&self, p: &Map<String, Value>) -> Value {
        let stage = tr_opt_str(p, "stage").unwrap_or("pre");
        if stage == "extras" {
            let extras = build_poll_extras(
                tr_str(p, "task_id"),
                p.get("worker_observation").and_then(Value::as_object),
                p.get("created_at"),
                p.get("updated_at"),
                p.get("finished_at"),
                tr_opt_str(p, "request_id"),
                tr_bool(p, "terminal", false),
                p.get("artifact_quality"),
            );
            return Value::Object(extras);
        }
        let retry_persist = tr_bool(p, "has_terminal_persist", false)
            && tr_bool(p, "terminal_persistence_pending", false)
            && tr_bool(p, "has_terminal_candidate", false);
        let stall_reap = evaluate_stall_reap(
            self.stall_timeout,
            tr_str(p, "status"),
            tr_f64(p, "updated_at", 0.0),
            tr_f64(p, "created_at", 0.0),
            tr_f64(p, "now", 0.0),
            &self.kind,
            &self.error_source,
        );
        json!({
            "retry_persist": retry_persist,
            "stall_reap": stall_reap,
        })
    }

    pub fn cleanup_stale(&mut self, p: &Map<String, Value>) -> Value {
        self.sync_live_ids(p.get("live_task_ids"));
        let ttl = p.get("max_age").and_then(Value::as_f64).unwrap_or(self.ttl);
        let now = tr_f64(p, "now", 0.0);
        let candidates = parse_candidates(p.get("candidates"));
        let expired = select_ttl_expired(&candidates, now, ttl);
        for tid in &expired {
            self.tracked_ids.remove(tid);
        }
        json!({ "expired": expired })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_window_trims_to_byte_and_count_caps() {
        let res =
            compute_event_window_update(3, Some(2), 0, 3, &[100, 200, 300], 250, 10, 500, 1000);
        assert_eq!(res["seq"], json!(3));
        assert_eq!(res["trimmed"], json!(3));
        assert_eq!(res["retained_bytes"], json!(250));
    }

    #[test]
    fn event_window_keeps_newest_even_above_buffer_cap() {
        let res = compute_event_window_update(2, Some(1), 0, 2, &[100, 200], 600, 10, 500, 1000);
        assert_eq!(res["trimmed"], json!(2));
        assert_eq!(res["retained_bytes"], json!(600));
        assert_eq!(res["clear_all"], json!(false));
    }

    #[test]
    fn rejects_runtime_owned_custom_fields() {
        let err = validate_custom_fields(&["status".into(), "ok".into()], &[]).unwrap_err();
        assert!(err.message.contains("status"));
    }
}
