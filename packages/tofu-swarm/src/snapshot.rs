//! Durable swarm snapshot matching, monotonic stamping, wave filtering,
//! checkpoint outcome projection, driver outcome aggregation, await-response
//! assembly, and persisted/recorded status projections.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::dag::{propagate_blocked_descendants, DagSpecNode};
use crate::presentation::{count_file_writes, snapshot_tool_timeline};
use crate::recovery::{checkpoint_recovery_error, settle_interrupted_tool_round};
use crate::result_format::format_commas;

const MESSAGE_SNAPSHOT_FIELDS: &[&str] = &[
    "messageReceipts",
    "messageReceiptsVersions",
    "messageReceiptsAvailable",
    "messageParticipants",
];

const NON_SUCCESS_STATUSES: &[&str] = &["failed", "cancelled", "aborted", "stalled", "interrupted"];

const TERMINAL_SESSION_STATUSES: &[&str] = &["terminated", "quarantined:ownerless"];

/// Unwrap sparse `summary_items` / v2 tool-result envelopes or bare handles.
pub fn unwrap_result_payload(payload: &Value) -> Value {
    let items_opt: Option<&Vec<Value>> = payload.as_object().and_then(|obj| {
        if let Some(items) = obj.get("items").and_then(Value::as_array) {
            // Both sparse {"summary":..., "items":[...]} and full v2 envelopes carry items.
            if obj.contains_key("summary")
                || obj
                    .get("contractVersion")
                    .and_then(Value::as_str)
                    .map(|s| s.starts_with("tofu.tool-result/"))
                    .unwrap_or(false)
            {
                return Some(items);
            }
        }
        None
    });

    let Some(items) = items_opt else {
        return payload.clone();
    };
    for item in items {
        if let Some(obj) = item.as_object() {
            let has_agent_id = obj
                .get("agent_id")
                .map(|v| match v {
                    Value::String(s) => !s.is_empty(),
                    Value::Null | Value::Bool(false) => false,
                    _ => true,
                })
                .unwrap_or(false);
            let has_list_key = ["agents", "completed", "results"]
                .iter()
                .any(|k| obj.get(*k).map(Value::is_array).unwrap_or(false));
            if has_agent_id || has_list_key {
                return item.clone();
            }
        }
    }
    if let Some(first) = items.first() {
        if first.is_object() {
            return first.clone();
        }
    }
    payload.clone()
}

/// Decode a spawn round's launch handle without inferring identity from agent names.
pub fn round_handle(
    round_entry: &Value,
    fallback_observation: Option<&Value>,
) -> Map<String, Value> {
    let Some(obj) = round_entry.as_object() else {
        return Map::new();
    };
    if obj.get("toolName").and_then(Value::as_str) != Some("spawn_agents") {
        return Map::new();
    }
    let Some(raw) = obj.get("toolContent").and_then(Value::as_str) else {
        return Map::new();
    };
    if raw.is_empty() {
        return Map::new();
    }
    let decoded = match serde_json::from_str::<Value>(raw) {
        Ok(val) => unwrap_result_payload(&val),
        Err(_) => match fallback_observation {
            Some(obs) => unwrap_result_payload(obs),
            None => Value::Null,
        },
    };
    decoded.as_object().cloned().unwrap_or_default()
}

pub fn run_id(value: &Value) -> String {
    let Some(obj) = value.as_object() else {
        return String::new();
    };
    for key in ["swarm_run_id", "swarm_id"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                return s.to_owned();
            }
        }
    }
    String::new()
}

pub fn round_handle_ids(round_entry: &Value, fallback_observation: Option<&Value>) -> Vec<String> {
    let handle = round_handle(round_entry, fallback_observation);
    let Some(agents) = handle.get("agents").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for a in agents {
        if let Some(id) = a
            .as_object()
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
        {
            if !id.is_empty() && seen.insert(id.to_owned()) {
                out.push(id.to_owned());
            }
        }
    }
    out
}

