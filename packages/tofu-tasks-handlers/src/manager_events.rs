//! Durable task-registry, event-append and event-delivery planners.
//!
//! These are stateless JSON-in/JSON-out state machines behind
//! `lib/tasks_pkg/manager/_events.py`, `_persist.py`, `_registry.py`,
//! `lib/tasks_pkg/event_delivery.py` and `lib/tasks_pkg/event_log.py`.
//! Python keeps storage I/O, process-local signalling, callbacks and the
//! mutable task/lane containers; every decision here is pure and unit-tested
//! against the ordered/durable semantics those modules depend on.

use serde_json::{json, Value};

use crate::manager_ops::reconcile_readopt_seq;

const TERMINAL_STATUSES: &[&str] = &["done", "error", "aborted", "interrupted"];

const HEAVY_TERMINAL_FIELDS: &[&str] = &[
    "messages",
    "_flow_turns",
    "_flowLiveTurn",
    "_tool_result_cache",
    "_unchanged_tool_result_receipts",
    "_settled_tool_results",
    "_tool_call_id_receipts",
    "_working_file_sources",
    "_working_tool_source_starts",
    "_working_tool_sources",
    "_nativePreparedInvocation",
    "_model_routing_selection",
    "_modelImageReuse",
    "_acceptedCompactionReceipt",
    "_requestTextCountMemo",
    "_anthropicToolInputs",
    "_snapshotMessages",
    "_stateSnapshotMessages",
    "_wireMessageRows",
];

const CONVERSATION_TERMINAL_PROJECTION_FIELDS: &[&str] = &[
    "toolRounds",
    "segments",
    "programRuns",
    "_checkpointToolRounds",
    "_injected_notes",
    "_turnProjectionState",
    "_projectionCaptureRows",
];

const TERMINAL_TOOL_GRAPH_TASK_FIELDS: &[&str] = &[
    "_tool_schema",
    "_executable_tool_catalog",
    "_toolContractDocumentsByName",
    "_executableToolSearchTextByName",
];

fn s(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(st)) => st.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Some(Value::String(st)) => !st.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn as_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::String(st)) => st.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn string_set(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

// ── manager/_events.py: re-adoption, withholding and append outcomes ────────

/// The complete `_try_readopt_task` admission decision.
///
/// A live task that fell out of the chat runtime may only be re-adopted when
/// the durable log can seed its next sequence. Terminal tasks must not
/// resurrect as phantom running rows, discard-tombstoned carriers retire by
/// design, and an unreadable authority withholds the frame instead of minting
/// a colliding fallback sequence.
pub fn plan_readopt(payload: &Value) -> Value {
    if !truthy(payload.get("task_id_present")) {
        return json!({"action": "refuse_no_task"});
    }
    let status = s(payload.get("status"));
    if TERMINAL_STATUSES.contains(&status.as_str()) {
        return json!({"action": "refuse_terminal"});
    }
    if truthy(payload.get("discarded_at")) {
        return json!({"action": "refuse_tombstone"});
    }
    let seeded = match payload.get("seeded") {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) => v,
            None => return json!({"action": "refuse_unseeded"}),
        },
        _ => return json!({"action": "refuse_unseeded"}),
    };
    let has_retained = truthy(payload.get("has_retained"));
    let retained_last_seq = payload.get("retained_last_seq").and_then(Value::as_i64);
    let reconciled = reconcile_readopt_seq(has_retained, retained_last_seq, seeded);
    json!({
        "action": "adopt",
        "next_seq": reconciled["next_seq"].clone(),
        "clear_retained": reconciled["clear_retained"].clone(),
        "retained_next": reconciled["retained_next"].clone(),
        "set_base_seq": reconciled["set_base_seq"].clone(),
    })
}

