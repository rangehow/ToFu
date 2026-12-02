//! Deep second-pass pure-Rust ops for `delivery_and_events.*`:
//! - `event_log.py` (maintenance tick planner/applier, prune-page folding, append validation/building, bounds normalization)
//! - `event_delivery_profile.py` (explicit state-dict transition + snapshot)
//! - `event_delivery.py` (off-hot-path init/snapshot/receipt/lane-exclusion/storage-error-code)
//! - `persistence_wait.py` (checkpoint planner + backoff/log formatter)
//! - `persistence_store.py` (store command builder & transcript response normalizer)

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::native_runtime::{py_truthy, strict_i64};

const MAINTENANCE_FAILURE_BACKOFF_MAX_S: f64 = 900.0;

fn as_f64(v: Option<&Value>, default: f64) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(default)
}

fn as_i64(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|u| u as i64))
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn as_bool(v: Option<&Value>, default: bool) -> bool {
    v.and_then(Value::as_bool).unwrap_or(default)
}

fn backlog_cadence(normal_interval_s: f64, has_backlog: bool, backlog_interval_s: f64) -> f64 {
    if has_backlog {
        normal_interval_s.min(backlog_interval_s)
    } else {
        normal_interval_s
    }
}

fn maintenance_failure_backoff(failures: i64, backlog_interval_s: f64) -> f64 {
    if failures <= 0 {
        return 0.0;
    }
    let exp = failures.min(6) as u32;
    MAINTENANCE_FAILURE_BACKOFF_MAX_S.min(backlog_interval_s * (1u64 << exp) as f64)
}

fn default_maintenance_state() -> Map<String, Value> {
    let mut m = Map::new();
    for k in [
        "last_task_event_prune",
        "last_attempt_prune",
        "last_sync_prune",
        "last_receipt_prune",
        "last_trash_prune",
        "last_tool_artifact_prune",
        "last_reclaim",
    ] {
        m.insert(k.to_string(), json!(0.0));
    }
    for k in [
        "attempt_backlog",
        "sync_backlog",
        "receipt_backlog",
        "trash_backlog",
        "tool_artifact_backlog",
        "reclaim_backlog",
        "task_event_retention_enabled",
        "task_event_backlog",
    ] {
        m.insert(k.to_string(), Value::Bool(true));
    }
    m.insert("reclaim_offline_required".to_string(), Value::Bool(false));
    m.insert("maintenance_circuit_open".to_string(), Value::Bool(false));
    for k in [
        "task_event_failures",
        "attempt_failures",
        "sync_failures",
        "receipt_failures",
        "trash_failures",
        "tool_artifact_failures",
        "reclaim_failures",
    ] {
        m.insert(k.to_string(), json!(0));
    }
    m
}

fn merge_maintenance_state(raw: Option<&Value>) -> Map<String, Value> {
    let mut state = default_maintenance_state();
    if let Some(obj) = raw.and_then(Value::as_object) {
        for (k, v) in obj {
            state.insert(k.clone(), v.clone());
        }
    }
    state
}

/// Plan one tick of `_sidecar_maintenance_loop`, honoring current module-global
/// intervals/TTLs/reclaim params passed via `config`.
fn sidecar_maintenance_plan_tick(payload: &Value) -> RpcResult<Value> {
    let mut state = merge_maintenance_state(payload.get("state"));
    if as_bool(state.get("maintenance_circuit_open"), false) {
        return Ok(json!({
            "circuit_open": true,
            "due_units": [],
            "next_state": Value::Object(state),
        }));
    }

    let empty_cfg = Map::new();
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_cfg);
    let now_ms = as_i64(payload.get("now_ms"), 0);
    let now_mono = as_f64(payload.get("now_mono"), 0.0);
    let backlog_interval_s = as_f64(cfg.get("backlog_maintenance_interval_s"), 30.0);

    let mut due_units: Vec<Value> = Vec::new();

    // 1. task_event
    let te_backlog = as_bool(state.get("task_event_backlog"), true);
    let te_failures = as_i64(state.get("task_event_failures"), 0);
    let te_interval = backlog_cadence(
        as_f64(cfg.get("task_event_prune_interval_s"), 300.0),
        te_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(te_failures, backlog_interval_s));
    if as_bool(state.get("task_event_retention_enabled"), true)
        && now_mono - as_f64(state.get("last_task_event_prune"), 0.0) >= te_interval
    {
        state.insert("last_task_event_prune".to_string(), json!(now_mono));
        let batch_rows = if te_backlog {
            as_i64(cfg.get("prune_backlog_batch_rows"), 1000)
        } else {
            as_i64(cfg.get("prune_batch_rows"), 25)
        };
        due_units.push(json!({
            "unit": "task_event",
            "operation_label": "task-event retention",
            "batch_rows": batch_rows,
            "interval_s": te_interval,
        }));
    }

    // 2. attempt_event
    let att_backlog = as_bool(state.get("attempt_backlog"), true);
    let att_failures = as_i64(state.get("attempt_failures"), 0);
    let att_interval = backlog_cadence(
        as_f64(cfg.get("attempt_event_prune_interval_s"), 300.0),
        att_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(
        att_failures,
        backlog_interval_s,
    ));
    let att_ttl_ms = as_i64(cfg.get("attempt_event_ttl_ms"), 0);
    if now_mono - as_f64(state.get("last_attempt_prune"), 0.0) >= att_interval && att_ttl_ms > 0 {
        state.insert("last_attempt_prune".to_string(), json!(now_mono));
        let max_attempts = if att_backlog {
            256
        } else {
            as_i64(cfg.get("attempt_event_prune_max_attempts"), 16)
        };
        let max_rows = if att_backlog {
            as_i64(cfg.get("attempt_event_prune_backlog_rows"), 4096)
        } else {
            as_i64(cfg.get("attempt_event_prune_max_rows"), 256)
        };
        due_units.push(json!({
            "unit": "attempt_event",
            "operation_label": "attempt-event retention",
            "command": "turn.events.prune",
            "payload": {
                "settled_before_ms": now_ms - att_ttl_ms,
                "max_attempts": max_attempts,
                "max_rows": max_rows,
            },
            "deadline": 60,
            "interval_s": att_interval,
        }));
    }

    // 3. sync_log
    let sync_backlog = as_bool(state.get("sync_backlog"), true);
    let sync_failures = as_i64(state.get("sync_failures"), 0);
    let sync_interval = backlog_cadence(
        as_f64(cfg.get("conversation_sync_prune_interval_s"), 300.0),
        sync_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(
        sync_failures,
        backlog_interval_s,
    ));
    let sync_ttl_ms = as_i64(cfg.get("conversation_sync_replay_ttl_ms"), 0);
    if now_mono - as_f64(state.get("last_sync_prune"), 0.0) >= sync_interval && sync_ttl_ms > 0 {
        state.insert("last_sync_prune".to_string(), json!(now_mono));
        let max_rows = if sync_backlog {
            as_i64(cfg.get("conversation_sync_prune_backlog_rows"), 20_000)
        } else {
            as_i64(cfg.get("conversation_sync_prune_max_rows"), 512)
        };
        due_units.push(json!({
            "unit": "sync_log",
            "operation_label": "sync-log retention",
            "command": "turn.sync.prune",
            "payload": {
                "created_before_ms": now_ms - sync_ttl_ms,
                "max_rows": max_rows,
            },
            "deadline": 60,
            "interval_s": sync_interval,
        }));
    }

    // 4. command_receipt
    let rec_backlog = as_bool(state.get("receipt_backlog"), true);
    let rec_failures = as_i64(state.get("receipt_failures"), 0);
    let rec_interval = backlog_cadence(
        as_f64(cfg.get("command_receipt_prune_interval_s"), 300.0),
        rec_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(
        rec_failures,
        backlog_interval_s,
    ));
    if now_mono - as_f64(state.get("last_receipt_prune"), 0.0) >= rec_interval {
        state.insert("last_receipt_prune".to_string(), json!(now_mono));
        let rec_ttl_ms = as_i64(cfg.get("command_receipt_ttl_ms"), 0);
        let limit = if rec_backlog {
            as_i64(cfg.get("command_receipt_prune_backlog_rows"), 20_000)
        } else {
            as_i64(cfg.get("command_receipt_prune_max_rows"), 512)
        };
        due_units.push(json!({
            "unit": "command_receipt",
            "operation_label": "command-receipt retention",
            "command": "command.receipt.prune",
            "payload": {
                "created_before_ms": now_ms - rec_ttl_ms,
                "limit": limit,
            },
            "deadline": 60,
            "interval_s": rec_interval,
        }));
    }

    // 5. conversation_trash
    let trash_backlog = as_bool(state.get("trash_backlog"), true);
    let trash_failures = as_i64(state.get("trash_failures"), 0);
    let trash_interval = backlog_cadence(
        as_f64(cfg.get("conversation_trash_prune_interval_s"), 3600.0),
        trash_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(
        trash_failures,
        backlog_interval_s,
    ));
    if now_mono - as_f64(state.get("last_trash_prune"), 0.0) >= trash_interval {
        state.insert("last_trash_prune".to_string(), json!(now_mono));
        let trash_ttl_ms = as_i64(cfg.get("conversation_trash_ttl_ms"), 30 * 24 * 3600 * 1000);
        due_units.push(json!({
            "unit": "conversation_trash",
            "operation_label": "conversation-trash retention",
            "command": "conversation.trash.prune",
            "payload": {
                "deleted_before_ms": now_ms - trash_ttl_ms,
                "max_conversations": as_i64(cfg.get("conversation_trash_prune_max_conversations"), 2),
            },
            "deadline": 60,
            "interval_s": trash_interval,
        }));
    }

    // 6. tool_artifact
    let ta_backlog = as_bool(state.get("tool_artifact_backlog"), true);
    let ta_failures = as_i64(state.get("tool_artifact_failures"), 0);
    let ta_interval = backlog_cadence(
        as_f64(cfg.get("tool_result_artifact_prune_interval_s"), 300.0),
        ta_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(ta_failures, backlog_interval_s));
    if now_mono - as_f64(state.get("last_tool_artifact_prune"), 0.0) >= ta_interval {
        state.insert("last_tool_artifact_prune".to_string(), json!(now_mono));
        due_units.push(json!({
            "unit": "tool_artifact",
            "operation_label": "tool-result-artifact retention",
            "now_ms": now_ms,
            "interval_s": ta_interval,
        }));
    }

    // 7. reclaim
    let reclaim_backlog = as_bool(state.get("reclaim_backlog"), true);
    let reclaim_failures = as_i64(state.get("reclaim_failures"), 0);
    let reclaim_interval = backlog_cadence(
        as_f64(cfg.get("reclaim_interval_s"), 300.0),
        reclaim_backlog,
        backlog_interval_s,
    )
    .max(maintenance_failure_backoff(
        reclaim_failures,
        backlog_interval_s,
    ));
    let reclaim_pages = as_i64(cfg.get("reclaim_pages"), 8192);
    if reclaim_pages > 0
        && !as_bool(state.get("reclaim_offline_required"), false)
        && now_mono - as_f64(state.get("last_reclaim"), 0.0) >= reclaim_interval
    {
        state.insert("last_reclaim".to_string(), json!(now_mono));
        due_units.push(json!({
            "unit": "reclaim",
            "operation_label": "storage reclaim",
            "command": "system.reclaim",
            "payload": {
                "max_pages": reclaim_pages,
                "min_free_pages": as_i64(cfg.get("reclaim_min_free_pages"), 1024),
                "budget_ms": as_i64(cfg.get("reclaim_budget_ms"), 250),
            },
            "deadline": 90,
            "interval_s": reclaim_interval,
        }));
    }

    Ok(json!({
        "circuit_open": false,
        "due_units": due_units,
        "next_state": Value::Object(state),
    }))
}

