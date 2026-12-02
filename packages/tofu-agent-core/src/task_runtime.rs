//! Pure-Rust TaskRuntime policies, retention accounting, event window trimming,
//! terminal event assembly, poll projection, and eviction selection.
//!
//! Mirrors `lib/agent_core/task_runtime_policy.py` and pure domain logic in
//! `lib/agent_core/task_runtime.py`.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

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
