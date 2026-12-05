//! Pure-Rust Wave 14D Group 4A engine ops:
//! - `turn_trace.*` (`turn_trace.py`): row filtering/dedup, status/projection merge, summary/lead log formatting
//! - `model_and_replay.*` (`model_replay.py`, `durable_chat_replay.py`, `model_config.py`):
//!   consolidated policy witnesses, restore preflight, context activity scan, rebind proof validation,
//!   diagnostic log formatting, durable replay validation/planning, model_config reconcile/stamp planning
//! - `request_inspector.*` & `snapshot_delta.*` (`request_inspector.py`, `request_inspector_history.py`,
//!   `snapshot_delta.py` safe subset): event page filtering, archive chunk shaping, conv wire entry building,
//!   cache eviction selection, history accept/sort, lineage delta restoration & snapshot rebuild.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::model_and_replay::{
    apply_chat_mode, first_changed_header, normalize_chat_mode, policy_fields_vec,
    sha256_canonical_digest, ROUTE_FIELDS,
};
use crate::native_runtime::py_json_dumps;
use crate::request_inspector::{canonical_json, fold_conv_wire_assemble};

fn py_truthy(v: &Value) -> bool {
    crate::native_runtime::py_truthy(Some(v))
}

fn strict_i64(v: &Value) -> Option<i64> {
    crate::native_runtime::strict_i64(Some(v))
}

const JS_MAX_SAFE_INT: i64 = 9_007_199_254_740_991; // (1 << 53) - 1

const TRACE_SOURCES: &[&str] = &[
    "event-log",
    "live-projection",
    "turn-snapshot",
    "attempt-receipts",
];

const TRACE_TERMINAL_TYPES: &[&str] = &["done", "error", "aborted", "interrupted"];

const TRACE_PAYLOAD_TYPES: &[&str] = &[
    "round_start",
    "round_end",
    "phase",
    "tool_start",
    "tool_progress",
    "tool_result",
    "tool_complete",
    "workspace_admission_wait",
    "compaction",
    "compaction_done",
    "write_approval_request",
    "round_usage",
    "retry_reset",
    "model_fallback",
    "model_request_start",
    "model_request_complete",
    "step_start",
    "step_complete",
    "memory_prefetch",
    "done",
    "error",
    "aborted",
    "interrupted",
];

const SNAPSHOT_TYPE: &str = "messages_snapshot";
const WIRE_PROJECTION_TYPE: &str = "tool_wire_projection";
const DELTA_MARKER: &str = "prefixLen";
const SNAPSHOT_DELTA_VERSION_MARKER: &str = "snapshotDeltaVersion";
const SNAPSHOT_DELTA_VERSION: i64 = 2;

const REPLAY_CLEAR_KEYS: &[&str] = &[
    "_goalWorkerState",
    "_modelReplayBase",
    "_modelReplayHistoryProof",
    "_modelReplayProofEligible",
    "_modelReplayProofPin",
    "_modelReplayToolLatch",
    "_modelReplayProtectedCount",
    "_modelReplayPolicyFields",
    "_modelReplayPolicyDrift",
    "_modelReplayHistoryHeaders",
    "_contextLastModelActivityAtMs",
];

fn as_i64_loose(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn as_opt_i64_strict(v: Option<&Value>) -> Option<i64> {
    v.and_then(strict_i64)
}

fn activity_timestamp_ms(v: Option<&Value>) -> i64 {
    match as_opt_i64_strict(v) {
        Some(n) if n > 0 && n <= JS_MAX_SAFE_INT => n,
        _ => 0,
    }
}

fn matches_any_prefix(s: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|p| !p.is_empty() && s.starts_with(p))
}

fn string_set_or_default(val: Option<&Value>, defaults: &[&str]) -> HashSet<String> {
    match val.and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        None => defaults.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn string_vec_or_default(val: Option<&Value>, defaults: &[&str]) -> Vec<String> {
    match val.and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        None => defaults.iter().map(|s| (*s).to_string()).collect(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  1. turn_trace.*
// ═══════════════════════════════════════════════════════════════════════════

fn turn_trace_filter_and_dedup_rows(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("page");
    let payload_types = string_set_or_default(payload.get("payload_types"), TRACE_PAYLOAD_TYPES);
    let terminal_types = string_set_or_default(payload.get("terminal_types"), TRACE_TERMINAL_TYPES);
    let flow_prefixes = string_vec_or_default(payload.get("flow_prefixes"), &["flow_"]);

    match mode {
        "page" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let is_boundary = payload
                .get("is_boundary")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut known: HashSet<i64> = payload
                .get("existing_ids")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(strict_i64).collect())
                .unwrap_or_default();

            let mut out: Vec<Value> = Vec::with_capacity(rows.len());
            let mut last_seq: Option<i64> = None;

            for row in rows {
                let Some(obj) = row.as_object() else {
                    continue;
                };
                let seq = as_i64_loose(obj.get("sequence"));
                last_seq = Some(seq);
                let ev_obj = obj
                    .get("event")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let event_type = ev_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let ts_ms = as_i64_loose(obj.get("created_at_ms"));

                if is_boundary {
                    if known.contains(&seq) {
                        continue;
                    }
                    let kept_payload = if terminal_types.contains(&event_type) {
                        Value::Object(ev_obj)
                    } else {
                        json!({})
                    };
                    out.push(json!({
                        "event_id": seq,
                        "type": event_type,
                        "payload": kept_payload,
                        "ts_ms": ts_ms,
                    }));
                    known.insert(seq);
                } else if event_type == "delta"
                    || payload_types.contains(&event_type)
                    || matches_any_prefix(&event_type, &flow_prefixes)
                {
                    let projected_payload = if event_type == "delta" {
                        json!({})
                    } else {
                        Value::Object(ev_obj)
                    };
                    out.push(json!({
                        "event_id": seq,
                        "type": event_type,
                        "payload": projected_payload,
                        "ts_ms": ts_ms,
                    }));
                }
            }

            if payload
                .get("sort")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                out.sort_by_key(|r| as_i64_loose(r.get("event_id")));
            }

            Ok(json!({
                "rows": out,
                "last_sequence": last_seq,
                "scanned": rows.len(),
            }))
        }
        "exported" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut rows: Vec<Value> = Vec::with_capacity(events.len());
            for item in events {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(seq) = as_opt_i64_strict(obj.get("seq")) else {
                    continue;
                };
                let ts_ms = as_opt_i64_strict(obj.get("timestamp_ms")).unwrap_or(0);
                if ts_ms <= 0 {
                    continue;
                }
                let ev_obj = obj
                    .get("event")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let event_type = ev_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !(event_type == "delta"
                    || payload_types.contains(&event_type)
                    || matches_any_prefix(&event_type, &flow_prefixes))
                {
                    continue;
                }
                let projected_payload = if event_type == "delta" {
                    json!({})
                } else {
                    Value::Object(ev_obj)
                };
                rows.push(json!({
                    "event_id": seq,
                    "type": event_type,
                    "payload": projected_payload,
                    "ts_ms": ts_ms,
                }));
            }
            rows.sort_by_key(|r| as_i64_loose(r.get("event_id")));
            let resolved_now_ms = match as_opt_i64_strict(payload.get("now_ms")) {
                Some(n) => n,
                None => {
                    let mut last_terminal: Option<i64> = None;
                    for r in &rows {
                        let t = r.get("type").and_then(Value::as_str).unwrap_or("");
                        if terminal_types.contains(t) {
                            last_terminal = Some(as_i64_loose(r.get("ts_ms")));
                        }
                    }
                    last_terminal.unwrap_or_else(|| {
                        rows.last()
                            .map(|r| as_i64_loose(r.get("ts_ms")))
                            .unwrap_or(0)
                    })
                }
            };
            Ok(json!({
                "rows": rows,
                "now_ms": resolved_now_ms,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown turn_trace.filter_and_dedup_rows mode: {other}"
        ))),
    }
}