fn sidecar_maintenance_apply_result(payload: &Value) -> RpcResult<Value> {
    let mut state = merge_maintenance_state(payload.get("state"));
    let empty_cfg = Map::new();
    let cfg = payload
        .get("config")
        .and_then(Value::as_object)
        .unwrap_or(&empty_cfg);
    let backlog_interval_s = as_f64(cfg.get("backlog_maintenance_interval_s"), 30.0);
    let unit = payload.get("unit").and_then(Value::as_str).unwrap_or("");
    let ok = as_bool(payload.get("ok"), true);
    let mut warnings: Vec<String> = Vec::new();
    let mut circuit_opened = false;
    let mut abort_tick = false;

    let (fail_key, backlog_key, op_label) = match unit {
        "task_event" => (
            "task_event_failures",
            "task_event_backlog",
            "task-event retention",
        ),
        "attempt_event" => (
            "attempt_failures",
            "attempt_backlog",
            "attempt-event retention",
        ),
        "sync_log" => ("sync_failures", "sync_backlog", "sync-log retention"),
        "command_receipt" => (
            "receipt_failures",
            "receipt_backlog",
            "command-receipt retention",
        ),
        "conversation_trash" => (
            "trash_failures",
            "trash_backlog",
            "conversation-trash retention",
        ),
        "tool_artifact" => (
            "tool_artifact_failures",
            "tool_artifact_backlog",
            "tool-result-artifact retention",
        ),
        "reclaim" => ("reclaim_failures", "reclaim_backlog", "storage reclaim"),
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown maintenance unit: {unit}"
            )))
        }
    };

    if !ok {
        let err_msg = payload
            .get("error_message")
            .and_then(Value::as_str)
            .unwrap_or("");
        let err_code = payload
            .get("error_code")
            .and_then(Value::as_str)
            .unwrap_or("");
        let lower = err_msg.to_lowercase();
        if lower.contains("migration") && lower.contains("paus") {
            state.insert(fail_key.to_string(), json!(0));
            abort_tick = true;
        } else if err_code == "database_timeout" {
            state.insert("maintenance_circuit_open".to_string(), Value::Bool(true));
            if unit == "reclaim" {
                state.insert("reclaim_backlog".to_string(), Value::Bool(false));
            }
            circuit_opened = true;
            abort_tick = true;
            warnings.push(format!(
                "[EventLog] online storage maintenance disabled until restart: {op_label} exceeded the shared writer budget ({err_msg})"
            ));
        } else {
            let next_fail = as_i64(state.get(fail_key), 0) + 1;
            state.insert(fail_key.to_string(), json!(next_fail));
            state.insert(backlog_key.to_string(), Value::Bool(true));
            if unit == "task_event" {
                let interval_s = as_f64(payload.get("interval_s"), 300.0);
                let next_s =
                    interval_s.max(maintenance_failure_backoff(next_fail, backlog_interval_s));
                warnings.push(format!(
                    "[EventLog] task-event retention failed ({next_fail} consecutive, next pass in {next_s:.0}s): {err_msg}"
                ));
            } else {
                warnings.push(format!(
                    "[EventLog] {op_label} failed ({next_fail} consecutive): {err_msg}"
                ));
            }
        }
        return Ok(json!({
            "next_state": Value::Object(state),
            "warnings": warnings,
            "circuit_opened": circuit_opened,
            "abort_tick": abort_tick,
        }));
    }

    let empty_resp = Map::new();
    let resp = payload
        .get("response")
        .and_then(Value::as_object)
        .unwrap_or(&empty_resp);
    let cur_reclaim = as_bool(state.get("reclaim_backlog"), true);

    match unit {
        "task_event" => {
            let empty_map = Map::new();
            let stream = resp
                .get("stream")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let structural = resp
                .get("structural")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let deferred = if py_truthy(stream.get("deferred")) {
                stream
            } else {
                structural
            };
            if py_truthy(deferred.get("deferred")) {
                state.insert(
                    "task_event_retention_enabled".to_string(),
                    Value::Bool(false),
                );
                state.insert("task_event_backlog".to_string(), Value::Bool(false));
                let reason = deferred
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("None");
                let req_idx = deferred
                    .get("required_index")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                warnings.push(format!(
                    "[EventLog] task-event retention disabled until restart: reason={reason} required_index={req_idx}"
                ));
            } else {
                state.insert(
                    "task_event_backlog".to_string(),
                    Value::Bool(
                        py_truthy(stream.get("remaining"))
                            || py_truthy(structural.get("remaining")),
                    ),
                );
            }
            let any_del = py_truthy(stream.get("deleted")) || py_truthy(structural.get("deleted"));
            state.insert(
                "reclaim_backlog".to_string(),
                Value::Bool(cur_reclaim || any_del),
            );
        }
        "attempt_event" => {
            state.insert(
                "attempt_backlog".to_string(),
                Value::Bool(py_truthy(resp.get("remaining"))),
            );
            state.insert(
                "reclaim_backlog".to_string(),
                Value::Bool(cur_reclaim || py_truthy(resp.get("deleted_rows"))),
            );
        }
        "sync_log" => {
            state.insert(
                "sync_backlog".to_string(),
                Value::Bool(py_truthy(resp.get("remaining"))),
            );
            state.insert(
                "reclaim_backlog".to_string(),
                Value::Bool(cur_reclaim || py_truthy(resp.get("deletedRows"))),
            );
        }
        "command_receipt" => {
            state.insert(
                "receipt_backlog".to_string(),
                Value::Bool(py_truthy(resp.get("has_more"))),
            );
            state.insert(
                "reclaim_backlog".to_string(),
                Value::Bool(cur_reclaim || py_truthy(resp.get("deleted"))),
            );
        }
        "conversation_trash" => {
            state.insert(
                "trash_backlog".to_string(),
                Value::Bool(py_truthy(resp.get("remaining"))),
            );
            state.insert(
                "reclaim_backlog".to_string(),
                Value::Bool(cur_reclaim || py_truthy(resp.get("purgedConversations"))),
            );
        }
        "tool_artifact" => {
            state.insert(
                "tool_artifact_backlog".to_string(),
                Value::Bool(py_truthy(resp.get("remaining"))),
            );
            state.insert(
                "reclaim_backlog".to_string(),
                Value::Bool(cur_reclaim || py_truthy(resp.get("deleted"))),
            );
        }
        "reclaim" => {
            let reclaimed = as_i64(resp.get("reclaimed"), 0);
            let freelist = as_i64(resp.get("freelist"), 0);
            let min_free = as_i64(cfg.get("reclaim_min_free_pages"), 1024);
            let backend = resp.get("backend").and_then(Value::as_str).unwrap_or("");
            if backend == "tofu-db" {
                if py_truthy(resp.get("offline_required")) {
                    state.insert("reclaim_offline_required".to_string(), Value::Bool(true));
                    state.insert("reclaim_backlog".to_string(), Value::Bool(false));
                    let rc = resp
                        .get("reason_code")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    warnings.push(format!(
                        "[EventLog] online page reclaim disabled until restart: the native TofuDB authority owns all reclamation and this engine build reports no online collector (reason={rc}); use the documented offline collect-garbage CLI for the native backend."
                    ));
                } else {
                    state.insert(
                        "reclaim_backlog".to_string(),
                        Value::Bool(py_truthy(resp.get("more_candidates"))),
                    );
                }
            } else if py_truthy(resp.get("offline_required")) {
                state.insert("reclaim_offline_required".to_string(), Value::Bool(true));
                state.insert("reclaim_backlog".to_string(), Value::Bool(false));
                if resp.get("reason_code").and_then(Value::as_str)
                    == Some("unsupported_storage_topology")
                {
                    let sc = resp
                        .get("storage_class")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    let ft = resp
                        .get("filesystem_type")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    warnings.push(format!(
                        "[EventLog] online page reclaim disabled until restart: authority storage is {sc} ({ft}); automatic SQLite page relocation never enters the shared writer on this topology. Use the documented offline storage_deep_clean workflow."
                    ));
                } else {
                    let fl_gib = as_i64(resp.get("freelist_bytes"), 0) as f64 / 1_073_741_824.0;
                    let fl_pct = as_f64(resp.get("freelist_ratio"), 0.0) * 100.0;
                    let file_gib = as_i64(resp.get("file_bytes"), 0) as f64 / 1_073_741_824.0;
                    warnings.push(format!(
                        "[EventLog] online page reclaim disabled until restart: the SQLite freelist is bulk-compaction sized ({fl_gib:.1} GiB, {fl_pct:.1}% of {file_gib:.1} GiB); run the documented offline storage_deep_clean workflow"
                    ));
                }
            } else {
                state.insert(
                    "reclaim_backlog".to_string(),
                    Value::Bool(reclaimed != 0 && freelist >= min_free),
                );
            }
        }
        _ => {}
    }

    state.insert(fail_key.to_string(), json!(0));
    Ok(json!({
        "next_state": Value::Object(state),
        "warnings": warnings,
        "circuit_opened": false,
        "abort_tick": false,
    }))
}