pub fn matching_snapshot_ids(
    round_entry: &Value,
    snapshot: &Value,
    fallback_observation: Option<&Value>,
) -> Vec<String> {
    let identity = run_id(snapshot);
    if identity.is_empty() {
        return Vec::new();
    }
    let handle = Value::Object(round_handle(round_entry, fallback_observation));
    if run_id(&handle) != identity {
        return Vec::new();
    }
    let snap_ids: HashSet<String> = snapshot
        .get("agents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.as_object()?.get("id")?.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    round_handle_ids(round_entry, fallback_observation)
        .into_iter()
        .filter(|id| snap_ids.contains(id))
        .collect()
}

pub fn snapshot_version(snap: &Value) -> i64 {
    let Some(obj) = snap.as_object() else {
        return -1;
    };
    match obj.get("version") {
        Some(v) if !v.is_boolean() => v.as_i64().unwrap_or(-1),
        _ => -1,
    }
}

/// Filter snapshot to `keep_ids`, preserving per-agent fields verbatim and
/// recomputing derived counts/version.
pub fn filter_snapshot(snapshot: &Value, keep_ids: &HashSet<String>) -> Value {
    let Some(obj) = snapshot.as_object() else {
        return snapshot.clone();
    };
    let agents: Vec<Value> = obj
        .get("agents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|a| {
                    a.as_object()
                        .and_then(|m| m.get("id"))
                        .and_then(Value::as_str)
                        .map(|id| keep_ids.contains(id))
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let done_count = agents
        .iter()
        .filter(|a| {
            matches!(
                a.get("status").and_then(Value::as_str),
                Some("done" | "failed" | "aborted")
            )
        })
        .count() as i64;

    let total_tokens: i64 = agents
        .iter()
        .filter_map(|a| {
            let t = a.get("tokens")?;
            if t.is_boolean() {
                None
            } else {
                t.as_i64()
            }
        })
        .sum();

    let settled = obj
        .get("settled")
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            Value::String(s) => !s.is_empty(),
            Value::Null => false,
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        })
        .unwrap_or(false);

    let mut out = Map::new();
    out.insert("agents".to_owned(), Value::Array(agents.clone()));
    for &key in MESSAGE_SNAPSHOT_FIELDS {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    let rid = run_id(snapshot);
    if !rid.is_empty() {
        out.insert("swarm_id".to_owned(), Value::String(rid));
    }
    out.insert("settled".to_owned(), Value::Bool(settled));
    out.insert("totalTokens".to_owned(), json!(total_tokens));
    out.insert("agentCount".to_owned(), json!(agents.len()));
    out.insert("doneCount".to_owned(), json!(done_count));
    out.insert(
        "version".to_owned(),
        json!((if settled { 1 } else { 0 }) * 100_000 + done_count),
    );
    Value::Object(out)
}

/// Stamp `snapshot` monotonically onto a spawn round (matches `lib/swarm/snapshot.py:stamp_round`).
/// Returns `(updated_round, changed)`.
pub fn stamp_round(
    round_entry: &Value,
    snapshot_in: &Value,
    fallback_observation: Option<&Value>,
) -> (Value, bool) {
    let Some(mut round_obj) = round_entry.as_object().cloned() else {
        return (round_entry.clone(), false);
    };
    let existing = round_obj.get("_swarmSnapshot").cloned();
    let incoming_run = run_id(snapshot_in);
    let receipt_run = run_id(&Value::Object(round_handle(
        round_entry,
        fallback_observation,
    )));
    let existing_run = existing.as_ref().map(run_id).unwrap_or_default();

    if incoming_run.is_empty()
        || incoming_run != receipt_run
        || (!existing_run.is_empty() && existing_run != incoming_run)
    {
        return (Value::Object(round_obj), false);
    }

    let mut snapshot = snapshot_in.clone();

    if let Some(Value::Object(existing_obj)) = &existing {
        let mut old_agents: HashMap<String, &Map<String, Value>> = HashMap::new();
        if let Some(arr) = existing_obj.get("agents").and_then(Value::as_array) {
            for a in arr {
                if let Some(m) = a.as_object() {
                    if let Some(id) = m.get("id").and_then(Value::as_str) {
                        old_agents.insert(id.to_owned(), m);
                    }
                }
            }
        }
        if let Some(snap_obj) = snapshot.as_object_mut() {
            let merged_agents: Vec<Value> = snap_obj
                .get("agents")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|agent| {
                            let Some(a_obj) = agent.as_object() else {
                                return agent.clone();
                            };
                            let aid = a_obj.get("id").and_then(Value::as_str).unwrap_or("");
                            if let Some(old) = old_agents.get(aid) {
                                let old_v = old
                                    .get("messageReceiptsVersion")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(-1);
                                let new_v = a_obj
                                    .get("messageReceiptsVersion")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(-1);
                                if old_v > new_v {
                                    let mut next = a_obj.clone();
                                    next.insert(
                                        "messageReceipts".to_owned(),
                                        old.get("messageReceipts")
                                            .cloned()
                                            .unwrap_or_else(|| json!([])),
                                    );
                                    next.insert("messageReceiptsVersion".to_owned(), json!(old_v));
                                    return Value::Object(next);
                                }
                            }
                            agent.clone()
                        })
                        .collect()
                })
                .unwrap_or_default();
            snap_obj.insert("agents".to_owned(), Value::Array(merged_agents));

            if let Some(old_versions) = existing_obj
                .get("messageReceiptsVersions")
                .and_then(Value::as_object)
            {
                let mut versions = snap_obj
                    .get("messageReceiptsVersions")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut receipts = snap_obj
                    .get("messageReceipts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for (recipient, rev_val) in old_versions {
                    let rev = rev_val.as_i64().unwrap_or(-1);
                    let cur = versions
                        .get(recipient)
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
                    if rev > cur {
                        versions.insert(recipient.clone(), json!(rev));
                        receipts.retain(|row| {
                            row.get("agentId").and_then(Value::as_str) != Some(recipient.as_str())
                        });
                        if let Some(old_recs) = existing_obj
                            .get("messageReceipts")
                            .and_then(Value::as_array)
                        {
                            for row in old_recs {
                                if row.get("agentId").and_then(Value::as_str)
                                    == Some(recipient.as_str())
                                {
                                    receipts.push(row.clone());
                                }
                            }
                        }
                    }
                }
                let mut referenced_tasks: HashSet<String> = HashSet::new();
                for row in &receipts {
                    for key in ["senderTaskId", "inputTaskId"] {
                        if let Some(tid) = row.get(key).and_then(Value::as_str) {
                            referenced_tasks.insert(tid.to_owned());
                        }
                    }
                }
                let mut participants_map: Map<String, Value> = Map::new();
                if let Some(old_parts) = existing_obj
                    .get("messageParticipants")
                    .and_then(Value::as_array)
                {
                    for row in old_parts {
                        if let Some(tid) = row.get("taskId").and_then(Value::as_str) {
                            if referenced_tasks.contains(tid) {
                                let pid = row.get("id").and_then(Value::as_str).unwrap_or("");
                                participants_map.insert(format!("{pid}\0{tid}"), row.clone());
                            }
                        }
                    }
                }
                if let Some(new_parts) = snap_obj
                    .get("messageParticipants")
                    .and_then(Value::as_array)
                {
                    for row in new_parts {
                        let pid = row.get("id").and_then(Value::as_str).unwrap_or("");
                        let tid = row.get("taskId").and_then(Value::as_str).unwrap_or("");
                        participants_map.insert(format!("{pid}\0{tid}"), row.clone());
                    }
                }
                let avail = snap_obj
                    .get("messageReceiptsAvailable")
                    .cloned()
                    .unwrap_or(Value::Bool(false));
                snap_obj.insert(
                    "messageReceiptsVersions".to_owned(),
                    Value::Object(versions),
                );
                snap_obj.insert("messageReceipts".to_owned(), Value::Array(receipts));
                snap_obj.insert(
                    "messageParticipants".to_owned(),
                    Value::Array(participants_map.into_values().collect()),
                );
                snap_obj.insert("messageReceiptsAvailable".to_owned(), avail);
            }
        }
    }

    let mut changed = false;
    let existing_val = existing.unwrap_or(Value::Null);
    if existing_val != snapshot {
        if snapshot_version(&snapshot) < snapshot_version(&existing_val) {
            if let Some(existing_obj) = existing_val.as_object() {
                let mut merged = existing_obj.clone();
                if let Some(snap_obj) = snapshot.as_object() {
                    for &key in MESSAGE_SNAPSHOT_FIELDS {
                        if let Some(v) = snap_obj.get(key) {
                            merged.insert(key.to_owned(), v.clone());
                        }
                    }
                    let mut incoming_agents: HashMap<String, &Map<String, Value>> = HashMap::new();
                    if let Some(arr) = snap_obj.get("agents").and_then(Value::as_array) {
                        for a in arr {
                            if let Some(m) = a.as_object() {
                                if let Some(id) = m.get("id").and_then(Value::as_str) {
                                    incoming_agents.insert(id.to_owned(), m);
                                }
                            }
                        }
                    }
                    let updated_agents: Vec<Value> = existing_obj
                        .get("agents")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .map(|row| {
                                    let Some(r_obj) = row.as_object() else {
                                        return row.clone();
                                    };
                                    let rid = r_obj.get("id").and_then(Value::as_str).unwrap_or("");
                                    if let Some(inc) = incoming_agents.get(rid) {
                                        let inc_v = inc
                                            .get("messageReceiptsVersion")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(-1);
                                        let cur_v = r_obj
                                            .get("messageReceiptsVersion")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(-1);
                                        if inc_v > cur_v {
                                            let mut next = r_obj.clone();
                                            if let Some(recs) = inc.get("messageReceipts") {
                                                next.insert(
                                                    "messageReceipts".to_owned(),
                                                    recs.clone(),
                                                );
                                            }
                                            next.insert(
                                                "messageReceiptsVersion".to_owned(),
                                                json!(inc_v),
                                            );
                                            return Value::Object(next);
                                        }
                                    }
                                    row.clone()
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    merged.insert("agents".to_owned(), Value::Array(updated_agents));
                }
                let merged_val = Value::Object(merged);
                if merged_val != existing_val {
                    round_obj.insert("_swarmSnapshot".to_owned(), merged_val);
                    changed = true;
                }
            }
        } else {
            round_obj.insert("_swarmSnapshot".to_owned(), snapshot);
            changed = true;
        }
    }

    let has_swarm_flag = round_obj
        .get("_swarm")
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false);
    if !has_swarm_flag {
        round_obj.insert("_swarm".to_owned(), Value::Bool(true));
        changed = true;
    }

    (Value::Object(round_obj), changed)
}

/// Project durable checkpoint outcome without inferring success from transcript text.
pub fn checkpoint_outcome(checkpoint: &Value) -> &'static str {
    let Some(obj) = checkpoint.as_object() else {
        return "unknown";
    };
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let result = obj.get("result").and_then(Value::as_object);

    if let Some(&ns) = NON_SUCCESS_STATUSES.iter().find(|&&s| s == status) {
        return ns;
    }
    if status != "completed" {
        return "unknown";
    }
    if let Some(res) = result {
        if let Some(r_status) = res.get("status").and_then(Value::as_str) {
            if let Some(&ns) = NON_SUCCESS_STATUSES.iter().find(|&&s| s == r_status) {
                return ns;
            }
        }
        let has_error = res
            .get("error_message")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if has_error {
            return "failed";
        }
        if let Some(r_status) = res.get("status").and_then(Value::as_str) {
            if !r_status.is_empty() && r_status != "completed" {
                return "unknown";
            }
        }
    }
    "completed"
}