fn turn_trace_merge_status_projection(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;
    let contract_version = as_opt_i64_strict(payload.get("contract_version")).unwrap_or(2);

    match mode {
        "task_status_history" => {
            let max_entries = payload
                .get("max_entries")
                .and_then(Value::as_u64)
                .unwrap_or(256) as usize;
            let dropped_in = as_i64_loose(payload.get("dropped_count")).max(0);
            let Some(history) = payload.get("history").and_then(Value::as_array) else {
                return Ok(json!({
                    "history": [],
                    "dropped": dropped_in,
                }));
            };
            let start = history.len().saturating_sub(max_entries);
            let detached: Vec<Value> = history[start..]
                .iter()
                .filter(|e| e.is_object())
                .cloned()
                .collect();
            let dropped = dropped_in + (history.len().saturating_sub(detached.len())) as i64;
            Ok(json!({
                "history": detached,
                "dropped": dropped,
            }))
        }
        "project_running" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let mut next_projection = payload
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut previous: Option<Map<String, Value>> = next_projection
                .get("timingTrace")
                .and_then(Value::as_object)
                .cloned();
            if let Some(ref prev) = previous {
                let prev_tid = prev.get("taskId").and_then(Value::as_str).unwrap_or("");
                if prev_tid != task_id {
                    next_projection.remove("timingTrace");
                    previous = None;
                }
            }
            let history = payload
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let dropped = as_i64_loose(payload.get("dropped")).max(0);
            if history.is_empty() && dropped == 0 {
                return Ok(json!({
                    "changed": false,
                    "projection": next_projection,
                    "trace": Value::Null,
                    "source": Value::Null,
                }));
            }
            let mut trace = previous.unwrap_or_default();
            trace.insert("version".into(), json!(contract_version));
            trace.insert("taskId".into(), json!(task_id));
            trace.insert("running".into(), json!(true));
            trace.insert("status".into(), json!("running"));
            trace.insert("statusHistory".into(), Value::Array(history));
            if dropped > 0 {
                trace.insert("statusDroppedCount".into(), json!(dropped));
            }
            let source = trace
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("live-projection")
                .to_string();
            Ok(json!({
                "changed": true,
                "projection": next_projection,
                "trace": trace,
                "source": source,
            }))
        }
        "finalize" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let read_failed = payload
                .get("read_failed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next_projection = payload
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut document = payload
                .get("document")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !py_truthy(document.get("eventsAvailable").unwrap_or(&Value::Null)) {
                return Ok(json!({
                    "available": false,
                    "projection": next_projection,
                }));
            }
            if let Some(prev_trace) = next_projection
                .get("timingTrace")
                .and_then(Value::as_object)
            {
                let prev_tid = prev_trace
                    .get("taskId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if prev_tid == task_id {
                    if let Some(obs) = prev_trace
                        .get("clientObservations")
                        .and_then(Value::as_array)
                    {
                        document.insert("clientObservations".into(), Value::Array(obs.clone()));
                    }
                    if let Some(obs_dropped) = prev_trace.get("clientObservationDroppedCount") {
                        if py_truthy(obs_dropped) {
                            let val = as_i64_loose(Some(obs_dropped)).max(0);
                            document.insert("clientObservationDroppedCount".into(), json!(val));
                        }
                    }
                }
            }
            document.insert("running".into(), json!(false));
            document.insert("source".into(), json!("turn-snapshot"));
            document.insert("eventLogAvailable".into(), json!(!read_failed));
            Ok(json!({
                "available": true,
                "projection": next_projection,
                "document": document,
                "source": "turn-snapshot",
            }))
        }
        "read_persisted" => {
            let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
            let Some(result_obj) = payload.get("result").and_then(Value::as_object) else {
                return Ok(json!({"found": false}));
            };
            let Some(trace_obj) = result_obj.get("timingTrace").and_then(Value::as_object) else {
                return Ok(json!({"found": false}));
            };
            let mut doc = trace_obj.clone();
            let has_evidence = py_truthy(doc.get("eventsAvailable").unwrap_or(&Value::Null))
                || doc.get("summary").is_some_and(Value::is_object)
                || py_truthy(doc.get("spans").unwrap_or(&Value::Null))
                || py_truthy(doc.get("statusHistory").unwrap_or(&Value::Null))
                || py_truthy(doc.get("clientObservations").unwrap_or(&Value::Null))
                || doc.get("tStart").is_some_and(|v| !v.is_null());
            doc.insert("version".into(), json!(contract_version));
            doc.insert("taskId".into(), json!(task_id));
            doc.insert("eventsAvailable".into(), json!(has_evidence));
            doc.insert("eventLogAvailable".into(), json!(false));
            let raw_source = doc
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("attempt-receipts");
            let source = if TRACE_SOURCES.contains(&raw_source) {
                raw_source
            } else {
                "attempt-receipts"
            };
            Ok(json!({
                "found": true,
                "document": doc,
                "source": source,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown turn_trace.merge_status_projection mode: {other}"
        ))),
    }
}

fn turn_trace_format_trace_summary_logs(payload: &Value) -> RpcResult<Value> {
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
    let logged = payload.get("logged").unwrap_or(&Value::Null);
    let is_lead = payload
        .get("is_lead")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let doc = payload
        .get("document")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let ledger = payload
        .get("ledger")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let read_failed =
        doc.get("coverageReason").and_then(Value::as_str) == Some("event-read-failed");
    if logged == &Value::Bool(true) || (read_failed && py_truthy(logged)) {
        return Ok(json!({"skip": true}));
    }

    let new_logged_value = if read_failed {
        json!("event-read-failed")
    } else {
        json!(true)
    };
    let tid_disp = if task_id.is_empty() { "-" } else { task_id };
    let conv_disp = if conv_id.is_empty() { "-" } else { conv_id };
    let status_raw = doc.get("status").and_then(Value::as_str).unwrap_or("");
    let status_disp = if status_raw.is_empty() {
        "-"
    } else {
        status_raw
    };
    let cov_raw = doc.get("coverage").and_then(Value::as_str).unwrap_or("");
    let cov_disp = if cov_raw.is_empty() { "-" } else { cov_raw };

    if read_failed {
        let log_message = format!(
            "[TurnTraceSummary] task={tid_disp} conv={conv_disp} status={status_disp} coverage={cov_disp} coverageReason=event-read-failed"
        );
        return Ok(json!({
            "skip": false,
            "read_failed": true,
            "new_logged_value": new_logged_value,
            "log_message": log_message,
            "lead_summary": Value::Null,
            "lead_rounds": Value::Null,
        }));
    }

    let summary = doc
        .get("summary")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let ms = |k: &str| as_i64_loose(summary.get(k));
    let rounds = as_i64_loose(ledger.get("rounds"));

    let log_message = format!(
        "[TurnTraceSummary] task={tid_disp} conv={conv_disp} status={status_disp} \
totalMs={} llmMs={} toolMs={} waitMs={} admissionWaitMs={} retryWaitMs={} \
compactionMs={} approvalWaitMs={} unattributedMs={} ttftMs={} \
rounds={rounds} spawnWaitMs={} flowStepMs={} orchestrationMs={} \
startupMs={} roundPrepMs={} roundSettleMs={} finalizeMs={} \
failedAttemptMs={} coverage={cov_disp}",
        ms("totalMs"),
        ms("llmMs"),
        ms("toolMs"),
        ms("waitMs"),
        ms("admissionWaitMs"),
        ms("retryWaitMs"),
        ms("compactionMs"),
        ms("approvalWaitMs"),
        ms("unattributedMs"),
        ms("ttftMs"),
        ms("spawnWaitMs"),
        ms("flowStepMs"),
        ms("orchestrationMs"),
        ms("startupMs"),
        ms("roundPrepMs"),
        ms("roundSettleMs"),
        ms("finalizeMs"),
        ms("failedAttemptMs"),
    );

    let (lead_summary, lead_rounds) = if is_lead {
        let mut clean_summary = Map::new();
        for (k, v) in &summary {
            if k != "overBudget" {
                clean_summary.insert(k.clone(), v.clone());
            }
        }
        let cov_reason = doc
            .get("coverageReason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let ls = json!({
            "task": task_id,
            "conv": conv_id,
            "turn": turn_id,
            "status": status_raw,
            "coverage": cov_raw,
            "coverageReason": cov_reason,
            "rounds": ledger.get("rounds").cloned().unwrap_or_else(|| json!(0)),
            "summary": clean_summary,
        });
        let lr = match ledger.get("roundAggregates").and_then(Value::as_object) {
            Some(ra) if !ra.is_empty() => {
                let mut m = Map::new();
                m.insert("task".into(), json!(task_id));
                m.insert("conv".into(), json!(conv_id));
                m.insert("turn".into(), json!(turn_id));
                for (k, v) in ra {
                    m.insert(k.clone(), v.clone());
                }
                Value::Object(m)
            }
            _ => Value::Null,
        };
        (ls, lr)
    } else {
        (Value::Null, Value::Null)
    };

    Ok(json!({
        "skip": false,
        "read_failed": false,
        "new_logged_value": new_logged_value,
        "log_message": log_message,
        "lead_summary": lead_summary,
        "lead_rounds": lead_rounds,
    }))
}