fn event_log_fold_prune_page(payload: &Value) -> RpcResult<Value> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("event");
    let deleted_total = as_i64(payload.get("deleted_total"), 0);
    let batches = as_i64(payload.get("batches"), 0);
    let batch_rows = as_i64(payload.get("batch_rows"), 25);
    let empty_map = Map::new();
    let resp = payload
        .get("response")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);

    if kind == "event" && py_truthy(resp.get("deferred")) {
        let reason = resp
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unavailable");
        let req_idx = resp
            .get("required_index")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(json!({
            "result": {
                "deleted": deleted_total,
                "batches": batches + 1,
                "remaining": false,
                "deferred": true,
                "reason": reason,
                "required_index": req_idx,
            },
            "stop": true,
        }));
    }

    let deleted = as_i64(resp.get("deleted"), 0);
    let next_deleted = deleted_total + deleted;
    let next_batches = batches + 1;
    let remaining = if kind == "tool_artifact" {
        py_truthy(resp.get("hasMore"))
    } else if resp.contains_key("has_more") {
        py_truthy(resp.get("has_more"))
    } else {
        deleted >= batch_rows
    };
    Ok(json!({
        "result": {
            "deleted": next_deleted,
            "batches": next_batches,
            "remaining": remaining,
        },
        "stop": !remaining,
    }))
}

fn event_log_append_validate_and_build(payload: &Value) -> RpcResult<Value> {
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("validate");
    if phase == "check_rejection" {
        let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
        let event_id = payload.get("event_id").cloned().unwrap_or(Value::Null);
        let rejected = payload
            .get("result")
            .and_then(Value::as_object)
            .and_then(|r| r.get("rejected"))
            .and_then(Value::as_str);
        if matches!(rejected, Some("attempt_not_live" | "worker_claim_stale")) {
            let reason = rejected.unwrap();
            let prefix: String = task_id.chars().take(8).collect();
            let eid_str = match &event_id {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            return Ok(json!({
                "stale": true,
                "message": format!("event {eid_str} for task {prefix} rejected: publication refused: {reason}"),
            }));
        }
        return Ok(json!({"stale": false}));
    }

    if !py_truthy(payload.get("task_id")) {
        return Err(RpcError::event_durability_error(
            "task_id is required for durable events",
        ));
    }
    if payload.get("event_id").is_none_or(Value::is_null) {
        return Err(RpcError::event_durability_error(
            "event_id is required; TaskRuntime owns sequence allocation",
        ));
    }
    if payload.get("event_is_dict") != Some(&Value::Bool(true)) {
        return Err(RpcError::event_durability_error(
            "durable task events must be objects",
        ));
    }

    let require_live = match payload.get("require_attempts_live") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Array(arr)) => {
            if arr.is_empty()
                || arr.len() > 2
                || arr.iter().any(|v| {
                    v.as_str()
                        .is_none_or(|s| s.is_empty() || s.chars().count() > 128)
                })
            {
                return Err(RpcError::event_durability_error(
                    "require_attempts_live must be 1-2 attempt ids of <=128 chars",
                ));
            }
            Value::Array(arr.clone())
        }
        _ => {
            return Err(RpcError::event_durability_error(
                "require_attempts_live must be 1-2 attempt ids of <=128 chars",
            ))
        }
    };

    let task_id_str = match payload.get("task_id") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    let sequence = as_i64(payload.get("event_id"), 0);
    let batch_timeout = as_f64(payload.get("batch_timeout"), 5.0);
    let worker_claim = payload.get("worker_claim").filter(|v| !v.is_null());
    let user_id = payload.get("user_id").filter(|v| !v.is_null());

    let mut batch_kwargs = Map::new();
    batch_kwargs.insert("task_id".to_string(), Value::String(task_id_str.clone()));
    batch_kwargs.insert("sequence".to_string(), json!(sequence));
    batch_kwargs.insert("wait".to_string(), Value::Bool(true));
    batch_kwargs.insert("timeout".to_string(), json!(batch_timeout));
    batch_kwargs.insert("require_attempts_live".to_string(), require_live.clone());
    if let Some(wc) = worker_claim {
        batch_kwargs.insert("worker_claim".to_string(), wc.clone());
    }
    if let Some(uid) = user_id {
        batch_kwargs.insert("user_id".to_string(), uid.clone());
    }

    let mut fallback_payload = Map::new();
    fallback_payload.insert("task_id".to_string(), Value::String(task_id_str));
    fallback_payload.insert("sequence".to_string(), json!(sequence));
    if !require_live.is_null() {
        fallback_payload.insert("require_attempts_live".to_string(), require_live.clone());
    }
    if let Some(wc) = worker_claim {
        fallback_payload.insert("worker_claim".to_string(), wc.clone());
    }
    if let Some(uid) = user_id {
        fallback_payload.insert("user_id".to_string(), uid.clone());
    }

    Ok(json!({
        "require_attempts_live": require_live,
        "batch_kwargs": Value::Object(batch_kwargs),
        "fallback_payload": Value::Object(fallback_payload),
    }))
}