pub fn result_output_fields(
    status: &str,
    error_message: &str,
    final_answer: &str,
    contract_error: &str,
    answer_key: &str,
) -> Value {
    let mut out = Map::new();
    if status == "completed" && error_message.is_empty() {
        out.insert(
            answer_key.to_owned(),
            Value::String(final_answer.to_owned()),
        );
        if !contract_error.is_empty() {
            out.insert(
                "contract_error".to_owned(),
                Value::String(contract_error.to_owned()),
            );
        }
    } else {
        out.insert(answer_key.to_owned(), Value::String(String::new()));
        out.insert(
            "partial_output".to_owned(),
            Value::String(final_answer.to_owned()),
        );
    }
    Value::Object(out)
}

pub fn last_assistant_text(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        if let Some(obj) = msg.as_object() {
            if obj.get("role").and_then(Value::as_str) == Some("assistant") {
                if let Some(content) = obj.get("content").and_then(Value::as_str) {
                    let trimmed = content.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_owned();
                    }
                }
            }
        }
    }
    String::new()
}

pub fn unsettled_status(
    agent_id: &str,
    started_ids: &HashSet<String>,
    terminated: bool,
    restart_suspended: bool,
    aborted: bool,
    stalled_ids: &HashSet<String>,
) -> &'static str {
    if restart_suspended {
        if !aborted && started_ids.contains(agent_id) {
            return "running";
        }
        return "interrupted";
    }
    if terminated {
        if aborted {
            return "aborted";
        }
        if stalled_ids.contains(agent_id) {
            return "stalled";
        }
        return "unknown";
    }
    if started_ids.contains(agent_id) {
        return "running";
    }
    if aborted {
        "aborted"
    } else {
        "pending"
    }
}

pub fn pending_status_fields(
    depends_on: &[String],
    status: &str,
    result_ids: &HashSet<String>,
) -> Value {
    if status != "pending" {
        return json!({});
    }
    let dependencies: Vec<String> = depends_on
        .iter()
        .filter(|dep| !result_ids.contains(*dep))
        .cloned()
        .collect();
    let wait_reason = if dependencies.is_empty() {
        "capacity"
    } else {
        "dependencies"
    };
    json!({
        "waitReason": wait_reason,
        "dependsOn": dependencies,
    })
}

/// Compute driver terminal outcome counts, reason codes, outcome label, and UI content.
#[allow(clippy::too_many_arguments)]
pub fn compute_driver_outcome(
    spec_ids: &[String],
    result_statuses: &HashMap<String, String>,
    stalled_ids: &HashSet<String>,
    total_results: usize,
    failed_results: usize,
    total_tokens: i64,
    driver_error: Option<&str>,
    stop_stalled: bool,
    aborted: bool,
    restart_suspended: bool,
) -> Value {
    let mut outcomes: Map<String, Value> = Map::new();
    let mut counts: HashMap<&str, usize> = HashMap::from([
        ("completed", 0),
        ("failed", 0),
        ("cancelled", 0),
        ("stalled", 0),
        ("unknown", 0),
    ]);
    for sid in spec_ids {
        let st = if let Some(s) = result_statuses.get(sid) {
            s.as_str()
        } else if stalled_ids.contains(sid) {
            "stalled"
        } else {
            "unknown"
        };
        let bucket = if counts.contains_key(st) {
            st
        } else {
            "unknown"
        };
        *counts.get_mut(bucket).unwrap() += 1;
    }
    for k in ["completed", "failed", "cancelled", "stalled", "unknown"] {
        outcomes.insert(k.to_owned(), json!(counts[k]));
    }

    let mut reasons: Vec<String> = Vec::new();
    let has_driver_err = driver_error.map(|s| !s.is_empty()).unwrap_or(false);
    if has_driver_err {
        reasons.push("driver_error".to_owned());
    }
    if stop_stalled || counts["stalled"] > 0 {
        reasons.push("liveness_stall".to_owned());
    }
    if aborted {
        reasons.push("abort_requested".to_owned());
    }
    for st in ["failed", "cancelled", "unknown"] {
        if counts[st] > 0 {
            reasons.push(format!("agent_{st}"));
        }
    }

    let outcome = if restart_suspended {
        "interrupted"
    } else if has_driver_err || counts["failed"] > 0 {
        "failed"
    } else if stop_stalled || counts["stalled"] > 0 {
        "stalled"
    } else if aborted || counts["cancelled"] > 0 {
        "cancelled"
    } else if counts["unknown"] > 0 {
        "incomplete"
    } else {
        "completed"
    };

    let phase = if restart_suspended {
        "interrupted"
    } else {
        "complete"
    };
    let icon = if outcome == "completed" {
        "✅"
    } else {
        "⚠️"
    };
    let content = format!(
        "{icon} Swarm {outcome} — {} agents ({} completed, {} failed, {} cancelled, {} stalled, {} unknown), {} tokens",
        spec_ids.len(),
        counts["completed"],
        failed_results,
        counts["cancelled"],
        counts["stalled"],
        counts["unknown"],
        format_commas(total_tokens),
    );

    let mut progress_event = json!({
        "type": "swarm_phase",
        "phase": phase,
        "content": content,
        "outcome": outcome,
        "outcomeCounts": Value::Object(outcomes.clone()),
        "reasonCodes": reasons,
        "agentCount": total_results,
        "failedCount": failed_results,
        "totalTokens": total_tokens,
    });
    if let Some(err) = driver_error {
        if !err.is_empty() {
            progress_event
                .as_object_mut()
                .unwrap()
                .insert("error".to_owned(), Value::String(err.to_owned()));
        }
    }

    json!({
        "outcome": outcome,
        "outcomeCounts": Value::Object(outcomes),
        "reasonCodes": reasons,
        "progressEvent": progress_event,
    })
}

/// Fold agent roster status counts (`integration/_state.py:_agent_status_counts`).
pub fn agent_status_counts(agents: &[Value]) -> Value {
    let mut running = 0usize;
    let mut pending = 0usize;
    let mut completed = 0usize;
    for a in agents {
        match a.get("status").and_then(Value::as_str) {
            Some("running" | "retrying") => running += 1,
            Some("pending") => pending += 1,
            Some("completed" | "failed" | "cancelled" | "aborted") => completed += 1,
            _ => {}
        }
    }
    json!({
        "running": running,
        "pending": pending,
        "completed": completed,
    })
}