pub fn dispatch_turn_trace(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "turn_trace.filter_and_dedup_rows" => Ok(Some(turn_trace_filter_and_dedup_rows(payload)?)),
        "turn_trace.merge_status_projection" => {
            Ok(Some(turn_trace_merge_status_projection(payload)?))
        }
        "turn_trace.format_trace_summary_logs" => {
            Ok(Some(turn_trace_format_trace_summary_logs(payload)?))
        }
        _ => Ok(None),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  2. model_and_replay.*
// ═══════════════════════════════════════════════════════════════════════════

fn compute_policy_witness_bundle(
    config: &Value,
    tool_replay_projection_version: i64,
    normalized_context_flags: &Value,
    is_opus_47: bool,
) -> Value {
    let fields = policy_fields_vec(
        config,
        tool_replay_projection_version,
        normalized_context_flags,
    );
    let policy_digest = sha256_canonical_digest(&fields);

    let route_set: HashSet<&str> = ROUTE_FIELDS.iter().copied().collect();
    let cfg_obj = config.as_object();
    let mut portable_cfg = Map::new();
    if let Some(map) = cfg_obj {
        for (k, v) in map {
            if !route_set.contains(k.as_str()) {
                portable_cfg.insert(k.clone(), v.clone());
            }
        }
    }
    let portable_fields = policy_fields_vec(
        &Value::Object(portable_cfg),
        tool_replay_projection_version,
        normalized_context_flags,
    );
    let portable_digest = sha256_canonical_digest(&portable_fields);

    let thinking_disabled =
        cfg_obj.and_then(|m| m.get("thinkingEnabled")) == Some(&Value::Bool(false));
    let eff_depth = cfg_obj
        .and_then(|m| m.get("thinkingDepth"))
        .filter(|v| py_truthy(v))
        .or_else(|| cfg_obj.and_then(|m| m.get("defaultThinkingDepth")))
        .and_then(Value::as_str)
        .unwrap_or("");

    let effort_digest = if !is_opus_47 || thinking_disabled || eff_depth == "off" {
        String::new()
    } else {
        let mut effort_cfg = Map::new();
        if let Some(map) = cfg_obj {
            for (k, v) in map {
                if k != "thinkingDepth" && k != "defaultThinkingDepth" {
                    effort_cfg.insert(k.clone(), v.clone());
                }
            }
        }
        let effort_fields = policy_fields_vec(
            &Value::Object(effort_cfg),
            tool_replay_projection_version,
            normalized_context_flags,
        );
        sha256_canonical_digest(&effort_fields)
    };

    json!({
        "policy_fields": fields,
        "policy_witness": policy_digest,
        "portable_policy_witness": portable_digest,
        "effort_policy_witness": effort_digest,
    })
}

fn has_resume_data_local(cfg: &Map<String, Value>) -> bool {
    cfg.get("checkpointToolRounds").is_some_and(py_truthy)
        || cfg.get("contentPrefix").is_some_and(py_truthy)
        || cfg.get("resumePrefill").is_some_and(py_truthy)
        || cfg.get("_resumeSource").is_some_and(py_truthy)
}

fn supports_prefix_restore_local(cfg: &Map<String, Value>, has_validated_context: bool) -> bool {
    let flow = cfg.get("flowId").is_some_and(py_truthy)
        || cfg.get("flowBuiltin").is_some_and(py_truthy)
        || cfg.get("flowDefinition").is_some_and(py_truthy);
    if flow {
        return false;
    }
    if cfg.get("toolHistory").is_some_and(py_truthy) {
        return false;
    }
    if cfg.get("autopilot").is_some_and(py_truthy) {
        return has_validated_context;
    }
    true
}

fn replay_compute_all_policy_witnesses(payload: &Value) -> RpcResult<Value> {
    let empty = Value::Object(Map::new());
    let config = payload.get("config").unwrap_or(&empty);
    let ver = as_opt_i64_strict(payload.get("tool_replay_projection_version")).unwrap_or(3);
    let norm = payload.get("normalized_context_flags").unwrap_or(&empty);
    let is_opus_47 = payload
        .get("is_opus_47")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(compute_policy_witness_bundle(config, ver, norm, is_opus_47))
}

fn replay_restore_prefix_preflight(payload: &Value) -> RpcResult<Value> {
    let empty_map = Map::new();
    let cfg_obj = payload
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let cfg_val = Value::Object(cfg_obj.clone());
    let rows_len = payload.get("rows_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    let has_validated = payload
        .get("has_validated_context")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_turn_witnesses = payload
        .get("max_turn_witnesses")
        .and_then(Value::as_u64)
        .unwrap_or(10_000) as usize;
    let prospective_resume = payload
        .get("prospective_resume")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let detached = payload
        .get("detached")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let target_has_projection = payload
        .get("target_has_projection")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if rows_len == 0 {
        return Ok(json!({
            "clear_keys": REPLAY_CLEAR_KEYS,
            "proceed": false,
            "status": "empty_history",
            "resume": false,
            "witnesses": Value::Null,
            "need_turn_witnesses": false,
            "need_activity_scan": false,
        }));
    }
    if !has_validated && rows_len > max_turn_witnesses {
        return Ok(json!({
            "clear_keys": REPLAY_CLEAR_KEYS,
            "proceed": false,
            "status": "over_budget",
            "resume": false,
            "witnesses": Value::Null,
            "need_turn_witnesses": false,
            "need_activity_scan": !detached,
        }));
    }

    let ver = as_opt_i64_strict(payload.get("tool_replay_projection_version")).unwrap_or(3);
    let empty = Value::Object(Map::new());
    let norm = payload.get("normalized_context_flags").unwrap_or(&empty);
    let is_opus_47 = payload
        .get("is_opus_47")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let witnesses = compute_policy_witness_bundle(&cfg_val, ver, norm, is_opus_47);

    if !supports_prefix_restore_local(cfg_obj, has_validated) {
        return Ok(json!({
            "clear_keys": REPLAY_CLEAR_KEYS,
            "proceed": false,
            "status": "unsupported_mode",
            "resume": false,
            "witnesses": witnesses,
            "need_turn_witnesses": !has_validated,
            "need_activity_scan": !detached,
        }));
    }

    let resume = prospective_resume || has_resume_data_local(cfg_obj);
    if !resume && target_has_projection {
        return Ok(json!({
            "clear_keys": REPLAY_CLEAR_KEYS,
            "proceed": false,
            "status": "resume_target",
            "resume": false,
            "witnesses": witnesses,
            "need_turn_witnesses": !has_validated,
            "need_activity_scan": !detached,
        }));
    }
    if detached && !has_validated {
        return Ok(json!({
            "clear_keys": REPLAY_CLEAR_KEYS,
            "proceed": false,
            "status": "cold",
            "resume": resume,
            "witnesses": witnesses,
            "need_turn_witnesses": true,
            "need_activity_scan": false,
        }));
    }

    Ok(json!({
        "clear_keys": REPLAY_CLEAR_KEYS,
        "proceed": true,
        "status": "cold",
        "resume": resume,
        "witnesses": witnesses,
        "need_turn_witnesses": !has_validated,
        "need_activity_scan": !detached,
    }))
}

fn replay_scan_context_activity(payload: &Value) -> RpcResult<Value> {
    let mut activity = activity_timestamp_ms(payload.get("current_activity"));
    if let Some(rows) = payload.get("rows").and_then(Value::as_array) {
        let last_idx = rows.len().saturating_sub(1);
        for (idx, row) in rows.iter().enumerate() {
            let Some(obj) = row.as_object() else {
                continue;
            };
            if obj.get("actor").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let proj = obj.get("projection").and_then(Value::as_object);
            if idx == last_idx {
                let has_any = proj.is_some_and(|p| {
                    p.get("content").is_some_and(py_truthy)
                        || p.get("toolRounds").is_some_and(py_truthy)
                        || p.get("apiRounds").is_some_and(py_truthy)
                });
                if !has_any {
                    continue;
                }
            }
            activity = activity.max(activity_timestamp_ms(obj.get("updatedAt")));
        }
    }

    let mut legacy_turn_id: Option<String> = None;
    if let Some(cached) = payload.get("cached").and_then(Value::as_object) {
        let stamp = activity_timestamp_ms(cached.get("lastModelActivityAtMs"));
        if stamp == 0 && activity == 0 {
            if let Some(last_witness) = cached
                .get("turns")
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(Value::as_array)
            {
                if last_witness.len() == 2 {
                    if let Some(tid) = last_witness[0].as_str() {
                        legacy_turn_id = Some(tid.to_string());
                    }
                }
            }
        }
        activity = activity.max(stamp);
    }

    if let Some(legacy_row) = payload.get("legacy_row").and_then(Value::as_object) {
        if legacy_row.get("actor").and_then(Value::as_str) == Some("assistant") {
            activity = activity.max(activity_timestamp_ms(legacy_row.get("updatedAt")));
        }
    }

    Ok(json!({
        "activity_ms": activity,
        "legacy_turn_id": legacy_turn_id,
    }))
}

fn replay_validate_rebind_proof(payload: &Value) -> RpcResult<Value> {
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("precheck");
    let conv_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let input_turn_id = payload.get("input_turn_id");
    let input_prefix: String = input_turn_id
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(8)
        .collect();

    match stage {
        "precheck" => {
            let Some(pin) = payload.get("pin").and_then(Value::as_object) else {
                return Ok(json!({"action": "skip"}));
            };
            if !payload
                .get("has_history_proof")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Ok(json!({"action": "skip"}));
            }
            let revision = payload.get("revision").unwrap_or(&Value::Null);
            let status = if input_turn_id.is_none_or(Value::is_null) || revision.is_null() {
                Some("input_unsettled")
            } else if input_turn_id != pin.get("inputTurnId") {
                Some("input_not_pinned")
            } else if Some(revision) == pin.get("inputRevision") {
                Some("unchanged")
            } else {
                None
            };
            if let Some(st) = status {
                return Ok(json!({
                    "action": "done",
                    "status": st,
                    "log_message": format!("[ModelReplay] conv={conv_id} proof={st} input={input_prefix}"),
                }));
            }
            Ok(json!({
                "action": "fetch_context",
                "target_turn_id": pin.get("targetTurnId").cloned().unwrap_or(Value::Null),
            }))
        }
        "verify" => {
            let Some(pin) = payload.get("pin").and_then(Value::as_object) else {
                return Ok(json!({
                    "status": "unavailable",
                    "rebound": false,
                    "log_message": format!("[ModelReplay] conv={conv_id} proof=unavailable input={input_prefix}"),
                }));
            };
            let supported = payload
                .get("context_supported")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !supported {
                return Ok(json!({
                    "status": "unavailable",
                    "rebound": false,
                    "log_message": format!("[ModelReplay] conv={conv_id} proof=unavailable input={input_prefix}"),
                }));
            }
            let last_turn_id = payload.get("last_turn_id");
            let has_input_row = payload
                .get("has_input_row")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rows_nonempty = payload
                .get("rows_nonempty")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let fingerprint = payload
                .get("fingerprint")
                .and_then(Value::as_str)
                .unwrap_or("");
            let pin_history = pin.get("history").and_then(Value::as_str).unwrap_or("");
            let status = if !rows_nonempty
                || last_turn_id != pin.get("targetTurnId")
                || !has_input_row
                || fingerprint != pin_history
            {
                "history_changed"
            } else if payload.get("input_row_revision") != payload.get("revision") {
                "input_changed"
            } else if !payload
                .get("view_carries")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                "view_mismatch"
            } else {
                "rebound"
            };
            Ok(json!({
                "status": status,
                "rebound": status == "rebound",
                "log_message": format!("[ModelReplay] conv={conv_id} proof={status} input={input_prefix}"),
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown replay_validate_rebind_proof stage: {other}"
        ))),
    }
}

fn replay_format_diagnostic_logs(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;
    let conv_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    match mode {
        "history_change" => {
            let Some(recorded) = payload.get("recorded").and_then(Value::as_array) else {
                return Ok(json!({
                    "level": "warning",
                    "message": format!(
                        "[ModelReplay] conv={conv_id} restore=history_changed first_changed=unrecorded (the checkpoint predates header records)"
                    ),
                }));
            };
            let current = payload
                .get("current")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let change = first_changed_header(recorded, current);
            if change.is_null() {
                return Ok(json!({
                    "level": "warning",
                    "message": format!(
                        "[ModelReplay] conv={conv_id} restore=history_changed first_changed=none (recorded headers match; only an unrecorded publisher revision differs)"
                    ),
                }));
            }
            let arr = change.as_array().cloned().unwrap_or_default();
            let index = arr.first().and_then(Value::as_i64).unwrap_or(0);
            let old = arr.get(1).cloned().unwrap_or(Value::Null);
            let new = arr.get(2).cloned().unwrap_or(Value::Null);
            let turn_val = new
                .as_array()
                .and_then(|a| a.first())
                .or_else(|| old.as_array().and_then(|a| a.first()))
                .cloned()
                .unwrap_or(Value::Null);
            let turn_s = match &turn_val {
                Value::Null => "None".to_string(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Ok(json!({
                "level": "warning",
                "index": index,
                "turn": turn_val,
                "old": old,
                "new": new,
                "message": format!(
                    "[ModelReplay] conv={conv_id} restore=history_changed first_changed_index={index} turn={turn_s} checkpoint={old} current={new}"
                ),
            }))
        }
        "restore_outcome" => {
            let detached = payload
                .get("detached")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut logs: Vec<Value> = Vec::new();
            if detached {
                return Ok(json!({"logs": logs}));
            }
            let ev = payload
                .get("ev")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if ev.get("policy_equivalent").is_some_and(py_truthy) {
                logs.push(json!({
                    "level": "info",
                    "message": format!(
                        "[ModelReplay] conv={conv_id} policy=equivalent (witness spellings differ)"
                    ),
                }));
            }
            let ok = ev.get("ok").is_some_and(py_truthy);
            let status = ev.get("status").and_then(Value::as_str).unwrap_or("");
            let drift: Vec<String> = ev
                .get("drift")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if !ok {
                if status == "policy_changed" && !drift.is_empty() {
                    logs.push(json!({
                        "level": "warning",
                        "message": format!(
                            "[ModelReplay] conv={conv_id} restore=policy_changed drift={} — authority-bearing fields differ between the checkpoint and this request",
                            drift.join(",")
                        ),
                    }));
                } else if status == "nonportable_checkpoint" {
                    let drift_vals = payload
                        .get("drift_values")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let refusal = ev.get("refusal").cloned().unwrap_or(Value::Null);
                    let keep_media = ev.get("keep_media").is_some_and(py_truthy);
                    let drift_json = py_json_dumps(&drift_vals, true, false, false)?;
                    let refusal_json = py_json_dumps(&refusal, true, true, false)?;
                    let py_bool = if keep_media { "True" } else { "False" };
                    logs.push(json!({
                        "level": "warning",
                        "message": format!(
                            "[ModelReplay] conv={conv_id} restore=nonportable_checkpoint drift={drift_json} first_nonportable={refusal_json} keep_media={py_bool}"
                        ),
                    }));
                }
            } else if ev.get("portable").is_some_and(py_truthy) {
                let drift_str = if drift.is_empty() {
                    "route".to_string()
                } else {
                    drift.join(",")
                };
                logs.push(json!({
                    "level": "info",
                    "message": format!(
                        "[ModelReplay] conv={conv_id} restore=portable drift={drift_str}"
                    ),
                }));
            }
            Ok(json!({"logs": logs}))
        }
        other => Err(RpcError::value_error(format!(
            "unknown replay_format_diagnostic_logs mode: {other}"
        ))),
    }
}

fn durable_replay_validate_and_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "validate_owner_query" => {
            let task_id = payload.get("task_id").and_then(Value::as_str);
            let Some(tid) = task_id.filter(|s| !s.is_empty()) else {
                return Ok(json!({"valid": false, "query_task_id": "", "owner": Value::Null}));
            };
            let owner = match payload.get("user_id") {
                Some(Value::Number(n)) => n.as_i64(),
                Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
                Some(Value::Bool(b)) => Some(i64::from(*b)),
                _ => None,
            };
            let Some(valid_owner) = owner.filter(|&o| o > 0) else {
                return Ok(json!({"valid": false, "query_task_id": "", "owner": Value::Null}));
            };
            let strip_agent = payload
                .get("strip_agent_suffix")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let query_tid = if strip_agent {
                match tid.split_once("#agent:") {
                    Some((parent, _)) if !parent.is_empty() => parent,
                    _ => tid,
                }
            } else {
                tid
            };
            Ok(json!({
                "valid": true,
                "query_task_id": query_tid,
                "owner": valid_owner,
            }))
        }
        "parse_json_object" => {
            let val = payload.get("value").unwrap_or(&Value::Null);
            match val {
                Value::Object(m) => Ok(json!({"value": m, "warning": Value::Null})),
                Value::String(s) if !s.trim().is_empty() => {
                    match serde_json::from_str::<Value>(s) {
                        Ok(Value::Object(m)) => Ok(json!({"value": m, "warning": Value::Null})),
                        Ok(_) => Ok(json!({"value": {}, "warning": Value::Null})),
                        Err(e) => Ok(json!({"value": {}, "warning": e.to_string()})),
                    }
                }
                _ => Ok(json!({"value": {}, "warning": Value::Null})),
            }
        }
        "plan_replay_read" => {
            let requested = as_i64_loose(payload.get("requested_cursor"));
            let base = as_i64_loose(payload.get("base_cursor"));
            let boundary = as_i64_loose(payload.get("next_cursor"));
            let effective = base.max(requested.min(boundary));
            Ok(json!({
                "effective": effective,
                "should_read": effective < boundary,
                "since_event_id": effective - 1,
            }))
        }
        "plan_terminal_upgrade" => {
            let loaded = payload
                .get("terminal_payload_loaded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let retired_status = payload
                .get("recovery_retired_status")
                .and_then(Value::as_str)
                .unwrap_or("interrupted");
            let retired_conv = status == retired_status && !conv_id.is_empty();
            Ok(json!({
                "already_loaded": loaded,
                "retired_conversation_row": retired_conv,
                "include_metadata": retired_conv,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown durable_replay_validate_and_plan mode: {other}"
        ))),
    }
}

fn extract_schema_name_local(tool: &Value) -> String {
    if let Some(obj) = tool.as_object() {
        if let Some(name) = obj
            .get("function")
            .and_then(Value::as_object)
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
        {
            if !name.is_empty() {
                return name.to_string();
            }
        }
        if let Some(name) = obj.get("name").and_then(Value::as_str) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    String::new()
}

fn model_config_reconcile_plan(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("mode is required"))?;

    match mode {
        "memory_scope" => {
            let cfg_val = payload.get("cfg");
            let apply_first = payload
                .get("apply_chat_mode_first")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let effective_map = if apply_first && normalize_chat_mode(cfg_val).is_some() {
                apply_chat_mode(cfg_val).0
            } else {
                cfg_val
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default()
            };
            let project_path = effective_map
                .get("projectPath")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let remote_active = payload
                .get("remote_worktree_active")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let project_enabled = !project_path.is_empty() || remote_active;
            let memory_enabled = effective_map
                .get("memoryEnabled")
                .cloned()
                .unwrap_or(Value::Bool(true));
            Ok(json!({
                "memory_enabled": memory_enabled,
                "project_path": project_path,
                "project_enabled": project_enabled,
            }))
        }
        "build_reconcile_request" => {
            let prev_baseline = payload.get("prev_baseline").and_then(Value::as_object);
            let storage_free = payload
                .get("storage_free")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let owner_user_id = as_i64_loose(payload.get("owner_user_id"));
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let need_baseline_read = prev_baseline.is_none()
                && !storage_free
                && owner_user_id > 0
                && !conv_id.trim().is_empty();

            let prev_wire_names: Value = match prev_baseline {
                Some(b) => Value::Array(
                    b.get("wireNames")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                ),
                None => Value::Null,
            };
            let prev_has_gateway = prev_baseline
                .and_then(|b| b.get("hasGateway"))
                .is_some_and(py_truthy);
            let search_mode = payload
                .get("live_tool_search_mode")
                .and_then(Value::as_str)
                .unwrap_or("off");
            let mut req_direct: Vec<String> = payload
                .get("required_direct_names")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                })
                .unwrap_or_default();
            req_direct.sort();

            let request = json!({
                "authority_catalog": payload.get("authority_catalog").cloned().unwrap_or_else(|| json!([])),
                "candidate_wire_tools": payload.get("candidate_wire_tools").cloned().unwrap_or_else(|| json!([])),
                "namespace_by_name": payload.get("namespace_by_name").cloned().unwrap_or_else(|| json!({})),
                "discovery_policy_by_name": payload.get("discovery_policy_by_name").cloned().unwrap_or_else(|| json!({})),
                "disabled_tools": payload.get("disabled_tools").cloned().unwrap_or_else(|| json!([])),
                "plan_mode": payload.get("plan_mode").is_some_and(py_truthy),
                "plan_mode_banned_names": payload.get("plan_banned_names").cloned().unwrap_or_else(|| json!([])),
                "plan_mode_restricted_schemas": payload.get("plan_restricted_schemas").cloned().unwrap_or_else(|| json!({})),
                "required_direct_names": req_direct,
                "search_gateway_active": search_mode != "off",
                "previous_wire_names": prev_wire_names,
                "previous_wire_has_gateway": prev_has_gateway,
            });
            Ok(json!({
                "need_baseline_read": need_baseline_read,
                "request": request,
            }))
        }
        "stamp_reconciled" => {
            let rec = payload
                .get("reconciled")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("reconciled must be an object"))?;
            let wire_tools = rec
                .get("wire_tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let exec_catalog = rec
                .get("executable_catalog")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let disc_map = rec
                .get("discovery_policy_by_name")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let ns_map = payload
                .get("tool_namespace_by_name")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let frontend_set: HashSet<String> = payload
                .get("frontend_selected")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let req_direct: Vec<String> = payload
                .get("required_direct_names")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                })
                .unwrap_or_default();

            let mut wire_names: Vec<String> = Vec::new();
            let mut wire_set: HashSet<String> = HashSet::new();
            for t in &wire_tools {
                let name = extract_schema_name_local(t);
                if !name.is_empty() && wire_set.insert(name.clone()) {
                    wire_names.push(name);
                }
            }
            let live_pins: Vec<String> = frontend_set
                .intersection(&wire_set)
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut live_namespaces = Map::new();
            for (k, v) in &ns_map {
                if wire_set.contains(k) {
                    live_namespaces.insert(k.clone(), v.clone());
                }
            }
            let mut live_discovery = Map::new();
            for name in &wire_names {
                live_discovery.insert(
                    name.clone(),
                    disc_map
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| json!("eager")),
                );
            }
            let mut catalog_names: HashSet<String> = HashSet::new();
            for t in &exec_catalog {
                if let Some(name) = t
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    if !name.is_empty() {
                        catalog_names.insert(name.to_string());
                    }
                }
            }
            let searchable_count = catalog_names
                .iter()
                .filter(|n| {
                    disc_map.get(*n).and_then(Value::as_str).unwrap_or("eager") == "searchable"
                })
                .count();

            let prev_baseline = match payload.get("prev_baseline") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => Value::Null,
            };
            let has_real_tools = !wire_tools.is_empty() || !exec_catalog.is_empty();

            let cfg_updates = json!({
                "_disabledTools": rec.get("disabled_tools").cloned().unwrap_or_else(|| json!([])),
                "_disabledCatalogToolNames": rec.get("disabled_catalog_names").cloned().unwrap_or_else(|| json!([])),
                "_disabledToolRuleByName": rec.get("disabled_rule_by_name").cloned().unwrap_or_else(|| json!({})),
                "_planBlockedToolNames": rec.get("plan_blocked_names").cloned().unwrap_or_else(|| json!([])),
                "_softRevokedWireToolNames": rec.get("soft_revoked_wire_names").cloned().unwrap_or_else(|| json!([])),
                "_deferredAddedToolNames": rec.get("deferred_added_names").cloned().unwrap_or_else(|| json!([])),
                "_keepGatewayOnWire": rec.get("keep_gateway_on_wire").is_some_and(py_truthy),
                "_toolPrefixPreserved": rec.get("prefix_preserved").is_some_and(py_truthy),
                "_toolLifecycleBaseline": prev_baseline,
                "_requiredDirectToolNames": req_direct,
                "_toolExecutionScope": payload.get("execution_scope").and_then(Value::as_str).unwrap_or("available"),
                "_toolScriptSafeByName": payload.get("script_safe_by_name").cloned().unwrap_or_else(|| json!({})),
                "_executableToolNamespaceByName": ns_map,
                "_frontendSelectedToolNames": live_pins,
                "_toolNamespaceByName": live_namespaces,
                "_toolDiscoveryPolicyByName": live_discovery,
                "_toolSearchCatalogSize": exec_catalog.len(),
                "_toolSearchableCount": searchable_count,
                "_toolSearchMode": payload.get("tool_search_mode").cloned().unwrap_or(Value::Null),
            });

            Ok(json!({
                "has_real_tools": has_real_tools,
                "cfg_updates": cfg_updates,
                "discovery_policy_by_name": disc_map,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown model_config_reconcile_plan mode: {other}"
        ))),
    }
}