fn event_log_normalize_bounds(payload: &Value) -> RpcResult<Value> {
    if payload.get("mode").and_then(Value::as_str) == Some("read_limits") {
        let requested = as_i64(payload.get("limit"), 10_000).clamp(1, 100_000);
        let after = match payload.get("since_event_id") {
            None | Some(Value::Null) => -1,
            Some(v) => as_i64(Some(v), -1),
        };
        return Ok(json!({"requested": requested, "after": after}));
    }

    let empty = Map::new();
    let bounds = payload
        .get("bounds")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let retained_count = as_i64(bounds.get("retained_count"), 0).max(0);
    if retained_count == 0 {
        return Ok(json!({
            "retained_count": 0,
            "base_cursor": 0,
            "next_cursor": 0,
        }));
    }
    let base_cursor = as_i64(bounds.get("base_cursor"), 0).max(0);
    let next_cursor = (base_cursor + 1).max(as_i64(bounds.get("next_cursor"), 0));
    Ok(json!({
        "retained_count": retained_count,
        "base_cursor": base_cursor,
        "next_cursor": next_cursor,
    }))
}

/// Explicit state-dict transition op for `event_delivery_profile.py`.
fn delivery_profile_transition(payload: &Value) -> RpcResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    if action == "init" {
        let every = as_i64(payload.get("every"), 1);
        let init = crate::lifecycle_and_delivery::dispatch(
            "lifecycle_and_delivery.delivery_profile_init_state",
            &json!({
                "anchors": payload.get("anchors").cloned().unwrap_or(json!([])),
                "attempt_outcomes": payload.get("attempt_outcomes").cloned().unwrap_or(json!([])),
            }),
        )?;
        let state = json!({
            "every": every,
            "seen": 0,
            "selected": 0,
            "completed": 0,
            "invalid": 0,
            "observer_errors": 0,
            "failed_rounds": 0,
            "peak_frames": 0,
            "active_frames": 0,
            "barrier_errors": 0,
            "accepted_frames": 0,
            "acknowledged_frames": 0,
            "failed_attempts": 0,
            "publish_errors": 0,
            "active": {},
            "slow": [],
            "stages": init["stages"],
            "outcomes": init["outcomes"],
            "attempt_outcomes": init["attempt_outcomes"],
        });
        return Ok(json!({"state": state}));
    }

    let mut state = payload
        .get("state")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value_error("state must be an object"))?;
    let empty_args = Map::new();
    let args = payload
        .get("args")
        .and_then(Value::as_object)
        .unwrap_or(&empty_args);

    let record_stage = |st: &mut Map<String, Value>, stage: &str, nanos: i64| -> RpcResult<()> {
        let row = st
            .get("stages")
            .and_then(Value::as_object)
            .and_then(|s| s.get(stage))
            .cloned()
            .ok_or_else(|| RpcError::key_error(stage.to_string()))?;
        let res = crate::lifecycle_and_delivery::dispatch(
            "lifecycle_and_delivery.delivery_profile_record_stage",
            &json!({"row": row, "nanos": nanos}),
        )?;
        if res["invalid"] == Value::Bool(true) {
            let inv = as_i64(st.get("invalid"), 0) + 1;
            st.insert("invalid".to_string(), json!(inv));
        } else if let Some(stages) = st.get_mut("stages").and_then(Value::as_object_mut) {
            stages.insert(stage.to_string(), res["row"].clone());
        }
        Ok(())
    };

    let sample_key = |a: &Map<String, Value>| -> String {
        match a.get("sample_number") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => String::new(),
        }
    };

    let mut result_val = Value::Null;
    match action {
        "accept" => {
            let seen = as_i64(state.get("seen"), 0) + 1;
            state.insert("seen".to_string(), json!(seen));
            let every = as_i64(state.get("every"), 1).max(1);
            if (seen - 1) % every != 0 {
                return Ok(json!({"state": Value::Object(state), "result": Value::Null}));
            }
            let now = as_i64(args.get("now_ns"), 0);
            let sequence = as_i64(args.get("sequence"), 0);
            let selected = as_i64(state.get("selected"), 0) + 1;
            let active_frames = as_i64(state.get("active_frames"), 0) + 1;
            let accepted_frames = as_i64(state.get("accepted_frames"), 0) + 1;
            let peak_frames = as_i64(state.get("peak_frames"), 0).max(active_frames);
            state.insert("selected".to_string(), json!(selected));
            state.insert("active_frames".to_string(), json!(active_frames));
            state.insert("accepted_frames".to_string(), json!(accepted_frames));
            state.insert("peak_frames".to_string(), json!(peak_frames));
            let sample = json!({
                "number": seen,
                "frames": [[sequence, now]],
                "dispatch_ns": Value::Null,
                "ack_ns": Value::Null,
                "attempt_end_ns": Value::Null,
                "attempt_wall_ns": 0,
                "attempt_gap_ns": 0,
                "attempts": 0,
                "failed_attempts": 0,
                "published": 0,
                "publish_errors": 0,
                "max_publish_ns": 0,
            });
            if let Some(active) = state.get_mut("active").and_then(Value::as_object_mut) {
                active.insert(seen.to_string(), sample);
            }
            result_val = json!(seen);
        }
        "accept_frame" => {
            let key = sample_key(args);
            let now = as_i64(args.get("now_ns"), 0);
            let sequence = as_i64(args.get("sequence"), 0);
            if let Some(frames) = state
                .get_mut("active")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut(&key))
                .and_then(Value::as_object_mut)
                .and_then(|s| s.get_mut("frames"))
                .and_then(Value::as_array_mut)
            {
                frames.push(json!([sequence, now]));
            }
            let active_frames = as_i64(state.get("active_frames"), 0) + 1;
            let accepted_frames = as_i64(state.get("accepted_frames"), 0) + 1;
            let peak_frames = as_i64(state.get("peak_frames"), 0).max(active_frames);
            state.insert("active_frames".to_string(), json!(active_frames));
            state.insert("accepted_frames".to_string(), json!(accepted_frames));
            state.insert("peak_frames".to_string(), json!(peak_frames));
        }
        "dispatch" => {
            let key = sample_key(args);
            let now = as_i64(args.get("now_ns"), 0);
            let mut waits: Vec<i64> = Vec::new();
            if let Some(sample) = state
                .get_mut("active")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut(&key))
                .and_then(Value::as_object_mut)
            {
                if sample.get("dispatch_ns").is_none_or(Value::is_null) {
                    sample.insert("dispatch_ns".to_string(), json!(now));
                    if let Some(frames) = sample.get("frames").and_then(Value::as_array) {
                        for pair in frames {
                            if let Some(accepted) = pair.get(1).and_then(Value::as_i64) {
                                waits.push(now - accepted);
                            }
                        }
                    }
                }
            }
            for w in waits {
                record_stage(&mut state, "fifo_wait", w)?;
            }
        }
        "attempt_start" => {
            let key = sample_key(args);
            let now = as_i64(args.get("now_ns"), 0);
            let mut gap_opt: Option<i64> = None;
            if let Some(sample) = state
                .get_mut("active")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut(&key))
                .and_then(Value::as_object_mut)
            {
                if let Some(prev_end) = sample.get("attempt_end_ns").and_then(Value::as_i64) {
                    let gap = now - prev_end;
                    gap_opt = Some(gap);
                    let next_gap = as_i64(sample.get("attempt_gap_ns"), 0) + gap.max(0);
                    sample.insert("attempt_gap_ns".to_string(), json!(next_gap));
                }
            }
            if let Some(gap) = gap_opt {
                record_stage(&mut state, "attempt_gap", gap)?;
            }
            result_val = json!(now);
        }
        "attempt_end" => {
            let key = sample_key(args);
            let now = as_i64(args.get("now_ns"), 0);
            let start = as_i64(args.get("start"), 0);
            let failed = as_bool(args.get("failed"), false);
            let outcome = args.get("outcome").cloned().unwrap_or(Value::Null);
            let stage_row = state
                .get("stages")
                .and_then(Value::as_object)
                .and_then(|s| s.get("storage_attempt"))
                .cloned()
                .ok_or_else(|| RpcError::key_error("storage_attempt"))?;
            let res = crate::lifecycle_and_delivery::dispatch(
                "lifecycle_and_delivery.delivery_profile_attempt_end",
                &json!({
                    "stage_row": stage_row,
                    "attempt_outcomes": state.get("attempt_outcomes").cloned().unwrap_or(json!({})),
                    "start": start,
                    "now": now,
                    "failed": failed,
                    "outcome": outcome,
                }),
            )?;
            if res["invalid"] == Value::Bool(true) {
                let inv = as_i64(state.get("invalid"), 0) + 1;
                state.insert("invalid".to_string(), json!(inv));
            } else if let Some(stages) = state.get_mut("stages").and_then(Value::as_object_mut) {
                stages.insert("storage_attempt".to_string(), res["stage_row"].clone());
            }
            state.insert(
                "attempt_outcomes".to_string(),
                res["attempt_outcomes"].clone(),
            );
            let wall_delta = as_i64(res.get("wall_delta"), 0);
            if let Some(sample) = state
                .get_mut("active")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut(&key))
                .and_then(Value::as_object_mut)
            {
                sample.insert(
                    "attempt_wall_ns".to_string(),
                    json!(as_i64(sample.get("attempt_wall_ns"), 0) + wall_delta),
                );
                sample.insert("attempt_end_ns".to_string(), json!(now));
                sample.insert(
                    "attempts".to_string(),
                    json!(as_i64(sample.get("attempts"), 0) + 1),
                );
                sample.insert(
                    "failed_attempts".to_string(),
                    json!(as_i64(sample.get("failed_attempts"), 0) + i64::from(failed)),
                );
            }
            state.insert(
                "failed_attempts".to_string(),
                json!(as_i64(state.get("failed_attempts"), 0) + i64::from(failed)),
            );
        }
        "acknowledge" => {
            let key = sample_key(args);
            let now = as_i64(args.get("now_ns"), 0);
            let mut wall_opt: Option<i64> = None;
            let mut n_frames = 0i64;
            if let Some(sample) = state
                .get_mut("active")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.get_mut(&key))
                .and_then(Value::as_object_mut)
            {
                sample.insert("ack_ns".to_string(), json!(now));
                n_frames = sample
                    .get("frames")
                    .and_then(Value::as_array)
                    .map_or(0, |f| f.len() as i64);
                let dispatch_ns = sample
                    .get("dispatch_ns")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| RpcError::type_error("dispatch_ns missing on acknowledge"))?;
                wall_opt = Some(now - dispatch_ns);
            }
            state.insert(
                "acknowledged_frames".to_string(),
                json!(as_i64(state.get("acknowledged_frames"), 0) + n_frames),
            );
            if let Some(wall) = wall_opt {
                record_stage(&mut state, "persistence_wall", wall)?;
            }
        }
        "publication" => {
            let key = sample_key(args);
            let sample_clone = state
                .get("active")
                .and_then(Value::as_object)
                .and_then(|a| a.get(&key))
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| RpcError::key_error(key.clone()))?;
            let res = crate::lifecycle_and_delivery::dispatch(
                "lifecycle_and_delivery.delivery_profile_publication",
                &json!({
                    "frames": sample_clone.get("frames").cloned().unwrap_or(json!([])),
                    "sequence": args.get("sequence").cloned().unwrap_or(json!(0)),
                    "ack_ns": sample_clone.get("ack_ns").cloned().unwrap_or(Value::Null),
                    "visibility_start": args.get("visibility_start").cloned().unwrap_or(Value::Null),
                    "callback_start": args.get("callback_start").cloned().unwrap_or(Value::Null),
                    "end": args.get("end").cloned().unwrap_or(Value::Null),
                    "stages": state.get("stages").cloned().unwrap_or(json!({})),
                }),
            )?;
            let inv = as_i64(state.get("invalid"), 0) + as_i64(res.get("invalid_count"), 0);
            state.insert("invalid".to_string(), json!(inv));
            if res["valid"] == Value::Bool(true) {
                state.insert("stages".to_string(), res["stages"].clone());
                let accept_to_end = as_i64(res.get("accept_to_end"), 0);
                let cb_present = args.get("callback_start").is_some_and(|v| !v.is_null());
                let failed = as_bool(args.get("failed"), false);
                if let Some(sample) = state
                    .get_mut("active")
                    .and_then(Value::as_object_mut)
                    .and_then(|a| a.get_mut(&key))
                    .and_then(Value::as_object_mut)
                {
                    let prev_max = as_i64(sample.get("max_publish_ns"), 0);
                    sample.insert(
                        "max_publish_ns".to_string(),
                        json!(prev_max.max(accept_to_end)),
                    );
                    sample.insert(
                        "published".to_string(),
                        json!(as_i64(sample.get("published"), 0) + i64::from(cb_present)),
                    );
                    sample.insert(
                        "publish_errors".to_string(),
                        json!(as_i64(sample.get("publish_errors"), 0) + i64::from(failed)),
                    );
                }
                state.insert(
                    "publish_errors".to_string(),
                    json!(as_i64(state.get("publish_errors"), 0) + i64::from(failed)),
                );
            }
        }
        "failed_round" => {
            state.insert(
                "failed_rounds".to_string(),
                json!(as_i64(state.get("failed_rounds"), 0) + 1),
            );
        }
        "finish" => {
            let key = sample_key(args);
            let outcome = args
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or("committed");
            let max_slow = as_i64(args.get("max_slow_samples"), 16);
            let removed = state
                .get_mut("active")
                .and_then(Value::as_object_mut)
                .and_then(|a| a.remove(&key));
            if let Some(sample_val) = removed {
                let empty_obj = Map::new();
                let s = sample_val.as_object().unwrap_or(&empty_obj);
                let frames = s
                    .get("frames")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let n_frames = frames.len() as i64;
                let first_ns = frames
                    .first()
                    .and_then(|p| p.get(1))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                state.insert(
                    "active_frames".to_string(),
                    json!(as_i64(state.get("active_frames"), 0) - n_frames),
                );
                state.insert(
                    "completed".to_string(),
                    json!(as_i64(state.get("completed"), 0) + 1),
                );
                if let Some(outcomes) = state.get_mut("outcomes").and_then(Value::as_object_mut) {
                    let next_o = as_i64(outcomes.get(outcome), 0) + 1;
                    outcomes.insert(outcome.to_string(), json!(next_o));
                }
                let next_slow = crate::lifecycle_and_delivery::dispatch(
                    "lifecycle_and_delivery.delivery_profile_finish_sample",
                    &json!({
                        "slow": state.get("slow").cloned().unwrap_or(json!([])),
                        "sample": {
                            "number": s.get("number").cloned().unwrap_or(json!(0)),
                            "events": n_frames,
                            "first_frame_ns": first_ns,
                            "ack_ns": s.get("ack_ns").cloned().unwrap_or(Value::Null),
                            "attempts": s.get("attempts").cloned().unwrap_or(json!(0)),
                            "failed_attempts": s.get("failed_attempts").cloned().unwrap_or(json!(0)),
                            "published": s.get("published").cloned().unwrap_or(json!(0)),
                            "publish_errors": s.get("publish_errors").cloned().unwrap_or(json!(0)),
                            "attempt_wall_ns": s.get("attempt_wall_ns").cloned().unwrap_or(json!(0)),
                            "attempt_gap_ns": s.get("attempt_gap_ns").cloned().unwrap_or(json!(0)),
                            "max_publish_ns": s.get("max_publish_ns").cloned().unwrap_or(json!(0)),
                        },
                        "outcome": outcome,
                        "max_slow_samples": max_slow,
                    }),
                )?;
                state.insert("slow".to_string(), next_slow);
            }
        }
        "barrier" => {
            let start = as_i64(args.get("start"), 0);
            let end = as_i64(args.get("now_ns"), 0);
            let failed = as_bool(args.get("failed"), false);
            record_stage(&mut state, "flush_wall", end - start)?;
            state.insert(
                "barrier_errors".to_string(),
                json!(as_i64(state.get("barrier_errors"), 0) + i64::from(failed)),
            );
        }
        "failure_outcome" => {
            let code = args.get("code").and_then(Value::as_str);
            let allowed = args
                .get("allowed_outcomes")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let resolved = match code {
                Some(c) if c != "ok" && allowed.iter().any(|v| v.as_str() == Some(c)) => c,
                _ => "other_failure",
            };
            result_val = Value::String(resolved.to_string());
        }
        _ => {
            return Err(RpcError::value_error(format!(
                "unknown delivery_profile action: {action}"
            )))
        }
    }

    Ok(json!({
        "state": Value::Object(state),
        "result": result_val,
    }))
}