/// The bounded warning policy for a frame whose task is not registered.
///
/// The count advances only for a live task; a terminal or discarded carrier
/// is an expected late frame and is ignored without a warning.
pub fn plan_withheld_event(payload: &Value) -> Value {
    let status = s(payload.get("status"));
    if TERMINAL_STATUSES.contains(&status.as_str()) || truthy(payload.get("discarded_at")) {
        return json!({"action": "ignore_retired"});
    }
    let count = as_i64(payload.get("prior_count")).max(0) + 1;
    json!({
        "action": "withheld",
        "count": count,
        "should_log": count == 1 || (count & (count - 1)) == 0,
    })
}

/// The durable-append outcome state machine for one ordered event.
///
/// `record_task_event` answers with `true`, `false`, `carried` or `logged`.
/// A rejected terminal Turn must retain its pending settlement; every
/// rejection resets the snapshot baseline before refusing, an accepted
/// terminal schedules translations, and only an acknowledged effect may
/// authorize effect entry.
pub fn plan_terminal_event_outcome(payload: &Value) -> Value {
    let outcome = payload.get("outcome");
    let accepted = match outcome {
        Some(Value::Bool(true)) => true,
        Some(Value::String(st)) => st == "carried" || st == "logged",
        _ => false,
    };
    let carried_or_logged =
        matches!(outcome, Some(Value::String(st)) if st == "carried" || st == "logged");
    let is_true = matches!(outcome, Some(Value::Bool(true)));
    let specific_accepted =
        is_true || matches!(outcome, Some(Value::String(st)) if st == "carried");
    let is_terminal_event = truthy(payload.get("is_terminal_event"));
    let terminal_pending = truthy(payload.get("terminal_pending"));
    let is_tool_effect = truthy(payload.get("is_tool_effect"));
    json!({
        "accepted": accepted,
        "reset_projection": !accepted,
        "terminal_pending_raise": !accepted && is_terminal_event && terminal_pending,
        "refuse": !accepted,
        "schedule_translations": accepted && is_terminal_event,
        "append_after_turn": accepted && !carried_or_logged,
        "effect_durable": is_tool_effect && specific_accepted,
    })
}

// ── manager/_persist.py: heavy-state release planners ──────────────────────

/// The exact field set a terminal task may release, in stable order.
///
/// Only a terminal task without pending terminal persistence is eligible.
/// A transient runtime never retains the `messages` context it does not own;
/// a conversation attempt additionally releases the Turn-owned projections.
pub fn plan_heavy_task_release(payload: &Value) -> Value {
    let status = s(payload.get("status"));
    let eligible = TERMINAL_STATUSES.contains(&status.as_str())
        && !truthy(payload.get("terminal_persistence_pending"));
    if !eligible {
        return json!({"eligible": false, "release_fields": [], "clear_image_reuse": false});
    }
    let present: Vec<String> = string_set(payload.get("present_fields"));
    let transient = truthy(payload.get("transient_runtime"));
    let is_conv = truthy(payload.get("is_conversation_attempt"));

    let mut release_fields = Vec::new();
    for &field in HEAVY_TERMINAL_FIELDS {
        if transient && field == "messages" {
            continue;
        }
        if present.iter().any(|p| p == field) {
            release_fields.push(Value::String(field.to_string()));
        }
    }
    if is_conv {
        for &field in CONVERSATION_TERMINAL_PROJECTION_FIELDS {
            if present.iter().any(|p| p == field) {
                release_fields.push(Value::String(field.to_string()));
            }
        }
    }
    let clear_image_reuse = present.iter().any(|p| p == "_modelImageReuse");
    json!({
        "eligible": true,
        "release_fields": release_fields,
        "clear_image_reuse": clear_image_reuse,
    })
}