pub fn dispatch_model_replay(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "model_and_replay.compute_all_policy_witnesses" => {
            Ok(Some(replay_compute_all_policy_witnesses(payload)?))
        }
        "model_and_replay.replay_restore_prefix_preflight" => {
            Ok(Some(replay_restore_prefix_preflight(payload)?))
        }
        "model_and_replay.replay_scan_context_activity" => {
            Ok(Some(replay_scan_context_activity(payload)?))
        }
        "model_and_replay.replay_validate_rebind_proof" => {
            Ok(Some(replay_validate_rebind_proof(payload)?))
        }
        "model_and_replay.replay_format_diagnostic_logs" => {
            Ok(Some(replay_format_diagnostic_logs(payload)?))
        }
        "model_and_replay.durable_replay_validate_and_plan" => {
            Ok(Some(durable_replay_validate_and_plan(payload)?))
        }
        "model_and_replay.model_config_reconcile_plan" => {
            Ok(Some(model_config_reconcile_plan(payload)?))
        }
        _ => Ok(None),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  3. request_inspector.* & snapshot_delta.*
// ═══════════════════════════════════════════════════════════════════════════

fn inspector_filter_event_page(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("page");

    match mode {
        "page" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut after = as_i64_loose(payload.get("after"));
            let mut scanned = payload.get("scanned").and_then(Value::as_u64).unwrap_or(0) as usize;
            let prev_structural = payload
                .get("structural_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let page_limit = payload
                .get("page_limit")
                .and_then(Value::as_u64)
                .unwrap_or(1000) as usize;
            let max_structural = payload
                .get("max_structural")
                .and_then(Value::as_u64)
                .unwrap_or(10_000) as usize;
            let max_scanned = payload
                .get("max_scanned")
                .and_then(Value::as_u64)
                .unwrap_or(200_000) as usize;

            let structural_types: HashSet<String> = payload
                .get("structural_types")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let flow_prefixes = string_vec_or_default(payload.get("flow_prefixes"), &["flow_"]);

            scanned += rows.len();
            let mut filtered: Vec<Value> = Vec::new();
            for row in rows {
                let Some(obj) = row.as_object() else {
                    continue;
                };
                let seq = as_i64_loose(obj.get("sequence"));
                if seq <= after {
                    return Err(RpcError::value_error("event cursor did not advance"));
                }
                after = seq;
                let ev_obj = obj
                    .get("event")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let event_type = ev_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !structural_types.contains(&event_type)
                    && !matches_any_prefix(&event_type, &flow_prefixes)
                {
                    continue;
                }
                filtered.push(json!({
                    "event_id": seq,
                    "type": event_type,
                    "payload": Value::Object(ev_obj),
                    "ts_ms": as_i64_loose(obj.get("created_at_ms")),
                }));
            }
            let total_structural = prev_structural + filtered.len();
            let eof = rows.len() < page_limit;
            let need_lookahead =
                !eof && (total_structural >= max_structural || scanned >= max_scanned);
            Ok(json!({
                "filtered": filtered,
                "after": after,
                "scanned": scanned,
                "structural_count": total_structural,
                "done": eof,
                "need_lookahead": need_lookahead,
            }))
        }
        "check_lookahead" => {
            let more = payload
                .get("more")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if more.is_empty() {
                return Ok(json!({"read_bound": Value::Null}));
            }
            let after = as_i64_loose(payload.get("after"));
            let next_seq = as_i64_loose(more[0].get("sequence"));
            if next_seq <= after {
                return Err(RpcError::value_error(
                    "event lookahead cursor did not advance",
                ));
            }
            let structural_count = payload
                .get("structural_count")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let scanned = payload.get("scanned").and_then(Value::as_u64).unwrap_or(0) as usize;
            let max_structural = payload
                .get("max_structural")
                .and_then(Value::as_u64)
                .unwrap_or(10_000) as usize;
            let reason = if structural_count >= max_structural {
                "event-limit"
            } else {
                "scan-limit"
            };
            Ok(json!({
                "read_bound": {
                    "reason": reason,
                    "afterSequence": after,
                    "structuralCount": structural_count,
                    "scannedCount": scanned,
                }
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown request_inspector.filter_event_page mode: {other}"
        ))),
    }
}

fn inspector_shape_archive_chunk(payload: &Value) -> RpcResult<Value> {
    let offset = as_i64_loose(payload.get("offset")).max(0);
    let raw_limit = as_i64_loose(payload.get("limit"));
    let clamped_limit = raw_limit.clamp(1, 1024 * 1024);
    if payload
        .get("clamp_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(json!({"offset": offset, "limit": clamped_limit}));
    }
    let archive_id = payload
        .get("archive_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let part = payload.get("part").and_then(Value::as_str).unwrap_or("");
    if let Some(res_obj) = payload.get("result").and_then(Value::as_object) {
        let mut out = res_obj.clone();
        out.insert("archiveId".into(), json!(archive_id));
        out.insert("state".into(), json!("retained"));
        return Ok(Value::Object(out));
    }
    Ok(json!({
        "archive": Value::Null,
        "archiveId": archive_id,
        "part": part,
        "state": "expired",
        "offset": offset,
        "nextOffset": offset,
        "hasMore": false,
        "availableBytes": 0,
        "dataBase64": "",
    }))
}

fn inspector_build_conv_wire_entries(payload: &Value) -> RpcResult<Value> {
    let grouped = payload
        .get("grouped")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let empty_map = Map::new();
    let snaps = payload
        .get("snapshots_by_task")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let children_map = payload
        .get("children_by_task")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    let mut turn_entries: Vec<Value> = Vec::with_capacity(grouped.len());
    for item in grouped {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        let turn_id = item_obj.get("turnId").cloned().unwrap_or_else(|| json!(""));
        let auth = item_obj
            .get("auth")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let task_id = auth
            .get("taskId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let mut snapshot_read_failed = false;
        let mut read_bound = Value::Null;
        let mut messages = Value::Null;
        if let Some(snap_info) = snaps.get(&task_id).and_then(Value::as_object) {
            read_bound = snap_info.get("readBound").cloned().unwrap_or(Value::Null);
            let read_ok = snap_info
                .get("readOk")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !read_ok {
                snapshot_read_failed = true;
            } else if let Some(msgs) = snap_info.get("messages") {
                if !msgs.is_null() {
                    messages = msgs.clone();
                }
            }
        }

        let mut child_discovery_failed = false;
        let mut child_limit = false;
        let mut children: Vec<Value> = Vec::new();
        if py_truthy(&messages) {
            if let Some(ch_info) = children_map.get(&task_id).and_then(Value::as_object) {
                child_discovery_failed = !ch_info
                    .get("discoveryOk")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                child_limit = ch_info
                    .get("childLimit")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(cids) = ch_info.get("childIds").and_then(Value::as_array) {
                    for cid_val in cids {
                        let Some(cid) = cid_val.as_str() else {
                            continue;
                        };
                        let csnap = snaps.get(cid).and_then(Value::as_object);
                        let child_ok = csnap
                            .and_then(|s| s.get("readOk"))
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let cbound = csnap
                            .and_then(|s| s.get("readBound"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let cmsgs = if child_ok {
                            csnap
                                .and_then(|s| s.get("messages"))
                                .cloned()
                                .unwrap_or(Value::Null)
                        } else {
                            Value::Null
                        };
                        children.push(json!({
                            "taskId": cid,
                            "readBound": cbound,
                            "readFailed": !child_ok,
                            "messages": cmsgs,
                        }));
                    }
                }
            }
        }

        turn_entries.push(json!({
            "turnId": turn_id,
            "taskId": task_id,
            "createdAt": auth.get("createdAt").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| json!(0)),
            "live": auth.get("live").is_some_and(py_truthy),
            "status": auth.get("status").and_then(Value::as_str).unwrap_or(""),
            "readError": auth.get("readError").is_some_and(py_truthy),
            "snapshotReadFailed": snapshot_read_failed,
            "readBound": read_bound,
            "messages": messages,
            "childDiscoveryFailed": child_discovery_failed,
            "childLimit": child_limit,
            "children": children,
        }));
    }

    if let Some(conv_id) = payload.get("conv_id").and_then(Value::as_str) {
        let page_read_error = payload
            .get("page_read_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let page_has_more = payload
            .get("page_has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Ok(fold_conv_wire_assemble(
            conv_id,
            page_read_error,
            page_has_more,
            &turn_entries,
        ));
    }

    Ok(Value::Array(turn_entries))
}

fn inspector_select_cache_evictions(payload: &Value) -> RpcResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let new_idx = payload.get("new_index").and_then(Value::as_i64);
    let new_size = as_i64_loose(payload.get("new_size"));
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let budget = as_i64_loose(payload.get("budget"));
    let max_entries = payload
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(16) as usize;
    let source_valid = payload
        .get("source_valid")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    #[derive(Clone)]
    struct CacheItem {
        id: Value,
        ts: f64,
        size: i64,
        busy: bool,
    }

    let mut expired: Vec<Value> = Vec::new();
    let mut live: Vec<CacheItem> = Vec::new();
    for (idx, item) in entries.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = obj.get("id").cloned().unwrap_or_else(|| json!(idx));
        let ts = obj.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        let ttl = obj.get("ttl").and_then(Value::as_f64).unwrap_or(0.0);
        let size = as_i64_loose(obj.get("size"));
        let busy = obj.get("busy").and_then(Value::as_bool).unwrap_or(false);
        if (now - ts) >= ttl && !busy {
            expired.push(id);
        } else {
            live.push(CacheItem { id, ts, size, busy });
        }
    }

    if new_size > budget || !source_valid {
        return Ok(json!({
            "expired": expired,
            "evict": [],
            "store": false,
        }));
    }

    if let Some(rm_idx) = new_idx {
        let target = json!(rm_idx);
        live.retain(|it| it.id != target);
    } else if let Some(new_id) = payload.get("new_id") {
        if !new_id.is_null() {
            live.retain(|it| &it.id != new_id);
        }
    }

    let mut evict: Vec<Value> = Vec::new();
    while !live.is_empty()
        && (live.len() >= max_entries
            || live.iter().map(|it| it.size).sum::<i64>() + new_size > budget)
    {
        let oldest_pos = live
            .iter()
            .enumerate()
            .filter(|(_, it)| !it.busy)
            .min_by(|(_, a), (_, b)| a.ts.partial_cmp(&b.ts).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(pos, _)| pos);
        match oldest_pos {
            Some(pos) => {
                let removed = live.remove(pos);
                evict.push(removed.id);
            }
            None => {
                return Ok(json!({
                    "expired": expired,
                    "evict": evict,
                    "store": false,
                }));
            }
        }
    }

    Ok(json!({
        "expired": expired,
        "evict": evict,
        "store": true,
    }))
}

fn inspector_history_accept_and_sort(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("accept_batch");

    match mode {
        "accept_batch" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("Event page is invalid"))?;
            if let Some(limit) = payload.get("limit").and_then(Value::as_u64) {
                if rows.len() > limit as usize {
                    return Err(RpcError::value_error("Event page is invalid"));
                }
            }
            let mut after = as_i64_loose(payload.get("after"));
            let next_cursor = as_i64_loose(payload.get("next_cursor"));
            let rounds: Option<HashSet<String>> =
                payload.get("rounds").and_then(Value::as_array).map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                });
            let turn = payload.get("turn").and_then(Value::as_str).unwrap_or("");
            let kind = payload.get("kind").and_then(Value::as_str);
            let last = payload
                .get("last")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let resolved_kinds = payload.get("resolved_kinds").and_then(Value::as_array);

            let mut actions: Vec<Value> = Vec::with_capacity(rows.len());
            for (idx, row) in rows.iter().enumerate() {
                let Some(row_obj) = row.as_object() else {
                    return Err(RpcError::value_error("Event row is invalid"));
                };
                let seq = as_opt_i64_strict(row_obj.get("sequence"));
                let ev_obj = row_obj.get("event").and_then(Value::as_object);
                let (Some(sequence), Some(ev_map)) = (seq, ev_obj) else {
                    return Err(RpcError::value_error(
                        "Event page did not advance with valid rows",
                    ));
                };
                if sequence <= after || sequence < 0 {
                    return Err(RpcError::value_error(
                        "Event page did not advance with valid rows",
                    ));
                }
                if sequence >= next_cursor {
                    return Err(RpcError::value_error(
                        "Event page exceeded its source fence",
                    ));
                }
                let event_type = ev_map.get("type").and_then(Value::as_str).unwrap_or("");
                let ts_ms = as_i64_loose(row_obj.get("created_at_ms"));
                let round_num_str = match ev_map.get("roundNum") {
                    None | Some(Value::Null) => "None".to_string(),
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    Some(Value::Bool(true)) => "True".to_string(),
                    Some(Value::Bool(false)) => "False".to_string(),
                    Some(other) => other.to_string(),
                };
                let ev_turn = ev_map.get("turn").and_then(Value::as_str).unwrap_or("");

                let (action, address) = if event_type == SNAPSHOT_TYPE {
                    let row_kind = resolved_kinds
                        .and_then(|rk| rk.get(idx))
                        .and_then(Value::as_str)
                        .or_else(|| ev_map.get("kind").and_then(Value::as_str))
                        .unwrap_or("request");
                    let matched = kind.is_none_or(|k| row_kind == k)
                        && (turn.is_empty() || ev_turn == turn)
                        && rounds
                            .as_ref()
                            .is_none_or(|set| set.contains(&round_num_str));
                    if matched {
                        let addr = if last {
                            "last".to_string()
                        } else {
                            round_num_str
                        };
                        ("snapshot_select", Some(addr))
                    } else {
                        ("snapshot_discard", None)
                    }
                } else if event_type == WIRE_PROJECTION_TYPE {
                    let matched = rounds
                        .as_ref()
                        .is_some_and(|set| set.contains(&round_num_str))
                        && (turn.is_empty() || ev_turn == turn);
                    if matched {
                        ("wire_keep", None)
                    } else {
                        ("wire_discard", None)
                    }
                } else {
                    ("ignore", None)
                };

                actions.push(json!({
                    "event_id": sequence,
                    "type": event_type,
                    "ts_ms": ts_ms,
                    "action": action,
                    "address": address,
                }));
                after = sequence;
            }
            Ok(json!({
                "actions": actions,
                "after": after,
                "scanned_delta": rows.len(),
            }))
        }
        "sort_rows" => {
            let mut rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            rows.sort_by_key(|r| as_i64_loose(r.get("event_id")));
            Ok(Value::Array(rows))
        }
        other => Err(RpcError::value_error(format!(
            "unknown request_inspector.history_accept_and_sort mode: {other}"
        ))),
    }
}