fn delivery_profile_snapshot(payload: &Value) -> RpcResult<Value> {
    let empty_obj = Map::new();
    let state = payload
        .get("state")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let policy = payload
        .get("policy")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let now = as_i64(payload.get("now_ns"), 0);
    let metadata_bytes = as_i64(payload.get("metadata_bytes"), 0);
    let max_slow = as_i64(policy.get("maximumSlowSamples"), 16);

    let active_map = state
        .get("active")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let mut active_samples: Vec<Value> = Vec::with_capacity(active_map.len());
    for s in active_map.values() {
        let frames = s
            .get("frames")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let first_ns = frames
            .first()
            .and_then(|p| p.get(1))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        active_samples.push(json!({
            "number": s.get("number").cloned().unwrap_or(json!(0)),
            "events": frames.len(),
            "attempts": s.get("attempts").cloned().unwrap_or(json!(0)),
            "first_frame_ns": first_ns,
            "persistence_started": s.get("dispatch_ns").is_some_and(|v| !v.is_null()),
        }));
    }

    let oldest = crate::lifecycle_and_delivery::dispatch(
        "lifecycle_and_delivery.delivery_profile_oldest_active",
        &json!({
            "active_samples": active_samples,
            "now": now,
            "max_slow_samples": max_slow,
        }),
    )?;

    Ok(json!({
        "enabled": true,
        "contract": policy.get("format").cloned().unwrap_or(Value::Null),
        "sampleEvery": state.get("every").cloned().unwrap_or(json!(1)),
        "seenBatches": state.get("seen").cloned().unwrap_or(json!(0)),
        "selectedBatches": state.get("selected").cloned().unwrap_or(json!(0)),
        "completedSamples": state.get("completed").cloned().unwrap_or(json!(0)),
        "activeSamples": active_map.len(),
        "acceptedFrameAnchors": state.get("accepted_frames").cloned().unwrap_or(json!(0)),
        "acknowledgedFrameAnchors": state.get("acknowledged_frames").cloned().unwrap_or(json!(0)),
        "failedAttempts": state.get("failed_attempts").cloned().unwrap_or(json!(0)),
        "publishErrors": state.get("publish_errors").cloned().unwrap_or(json!(0)),
        "activeFrameAnchors": state.get("active_frames").cloned().unwrap_or(json!(0)),
        "peakFrameAnchors": state.get("peak_frames").cloned().unwrap_or(json!(0)),
        "invalidClocks": state.get("invalid").cloned().unwrap_or(json!(0)),
        "observerErrors": state.get("observer_errors").cloned().unwrap_or(json!(0)),
        "failedPersistenceRounds": state.get("failed_rounds").cloned().unwrap_or(json!(0)),
        "barrierErrors": state.get("barrier_errors").cloned().unwrap_or(json!(0)),
        "outcomes": state.get("outcomes").cloned().unwrap_or(json!({})),
        "policy": Value::Object(policy.clone()),
        "attemptOutcomes": state.get("attempt_outcomes").cloned().unwrap_or(json!({})),
        "stages": state.get("stages").cloned().unwrap_or(json!({})),
        "slowSamples": state.get("slow").cloned().unwrap_or(json!([])),
        "oldestActive": oldest,
        "metadataBytes": metadata_bytes,
    }))
}