/// The terminal tool-graph retirement plan: replace, never clear, containers.
pub fn plan_terminal_tool_release(payload: &Value) -> Value {
    let status = s(payload.get("status"));
    let eligible = TERMINAL_STATUSES.contains(&status.as_str())
        && !truthy(payload.get("terminal_persistence_pending"))
        && !truthy(payload.get("transient_runtime"))
        && truthy(payload.get("is_conversation_attempt"));
    if !eligible {
        return json!({
            "eligible": false,
            "task_fields": [],
            "config_fields": [],
            "delegation": false,
        });
    }
    let task_present = string_set(payload.get("task_fields_present"));
    let config_present = string_set(payload.get("config_fields_present"));
    let mut task_fields = Vec::new();
    for &field in TERMINAL_TOOL_GRAPH_TASK_FIELDS {
        if task_present.iter().any(|p| p == field) {
            task_fields.push(Value::String(field.to_string()));
        }
    }
    let mut config_fields = Vec::new();
    for field in [
        "_executableToolCatalog",
        "_toolContractDocumentsByName",
        "_executableToolSearchTextByName",
    ] {
        if config_present.iter().any(|p| p == field) {
            config_fields.push(Value::String(field.to_string()));
        }
    }
    json!({
        "eligible": true,
        "task_fields": task_fields,
        "config_fields": config_fields,
        "delegation": truthy(payload.get("delegation_present")),
    })
}

// ── event_delivery.py: admission batch and run planners ────────────────────

/// Whether an accepted progress frame may join the unstarted queue tail.
///
/// Only the same detached structural identity, in immediate sequence order,
/// below both the frame and byte batch bounds may merge. Everything else
/// becomes its own item; no canonical frame is discarded.
pub fn plan_delivery_submit(payload: &Value) -> Value {
    let has_progress = truthy(payload.get("has_progress"));
    let has_tail = truthy(payload.get("has_tail"));
    let merge = has_progress
        && has_tail
        && !truthy(payload.get("tail_persistence_started"))
        && truthy(payload.get("tail_has_progress"))
        && truthy(payload.get("same_identity"))
        && truthy(payload.get("contiguous"))
        && as_i64(payload.get("tail_event_count")) < as_i64(payload.get("progress_batch_limit"))
        && as_i64(payload.get("tail_progress_payload_bytes"))
            + as_i64(payload.get("progress_payload_bytes"))
            <= as_i64(payload.get("progress_batch_byte_limit"));

    if merge {
        let merged_bytes =
            as_i64(payload.get("tail_progress_wire_bytes")) + as_i64(payload.get("retained_bytes"));
        return json!({
            "merge": true,
            "merged_bytes": merged_bytes,
            "extra_bytes": merged_bytes - as_i64(payload.get("tail_retained_bytes")),
            "charge": 0,
            "projection_added": false,
        });
    }

    let mut charge = as_i64(payload.get("retained_bytes"));
    let projection_added = truthy(payload.get("projection_identity_present"))
        && !truthy(payload.get("projection_identity_resident"));
    if projection_added {
        charge += as_i64(payload.get("projection_bytes"));
    }
    json!({
        "merge": false,
        "merged_bytes": 0,
        "extra_bytes": 0,
        "charge": charge,
        "projection_added": projection_added,
    })
}

/// The contiguous prefix one storage call persists, head first.
///
/// An unstarted head claims following items of its batch scope within the
/// existing RPC row bound and never waits for more. A started head keeps
/// exactly the run it froze through failure and repair. Items without a
/// batch port end runs; a run of one persists through its own port.
pub fn plan_delivery_run(payload: &Value) -> Value {
    let head_started = truthy(payload.get("head_persistence_started"));
    let head_run_length = as_i64(payload.get("head_run_length")).max(1);
    if head_started {
        return json!({
            "run_length": head_run_length,
            "mark_started_count": 0,
        });
    }
    let head_has_batch = truthy(payload.get("head_has_batch"));
    let limit = as_i64(payload.get("structural_batch_limit")).max(0);
    let mut rows = as_i64(payload.get("head_event_count")).max(0);
    let mut length = 1i64;
    if head_has_batch {
        if let Some(items) = payload.get("items").and_then(Value::as_array) {
            for item in items {
                if !truthy(item.get("has_batch"))
                    || !truthy(item.get("same_scope"))
                    || truthy(item.get("starts_run"))
                {
                    break;
                }
                let event_count = as_i64(item.get("event_count")).max(0);
                if rows + event_count > limit {
                    break;
                }
                length += 1;
                rows += event_count;
            }
        }
    }
    json!({
        "run_length": length,
        "mark_started_count": length,
    })
}