// ── snapshot_delta.* pure-Rust lineage & snapshot rebuild ──

fn short_content_hash(val: &Value) -> String {
    let canon = canonical_json(val);
    let digest = hex::encode(Sha256::digest(canon.as_bytes()));
    digest[..16].to_string()
}

fn short_list_prefix_hash(items: &[Value], k: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"[");
    for (idx, item) in items.iter().take(k).enumerate() {
        if idx > 0 {
            hasher.update(b",");
        }
        hasher.update(canonical_json(item).as_bytes());
    }
    hasher.update(b"]");
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

fn restore_lineage_core(
    trace: &Map<String, Value>,
    base_sources: Option<&[Value]>,
) -> (Map<String, Value>, Vec<Value>) {
    let count = base_sources.map_or(0, <[Value]>::len);
    let prefix_strict = as_opt_i64_strict(trace.get("prefixLen"));
    let version_ok = as_opt_i64_strict(trace.get("sourceDeltaVersion")) == Some(1);

    let mut reason = String::new();
    if !version_ok {
        reason = "unsupported context source delta version".to_string();
    } else if prefix_strict.is_none_or(|p| p < 0 || (p as usize) > count) {
        reason = "context source baseline missing or invalid".to_string();
    }
    let kept = match prefix_strict {
        Some(p) => p.clamp(0, count as i64) as usize,
        None => 0,
    };
    if reason.is_empty() {
        let base_slice = base_sources.unwrap_or(&[]);
        let actual_hash = short_list_prefix_hash(base_slice, kept);
        let expected_hash = trace.get("prefixHash").and_then(Value::as_str);
        if expected_hash != Some(actual_hash.as_str()) {
            reason = "context source prefix hash mismatch".to_string();
        }
    }
    let tail_val = trace.get("newSources");
    let tail: Vec<Value> = match tail_val {
        None => Vec::new(),
        Some(Value::Array(arr)) if arr.iter().all(Value::is_object) => arr.clone(),
        _ => {
            if reason.is_empty() {
                reason = "invalid context source tail".to_string();
            }
            Vec::new()
        }
    };
    let mut restored: Vec<Value> = Vec::with_capacity(kept + tail.len());
    if let Some(base_slice) = base_sources {
        restored.extend_from_slice(&base_slice[..kept]);
    }
    restored.extend(tail);

    if reason.is_empty() {
        let expected_count = as_opt_i64_strict(trace.get("sourceCount"));
        if expected_count != Some(restored.len() as i64) {
            reason = "context source count mismatch".to_string();
        }
    }

    let mut header = Map::new();
    for (k, v) in trace {
        if !matches!(
            k.as_str(),
            "sourceDeltaVersion" | "prefixLen" | "prefixHash" | "sourceCount" | "newSources"
        ) {
            header.insert(k.clone(), v.clone());
        }
    }
    if !reason.is_empty() {
        header.insert("degraded".into(), json!(true));
        header.insert("degradedReason".into(), json!(reason));
    }
    (header, restored)
}