fn event_delivery_init_validate(payload: &Value) -> RpcResult<Value> {
    let profile_every = match payload.get("profile_every") {
        None | Some(Value::Null) => {
            let env_str = payload
                .get("env_profile_every")
                .and_then(Value::as_str)
                .unwrap_or("0");
            env_str.trim().parse::<i64>().unwrap_or(0).max(0)
        }
        Some(v) => {
            let Some(n) = strict_i64(Some(v)) else {
                return Err(RpcError::value_error(
                    "profile_every must be a nonnegative integer",
                ));
            };
            if n < 0 {
                return Err(RpcError::value_error(
                    "profile_every must be a nonnegative integer",
                ));
            }
            n
        }
    };

    let budget_max_events = as_i64(payload.get("budget_batch_max_events"), 64);
    let budget_max_bytes = as_i64(payload.get("budget_batch_max_bytes"), 65536);
    let progress_max_frames = as_i64(payload.get("progress_batch_max_frames"), 32);
    let progress_max_wire = as_i64(payload.get("progress_batch_max_wire_bytes"), 65536);
    let retry_attempts = as_i64(payload.get("retry_attempts"), 8).max(1);
    let retry_delay = as_f64(payload.get("retry_delay"), 0.1).max(0.0);

    Ok(json!({
        "profile_every": profile_every,
        "progress_batch_limit": budget_max_events.min(progress_max_frames),
        "progress_batch_byte_limit": budget_max_bytes.min(progress_max_wire),
        "structural_batch_limit": budget_max_events,
        "retry_attempts": retry_attempts,
        "retry_delay": retry_delay,
        "metrics": {
            "accepted": 0,
            "committed": 0,
            "completed": 0,
            "retries": 0,
            "failures": 0,
            "peak_events": 0,
            "peak_bytes": 0,
            "peak_workers": 0,
            "admission_waits": 0,
            "revoked_events": 0,
            "max_lag_ms": 0.0,
            "merged_progress": 0,
            "peak_batches": 0,
        },
    }))
}

fn event_delivery_format_snapshot(payload: &Value) -> RpcResult<Value> {
    let mut out = payload
        .get("metrics")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    out.insert(
        "storage_failures".to_string(),
        payload
            .get("storage_failures")
            .cloned()
            .unwrap_or(json!({})),
    );
    out.insert(
        "pending_events".to_string(),
        json!(as_i64(payload.get("pending_frames"), 0)),
    );
    out.insert(
        "pending_batches".to_string(),
        json!(as_i64(payload.get("count"), 0)),
    );
    out.insert(
        "pending_bytes".to_string(),
        json!(as_i64(payload.get("bytes"), 0)),
    );
    out.insert(
        "workers".to_string(),
        json!(as_i64(payload.get("workers"), 0)),
    );
    out.insert(
        "active_workers".to_string(),
        json!(as_i64(payload.get("active"), 0)),
    );
    out.insert("worker_capacity".to_string(), json!(0));
    out.insert(
        "idle_reuse_workers".to_string(),
        json!(as_i64(payload.get("idle_reuse_workers"), 1)),
    );
    out.insert(
        "event_capacity".to_string(),
        json!(as_i64(payload.get("capacity"), 0)),
    );
    out.insert(
        "progress_batch_capacity".to_string(),
        json!(as_i64(payload.get("progress_batch_limit"), 0)),
    );
    out.insert(
        "byte_capacity".to_string(),
        json!(as_i64(payload.get("byte_capacity"), 0)),
    );
    out.insert(
        "failed_lanes".to_string(),
        json!(as_i64(payload.get("failed_lanes"), 0)),
    );
    let has_profiler = as_bool(payload.get("has_profiler"), false);
    let perf = if has_profiler {
        match payload.get("profiler_snapshot") {
            Some(v) if py_truthy(Some(v)) => v.clone(),
            _ => json!({"enabled": true, "available": false}),
        }
    } else {
        json!({"enabled": false})
    };
    out.insert("performance_profile".to_string(), perf);
    Ok(Value::Object(out))
}

fn event_delivery_flush_receipt(payload: &Value) -> RpcResult<Value> {
    Ok(json!({
        "contract": "tofu.task-event-delivery/v1",
        "accepted": as_i64(payload.get("accepted"), 0),
        "completed": as_i64(payload.get("completed"), 0),
        "revoked": as_bool(payload.get("revoked"), false),
        "visibleCursor": as_i64(payload.get("visible_cursor"), 0),
    }))
}

fn event_delivery_lane_excluded(payload: &Value) -> RpcResult<Value> {
    let empty = Map::new();
    let flags = payload
        .get("flags")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let excluded = py_truthy(flags.get("_eventDeliveryDetached"))
        || py_truthy(flags.get("_transientRuntime"))
        || py_truthy(flags.get("_invocationPublicationFence"))
        || py_truthy(flags.get("has_invocation_event_sink"))
        || py_truthy(flags.get("_flowLiveTurn"))
        || py_truthy(flags.get("_flowRootAttemptId"))
        || py_truthy(flags.get("_flow_managed"))
        || py_truthy(flags.get("_suppressEvents"));
    let worker_started = py_truthy(flags.get("_workerStartedAt"));
    Ok(json!({
        "excluded": excluded,
        "can_bind": !excluded && worker_started,
    }))
}