/// Project a persisted session row into the 3-state status envelope
/// (matches `integration/_state.py:persisted_swarm_status`).
pub fn project_persisted_swarm_status(
    row: &Value,
    task_id: &str,
    key: &str,
    interrupted: bool,
) -> Value {
    let mut agents: Vec<Value> = Vec::new();
    if let Some(arr) = row.get("agents").and_then(Value::as_array) {
        for a in arr {
            let Some(m) = a.as_object() else {
                continue;
            };
            let result = m.get("result").and_then(Value::as_object);
            let mut status = m
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("pending")
                .to_owned();
            let error = result
                .and_then(|r| r.get("error_message"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if status == "completed" && !error.is_empty() {
                status = "failed".to_owned();
            }
            let objective: String = m
                .get("objective")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            agents.push(json!({
                "id": m.get("agent_id").cloned().unwrap_or(Value::Null),
                "role": m.get("role").and_then(Value::as_str).unwrap_or(""),
                "objective": objective,
                "status": status,
                "error": error,
            }));
        }
    }

    let row_status = row.get("status").and_then(Value::as_str).unwrap_or("");
    let swarm_run_id = row
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let created_at = row.get("created_at").cloned().unwrap_or(json!(0));

    if row_status == "running" && interrupted {
        for a in &mut agents {
            if let Some(m) = a.as_object_mut() {
                if matches!(
                    m.get("status").and_then(Value::as_str),
                    Some("pending" | "running" | "retrying")
                ) {
                    m.insert("status".to_owned(), Value::String("interrupted".to_owned()));
                }
            }
        }
        let counts = agent_status_counts(&agents);
        let mut out = json!({
            "active": false,
            "known": true,
            "terminated": false,
            "awaitingContinue": true,
            "recoveryReason": "server_restart",
            "source": "persisted",
            "task_id": task_id,
            "swarm_key": key,
            "swarm_run_id": swarm_run_id,
            "agents": agents,
            "agent_count": agents.len(),
            "created_at": created_at,
        });
        if let (Some(dst), Some(src)) = (out.as_object_mut(), counts.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        return out;
    }

    if TERMINAL_SESSION_STATUSES.contains(&row_status) {
        return json!({
            "active": false,
            "known": true,
            "terminated": true,
            "source": "persisted",
            "task_id": task_id,
            "swarm_run_id": swarm_run_id,
            "agents": agents,
            "agent_count": agents.len(),
            "created_at": created_at,
        });
    }

    json!({
        "active": Value::Null,
        "known": false,
        "persisted_status": row.get("status").cloned().unwrap_or(Value::Null),
        "task_id": task_id,
        "swarm_run_id": swarm_run_id,
        "agents": agents,
        "agent_count": agents.len(),
    })
}

/// Project recorded durable run results into status envelope
/// (matches `integration/_state.py:recorded_run_status`).
pub fn project_recorded_run_status(
    records: &[(String, Value)],
    task_id: &str,
    resolved_key: &str,
    swarm_run_id: &str,
) -> Option<Value> {
    let mut conv_keys = HashSet::new();
    conv_keys.insert(task_id);
    conv_keys.insert(resolved_key);

    let mut agents = Vec::new();
    for (agent_id, record) in records {
        let Some(rec_obj) = record.as_object() else {
            continue;
        };
        let sw_key = rec_obj
            .get("swarmKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        let c_id = rec_obj
            .get("conversationId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !conv_keys.contains(sw_key) && !conv_keys.contains(c_id) {
            continue;
        }
        let result = rec_obj.get("result").cloned().unwrap_or_else(|| json!({}));
        let synthetic = json!({
            "status": rec_obj.get("status").cloned().unwrap_or(Value::Null),
            "result": result,
        });
        let status = checkpoint_outcome(&synthetic);
        if status == "unknown" {
            continue;
        }
        let error = synthetic
            .get("result")
            .and_then(|r| r.get("error_message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let objective: String = rec_obj
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        agents.push(json!({
            "id": agent_id,
            "role": rec_obj.get("role").and_then(Value::as_str).unwrap_or(""),
            "objective": objective,
            "status": status,
            "error": error,
        }));
    }

    if agents.is_empty() {
        return None;
    }
    let counts = agent_status_counts(&agents);
    let mut out = json!({
        "active": false,
        "known": true,
        "terminated": true,
        "source": "run_record",
        "task_id": task_id,
        "swarm_run_id": swarm_run_id,
        "agents": agents,
        "agent_count": agents.len(),
    });
    if let (Some(dst), Some(src)) = (out.as_object_mut(), counts.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    Some(out)
}

/// Build the structured `await_agents` response dict, splitting `unknown` partial payloads
/// and synthesizing actionable timeout notes (`master.py:_build_await_response`).
#[allow(clippy::too_many_arguments)]
pub fn build_await_response(
    roster: &[Value],
    completed_payloads_in: Vec<Value>,
    completed_ids: &[String],
    still_running: &[String],
    unknown_in: &[String],
    mode: &str,
    timed_out: bool,
    note_in: &str,
    awaited_ids: Option<&[String]>,
    poll_wait_cap_s: i64,
) -> Value {
    let mut completed_payloads = Vec::new();
    let mut partial_payloads = Vec::new();
    let mut unknown_set: HashSet<String> = unknown_in.iter().cloned().collect();

    for p in completed_payloads_in {
        if p.get("status").and_then(Value::as_str) == Some("unknown") {
            if let Some(aid) = p.get("agent_id").and_then(Value::as_str) {
                unknown_set.insert(aid.to_owned());
            }
            partial_payloads.push(p);
        } else {
            completed_payloads.push(p);
        }
    }
    let mut unknown: Vec<String> = unknown_set.into_iter().collect();
    unknown.sort();

    let mut awaited_set: HashSet<&str> = completed_ids.iter().map(String::as_str).collect();
    awaited_set.extend(still_running.iter().map(String::as_str));

    let also_running: Vec<String> = roster
        .iter()
        .filter_map(|e| {
            let st = e.get("status")?.as_str()?;
            let aid = e.get("agent_id")?.as_str()?;
            if st == "running" && !awaited_set.contains(aid) {
                Some(aid.to_owned())
            } else {
                None
            }
        })
        .collect();

    let mut note = note_in.to_owned();
    if timed_out && note.is_empty() {
        let n_done = completed_payloads.len();
        let n_left = still_running.len();
        let awaited_list = awaited_ids.map(|a| a.join(", ")).unwrap_or_default();
        let still_list = if still_running.is_empty() {
            "none".to_owned()
        } else {
            still_running.join(", ")
        };
        note = format!(
            "Timed out waiting for the await window to satisfy mode='{mode}' \
on awaited id(s) [{awaited_list}]: \
{n_done} awaited agent(s) done, {n_left} awaited still running ({still_list}). "
        );
        if !also_running.is_empty() {
            let mut sorted_awaited: Vec<&str> = awaited_set.into_iter().collect();
            sorted_awaited.sort();
            let repr_awaited: Vec<String> =
                sorted_awaited.iter().map(|s| format!("'{s}'")).collect();
            note.push_str(&format!(
                "This await covered only [{}]; the swarm also has {} other agent(s) still running OUTSIDE this wait: {}. ",
                repr_awaited.join(", "),
                also_running.len(),
                also_running.join(", ")
            ));
        }
        note.push_str(&format!(
            "The running agents are NOT cancelled — they keep going in the \
background and you will receive their <swarm-update> on a later \
round. Continue with other work, or call poll with explicit \
agent handles in ids and wait_s between 0 and {poll_wait_cap_s} \
to wait. No-ID poll() is a snapshot, not a wait for all agents."
        ));
    }

    let awaited_sorted: Value = match awaited_ids {
        Some(ids) => {
            let mut s = ids.to_vec();
            s.sort();
            json!(s)
        }
        None => Value::Null,
    };

    let mut out = json!({
        "awaited_ids": awaited_sorted,
        "completed": completed_payloads,
        "partial": partial_payloads,
        "still_running": still_running,
        "also_running": also_running,
        "swarm_status": roster,
        "mode": mode,
        "timed_out": timed_out,
    });
    if !unknown.is_empty() {
        out.as_object_mut()
            .unwrap()
            .insert("unknown".to_owned(), json!(unknown));
    }
    if !note.is_empty() {
        out.as_object_mut()
            .unwrap()
            .insert("note".to_owned(), Value::String(note));
    }
    out
}

fn round_1dp(x: f64) -> f64 {
    if !x.is_finite() {
        return 0.0;
    }
    (x * 10.0).round_ties_even() / 10.0
}

fn spec_depends_on(spec: &Map<String, Value>) -> Vec<String> {
    spec.get("depends_on")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Build the durable per-agent snapshot payload (`master.py:_build_agent_snapshot`).
#[allow(clippy::too_many_arguments)]
pub fn build_agent_snapshot(
    specs: &[Value],
    results_by_id: &Map<String, Value>,
    live_agents: &Map<String, Value>,
    started_at_ms: &Map<String, Value>,
    stalled_agents: &Map<String, Value>,
    terminated: bool,
    restart_suspended: bool,
    aborted: bool,
    task_id: &str,
) -> Value {
    let started_ids: HashSet<String> = started_at_ms.keys().cloned().collect();
    let stalled_ids: HashSet<String> = stalled_agents.keys().cloned().collect();
    let result_ids: HashSet<String> = results_by_id.keys().cloned().collect();

    let mut agents: Vec<Value> = Vec::with_capacity(specs.len());
    let mut total_tokens: i64 = 0;

    for spec_val in specs {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let sid = spec.get("id").and_then(Value::as_str).unwrap_or("");
        let role = spec.get("role").and_then(Value::as_str).unwrap_or("");
        let spec_model = spec.get("model").and_then(Value::as_str).unwrap_or("");
        let objective = spec.get("objective").and_then(Value::as_str).unwrap_or("");
        let rfc = spec
            .get("required_for_completion")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        if let Some(res) = results_by_id.get(sid).and_then(Value::as_object) {
            let raw_status = res.get("status").and_then(Value::as_str).unwrap_or("");
            let err_msg = res
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("");
            let terminal_status = if restart_suspended && raw_status == "cancelled" {
                "interrupted"
            } else if raw_status == "completed" && !err_msg.is_empty() {
                "failed"
            } else {
                raw_status
            };
            let status = match terminal_status {
                "completed" => "done",
                "failed" => "failed",
                other => other,
            };
            let tokens = res.get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
            total_tokens += tokens;
            let tool_log = res
                .get("tool_log")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let (tools, tool_calls, omitted) = snapshot_tool_timeline(&tool_log);
            let modified_files = count_file_writes(&tool_log);
            let elapsed = round_1dp(
                res.get("elapsed_seconds")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            );
            let rounds = res.get("rounds_used").and_then(Value::as_i64).unwrap_or(0);
            let preview = res
                .get("final_answer")
                .and_then(Value::as_str)
                .unwrap_or("");
            let model = res
                .get("resolved_model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(spec_model);

            agents.push(json!({
                "id": sid,
                "role": role,
                "model": model,
                "objective": objective,
                "required_for_completion": rfc,
                "status": status,
                "elapsed": elapsed,
                "tokens": tokens,
                "round": rounds,
                "preview": preview,
                "modifiedFiles": modified_files,
                "tools": tools,
                "toolCalls": tool_calls,
                "toolCallsOmitted": omitted,
                "error": err_msg,
            }));
        } else {
            let live = unsettled_status(
                sid,
                &started_ids,
                terminated,
                restart_suspended,
                aborted,
                &stalled_ids,
            );
            let mut live_tools: Vec<String> = Vec::new();
            let mut live_tool_calls: Vec<Value> = Vec::new();
            let mut live_omitted: usize = 0;
            let mut live_files: usize = 0;
            let mut live_tokens: i64 = 0;
            let mut live_rounds: i64 = 0;

            if live == "running" {
                if let Some(la) = live_agents.get(sid).and_then(Value::as_object) {
                    let live_log = la
                        .get("tool_log")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let (t, c, o) = snapshot_tool_timeline(&live_log);
                    live_tools = t;
                    live_tool_calls = c;
                    live_omitted = o;
                    live_files = count_file_writes(&live_log);
                    live_tokens = la.get("total_tokens").and_then(Value::as_i64).unwrap_or(0);
                    live_rounds = la.get("rounds_used").and_then(Value::as_i64).unwrap_or(0);
                }
            }

            let deps = spec_depends_on(spec);
            let pending_fields = pending_status_fields(&deps, live, &result_ids);
            let started_at_val = if live == "running" {
                started_at_ms.get(sid).cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let (stall_silent, stall_note) = if live == "stalled" {
                let s_obj = stalled_agents.get(sid).and_then(Value::as_object);
                (
                    s_obj
                        .and_then(|m| m.get("silent_seconds"))
                        .cloned()
                        .unwrap_or(Value::Null),
                    s_obj
                        .and_then(|m| m.get("note"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            } else {
                (Value::Null, String::new())
            };

            let mut row = json!({
                "id": sid,
                "role": role,
                "model": spec_model,
                "objective": objective,
                "required_for_completion": rfc,
                "status": live,
                "elapsed": "",
                "tokens": live_tokens,
                "round": live_rounds,
                "preview": "",
                "modifiedFiles": live_files,
                "error": "",
                "startedAt": started_at_val,
                "stallSilentSeconds": stall_silent,
                "stallNote": stall_note,
                "tools": live_tools,
                "toolCalls": live_tool_calls,
                "toolCallsOmitted": live_omitted,
            });
            if let (Some(dst), Some(pf)) = (row.as_object_mut(), pending_fields.as_object()) {
                for (k, v) in pf {
                    dst.insert(k.clone(), v.clone());
                }
            }
            agents.push(row);
        }
    }

    let done_count = agents
        .iter()
        .filter(|a| {
            matches!(
                a.get("status").and_then(Value::as_str),
                Some("done" | "failed" | "aborted")
            )
        })
        .count();
    let settled = terminated && !restart_suspended;
    let version = (if settled { 1 } else { 0 }) * 100_000 + done_count;

    json!({
        "agents": agents,
        "settled": settled,
        "swarm_id": task_id,
        "totalTokens": total_tokens,
        "agentCount": agents.len(),
        "doneCount": done_count,
        "version": version,
    })
}

/// Build the summary status map for `MasterOrchestrator.get_status`.
#[allow(clippy::too_many_arguments)]
pub fn build_master_status(
    specs: &[Value],
    results_by_id: &Map<String, Value>,
    live_agents: &Map<String, Value>,
    started_at_ms: &Map<String, Value>,
    stalled_ids: &HashSet<String>,
    terminated: bool,
    restart_suspended: bool,
    aborted: bool,
    include_tool_timeline: bool,
    cap: usize,
) -> Value {
    let started_ids: HashSet<String> = started_at_ms.keys().cloned().collect();
    let result_ids: HashSet<String> = results_by_id.keys().cloned().collect();
    let mut out = Map::new();

    for spec_val in specs {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let sid = spec.get("id").and_then(Value::as_str).unwrap_or("");
        let role = spec.get("role").and_then(Value::as_str).unwrap_or("");
        let model = spec.get("model").and_then(Value::as_str).unwrap_or("");
        let objective: String = spec
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        let rfc = spec
            .get("required_for_completion")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let (status, rounds, err_msg) =
            if let Some(res) = results_by_id.get(sid).and_then(Value::as_object) {
                let raw_status = res.get("status").and_then(Value::as_str).unwrap_or("");
                let st = if restart_suspended && raw_status == "cancelled" {
                    "interrupted"
                } else {
                    raw_status
                };
                let r = res.get("rounds_used").and_then(Value::as_i64).unwrap_or(0);
                let e = res
                    .get("error_message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                (st.to_owned(), r, e)
            } else {
                let st = unsettled_status(
                    sid,
                    &started_ids,
                    terminated,
                    restart_suspended,
                    aborted,
                    stalled_ids,
                );
                let r = live_agents
                    .get(sid)
                    .and_then(|la| la.get("rounds_used"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                (st.to_owned(), r, String::new())
            };

        let started_val = if matches!(status.as_str(), "running" | "retrying") {
            started_at_ms.get(sid).cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };

        let mut row = json!({
            "role": role,
            "model": model,
            "startedAt": started_val,
            "objective": objective,
            "required_for_completion": rfc,
            "status": status,
            "round": rounds,
            "error": err_msg,
        });
        let deps = spec_depends_on(spec);
        let pf = pending_status_fields(&deps, &status, &result_ids);
        if let (Some(dst), Some(pf_obj)) = (row.as_object_mut(), pf.as_object()) {
            for (k, v) in pf_obj {
                dst.insert(k.clone(), v.clone());
            }
            if include_tool_timeline {
                let (tail, total) = if let Some(res) = results_by_id
                    .get(sid)
                    .and_then(Value::as_object)
                    .or_else(|| live_agents.get(sid).and_then(Value::as_object))
                {
                    let log = res
                        .get("tool_log")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let total_len = res
                        .get("tool_log_total")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(log.len());
                    let start = log.len().saturating_sub(cap);
                    (log[start..].to_vec(), total_len)
                } else {
                    (Vec::new(), 0)
                };
                let (tools, calls, omitted) = snapshot_tool_timeline(&tail);
                dst.insert("tools".to_owned(), json!(tools));
                dst.insert("toolCalls".to_owned(), Value::Array(calls));
                dst.insert(
                    "toolCallsOmitted".to_owned(),
                    json!(total.saturating_sub(tail.len()) + omitted),
                );
            }
        }
        out.insert(sid.to_owned(), row);
    }

    Value::Object(out)
}

/// Build the `swarm_agent_complete` UI progress event (`master.py:_emit_agent_complete`).
pub fn build_agent_complete_event(
    spec: &Value,
    result: &Value,
    model: &str,
    terminal_status: &str,
) -> Value {
    let sid = spec.get("id").and_then(Value::as_str).unwrap_or("");
    let role = spec.get("role").and_then(Value::as_str).unwrap_or("");
    let objective = spec.get("objective").and_then(Value::as_str).unwrap_or("");
    let elapsed_raw = result
        .get("elapsed_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let tokens = result
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let summary = result
        .get("final_answer")
        .and_then(Value::as_str)
        .unwrap_or("");
    let error = result
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_log = result
        .get("tool_log")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let modified_files = count_file_writes(&tool_log);
    let icon = if terminal_status == "completed" {
        "✅"
    } else {
        "❌"
    };
    json!({
        "type": "swarm_agent_complete",
        "agentId": sid,
        "role": role,
        "objective": objective,
        "model": model,
        "status": terminal_status,
        "elapsed": round_1dp(elapsed_raw),
        "tokens": tokens,
        "summary": summary,
        "error": error,
        "modifiedFiles": modified_files,
        "content": format!("{icon} [{role}] Done in {elapsed_raw:.1}s"),
    })
}

/// Build the response dict for `MasterOrchestrator.get_agent_result`.
pub fn build_get_agent_result_response(
    agent_id: &str,
    found_entry: Option<&Value>,
    is_running: bool,
    is_pending: bool,
    poll_wait_cap_s: i64,
) -> Value {
    if let Some(entry) = found_entry.and_then(Value::as_object) {
        let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
        let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
        let err_msg = entry
            .get("error_message")
            .and_then(Value::as_str)
            .unwrap_or("");
        let final_answer = entry
            .get("final_answer")
            .and_then(Value::as_str)
            .unwrap_or("");
        let contract_error = entry
            .get("contract_error")
            .and_then(Value::as_str)
            .unwrap_or("");
        let elapsed_raw = entry
            .get("elapsed_seconds")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let tokens = entry
            .get("total_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tool_calls = entry
            .get("tool_calls_made")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let rounds = entry
            .get("rounds_used")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut out = json!({
            "found": true,
            "agent_id": agent_id,
            "role": role,
            "status": status,
            "error": err_msg,
            "elapsed": round_1dp(elapsed_raw),
            "tokens": tokens,
            "tool_calls": tool_calls,
            "rounds": rounds,
        });
        let fields = result_output_fields(
            status,
            err_msg,
            final_answer,
            contract_error,
            "final_answer",
        );
        if let (Some(dst), Some(src)) = (out.as_object_mut(), fields.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
            if let Some(po) = entry
                .get("recovered_partial_output")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                dst.insert("partial_output".to_owned(), Value::String(po.to_owned()));
            }
        }
        return out;
    }

    if is_running {
        return json!({
            "found": true,
            "agent_id": agent_id,
            "status": "running",
            "message": format!(
                "Agent {agent_id} is still running — wait for the next <swarm-update> or call poll(id='{agent_id}', wait_s={poll_wait_cap_s}), which returns as soon as it finishes; no-ID poll() is only a snapshot."
            ),
        });
    }
    if is_pending {
        return json!({
            "found": true,
            "agent_id": agent_id,
            "status": "pending",
            "message": format!("Agent {agent_id} is queued waiting on dependencies."),
        });
    }
    json!({
        "found": false,
        "agent_id": agent_id,
        "message": format!("No agent with id='{agent_id}' in this swarm session."),
    })
}

/// Partition `await_agents` requested/already_done/to_wait/unknown sets.
pub fn plan_await_state(
    ids: Option<&[String]>,
    mode_in: &str,
    known_ids: &HashSet<String>,
    done_ids: &HashSet<String>,
    delivered_ids: &HashSet<String>,
) -> Value {
    let mode = if mode_in == "all" { "all" } else { "any" };
    let has_ids = ids.map(|a| !a.is_empty()).unwrap_or(false);
    let requested: HashSet<String> = if let Some(list) = ids.filter(|a| !a.is_empty()) {
        list.iter().cloned().collect()
    } else {
        known_ids.union(done_ids).cloned().collect()
    };

    let mut already_done: Vec<String> = requested
        .intersection(done_ids)
        .filter(|id| has_ids || !delivered_ids.contains(*id))
        .cloned()
        .collect();
    already_done.sort();

    let mut to_wait: Vec<String> = requested
        .intersection(known_ids)
        .filter(|id| !done_ids.contains(*id))
        .cloned()
        .collect();
    to_wait.sort();

    let mut unknown: Vec<String> = requested
        .iter()
        .filter(|id| !known_ids.contains(*id) && !done_ids.contains(*id))
        .cloned()
        .collect();
    unknown.sort();

    let mut req_sorted: Vec<String> = requested.into_iter().collect();
    req_sorted.sort();

    json!({
        "mode": mode,
        "requested": req_sorted,
        "already_done": already_done,
        "to_wait": to_wait,
        "unknown": unknown,
    })
}

/// Synthesize the `nothing to wait for` note in `MasterOrchestrator.await_agents`.
pub fn build_await_nothing_to_wait_note(
    completed_count: usize,
    has_ids: bool,
    has_done: bool,
    unknown: &[String],
) -> String {
    if completed_count > 0 {
        format!(
            "{completed_count} agent(s) have stored outcomes; returning their evidence immediately."
        )
    } else if !has_ids && has_done {
        "All completed agent results were already delivered. Use get_agent_result with explicit ids only when you need to reread a full result.".to_owned()
    } else if !unknown.is_empty() {
        let mut s = unknown.to_vec();
        s.sort();
        let parts: Vec<String> = s
            .iter()
            .map(|u| format!("'{}'", u.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect();
        format!(
            "No matching agents — id(s) [{}] unknown to this swarm session.",
            parts.join(", ")
        )
    } else {
        "No agents currently running or pending — the swarm has finished. Call spawn_agents to launch a new wave.".to_owned()
    }
}

/// Synthesize the break-on-terminated note in `MasterOrchestrator.await_agents`.
pub fn build_await_terminated_note(completed_count: usize, still_running: &[String]) -> String {
    format!(
        "The swarm has finished — {completed_count} agent(s) completed, but {} requested agent(s) ({}) never produced a result (cancelled/aborted or dropped before running) and will NOT complete. Not waiting further. Re-spawn them with spawn_agents if you still need that work.",
        still_running.len(),
        still_running.join(", ")
    )
}

/// Format stuck-agent timeout diagnostics for `MasterOrchestrator._build_await_response`.
pub fn build_await_timeout_diagnosis(still_running_states: &[Value]) -> Value {
    let mut stuck_detail = Vec::new();
    let mut zero_round_ids = Vec::new();
    let mut progressed_ids = Vec::new();

    for st in still_running_states {
        let sid = st.get("id").and_then(Value::as_str).unwrap_or("");
        let rounds = st.get("rounds").and_then(Value::as_i64).unwrap_or(0);
        let model = st.get("model").and_then(Value::as_str).unwrap_or("");
        let model_part = if model.is_empty() {
            String::new()
        } else {
            format!(",model={model}")
        };
        stuck_detail.push(format!("{sid}(rounds={rounds}{model_part})"));
        if rounds == 0 {
            zero_round_ids.push(sid.to_owned());
        } else {
            progressed_ids.push(sid.to_owned());
        }
    }

    let mut diagnosis = Vec::new();
    if !zero_round_ids.is_empty() {
        diagnosis.push(format!(
            "rounds=0 agents never completed an LLM round and may be stalled upstream: {}",
            zero_round_ids.join(",")
        ));
    }
    if !progressed_ids.is_empty() {
        diagnosis.push(format!(
            "non-zero-round agents already made LLM progress; inspect their latest tool/dispatch instead of classifying them as pre-round stalls: {}",
            progressed_ids.join(",")
        ));
    }
    json!({
        "stuck_detail": stuck_detail,
        "diagnosis": diagnosis,
    })
}

const UNSAFE_RESTART_REASONS: &[&str] = &[
    "restart_tool_outcome_unknown",
    "restart_checkpoint_invalid",
    "restart_command_still_running",
    "restart_dependency_reconciliation_required",
];

fn parse_nonneg_rounds(val: Option<&Value>) -> Result<i64, Value> {
    match val {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Bool(b)) => Ok(if *b { 1 } else { 0 }),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(i.max(0))
            } else if let Some(f) = n.as_f64() {
                Ok((f as i64).max(0))
            } else {
                Err(Value::Number(n.clone()))
            }
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(0)
            } else if let Ok(i) = trimmed.parse::<i64>() {
                Ok(i.max(0))
            } else {
                Err(Value::String(s.clone()))
            }
        }
        Some(other) => Err(other.clone()),
    }
}

/// Complete pure rehydration classification + DAG unsafe-descendant propagation
/// (`master.py:rehydrate_in_background`).
pub fn plan_rehydrate_agents(
    specs: &[Value],
    persisted_agents: &[Value],
    resume_parent_stop: bool,
    surviving_errors: &Map<String, Value>,
) -> Value {
    let mut by_id: HashMap<String, Value> = HashMap::new();
    for a in persisted_agents {
        if let Some(aid) = a.get("agent_id").and_then(Value::as_str) {
            by_id.insert(aid.to_owned(), a.clone());
        }
    }

    let mut preloaded: Vec<Value> = Vec::new();
    let mut resume_candidates: Vec<Value> = Vec::new();
    let mut invalid_rounds: Vec<Value> = Vec::new();

    for spec_val in specs {
        let Some(spec) = spec_val.as_object() else {
            continue;
        };
        let sid = spec.get("id").and_then(Value::as_str).unwrap_or("");
        let retained_agent_id = spec
            .get("retained_agent_id")
            .and_then(Value::as_str)
            .unwrap_or("");

        let Some(mut a) = by_id.get(sid).cloned() else {
            resume_candidates.push(json!({
                "spec_id": sid,
                "fresh": true,
                "result": Value::Null,
                "messages": Value::Null,
                "rounds_used": 0,
                "settled_interrupted": false,
                "recovery_reason": "",
            }));
            continue;
        };

        let mut status = a
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_owned();

        if resume_parent_stop
            && status == "cancelled"
            && a.get("result")
                .and_then(|r| r.get("recovery_reason"))
                .and_then(Value::as_str)
                == Some("parent_stop")
            && retained_agent_id.is_empty()
        {
            status = "running".to_owned();
        }

        let mut settled_interrupted = false;
        let mut settled_recovery_reason = String::new();

        if matches!(status.as_str(), "pending" | "running" | "retrying") {
            let blocker = checkpoint_recovery_error(&a);
            let error_message = if !blocker.is_empty() {
                Some(format!(
                    "{blocker}: inspect the prior tool outcome before retrying"
                ))
            } else {
                surviving_errors
                    .get(sid)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            };

            if let Some(err_msg) = error_message {
                let b_code = err_msg.split(':').next().unwrap_or("").to_owned();
                let mut res_obj = a
                    .get("result")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                res_obj.insert("status".to_owned(), Value::String("failed".to_owned()));
                res_obj.insert("error_message".to_owned(), Value::String(err_msg));
                res_obj.insert("recovery_reason".to_owned(), Value::String(b_code));
                if let Some(a_obj) = a.as_object_mut() {
                    a_obj.insert("status".to_owned(), Value::String("failed".to_owned()));
                    a_obj.insert("result".to_owned(), Value::Object(res_obj));
                }
                status = "failed".to_owned();
            } else if let Some(settled) = settle_interrupted_tool_round(&a) {
                let mut rounds_val = a.get("rounds_used").cloned().unwrap_or(Value::Null);
                let is_tools_in_flight = a
                    .get("result")
                    .and_then(|r| r.get("checkpoint_phase"))
                    .and_then(Value::as_str)
                    == Some("tools_in_flight");
                if is_tools_in_flight {
                    if let Some(r_int) = rounds_val.as_i64() {
                        rounds_val = json!(r_int + 1);
                    }
                }
                settled_recovery_reason = a
                    .get("result")
                    .and_then(|r| r.get("recovery_reason"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();
                if let Some(a_obj) = a.as_object_mut() {
                    a_obj.insert("messages".to_owned(), Value::Array(settled));
                    a_obj.insert("rounds_used".to_owned(), rounds_val);
                }
                settled_interrupted = true;
            }
        }

        if !matches!(status.as_str(), "pending" | "running" | "retrying") {
            let outcome = checkpoint_outcome(&a);
            let res_obj = a
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let final_ans = res_obj
                .get("final_answer")
                .and_then(Value::as_str)
                .unwrap_or("");
            let partial = if final_ans.is_empty() {
                a.get("messages")
                    .and_then(Value::as_array)
                    .map(|m| last_assistant_text(m))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let delivered = a.get("delivered").and_then(Value::as_bool).unwrap_or(false);
            let needs_update = matches!(outcome, "completed" | "failed") && !delivered;
            preloaded.push(json!({
                "spec_id": sid,
                "result": Value::Object(res_obj),
                "status": outcome,
                "partial_output": partial,
                "delivered": delivered,
                "needs_update": needs_update,
            }));
        } else {
            let rounds = match parse_nonneg_rounds(a.get("rounds_used")) {
                Ok(r) => r,
                Err(bad) => {
                    invalid_rounds.push(json!({"spec_id": sid, "raw": bad}));
                    0
                }
            };
            let res_obj = a
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let msgs = a
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            resume_candidates.push(json!({
                "spec_id": sid,
                "fresh": false,
                "result": Value::Object(res_obj),
                "messages": Value::Array(msgs),
                "rounds_used": rounds,
                "settled_interrupted": settled_interrupted,
                "recovery_reason": settled_recovery_reason,
            }));
        }
    }

    // Build initial_blocked from terminal results (matches master.py:2050-2065).
    let mut initial_blocked: HashMap<String, (String, String)> = HashMap::new();
    for item in &preloaded {
        let sid = item.get("spec_id").and_then(Value::as_str).unwrap_or("");
        let orig = by_id.get(sid).cloned().unwrap_or_else(|| json!({}));
        let blocker = checkpoint_recovery_error(&orig);
        if !blocker.is_empty() {
            initial_blocked.insert(sid.to_owned(), (sid.to_owned(), blocker.to_owned()));
        }
        if item.get("status").and_then(Value::as_str) != Some("failed") {
            continue;
        }
        let res = item.get("result").and_then(Value::as_object);
        let rec_reason = res
            .and_then(|r| r.get("recovery_reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let reason = if UNSAFE_RESTART_REASONS.contains(&rec_reason) {
            rec_reason
        } else {
            let err_str = res
                .and_then(|r| r.get("error_message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            UNSAFE_RESTART_REASONS
                .iter()
                .copied()
                .find(|marker| err_str.starts_with(&format!("{marker}:")))
                .unwrap_or("")
        };
        if !reason.is_empty() {
            initial_blocked.insert(sid.to_owned(), (sid.to_owned(), reason.to_owned()));
        }
    }

    let dag_nodes: Vec<DagSpecNode> = specs
        .iter()
        .filter_map(|s| {
            let obj = s.as_object()?;
            Some(DagSpecNode {
                id: obj.get("id").and_then(Value::as_str)?.to_owned(),
                priority: 0,
                depends_on: spec_depends_on(obj),
            })
        })
        .collect();
    let blocked_by = propagate_blocked_descendants(&dag_nodes, &initial_blocked);

    let mut resume: Vec<Value> = Vec::new();
    let mut blocked_checkpoints: Vec<Value> = Vec::new();

    for cand in resume_candidates {
        let sid = cand.get("spec_id").and_then(Value::as_str).unwrap_or("");
        if let Some((prereq, reason)) = blocked_by.get(sid) {
            let orig = by_id.get(sid).cloned().unwrap_or_else(|| json!({}));
            let mut res_obj = orig
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let rec_reason = "restart_dependency_reconciliation_required";
            res_obj.insert("status".to_owned(), Value::String("failed".to_owned()));
            res_obj.insert(
                "recovery_reason".to_owned(),
                Value::String(rec_reason.to_owned()),
            );
            res_obj.insert(
                "error_message".to_owned(),
                Value::String(format!(
                    "{rec_reason}: prerequisite {prereq} has {reason}; reconcile the prior checkpoint/tool outcome before retrying dependent work"
                )),
            );
            let final_ans = res_obj
                .get("final_answer")
                .and_then(Value::as_str)
                .unwrap_or("");
            let orig_msgs = orig
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let partial = if final_ans.is_empty() {
                last_assistant_text(&orig_msgs)
            } else {
                String::new()
            };
            let delivered = orig
                .get("delivered")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rounds_used = if cand.get("fresh").and_then(Value::as_bool) == Some(true) {
                0
            } else {
                cand.get("rounds_used").and_then(Value::as_i64).unwrap_or(0)
            };
            blocked_checkpoints.push(json!({
                "spec_id": sid,
                "result": Value::Object(res_obj),
                "messages": Value::Array(orig_msgs),
                "rounds_used": rounds_used,
                "partial_output": partial,
                "delivered": delivered,
                "needs_update": !delivered,
            }));
        } else {
            resume.push(cand);
        }
    }

    json!({
        "preloaded": preloaded,
        "resume": resume,
        "blocked_checkpoints": blocked_checkpoints,
        "invalid_rounds": invalid_rounds,
    })
}

/// Build the resident process swarm status envelope (`integration/_state.py:resident_swarm_status`).
pub fn build_resident_swarm_status(
    task_id: &str,
    swarm_run_id: &str,
    status_map: &Map<String, Value>,
    is_terminated: bool,
    is_restart_suspended: bool,
    is_draining_handoff: bool,
    created_at: &Value,
) -> Value {
    let mut agents_info: Vec<Value> = Vec::with_capacity(status_map.len());
    for (sid, info) in status_map {
        let mut row = Map::new();
        row.insert("id".to_owned(), Value::String(sid.clone()));
        if let Some(m) = info.as_object() {
            for (k, v) in m {
                row.insert(k.clone(), v.clone());
            }
        }
        agents_info.push(Value::Object(row));
    }
    let counts = agent_status_counts(&agents_info);
    let mut out = json!({
        "active": is_draining_handoff || (!is_terminated && !is_restart_suspended),
        "known": true,
        "terminated": is_terminated && !is_restart_suspended,
        "awaitingContinue": is_restart_suspended && !is_draining_handoff,
        "task_id": task_id,
        "swarm_run_id": swarm_run_id,
        "agents": agents_info,
        "agent_count": agents_info.len(),
        "created_at": created_at,
    });
    if let (Some(dst), Some(src)) = (out.as_object_mut(), counts.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Build recovery-only `await_agents` disk response (`integration/_tools.py:_await_from_disk`).
pub fn build_await_from_disk_response(
    ids_in: &[String],
    recovered_by_id: &Map<String, Value>,
    mode: &str,
) -> Option<Value> {
    if ids_in.is_empty() {
        return None;
    }
    let mut deduped: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in ids_in {
        if seen.insert(raw.clone()) {
            deduped.push(raw.clone());
        }
    }
    let mut completed: Vec<Value> = Vec::new();
    let mut partial: Vec<Value> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();

    for sid in &deduped {
        let Some(rec_obj) = recovered_by_id.get(sid).and_then(Value::as_object) else {
            unknown.push(sid.clone());
            continue;
        };
        let mut payload = rec_obj.clone();
        let agent_status = payload.remove("agent_status").unwrap_or(Value::Null);
        let final_answer = payload.remove("final_answer").unwrap_or(Value::Null);
        let is_unknown = agent_status.as_str() == Some("unknown");
        payload.insert("status".to_owned(), agent_status);
        payload.insert("result".to_owned(), final_answer);
        if is_unknown {
            unknown.push(sid.clone());
            partial.push(Value::Object(payload));
        } else {
            completed.push(Value::Object(payload));
        }
    }
    if completed.is_empty() && partial.is_empty() {
        return None;
    }
    Some(json!({
        "status": "ok",
        "awaited_ids": deduped,
        "completed": completed,
        "partial": partial,
        "unknown": unknown,
        "still_running": [],
        "mode": mode,
        "timed_out": false,
        "source": "recovery",
        "note": "No live swarm session; recovered evidence only. Terminal results retain their actual statuses. Unknown ids are not verified as completed or running, and partial_output is not a final answer. No blocking wait occurred.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_round_monotonically_and_filters_wave() {
        let round = json!({
            "toolName": "spawn_agents",
            "toolContent": "{\"swarm_run_id\":\"run-1\",\"agents\":[{\"id\":\"a\"}]}"
        });
        let snap1 = json!({
            "swarm_id": "run-1",
            "agents": [{"id": "a", "status": "done", "tokens": 50}, {"id": "b", "status": "running"}],
            "settled": true,
            "version": 100001
        });
        let keep = HashSet::from(["a".to_owned()]);
        let filtered = filter_snapshot(&snap1, &keep);
        assert_eq!(filtered["agentCount"], 1);
        assert_eq!(filtered["doneCount"], 1);
        assert_eq!(filtered["version"], 100001);

        let (stamped, changed) = stamp_round(&round, &filtered, None);
        assert!(changed);
        assert_eq!(stamped["_swarm"], true);
        assert_eq!(stamped["_swarmSnapshot"]["version"], 100001);

        // Older partial cannot clobber settled snapshot.
        let older = json!({
            "swarm_id": "run-1",
            "agents": [{"id": "a", "status": "running"}],
            "settled": false,
            "version": 0
        });
        let (stamped2, changed2) = stamp_round(&stamped, &older, None);
        assert!(!changed2);
        assert_eq!(stamped2["_swarmSnapshot"]["version"], 100001);
    }

    #[test]
    fn builds_agent_snapshot_and_plans_rehydrate_dag() {
        let specs = vec![
            json!({"id": "a", "role": "researcher", "model": "m1", "objective": "find", "required_for_completion": true, "depends_on": []}),
            json!({"id": "b", "role": "coder", "model": "m2", "objective": "fix", "required_for_completion": true, "depends_on": ["a"]}),
        ];
        let mut results = Map::new();
        results.insert(
            "a".into(),
            json!({"status": "completed", "error_message": "", "elapsed_seconds": 1.25, "total_tokens": 120, "rounds_used": 2, "final_answer": "done", "tool_log": []}),
        );
        let snap = build_agent_snapshot(
            &specs,
            &results,
            &Map::new(),
            &Map::new(),
            &Map::new(),
            false,
            false,
            false,
            "run-99",
        );
        assert_eq!(snap["doneCount"], 1);
        assert_eq!(snap["totalTokens"], 120);
        assert_eq!(snap["agents"][0]["status"], "done");
        assert_eq!(snap["agents"][1]["status"], "pending");

        let persisted = vec![json!({
            "agent_id": "a",
            "status": "running",
            "rounds_used": 1,
            "messages": [],
            "result": {"checkpoint_phase": "ready"},
        })];
        let plan = plan_rehydrate_agents(&specs, &persisted, false, &Map::new());
        assert_eq!(plan["preloaded"].as_array().unwrap().len(), 1);
        assert_eq!(plan["preloaded"][0]["status"], "failed");
        assert_eq!(plan["blocked_checkpoints"].as_array().unwrap().len(), 1);
        assert_eq!(plan["blocked_checkpoints"][0]["spec_id"], "b");
        assert!(plan["resume"].as_array().unwrap().is_empty());
    }
}