#[derive(Hash, PartialEq, Eq, Clone)]
enum SnapshotKey {
    V2(String),
    V1(String, String),
}

fn snapshot_key(payload: &Map<String, Value>) -> SnapshotKey {
    let turn = payload
        .get("turn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if as_opt_i64_strict(payload.get(SNAPSHOT_DELTA_VERSION_MARKER)) == Some(SNAPSHOT_DELTA_VERSION)
    {
        SnapshotKey::V2(turn)
    } else {
        let kind = payload
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("request")
            .to_string();
        SnapshotKey::V1(turn, kind)
    }
}

fn lineage_key(payload: &Map<String, Value>, event_type: &str) -> (String, String, String) {
    let turn = payload
        .get("turn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stage = payload
        .get("contextLineage")
        .and_then(Value::as_object)
        .and_then(|t| t.get("stage"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (turn, event_type.to_string(), stage)
}

fn format_py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        other => other.to_string(),
    }
}

/// Reconstructs stored request snapshots and their context lineage in event order.
#[derive(Default)]
pub struct SnapshotRebuilder {
    tools_by_hash: HashMap<String, Value>,
    baselines: HashMap<SnapshotKey, Vec<Value>>,
    source_baselines: HashMap<(String, String, String), Vec<Value>>,
    warnings: Vec<String>,
}

impl SnapshotRebuilder {
    fn apply_lineage(
        &mut self,
        payload: &Map<String, Value>,
        event_type: &str,
    ) -> (Map<String, Value>, Option<Vec<Value>>) {
        let Some(trace) = payload.get("contextLineage").and_then(Value::as_object) else {
            return (payload.clone(), None);
        };
        let key = lineage_key(payload, event_type);
        let (header, sources) = if trace.contains_key("sourceDeltaVersion") {
            let base = self.source_baselines.get(&key).map(Vec::as_slice);
            restore_lineage_core(trace, base)
        } else if let Some(srcs) = trace.get("sources").and_then(Value::as_array) {
            let mut hdr = Map::new();
            for (k, v) in trace {
                if k != "sources" {
                    hdr.insert(k.clone(), v.clone());
                }
            }
            (hdr, srcs.clone())
        } else {
            return (payload.clone(), None);
        };
        self.source_baselines.insert(key, sources.clone());
        let mut out = payload.clone();
        out.insert("contextLineage".into(), Value::Object(header));
        (out, Some(sources))
    }

    fn process_row(&mut self, row: &Value) -> Option<Value> {
        let row_obj = row.as_object()?;
        let payload_obj = row_obj.get("payload").and_then(Value::as_object)?;
        let event_type = payload_obj
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| row_obj.get("type").and_then(Value::as_str))
            .unwrap_or("");

        self.rebuild(event_type, payload_obj).map(Value::Object)
    }

    pub fn rebuild(
        &mut self,
        event_type: &str,
        payload_obj: &Map<String, Value>,
    ) -> Option<Map<String, Value>> {
        if event_type == WIRE_PROJECTION_TYPE
            && payload_obj
                .get("contextLineage")
                .is_some_and(Value::is_object)
        {
            let (mut full, sources) = self.apply_lineage(payload_obj, event_type);
            if let Some(srcs) = sources {
                if let Some(cl) = full
                    .get_mut("contextLineage")
                    .and_then(Value::as_object_mut)
                {
                    cl.insert("sources".into(), Value::Array(srcs));
                }
            }
            return Some(full);
        }

        if event_type != SNAPSHOT_TYPE {
            return None;
        }

        if payload_obj.contains_key("toolsRef") || payload_obj.contains_key("deltaFormat") {
            let key = snapshot_key(payload_obj);
            let turn = payload_obj.get("turn").and_then(Value::as_str).unwrap_or_default();
            self.baselines.remove(&key);
            self.baselines.remove(&SnapshotKey::V2(turn.to_owned()));
            let mut unavailable = payload_obj.clone();
            unavailable.insert("degraded".into(), json!(true));
            unavailable.insert("degradedReason".into(), json!("Unsupported snapshot reference or delta format"));
            return Some(unavailable);
        }

        let (payload, lineage_sources) = self.apply_lineage(payload_obj, event_type);
        if let Some(tools_val) = payload.get("tools") {
            if tools_val.is_array() {
                let th = payload
                    .get("toolsHash")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| short_content_hash(tools_val));
                self.tools_by_hash.insert(th, tools_val.clone());
            }
        }

        let key = snapshot_key(&payload);
        let turn = payload
            .get("turn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if !payload.contains_key(DELTA_MARKER) {
            let mut full = payload.clone();
            let messages = full
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let modern_key = SnapshotKey::V2(turn);
            if full.get("degraded") == Some(&Value::Bool(true)) {
                self.baselines.remove(&key);
                self.baselines.remove(&modern_key);
            } else {
                self.baselines.insert(key, messages.clone());
                self.baselines.insert(modern_key, messages);
            }
            if let Some(srcs) = lineage_sources {
                if let Some(cl) = full
                    .get_mut("contextLineage")
                    .and_then(Value::as_object_mut)
                {
                    cl.insert("sources".into(), Value::Array(srcs));
                }
            }
            return Some(full);
        }

        let base = self.baselines.get(&key).cloned().unwrap_or_default();
        let base_count = base.len();
        let mut k = as_i64_loose(payload.get("prefixLen"));
        let mut full = Map::new();
        for (name, value) in &payload {
            if !matches!(
                name.as_str(),
                "prefixLen"
                    | "prefixHash"
                    | "newMessages"
                    | "toolsHash"
                    | "messageCount"
                    | "tools"
                    | SNAPSHOT_DELTA_VERSION_MARKER
            ) {
                full.insert(name.clone(), value.clone());
            }
        }
        let mut reason = String::new();
        let version = payload.get(SNAPSHOT_DELTA_VERSION_MARKER);
        if let Some(v) = version {
            if !v.is_null() && as_opt_i64_strict(Some(v)) != Some(SNAPSHOT_DELTA_VERSION) {
                reason = format!("unsupported snapshot delta version {}", format_py_repr(v));
            }
        }
        if reason.is_empty() && k > (base_count as i64) {
            reason = format!(
                "baseline has {base_count} message(s) but this round claims a {k}-message shared prefix (baseline row missing or pruned)"
            );
            k = base_count as i64;
        }
        let prefix_length = if k < 0 {
            ((base_count as i64) + k).max(0) as usize
        } else {
            (k as usize).min(base_count)
        };
        if reason.is_empty() {
            if let Some(expected_hash) = payload
                .get("prefixHash")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let actual_hash = short_list_prefix_hash(&base, prefix_length);
                if actual_hash != expected_hash {
                    reason = "prefix hash mismatch — the baseline this round was recorded against is not the one reconstructed here".to_string();
                }
            }
        }
        let mut tail = payload.get("newMessages");
        if tail.is_none() && version.is_none_or(Value::is_null) {
            tail = payload.get("deltaMessages").or_else(|| payload.get("messages"));
        }
        let tail = tail.and_then(Value::as_array).cloned().unwrap_or_default();
        let mut history = Vec::with_capacity(prefix_length + tail.len());
        history.extend_from_slice(&base[..prefix_length]);
        history.extend(tail);

        if reason.is_empty() {
            if let Some(expected) = as_opt_i64_strict(payload.get("messageCount")) {
                if (history.len() as i64) != expected {
                    reason = format!(
                        "rebuilt {} message(s) but the row recorded {expected}",
                        history.len()
                    );
                }
            }
        }
        let messages_verified = reason.is_empty() && payload.get("degraded") != Some(&Value::Bool(true));
        if let Some(inline_tools) = payload.get("tools").filter(|value| value.is_array()) {
            full.insert("tools".into(), inline_tools.clone());
        } else if let Some(hash) = payload
            .get("toolsHash")
            .and_then(Value::as_str)
            .filter(|hash| !hash.is_empty())
        {
            if let Some(saved_tools) = self.tools_by_hash.get(hash) {
                full.insert("tools".into(), saved_tools.clone());
            } else {
                full.insert("tools".into(), json!([]));
                if reason.is_empty() {
                    reason = format!("the row carrying tools hash {hash} is missing");
                }
            }
        }
        if !reason.is_empty() {
            full.insert("degraded".into(), json!(true));
            full.insert("degradedReason".into(), json!(reason));
            let rn = payload
                .get("roundNum")
                .map(|v| match v {
                    Value::Null => "None".to_string(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "None".to_string());
            self.warnings
                .push(format!("[SnapshotDelta] round={rn} degraded: {reason}"));
        }
        let legacy = version.is_none_or(Value::is_null);
        if messages_verified {
            self.baselines.insert(key, history.clone());
            if legacy {
                self.baselines.insert(SnapshotKey::V2(turn), history.clone());
            }
        } else {
            self.baselines.remove(&key);
            if legacy {
                self.baselines.remove(&SnapshotKey::V2(turn));
            }
        }
        full.insert("messages".into(), Value::Array(history));
        if let Some(srcs) = lineage_sources {
            if let Some(cl) = full
                .get_mut("contextLineage")
                .and_then(Value::as_object_mut)
            {
                cl.insert("sources".into(), Value::Array(srcs));
            }
        }
        Some(full)
    }
}

/// Fold the existing request snapshot format for the conversation wire feed.
#[derive(Default)]
pub struct WireSnapshots {
    rebuilder: Option<SnapshotRebuilder>,
    messages: Option<Vec<Value>>,
    incomplete: bool,
}

impl WireSnapshots {
    pub fn observe(&mut self, event: Value) {
        let is_snapshot = event["type"] == SNAPSHOT_TYPE;
        let replay = self.rebuilder.get_or_insert_with(SnapshotRebuilder::default);
        if let Some(mut frame) = replay.process_row(&json!({"payload":event})) {
            if is_snapshot {
                self.incomplete = frame["degraded"] == true;
                self.messages = match frame["messages"].take() {
                    Value::Array(messages) => Some(messages),
                    _ => None,
                };
            }
        }
    }

    pub fn finish(self) -> (Option<Vec<Value>>, bool) {
        (self.messages, self.incomplete)
    }
}

fn snapshot_delta_restore_lineage_and_rebuild(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("rebuild_snapshots");

    match mode {
        "restore_lineage" => {
            let trace = payload
                .get("trace")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("trace must be an object"))?;
            let base = payload
                .get("base_sources")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let (header, sources) = restore_lineage_core(trace, base);
            Ok(json!({
                "header": header,
                "sources": sources,
            }))
        }
        "rebuild_snapshots" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut rebuilder = SnapshotRebuilder::default();
            let mut out: Vec<Value> = Vec::new();
            for row in rows {
                if let Some(rebuilt) = rebuilder.process_row(row) {
                    out.push(rebuilt);
                }
            }
            Ok(json!({
                "payloads": out,
                "warnings": rebuilder.warnings,
            }))
        }
        "rebuild_attempt_event_frames" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut rebuilder = SnapshotRebuilder::default();
            let mut replacements: Vec<Value> = Vec::new();
            for (pos, ev) in events.iter().enumerate() {
                let Some(frame) = ev
                    .get("payload")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("event"))
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                let ftype = frame.get("type").and_then(Value::as_str).unwrap_or("");
                if ftype != SNAPSHOT_TYPE && ftype != WIRE_PROJECTION_TYPE {
                    continue;
                }
                let is_delta = frame.contains_key(DELTA_MARKER)
                    || frame
                        .get("contextLineage")
                        .and_then(Value::as_object)
                        .is_some_and(|t| t.contains_key("sourceDeltaVersion"));
                let rebuilt = rebuilder.process_row(&json!({"payload": frame}));
                if is_delta {
                    if let Some(r) = rebuilt {
                        if !r.get("degraded").is_some_and(py_truthy) {
                            replacements.push(json!({
                                "position": pos,
                                "event": r,
                            }));
                        }
                    }
                }
            }
            Ok(json!({
                "replacements": replacements,
                "warnings": rebuilder.warnings,
            }))
        }
        other => Err(RpcError::value_error(format!(
            "unknown snapshot_delta.restore_lineage_and_rebuild mode: {other}"
        ))),
    }
}