// ── event_log.py: retention page and tier-order planners ───────────────────

/// Classify one `event.prune` page and whether the sweep continues.
pub fn plan_prune_page(payload: &Value) -> Value {
    let response = payload.get("response").and_then(Value::as_object);
    let batch_rows = as_i64(payload.get("batch_rows")).max(0);
    if response.is_some_and(|r| truthy(r.get("deferred"))) {
        let r = response.unwrap();
        return json!({
            "deferred": true,
            "reason": s(r.get("reason")),
            "required_index": s(r.get("required_index")),
            "deleted": 0,
            "remaining": false,
        });
    }
    let deleted = response
        .map(|r| as_i64(r.get("deleted")).max(0))
        .unwrap_or(0);
    let remaining = match response.and_then(|r| r.get("has_more")) {
        Some(v) => truthy(Some(v)),
        None => deleted >= batch_rows,
    };
    json!({
        "deferred": false,
        "reason": "",
        "required_index": "",
        "deleted": deleted,
        "remaining": remaining,
    })
}

/// The streaming tier must drain before the structural tier may start.
pub fn plan_retention_next(payload: &Value) -> Value {
    json!({
        "run_structural": !truthy(payload.get("stream_deferred"))
            && !truthy(payload.get("stream_remaining")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readopt_adopts_only_seeded_live_task() {
        let adopt = plan_readopt(&json!({
            "task_id_present": true,
            "status": "running",
            "seeded": 12,
            "has_retained": true,
            "retained_last_seq": 11,
        }));
        assert_eq!(adopt["action"], "adopt");
        assert_eq!(adopt["next_seq"], 12);
        assert_eq!(adopt["clear_retained"], false);

        let divergent = plan_readopt(&json!({
            "task_id_present": true,
            "status": "running",
            "seeded": 12,
            "has_retained": true,
            "retained_last_seq": 3,
        }));
        assert_eq!(divergent["clear_retained"], true);
        assert_eq!(divergent["next_seq"], 12);
        assert_eq!(divergent["set_base_seq"], true);

        assert_eq!(
            plan_readopt(&json!({"task_id_present": true, "status": "done"}))["action"],
            "refuse_terminal"
        );
        assert_eq!(
            plan_readopt(&json!({
                "task_id_present": true, "status": "running", "discarded_at": 3.0
            }))["action"],
            "refuse_tombstone"
        );
        assert_eq!(
            plan_readopt(&json!({"task_id_present": true, "status": "running"}))["action"],
            "refuse_unseeded"
        );
    }

    #[test]
    fn withheld_policy_logs_powers_of_two_only() {
        let first = plan_withheld_event(&json!({"status": "running", "prior_count": 0}));
        assert_eq!(first["count"], 1);
        assert_eq!(first["should_log"], true);
        let second = plan_withheld_event(&json!({"status": "running", "prior_count": 1}));
        assert_eq!(second["should_log"], true);
        let third = plan_withheld_event(&json!({"status": "running", "prior_count": 2}));
        assert_eq!(third["should_log"], false);
        let fourth = plan_withheld_event(&json!({"status": "running", "prior_count": 3}));
        assert_eq!(fourth["count"], 4);
        assert_eq!(fourth["should_log"], true);
        assert_eq!(
            plan_withheld_event(&json!({"status": "done"}))["action"],
            "ignore_retired"
        );
        assert_eq!(
            plan_withheld_event(&json!({"status": "running", "discarded_at": 1.0}))["action"],
            "ignore_retired"
        );
    }

    #[test]
    fn terminal_outcome_keeps_pending_settlement_and_effect_gate() {
        let rejected_pending = plan_terminal_event_outcome(&json!({
            "outcome": false,
            "is_terminal_event": true,
            "terminal_pending": true,
            "is_tool_effect": false,
        }));
        assert_eq!(rejected_pending["accepted"], false);
        assert_eq!(rejected_pending["reset_projection"], true);
        assert_eq!(rejected_pending["terminal_pending_raise"], true);
        assert_eq!(rejected_pending["refuse"], true);

        let carried_effect = plan_terminal_event_outcome(&json!({
            "outcome": "carried",
            "is_terminal_event": false,
            "is_tool_effect": true,
        }));
        assert_eq!(carried_effect["accepted"], true);
        assert_eq!(carried_effect["append_after_turn"], false);
        assert_eq!(carried_effect["effect_durable"], true);

        let logged_done = plan_terminal_event_outcome(&json!({
            "outcome": "logged",
            "is_terminal_event": true,
            "is_tool_effect": true,
        }));
        assert_eq!(logged_done["schedule_translations"], true);
        assert_eq!(logged_done["append_after_turn"], false);
        assert_eq!(logged_done["effect_durable"], false);

        let plain_true = plan_terminal_event_outcome(&json!({
            "outcome": true,
            "is_terminal_event": false,
            "is_tool_effect": true,
        }));
        assert_eq!(plain_true["append_after_turn"], true);
        assert_eq!(plain_true["effect_durable"], true);
    }

    #[test]
    fn heavy_release_gates_on_terminal_and_pending_state() {
        let terminal = plan_heavy_task_release(&json!({
            "status": "done",
            "is_conversation_attempt": true,
            "present_fields": ["messages", "segments", "_modelImageReuse"],
        }));
        assert_eq!(terminal["eligible"], true);
        assert_eq!(
            terminal["release_fields"],
            json!(["messages", "_modelImageReuse", "segments"])
        );
        assert_eq!(terminal["clear_image_reuse"], true);

        let transient = plan_heavy_task_release(&json!({
            "status": "done",
            "transient_runtime": true,
            "is_conversation_attempt": true,
            "present_fields": ["messages", "segments"],
        }));
        assert_eq!(transient["release_fields"], json!(["segments"]));

        let pending = plan_heavy_task_release(&json!({
            "status": "done",
            "terminal_persistence_pending": true,
            "present_fields": ["messages"],
        }));
        assert_eq!(pending["eligible"], false);
        assert_eq!(pending["release_fields"], json!([]));

        let running = plan_heavy_task_release(&json!({
            "status": "running",
            "present_fields": ["messages"],
        }));
        assert_eq!(running["eligible"], false);
    }

    #[test]
    fn terminal_tool_release_requires_conversation_and_no_pending() {
        let plan = plan_terminal_tool_release(&json!({
            "status": "done",
            "is_conversation_attempt": true,
            "task_fields_present": [
                "_tool_schema",
                "_executable_tool_catalog"
            ],
            "config_fields_present": [
                "_executableToolCatalog",
                "_toolContractDocumentsByName"
            ],
            "delegation_present": true,
        }));
        assert_eq!(plan["eligible"], true);
        assert_eq!(
            plan["task_fields"],
            json!(["_tool_schema", "_executable_tool_catalog"])
        );
        assert_eq!(
            plan["config_fields"],
            json!(["_executableToolCatalog", "_toolContractDocumentsByName"])
        );
        assert_eq!(plan["delegation"], true);

        let pending = plan_terminal_tool_release(&json!({
            "status": "error",
            "is_conversation_attempt": true,
            "terminal_persistence_pending": true,
            "task_fields_present": ["_tool_schema"],
        }));
        assert_eq!(pending["eligible"], false);

        let inline = plan_terminal_tool_release(&json!({
            "status": "done",
            "task_fields_present": ["_tool_schema"],
        }));
        assert_eq!(inline["eligible"], false);
    }

    #[test]
    fn delivery_submit_merges_only_within_identity_and_bounds() {
        let merged = plan_delivery_submit(&json!({
            "has_progress": true,
            "has_tail": true,
            "tail_has_progress": true,
            "same_identity": true,
            "contiguous": true,
            "tail_event_count": 3,
            "progress_batch_limit": 8,
            "tail_progress_payload_bytes": 100,
            "progress_payload_bytes": 50,
            "progress_batch_byte_limit": 1000,
            "tail_progress_wire_bytes": 200,
            "retained_bytes": 80,
            "tail_retained_bytes": 120,
        }));
        assert_eq!(merged["merge"], true);
        assert_eq!(merged["merged_bytes"], 280);
        assert_eq!(merged["extra_bytes"], 160);
        assert_eq!(merged["charge"], 0);

        let byte_refused = plan_delivery_submit(&json!({
            "has_progress": true,
            "has_tail": true,
            "tail_has_progress": true,
            "same_identity": true,
            "contiguous": true,
            "tail_event_count": 3,
            "progress_batch_limit": 8,
            "tail_progress_payload_bytes": 900,
            "progress_payload_bytes": 200,
            "progress_batch_byte_limit": 1000,
            "retained_bytes": 80,
            "projection_identity_present": true,
            "projection_identity_resident": false,
            "projection_bytes": 20,
        }));
        assert_eq!(byte_refused["merge"], false);
        assert_eq!(byte_refused["charge"], 100);
        assert_eq!(byte_refused["projection_added"], true);

        let resident = plan_delivery_submit(&json!({
            "retained_bytes": 80,
            "projection_identity_present": true,
            "projection_identity_resident": true,
            "projection_bytes": 20,
        }));
        assert_eq!(resident["charge"], 80);
    }

    #[test]
    fn delivery_run_claims_prefix_within_row_bound() {
        let run = plan_delivery_run(&json!({
            "head_has_batch": true,
            "head_event_count": 1,
            "structural_batch_limit": 4,
            "items": [
                {"has_batch": true, "same_scope": true, "event_count": 2},
                {"has_batch": true, "same_scope": true, "event_count": 2},
                {"has_batch": true, "same_scope": false, "event_count": 1},
                {"has_batch": true, "same_scope": true, "event_count": 1}
            ]
        }));
        assert_eq!(run["run_length"], 2);
        assert_eq!(run["mark_started_count"], 2);

        let split = plan_delivery_run(&json!({
            "head_has_batch": true,
            "head_event_count": 1,
            "structural_batch_limit": 4,
            "items": [
                {"has_batch": false, "same_scope": true, "event_count": 1}
            ]
        }));
        assert_eq!(split["run_length"], 1);

        let frozen = plan_delivery_run(&json!({
            "head_persistence_started": true,
            "head_run_length": 3,
        }));
        assert_eq!(frozen["run_length"], 3);
        assert_eq!(frozen["mark_started_count"], 0);
    }

    #[test]
    fn prune_page_reports_deferred_and_remaining() {
        let deferred = plan_prune_page(&json!({
            "response": {"deferred": true, "reason": "unavailable", "required_index": "idx"},
            "batch_rows": 25,
        }));
        assert_eq!(deferred["deferred"], true);
        assert_eq!(deferred["reason"], "unavailable");
        assert_eq!(deferred["required_index"], "idx");
        assert_eq!(deferred["remaining"], false);

        let explicit_more = plan_prune_page(&json!({
            "response": {"deleted": 2, "has_more": true},
            "batch_rows": 25,
        }));
        assert_eq!(explicit_more["deleted"], 2);
        assert_eq!(explicit_more["remaining"], true);

        let inferred_full = plan_prune_page(&json!({
            "response": {"deleted": 25},
            "batch_rows": 25,
        }));
        assert_eq!(inferred_full["remaining"], true);

        let inferred_done = plan_prune_page(&json!({
            "response": {"deleted": 24},
            "batch_rows": 25,
        }));
        assert_eq!(inferred_done["remaining"], false);
    }

    #[test]
    fn retention_structural_tier_waits_for_streaming() {
        assert_eq!(
            plan_retention_next(&json!({"stream_deferred": true}))["run_structural"],
            false
        );
        assert_eq!(
            plan_retention_next(&json!({"stream_remaining": true}))["run_structural"],
            false
        );
        assert_eq!(plan_retention_next(&json!({}))["run_structural"], true);
    }
}