fn event_delivery_storage_error_code(payload: &Value) -> RpcResult<Value> {
    if payload.get("is_storage_error") != Some(&Value::Bool(true)) {
        return Ok(Value::String(String::new()));
    }
    let wire = payload
        .get("wire_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(wire.unwrap_or(code).to_string()))
}

fn persistence_wait_plan_checkpoint(payload: &Value) -> RpcResult<Value> {
    if payload.get("mode").and_then(Value::as_str) == Some("mark_state_evidence_tail") {
        let before = as_i64(payload.get("before"), 0);
        let after = as_i64(payload.get("after"), 0);
        if after == before + 1 {
            return Ok(json!({"store": [before, after]}));
        }
        return Ok(json!({"store": Value::Null}));
    }

    let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
    let round_num = as_i64(payload.get("round_num"), 0);
    let mut await_events = as_bool(payload.get("await_events"), true);
    let defer_events = as_bool(payload.get("defer_events"), false);
    let is_child = as_bool(payload.get("is_child"), false);
    let has_sink = as_bool(payload.get("has_sink"), false);
    let backlog_failed = as_bool(payload.get("backlog_failed"), false);
    let current_position = as_i64(payload.get("current_position"), 0);

    if phase == "ready" && is_child {
        await_events = false;
    }

    let evidence_tail = payload
        .get("evidence_tail")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .map(|a| (as_i64(a.first(), 0), as_i64(a.get(1), 0)));

    if await_events && defer_events && !has_sink {
        let mut through = current_position;
        if phase == "ready" {
            if let Some((before, after)) = evidence_tail {
                if after == through {
                    through = before;
                }
            }
        }
        return Ok(json!({
            "action": "defer",
            "deferred_ready": [round_num, through],
            "await_deferred": Value::Null,
            "await_current": false,
        }));
    }

    let deferred = payload
        .get("deferred")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .cloned();
    let await_deferred = match deferred {
        Some(arr) if !await_events => Value::Array(arr),
        _ => Value::Null,
    };
    let await_current = await_events || backlog_failed;
    Ok(json!({
        "action": "await",
        "deferred_ready": Value::Null,
        "await_deferred": await_deferred,
        "await_current": await_current,
    }))
}

fn persistence_wait_backoff_and_log(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("retry");
    if mode == "released_log" {
        let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
        let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
        let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
        let round_num = payload.get("round_num").cloned().unwrap_or(json!(0));
        let elapsed_ms = (as_f64(payload.get("elapsed"), 0.0) * 1000.0) as i64;
        let awaited_str = match payload.get("awaited") {
            None | Some(Value::Null) => "-".to_string(),
            Some(v) => as_i64(Some(v), 0).to_string(),
        };
        let cost = payload.get("cost").and_then(Value::as_object);
        let (calls_str, persist_ms_str, queued_ms_str) = match cost {
            None => ("-".to_string(), "-".to_string(), "-".to_string()),
            Some(c) => (
                as_i64(c.get("persist_calls"), 0).to_string(),
                ((as_f64(c.get("persist_seconds"), 0.0) * 1000.0) as i64).to_string(),
                ((as_f64(c.get("queued_seconds"), 0.0) * 1000.0) as i64).to_string(),
            ),
        };
        let outcome = payload
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("ok");
        let msg = format!(
            "[EventBarrier] released task={task_id} conv={conv_id} checkpoint={phase} checkpointRound={round_num} elapsedMs={elapsed_ms} awaitedEvents={awaited_str} persistCalls={calls_str} persistMs={persist_ms_str} queuedMs={queued_ms_str} outcome={outcome}"
        );
        return Ok(json!({"message": msg}));
    }

    let attempt = as_i64(payload.get("attempt"), 1).max(1);
    let base_delay = as_f64(payload.get("base_delay_seconds"), 0.1);
    let max_delay = as_f64(payload.get("max_delay_seconds"), 2.0);
    let now_mono = as_f64(payload.get("now_mono"), 0.0);
    let prev_next_log = as_f64(payload.get("next_log"), 0.0);
    let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
    let label = payload.get("label").and_then(Value::as_str).unwrap_or("");
    let failure_desc = payload
        .get("failure_desc")
        .and_then(Value::as_str)
        .unwrap_or("");

    let should_log = now_mono >= prev_next_log;
    let next_log = if should_log {
        now_mono + 30.0
    } else {
        prev_next_log
    };
    let log_message = if should_log {
        Value::String(format!(
            "[AgentPersistence] task={task_id} operation={label} waiting attempt={attempt} after {failure_desc}"
        ))
    } else {
        Value::Null
    };
    let exp = (attempt - 1).clamp(0, 8) as u32;
    let delay = max_delay.min(base_delay * (1u64 << exp) as f64);
    let until = now_mono + delay;

    Ok(json!({
        "should_log": should_log,
        "next_log": next_log,
        "log_message": log_message,
        "delay": delay,
        "until": until,
    }))
}

fn persistence_build_store_command(payload: &Value) -> RpcResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "confirm_project_context_delivery" => {
            let project_key = payload
                .get("project_key")
                .and_then(Value::as_str)
                .unwrap_or("");
            let empty = Map::new();
            let delivery = payload
                .get("delivery")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let conv_id = delivery
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let token = delivery
                .get("deliveryToken")
                .and_then(Value::as_str)
                .unwrap_or("");
            let user_id = as_i64(delivery.get("userId"), 0);
            if project_key.is_empty() || conv_id.is_empty() || token.is_empty() || user_id < 1 {
                return Ok(json!({"valid": false}));
            }
            Ok(json!({
                "valid": true,
                "command": "project_brain.cursor.confirm",
                "command_id": format!("project-cursor-confirm:{conv_id}:{token}"),
                "user_id": user_id,
                "payload": {
                    "owner_user_id": user_id,
                    "project_key": project_key,
                    "conversation_id": conv_id,
                    "from_sequence": as_i64(delivery.get("fromSequence"), 0),
                    "delivered_sequence": as_i64(delivery.get("toSequence"), 0),
                    "delivery_token": token,
                },
            }))
        }
        "load_transcript" => {
            let Some(doc) = payload.get("document").and_then(Value::as_object) else {
                return Ok(Value::Null);
            };
            let empty = Map::new();
            let meta = doc
                .get("metadata")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let messages = doc
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(json!({
                "messages": messages,
                "updated_at_ms": as_i64(meta.get("updated_at"), 0),
                "revision": as_i64(meta.get("rev"), 0),
            }))
        }
        "archive_transcript" => {
            let archive_id = payload
                .get("archive_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let user_id = payload.get("user_id").cloned().unwrap_or(json!(0));
            let empty = Map::new();
            let identity = payload
                .get("identity")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let msgs_before = {
                let raw = as_i64(payload.get("msgs_before"), 0);
                if raw != 0 {
                    raw
                } else {
                    messages.len() as i64
                }
            };
            let reason_raw = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            let reason: String = reason_raw.chars().take(500).collect();
            let mut cmd_payload = Map::new();
            cmd_payload.insert(
                "archive_id".to_string(),
                Value::String(archive_id.to_string()),
            );
            for (k, v) in identity {
                cmd_payload.insert(k.clone(), v.clone());
            }
            cmd_payload.insert("user_id".to_string(), user_id.clone());
            cmd_payload.insert("messages".to_string(), Value::Array(messages));
            cmd_payload.insert(
                "summary".to_string(),
                Value::String(
                    payload
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
            );
            cmd_payload.insert(
                "receipt".to_string(),
                payload
                    .get("receipt")
                    .filter(|v| py_truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!({})),
            );
            cmd_payload.insert(
                "trigger".to_string(),
                payload
                    .get("trigger")
                    .cloned()
                    .unwrap_or_else(|| Value::String("force".to_string())),
            );
            cmd_payload.insert(
                "task_id".to_string(),
                payload
                    .get("task_id")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            cmd_payload.insert(
                "round_num".to_string(),
                json!(as_i64(payload.get("round_num"), 0)),
            );
            cmd_payload.insert(
                "model".to_string(),
                payload
                    .get("model")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            cmd_payload.insert(
                "tokens_before".to_string(),
                json!(as_i64(payload.get("tokens_before"), 0)),
            );
            cmd_payload.insert(
                "tokens_after".to_string(),
                json!(as_i64(payload.get("tokens_after"), 0)),
            );
            cmd_payload.insert("msgs_before".to_string(), json!(msgs_before));
            cmd_payload.insert(
                "msgs_after".to_string(),
                json!(as_i64(payload.get("msgs_after"), 0)),
            );
            cmd_payload.insert("reason".to_string(), Value::String(reason));
            cmd_payload.insert(
                "created_at_ms".to_string(),
                json!(as_i64(payload.get("created_at_ms"), 0)),
            );
            let uid_str = match &user_id {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            Ok(json!({
                "command": "compaction_archive.create",
                "command_id": format!("compaction-archive:create:{uid_str}:{archive_id}"),
                "payload": Value::Object(cmd_payload),
            }))
        }
        "update_archive_summary" => {
            let archive_id = payload
                .get("archive_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let archive_scope = payload
                .get("archive_scope")
                .and_then(Value::as_str)
                .unwrap_or("");
            let user_id = payload.get("user_id").cloned().unwrap_or(json!(0));
            let summary = payload.get("summary").and_then(Value::as_str).unwrap_or("");
            let tokens_after = as_i64(payload.get("tokens_after"), 0);
            let msgs_after = as_i64(payload.get("msgs_after"), 0);
            let receipt = payload.get("receipt").unwrap_or(&Value::Null);
            let post_messages = payload.get("post_messages").unwrap_or(&Value::Null);
            let digest = crate::runtime_and_workspace::archive_summary_update_digest(
                summary,
                Some(receipt),
                Some(post_messages),
            );
            let mut cmd_payload = Map::new();
            cmd_payload.insert(
                "archive_id".to_string(),
                Value::String(archive_id.to_string()),
            );
            cmd_payload.insert(
                "archive_scope".to_string(),
                Value::String(archive_scope.to_string()),
            );
            cmd_payload.insert("user_id".to_string(), user_id.clone());
            cmd_payload.insert("summary".to_string(), Value::String(summary.to_string()));
            cmd_payload.insert("tokens_after".to_string(), json!(tokens_after));
            cmd_payload.insert("msgs_after".to_string(), json!(msgs_after));
            if !receipt.is_null() {
                cmd_payload.insert("receipt".to_string(), receipt.clone());
            }
            if !post_messages.is_null() {
                cmd_payload.insert("post_messages".to_string(), post_messages.clone());
            }
            let uid_str = match &user_id {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            Ok(json!({
                "command": "compaction_archive.update_summary",
                "command_id": format!(
                    "compaction-archive:update:{uid_str}:{archive_id}:{tokens_after}:{msgs_after}:{digest}"
                ),
                "payload": Value::Object(cmd_payload),
            }))
        }
        "prune_archives" => {
            let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let keep = as_i64(payload.get("keep"), 0);
            if conv_id.is_empty() || keep <= 0 {
                return Ok(json!({"skip": true}));
            }
            let empty = Map::new();
            let identity = payload
                .get("identity")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let user_id = payload.get("user_id").cloned().unwrap_or(json!(0));
            let nonce = payload.get("nonce").and_then(Value::as_str).unwrap_or("");
            let mut cmd_payload = identity.clone();
            cmd_payload.insert("user_id".to_string(), user_id.clone());
            cmd_payload.insert("keep".to_string(), json!(keep));
            let uid_str = match &user_id {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            Ok(json!({
                "skip": false,
                "command": "compaction_archive.prune",
                "command_id": format!("compaction-archive:prune:{uid_str}:{conv_id}:{keep}:{nonce}"),
                "payload": Value::Object(cmd_payload),
            }))
        }
        "next_task_event_id" => {
            let floor = as_i64(payload.get("floor"), 0);
            let latest_seq = payload
                .get("latest")
                .and_then(Value::as_object)
                .and_then(|o| o.get("sequence"))
                .map(|v| as_i64(Some(v), -1))
                .unwrap_or(-1);
            Ok(json!(floor.max(latest_seq + 1)))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown persistence_build_store_command action: {action}"
        ))),
    }
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Option<Value>> {
    let res = match op {
        "delivery_and_events.sidecar_maintenance_plan_tick" => {
            sidecar_maintenance_plan_tick(payload)?
        }
        "delivery_and_events.sidecar_maintenance_apply_result" => {
            sidecar_maintenance_apply_result(payload)?
        }
        "delivery_and_events.event_log_fold_prune_page" => event_log_fold_prune_page(payload)?,
        "delivery_and_events.event_log_append_validate_and_build" => {
            event_log_append_validate_and_build(payload)?
        }
        "delivery_and_events.event_log_normalize_bounds" => event_log_normalize_bounds(payload)?,
        "delivery_and_events.delivery_profile_transition" => delivery_profile_transition(payload)?,
        "delivery_and_events.delivery_profile_snapshot" => delivery_profile_snapshot(payload)?,
        "delivery_and_events.event_delivery_init_validate" => {
            event_delivery_init_validate(payload)?
        }
        "delivery_and_events.event_delivery_format_snapshot" => {
            event_delivery_format_snapshot(payload)?
        }
        "delivery_and_events.event_delivery_flush_receipt" => {
            event_delivery_flush_receipt(payload)?
        }
        "delivery_and_events.event_delivery_lane_excluded" => {
            event_delivery_lane_excluded(payload)?
        }
        "delivery_and_events.event_delivery_storage_error_code" => {
            event_delivery_storage_error_code(payload)?
        }
        "delivery_and_events.persistence_wait_plan_checkpoint" => {
            persistence_wait_plan_checkpoint(payload)?
        }
        "delivery_and_events.persistence_wait_backoff_and_log" => {
            persistence_wait_backoff_and_log(payload)?
        }
        "delivery_and_events.persistence_build_store_command" => {
            persistence_build_store_command(payload)?
        }
        _ => return Ok(None),
    };
    Ok(Some(res))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_tick_plans_due_units_and_circuit_breaks_on_timeout() {
        let tick = sidecar_maintenance_plan_tick(&json!({
            "state": null,
            "config": {
                "backlog_maintenance_interval_s": 30.0,
                "task_event_prune_interval_s": 300.0,
                "attempt_event_ttl_ms": 86400000,
                "conversation_sync_replay_ttl_ms": 86400000,
                "reclaim_pages": 8192,
            },
            "now_ms": 1_000_000_000,
            "now_mono": 500.0,
        }))
        .unwrap();
        assert_eq!(tick["circuit_open"], false);
        assert_eq!(tick["due_units"].as_array().unwrap().len(), 7);

        let applied = sidecar_maintenance_apply_result(&json!({
            "state": tick["next_state"],
            "config": {"backlog_maintenance_interval_s": 30.0},
            "unit": "task_event",
            "ok": false,
            "error_code": "database_timeout",
            "error_message": "writer timed out",
        }))
        .unwrap();
        assert_eq!(applied["circuit_opened"], true);
        assert_eq!(applied["next_state"]["maintenance_circuit_open"], true);
    }

    #[test]
    fn event_log_append_validates_attempts_live() {
        let err = event_log_append_validate_and_build(&json!({
            "task_id": "t1",
            "event_id": 1,
            "event_is_dict": true,
            "require_attempts_live": ["a", "b", "c"],
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "EventDurabilityError");
        assert_eq!(
            err.message,
            "require_attempts_live must be 1-2 attempt ids of <=128 chars"
        );
    }

    #[test]
    fn delivery_profile_transition_roundtrip() {
        let init = delivery_profile_transition(&json!({
            "action": "init",
            "every": 1,
            "anchors": ["fifo_wait", "attempt_gap", "storage_attempt", "persistence_wall", "flush_wall", "visibility_wait", "publish_callback", "accept_to_visible", "accept_to_published"],
            "attempt_outcomes": ["ok", "database_busy", "other_failure"],
        }))
        .unwrap();
        let accepted = delivery_profile_transition(&json!({
            "action": "accept",
            "state": init["state"],
            "args": {"sequence": 1, "now_ns": 1000},
        }))
        .unwrap();
        assert_eq!(accepted["result"], 1);
        let disp = delivery_profile_transition(&json!({
            "action": "dispatch",
            "state": accepted["state"],
            "args": {"sample_number": 1, "now_ns": 1500},
        }))
        .unwrap();
        assert_eq!(disp["state"]["stages"]["fifo_wait"]["count"], 1);
    }

    #[test]
    fn persistence_wait_plan_checkpoint_defers_past_evidence_tail() {
        let res = persistence_wait_plan_checkpoint(&json!({
            "phase": "ready",
            "round_num": 2,
            "await_events": true,
            "defer_events": true,
            "is_child": false,
            "has_sink": false,
            "current_position": 10,
            "evidence_tail": [9, 10],
        }))
        .unwrap();
        assert_eq!(res["action"], "defer");
        assert_eq!(res["deferred_ready"], json!([2, 9]));
    }
}