pub fn dispatch_request_inspector(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    match op {
        "request_inspector.filter_event_page" => Ok(Some(inspector_filter_event_page(payload)?)),
        "request_inspector.shape_archive_chunk" => {
            Ok(Some(inspector_shape_archive_chunk(payload)?))
        }
        "request_inspector.build_conv_wire_entries" => {
            Ok(Some(inspector_build_conv_wire_entries(payload)?))
        }
        "request_inspector.select_cache_evictions" => {
            Ok(Some(inspector_select_cache_evictions(payload)?))
        }
        "request_inspector.history_accept_and_sort" => {
            Ok(Some(inspector_history_accept_and_sort(payload)?))
        }
        "snapshot_delta.restore_lineage_and_rebuild" => {
            Ok(Some(snapshot_delta_restore_lineage_and_rebuild(payload)?))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_trace_filter_and_exported_modes() {
        let page = turn_trace_filter_and_dedup_rows(&json!({
            "mode": "page",
            "rows": [
                {"sequence": 1, "created_at_ms": 100, "event": {"type": "delta", "text": "hi"}},
                {"sequence": 2, "created_at_ms": 120, "event": {"type": "phase", "phase": "working"}},
                {"sequence": 3, "created_at_ms": 130, "event": {"type": "unrelated"}},
                {"sequence": 4, "created_at_ms": 140, "event": {"type": "flow_node_start"}}
            ],
        }))
        .unwrap();
        assert_eq!(page["rows"].as_array().unwrap().len(), 3);
        assert_eq!(page["rows"][0]["payload"], json!({}));
        assert_eq!(page["rows"][1]["payload"]["phase"], "working");
        assert_eq!(page["last_sequence"], 4);

        let exp = turn_trace_filter_and_dedup_rows(&json!({
            "mode": "exported",
            "events": [
                {"seq": 2, "timestamp_ms": 200, "event": {"type": "done"}},
                {"seq": 1, "timestamp_ms": 100, "event": {"type": "round_start"}},
                {"seq": "bad", "timestamp_ms": 150, "event": {"type": "phase"}},
            ],
        }))
        .unwrap();
        assert_eq!(exp["now_ms"], 200);
        assert_eq!(exp["rows"][0]["event_id"], 1);
        assert_eq!(exp["rows"][1]["event_id"], 2);
    }

    #[test]
    fn turn_trace_merge_and_summary_logs() {
        let proj = turn_trace_merge_status_projection(&json!({
            "mode": "project_running",
            "task_id": "t1",
            "projection": {"timingTrace": {"taskId": "other"}},
            "history": [{"phase": "working"}],
            "dropped": 2,
            "contract_version": 2,
        }))
        .unwrap();
        assert_eq!(proj["changed"], true);
        assert_eq!(proj["trace"]["statusDroppedCount"], 2);
        assert_eq!(proj["source"], "live-projection");

        let log = turn_trace_format_trace_summary_logs(&json!({
            "task_id": "t1",
            "conv_id": "c1",
            "turn_id": "u1",
            "logged": null,
            "is_lead": true,
            "document": {
                "status": "done",
                "coverage": "full",
                "summary": {"totalMs": 500, "llmMs": 400, "overBudget": []}
            },
            "ledger": {"rounds": 2},
        }))
        .unwrap();
        assert_eq!(log["skip"], false);
        assert!(log["log_message"]
            .as_str()
            .unwrap()
            .contains("totalMs=500 llmMs=400"));
        assert!(log["lead_summary"]["summary"].get("overBudget").is_none());
    }

    #[test]
    fn policy_witness_bundle_and_preflight() {
        let w = replay_compute_all_policy_witnesses(&json!({
            "config": {"model": "claude-opus-4-7", "thinkingDepth": "high", "memoryEnabled": true},
            "tool_replay_projection_version": 3,
            "normalized_context_flags": {"tools": {}},
            "is_opus_47": true,
        }))
        .unwrap();
        assert_eq!(w["policy_witness"].as_str().unwrap().len(), 64);
        assert_eq!(w["portable_policy_witness"].as_str().unwrap().len(), 64);
        assert_eq!(w["effort_policy_witness"].as_str().unwrap().len(), 64);
        assert_ne!(w["policy_witness"], w["effort_policy_witness"]);

        let pf = replay_restore_prefix_preflight(&json!({
            "config": {"model": "claude-opus-4-7"},
            "rows_len": 3,
            "has_validated_context": false,
            "max_turn_witnesses": 100,
            "prospective_resume": false,
            "detached": false,
            "target_has_projection": true,
            "tool_replay_projection_version": 3,
            "normalized_context_flags": {},
            "is_opus_47": true,
        }))
        .unwrap();
        assert_eq!(pf["proceed"], false);
        assert_eq!(pf["status"], "resume_target");
    }

    #[test]
    fn context_activity_and_rebind_proof() {
        let act = replay_scan_context_activity(&json!({
            "current_activity": 0,
            "rows": [
                {"actor": "assistant", "updatedAt": 1000, "projection": {"content": "hi"}},
                {"actor": "assistant", "updatedAt": 2000, "projection": {}},
            ],
        }))
        .unwrap();
        assert_eq!(act["activity_ms"], 1000);

        let rb = replay_validate_rebind_proof(&json!({
            "stage": "verify",
            "conversation_id": "c1",
            "input_turn_id": "turn123456",
            "revision": 2,
            "pin": {"targetTurnId": "t2", "inputTurnId": "turn123456", "inputRevision": 1, "history": "abc"},
            "context_supported": true,
            "rows_nonempty": true,
            "last_turn_id": "t2",
            "has_input_row": true,
            "fingerprint": "abc",
            "input_row_revision": 2,
            "view_carries": true,
        }))
        .unwrap();
        assert_eq!(rb["status"], "rebound");
        assert_eq!(rb["rebound"], true);
    }

    #[test]
    fn request_snapshot_rejects_dependent_deltas_and_recovers_from_full_snapshot() {
        let mut replay = SnapshotRebuilder::default();
        let message = json!({"role":"user","content":"initial"});
        let initial = json!({"turn":"t1","kind":"request","messages":[message]});
        assert_eq!(
            replay.rebuild(SNAPSHOT_TYPE, initial.as_object().unwrap()).unwrap()["messages"],
            initial["messages"],
        );

        let corrupt = json!({
            "turn":"t1","kind":"request","snapshotDeltaVersion":2,
            "prefixLen":1,"prefixHash":"incorrect","messageCount":1,"newMessages":[],
        });
        assert_eq!(
            replay.rebuild(SNAPSHOT_TYPE, corrupt.as_object().unwrap()).unwrap()["degraded"],
            true,
        );
        let dependent = json!({
            "turn":"t1","kind":"request","snapshotDeltaVersion":2,
            "prefixLen":1,"messageCount":1,"newMessages":[],
        });
        assert_eq!(
            replay.rebuild(SNAPSHOT_TYPE, dependent.as_object().unwrap()).unwrap()["degraded"],
            true,
        );

        let complete = json!({
            "turn":"t1","kind":"request","messages":[{"role":"user","content":"replacement"}],
        });
        replay.rebuild(SNAPSHOT_TYPE, complete.as_object().unwrap()).unwrap();
        let recovered = replay.rebuild(SNAPSHOT_TYPE, dependent.as_object().unwrap()).unwrap();
        assert_eq!(recovered["messages"], complete["messages"]);
        assert!(!recovered.contains_key("degraded"));
    }

    #[test]
    fn inspector_page_cache_and_snapshot_rebuild() {
        let page = inspector_filter_event_page(&json!({
            "mode": "page",
            "rows": [
                {"sequence": 1, "created_at_ms": 10, "event": {"type": "messages_snapshot", "roundNum": 1}},
                {"sequence": 2, "created_at_ms": 20, "event": {"type": "delta"}},
            ],
            "after": -1,
            "structural_count": 0,
            "scanned": 0,
            "page_limit": 100,
            "structural_types": ["messages_snapshot"],
            "flow_prefixes": ["flow_"],
        }))
        .unwrap();
        assert_eq!(page["filtered"].as_array().unwrap().len(), 1);
        assert_eq!(page["after"], 2);
        assert_eq!(page["done"], true);

        let evict = inspector_select_cache_evictions(&json!({
            "entries": [
                {"id": 0, "ts": 10.0, "ttl": 5.0, "size": 100, "busy": false},
                {"id": 1, "ts": 18.0, "ttl": 300.0, "size": 60, "busy": false},
                {"id": 2, "ts": 19.0, "ttl": 300.0, "size": 50, "busy": true},
            ],
            "new_size": 50,
            "now": 20.0,
            "budget": 120,
            "max_entries": 4,
            "source_valid": true,
        }))
        .unwrap();
        assert_eq!(evict["expired"], json!([0]));
        assert_eq!(evict["evict"], json!([1]));
        assert_eq!(evict["store"], true);

        let m0 = json!({"role": "user", "content": "hi"});
        let m1 = json!({"role": "assistant", "content": "hello"});
        let ph = short_list_prefix_hash(std::slice::from_ref(&m0), 1);
        let tools = json!([{"name": "read_files"}]);
        let th = short_content_hash(&tools);
        let rebuilt = snapshot_delta_restore_lineage_and_rebuild(&json!({
            "mode": "rebuild_snapshots",
            "rows": [
                {"payload": {"type": "messages_snapshot", "turn": "t1", "roundNum": 1, "messages": [m0], "tools": tools, "toolsHash": th}},
                {"payload": {"type": "messages_snapshot", "turn": "t1", "roundNum": 2, "snapshotDeltaVersion": 2, "prefixLen": 1, "prefixHash": ph, "messageCount": 2, "newMessages": [m1], "toolsHash": th}},
            ],
        }))
        .unwrap();
        let payloads = rebuilt["payloads"].as_array().unwrap();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1]["messages"].as_array().unwrap().len(), 2);
        assert_eq!(payloads[1]["tools"], tools);
        assert!(payloads[1].get("degraded").is_none());
    }
}
