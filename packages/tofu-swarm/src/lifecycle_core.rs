//! Pure-Rust swarm lifecycle, persistence payload/validation, rehydration,
//! snapshot turn-scanning/stamping, messaging/receipt diffing, and recovery planners.
//!
//! Zero CPython / libpython linkage (`#![forbid(unsafe_code)]`).

use std::collections::{HashMap, HashSet};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::recovery::filter_delivery_hints;
use crate::snapshot::{agent_status_counts, filter_snapshot, matching_snapshot_ids, stamp_round};

fn non_empty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

// ═══════════════════════════════════════════════════════════
//  State / registry pure helpers (`integration/_state.py`)
// ═══════════════════════════════════════════════════════════

/// Normalize a timeout argument into a non-negative float with fallback.
pub fn normalize_timeout(raw: Option<&Value>, default_val: f64) -> f64 {
    let parsed = match raw {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    };
    match parsed {
        Some(f) if f.is_finite() => f.max(0.0),
        _ => default_val,
    }
}

/// Return excess retired alias keys to prune beyond `cap`.
pub fn retired_aliases_to_prune(
    aliases: &Map<String, Value>,
    active_keys: &HashSet<String>,
    cap: usize,
) -> Vec<String> {
    let retired: Vec<&String> = aliases
        .iter()
        .filter(|(_, target)| {
            target
                .as_str()
                .map(|t| !active_keys.contains(t))
                .unwrap_or(true)
        })
        .map(|(alias, _)| alias)
        .collect();
    if retired.len() <= cap {
        return Vec::new();
    }
    retired[..retired.len() - cap]
        .iter()
        .map(|s| (*s).clone())
        .collect()
}

/// Assemble one active swarm activity summary row (computes status counts in Rust).
pub fn build_active_swarm_summary(
    swarm_key: &str,
    swarm_id: &str,
    conv_id: &str,
    agents: Vec<Value>,
    messages: &Map<String, Value>,
    created_at: &Value,
) -> Value {
    let counts = agent_status_counts(&agents);
    let mut out = Map::new();
    out.insert("swarm_key".to_owned(), json!(swarm_key));
    out.insert("swarm_id".to_owned(), json!(swarm_id));
    for (k, v) in messages {
        out.insert(k.clone(), v.clone());
    }
    out.insert("conv_id".to_owned(), json!(conv_id));
    if let Some(counts_obj) = counts.as_object() {
        for (k, v) in counts_obj {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("agent_count".to_owned(), json!(agents.len()));
    out.insert("agents".to_owned(), Value::Array(agents));
    out.insert("created_at".to_owned(), created_at.clone());
    Value::Object(out)
}

/// Decide the action for `retire_previous_run_rows`.
pub fn plan_retire_previous_run(
    swarm_run_id: &str,
    header: &Value,
    identity: Option<&Value>,
    previous_identity: Option<&Value>,
) -> Value {
    if let (Some(id_obj), Some(prev_obj)) = (
        identity.and_then(Value::as_object),
        previous_identity.and_then(Value::as_object),
    ) {
        let mut with_new_run = prev_obj.clone();
        with_new_run.insert("run_id".to_owned(), json!(swarm_run_id));
        if Value::Object(with_new_run) != Value::Object(id_obj.clone()) {
            return json!({"action": "raise_conflict", "message": "Prior swarm run is outside the launch scope"});
        }
        let status = header.get("status").and_then(Value::as_str).unwrap_or("");
        if prev_obj == id_obj || status != "terminated" {
            return json!({"action": "return_false"});
        }
        let epoch = header
            .get("checkpoint_writer_epoch")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return json!({"action": "retire_exact", "epoch": epoch});
    }
    if header.get("task_id").and_then(Value::as_str) == Some(swarm_run_id) {
        return json!({"action": "return_true"});
    }
    json!({"action": "retire_legacy"})
}

/// Project `stop_swarm_agent` outcome.
pub fn plan_stop_swarm_agent(has_session: bool, status: &str, kill_ok: bool) -> Value {
    if !has_session || status.is_empty() {
        return json!({"outcome": "not_found", "status": ""});
    }
    if !matches!(status, "running" | "retrying") || !kill_ok {
        return json!({"outcome": "not_running", "status": status});
    }
    json!({"outcome": "stopped", "status": status})
}

// ═══════════════════════════════════════════════════════════
//  Rehydration pure helpers (`integration/_rehydrate.py`)
// ═══════════════════════════════════════════════════════════

/// Extract the task id whose worker claim owns a retained session's births.
pub fn extract_session_owner_task(sess: &Value) -> String {
    let parent_cfg = sess.get("config").and_then(|c| c.get("parent_cfg"));
    if let Some(rec) = non_empty_str(parent_cfg.and_then(|p| p.get("_swarmParentTaskId"))) {
        return rec.to_owned();
    }
    if let Some(tid) = non_empty_str(sess.get("task_id")) {
        return tid.to_owned();
    }
    non_empty_str(sess.get("swarm_key"))
        .unwrap_or("")
        .to_owned()
}

/// Check whether a terminated session has all specs in terminal status.
pub fn check_terminated_recovery_allowed(sess: &Value) -> bool {
    if sess.get("status").and_then(Value::as_str) != Some("terminated") {
        return true;
    }
    let mut by_id: HashMap<&str, &str> = HashMap::new();
    if let Some(agents) = sess.get("agents").and_then(Value::as_array) {
        for a in agents {
            if let Some(aid) = a.get("agent_id").and_then(Value::as_str) {
                let st = a.get("status").and_then(Value::as_str).unwrap_or("");
                by_id.insert(aid, st);
            }
        }
    }
    if let Some(specs) = sess.get("specs").and_then(Value::as_array) {
        for s in specs {
            let sid = s.get("id").and_then(Value::as_str).unwrap_or("");
            let st = by_id.get(sid).copied().unwrap_or("");
            if !matches!(st, "completed" | "failed" | "cancelled") {
                return false;
            }
        }
    }
    true
}

/// Build the legacy `_assemble_tool_list` cfg dict from persisted session config.
pub fn build_rebuild_tool_cfg(config: &Value) -> Value {
    let search_mode = non_empty_str(config.get("search_mode"))
        .or_else(|| non_empty_str(config.get("searchMode")))
        .unwrap_or("multi");
    let b = |k: &str, def: bool| config.get(k).and_then(Value::as_bool).unwrap_or(def);
    let mut cfg = json!({
        "searchMode": search_mode,
        "fetchEnabled": b("fetchEnabled", true),
        "codeExecEnabled": b("codeExecEnabled", false),
        "browserEnabled": b("browserEnabled", false),
        "desktopEnabled": b("desktopEnabled", false),
        "imageGenEnabled": b("imageGenEnabled", false),
        "memoryEnabled": b("memoryEnabled", true),
    });
    if let Some(plugins) = config.get("plugins") {
        cfg["plugins"] = plugins.clone();
    }
    json!({
        "cfg": cfg,
        "project_path": config.get("project_path").and_then(Value::as_str).unwrap_or(""),
        "search_mode": search_mode,
        "search_enabled": matches!(search_mode, "single" | "multi"),
        "fetch_enabled": b("fetchEnabled", true),
        "code_exec_enabled": b("codeExecEnabled", false),
        "browser_enabled": b("browserEnabled", false),
        "desktop_enabled": b("desktopEnabled", false),
        "image_gen_enabled": b("imageGenEnabled", false),
        "scheduler_enabled": b("schedulerEnabled", false),
    })
}

/// Validate original tool-authority receipt names and apply pure tool renames.
pub fn validate_continue_tool_receipt(
    names: Option<&Value>,
    renamed: &Map<String, Value>,
) -> Result<Vec<String>, String> {
    let Some(arr) = names.and_then(Value::as_array) else {
        return Err("Swarm restart has no original tool-authority receipt".to_owned());
    };
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = HashSet::with_capacity(arr.len());
    for item in arr {
        let Some(name) = item.as_str().filter(|s| !s.is_empty()) else {
            return Err("Swarm restart has no original tool-authority receipt".to_owned());
        };
        let mapped = renamed.get(name).and_then(Value::as_str).unwrap_or(name);
        if seen.insert(mapped.to_owned()) {
            out.push(mapped.to_owned());
        }
    }
    Ok(out)
}

/// Build the non-SQL rollback config recording an exact failed Continue activation attempt.
pub fn build_rollback_config(sess_config: &Value, attempt_id: &str, task_id: &str) -> Value {
    let mut cfg = sess_config.clone();
    if let Some(parent_cfg) = cfg.get_mut("parent_cfg").and_then(Value::as_object_mut) {
        parent_cfg.insert("_swarmParentAttemptId".to_owned(), json!(attempt_id));
        parent_cfg.insert("_swarmParentTaskId".to_owned(), json!(task_id));
        parent_cfg.insert(
            "_swarmRecoveryFailedAttempt".to_owned(),
            json!({"attemptId": attempt_id, "taskId": task_id}),
        );
    }
    cfg
}

/// Build startup execution parent and legacy requirement_source fallback.
#[allow(clippy::too_many_arguments)]
pub fn build_startup_execution_parent(
    task_id: &str,
    conv_id: &str,
    owner_user_id: i64,
    principal_tenant: &Value,
    principal_payload: &Value,
    parent_cfg: &Map<String, Value>,
    execution_context: &Map<String, Value>,
    worker_claim_task_id: Option<&str>,
    has_config_req_source: bool,
    config_req_source: Option<&Value>,
) -> Value {
    let mut parent = Map::new();
    parent.insert(
        "id".to_owned(),
        json!(worker_claim_task_id.unwrap_or(task_id)),
    );
    parent.insert("convId".to_owned(), json!(conv_id));
    parent.insert("_userId".to_owned(), json!(owner_user_id));
    parent.insert("_tenant_id".to_owned(), principal_tenant.clone());
    parent.insert("_principalContext".to_owned(), principal_payload.clone());
    parent.insert("config".to_owned(), Value::Object(parent_cfg.clone()));
    for (k, v) in execution_context {
        parent.insert(k.clone(), v.clone());
    }
    let req_source = if has_config_req_source {
        config_req_source.cloned().unwrap_or(Value::Null)
    } else if let Some(turn) = non_empty_str(parent_cfg.get("_swarmParentTurnId")) {
        let tenant_str = principal_tenant.as_str().unwrap_or("");
        let task_str = non_empty_str(parent_cfg.get("_swarmParentTaskId")).unwrap_or(task_id);
        json!({
            "owner": owner_user_id,
            "tenant": tenant_str,
            "conversation": conv_id,
            "turn": turn,
            "attempt": parent_cfg.get("_swarmParentAttemptId").cloned().unwrap_or(Value::Null),
            "task": task_str,
        })
    } else {
        Value::Null
    };
    json!({"parent": Value::Object(parent), "requirement_source": req_source})
}

/// Check whether a re-read SQL session row is still identical to expected snapshot/rebind state.
pub fn check_sql_session_current(
    current: &Value,
    row: &Value,
    is_continue: bool,
    durable_config: &Value,
    expected_epoch: i64,
) -> bool {
    if current.is_null() {
        return false;
    }
    if !is_continue {
        return current == row;
    }
    let cur_cfg = current.get("config").unwrap_or(&Value::Null);
    let cur_epoch = current
        .get("checkpoint_writer_epoch")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    cur_cfg == durable_config && cur_epoch == expected_epoch
}

// ═══════════════════════════════════════════════════════════
//  Persistence payload & validation helpers (`persistence.py`)
// ═══════════════════════════════════════════════════════════

/// Build `run_identity` dict for a durable session row.
pub fn build_run_identity(
    swarm_key: &str,
    row: &Value,
    owner_id: i64,
    normalized_project_path: &str,
) -> Value {
    let parent = row.get("config").and_then(|c| c.get("parent_cfg"));
    let tenant = parent
        .and_then(|p| p.get("_tenant_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let conv_id = row.get("conv_id").and_then(Value::as_str).unwrap_or("");
    json!({
        "swarm_key": swarm_key,
        "run_id": row.get("task_id").cloned().unwrap_or(json!("")),
        "owner_id": owner_id,
        "conversation_id": conv_id,
        "tenant_id": tenant,
        "project_path": normalized_project_path,
    })
}

/// Build the `swarm.session.save` payload for `admit_handoff`.
#[allow(clippy::too_many_arguments)]
pub fn build_admit_handoff_payload(
    identity: &Map<String, Value>,
    caller_task_id: &str,
    turn_id: &Value,
    attempt_id: &Value,
    stage: &str,
    continue_binding: bool,
    checkpoint_writer_epoch: i64,
) -> Value {
    let mut payload = identity.clone();
    payload.insert("save_mode".to_owned(), json!("admit"));
    payload.insert("caller_task_id".to_owned(), json!(caller_task_id));
    payload.insert("turn_id".to_owned(), turn_id.clone());
    payload.insert("attempt_id".to_owned(), attempt_id.clone());
    payload.insert("stage".to_owned(), json!(stage));
    if continue_binding {
        payload.insert("continue_binding".to_owned(), json!(true));
    }
    if checkpoint_writer_epoch != 0 {
        payload.insert(
            "checkpoint_writer_epoch".to_owned(),
            json!(checkpoint_writer_epoch),
        );
    }
    Value::Object(payload)
}

/// Build the `swarm.session.save` payload for `rebind_continue`.
#[allow(clippy::too_many_arguments)]
pub fn build_rebind_continue_payload(
    identity: &Map<String, Value>,
    save_mode: &str,
    expected_updated_at: &Value,
    config: &Value,
    caller_task_id: &str,
    turn_id: &Value,
    attempt_id: &Value,
    activation_failed: bool,
    unbound_only: bool,
) -> Value {
    let mut payload = identity.clone();
    payload.insert("save_mode".to_owned(), json!(save_mode));
    payload.insert(
        "expected_updated_at".to_owned(),
        expected_updated_at.clone(),
    );
    payload.insert("config".to_owned(), config.clone());
    payload.insert("caller_task_id".to_owned(), json!(caller_task_id));
    payload.insert("turn_id".to_owned(), turn_id.clone());
    payload.insert("attempt_id".to_owned(), attempt_id.clone());
    if activation_failed {
        payload.insert("activation_failed".to_owned(), json!(true));
        payload.insert("unbound_only".to_owned(), json!(unbound_only));
    }
    Value::Object(payload)
}

/// Validate the response from `swarm.session.save` in `continue_rebind` mode.
pub fn validate_rebind_continue_response(
    result: &Value,
    activation_failed: bool,
) -> Result<Option<i64>, String> {
    if activation_failed && result == &json!({"failed_activation_recorded": true}) {
        return Ok(None);
    }
    let epoch = result
        .as_object()
        .and_then(|m| m.get("checkpoint_writer_epoch"))
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    let rebound = result
        .as_object()
        .and_then(|m| m.get("rebound"))
        .and_then(Value::as_bool)
        == Some(true);
    if activation_failed || !rebound {
        return Err("Swarm Continue rebind not acknowledged".to_owned());
    }
    match epoch {
        Some(ep) if ep > 0 => Ok(Some(ep)),
        _ => Err("Swarm Continue rebind not acknowledged".to_owned()),
    }
}

/// Validate `swarm.agent.state.get` response row and extract `{...row, agents: [...]}`.
pub fn validate_agent_state_row(row: &Value, agent_id: &str) -> Result<Option<Value>, String> {
    let Some(obj) = row.as_object() else {
        return Ok(None);
    };
    let mut out = obj.clone();
    let agent = out.remove("agent").filter(|v| !v.is_null());
    if let Some(ref ag) = agent {
        let valid = ag
            .as_object()
            .and_then(|m| m.get("agent_id"))
            .and_then(Value::as_str)
            == Some(agent_id);
        if !valid {
            return Err("Invalid swarm agent state".to_owned());
        }
        out.insert("agents".to_owned(), Value::Array(vec![ag.clone()]));
    } else {
        out.insert("agents".to_owned(), Value::Array(Vec::new()));
    }
    Ok(Some(Value::Object(out)))
}

/// Classify retirement ack or refusal for `observation['outcome']`.
pub fn classify_retirement_outcome(
    is_error: bool,
    is_storage_error: bool,
    retryable: bool,
    code: &str,
    ack: &Value,
) -> Option<String> {
    if is_error {
        if is_storage_error
            && !retryable
            && matches!(code, "database_conflict" | "database_not_found")
        {
            return Some("refused".to_owned());
        }
        return None;
    }
    if let Some(deleted) = ack
        .as_object()
        .and_then(|m| m.get("deleted"))
        .and_then(Value::as_bool)
    {
        return Some(if deleted { "committed" } else { "noop" }.to_owned());
    }
    None
}

/// Evaluate `dispose_run` lifecycle receipt against expected identity and disposition.
pub fn check_dispose_run_receipt(receipt: &Value, identity: &Value, disposition: &str) -> Value {
    let disp = receipt
        .as_object()
        .and_then(|m| m.get("disposition"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let Some(disp_str) = disp else {
        return json!({"ok": false, "identity_matches": false});
    };
    let identity_matches = receipt.get("identity") == Some(identity);
    let ok = disposition == "ordinary_retirement" || disp_str == disposition;
    json!({"ok": ok, "identity_matches": identity_matches})
}

// ═══════════════════════════════════════════════════════════
//  Snapshot turn-page scanning & batch stamping (`snapshot.py`)
// ═══════════════════════════════════════════════════════════

/// Scan one page of turns for rounds matching `wanted` agent IDs in a single Rust call.
pub fn scan_snapshot_turn_page(
    turns: &[Value],
    snapshot: &Value,
    wanted: &HashSet<String>,
    fallback_obs_map: &Map<String, Value>,
    scanned: usize,
    max_rows: usize,
) -> Value {
    let take_n = max_rows.saturating_sub(scanned);
    let slice = &turns[..turns.len().min(take_n)];
    let mut matched_indices: Vec<usize> = Vec::new();
    let mut matched_ids: HashSet<String> = HashSet::new();
    for (idx, turn) in slice.iter().enumerate() {
        let rounds = turn
            .get("projection")
            .and_then(|p| p.get("toolRounds"))
            .and_then(Value::as_array);
        let Some(rounds) = rounds else {
            continue;
        };
        let mut turn_hit = false;
        for (r_idx, round_entry) in rounds.iter().enumerate() {
            let fb_key = format!("{idx}:{r_idx}");
            let fb = fallback_obs_map.get(&fb_key);
            for id in matching_snapshot_ids(round_entry, snapshot, fb) {
                if wanted.contains(&id) {
                    matched_ids.insert(id);
                    turn_hit = true;
                }
            }
        }
        if turn_hit {
            matched_indices.push(idx);
        }
    }
    let mut sorted_ids: Vec<String> = matched_ids.into_iter().collect();
    sorted_ids.sort();
    json!({
        "scanned_delta": slice.len(),
        "matched_indices": matched_indices,
        "matched_ids": sorted_ids,
    })
}

/// Stamp all matching `spawn_agents` rounds in a single turn projection in one Rust call.
pub fn stamp_turn_projection(
    projection: &Value,
    snapshot: &Value,
    wanted: &HashSet<String>,
    fallback_obs_map: &Map<String, Value>,
) -> Value {
    let Some(obj) = projection.as_object() else {
        return json!({"matched": false, "changed": false, "projection": projection});
    };
    let mut candidate = obj.clone();
    let Some(rounds) = candidate
        .get_mut("toolRounds")
        .and_then(Value::as_array_mut)
    else {
        return json!({"matched": false, "changed": false, "projection": projection});
    };
    let mut matched = false;
    let mut changed = false;
    for (r_idx, round_entry) in rounds.iter_mut().enumerate() {
        let fb_key = r_idx.to_string();
        let fb = fallback_obs_map.get(&fb_key);
        let hids: HashSet<String> = matching_snapshot_ids(round_entry, snapshot, fb)
            .into_iter()
            .filter(|id| wanted.contains(id))
            .collect();
        if hids.is_empty() {
            continue;
        }
        matched = true;
        let filtered = filter_snapshot(snapshot, &hids);
        let (stamped, did_change) = stamp_round(round_entry, &filtered, fb);
        if did_change {
            *round_entry = stamped;
            changed = true;
        }
    }
    json!({
        "matched": matched,
        "changed": changed,
        "projection": Value::Object(candidate),
    })
}

// ═══════════════════════════════════════════════════════════
//  Messages, Receipts, Retained, Recovery & Delivery helpers
// ═══════════════════════════════════════════════════════════

/// Diff previous and current mailbox message arrays and return changed items with 1-based `messageSequence`.
pub fn diff_mailbox_messages(previous: &[Value], current: &[Value]) -> Vec<Value> {
    let mut old_by_id: HashMap<&str, &Value> = HashMap::with_capacity(previous.len());
    for item in previous {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            old_by_id.insert(id, item);
        }
    }
    let mut out = Vec::new();
    for (idx, item) in current.iter().enumerate() {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        if old_by_id.get(id).copied() != Some(item) {
            if let Some(obj) = item.as_object() {
                let mut row = obj.clone();
                row.insert("messageSequence".to_owned(), json!(idx + 1));
                out.push(Value::Object(row));
            }
        }
    }
    out
}

/// Partition mailbox messages into submitted candidates, already-present IDs, and fresh unsent items.
pub fn plan_inject_messages(
    mailbox_messages: &[Value],
    existing_messages: &[Value],
    mailbox_key: &str,
) -> Value {
    let mut present: HashSet<String> = HashSet::new();
    for msg in existing_messages {
        if msg.get("_swarmMessageMailbox").and_then(Value::as_str) == Some(mailbox_key) {
            if let Some(ids) = msg.get("_swarmMessageIds").and_then(Value::as_array) {
                for id in ids.iter().filter_map(Value::as_str) {
                    present.insert(id.to_owned());
                }
            }
        }
    }
    let mut candidates = Vec::new();
    let mut fresh = Vec::new();
    for item in mailbox_messages {
        if item.get("state").and_then(Value::as_str) == Some("submitted") {
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            if !present.contains(id) {
                fresh.push(item.clone());
            }
            candidates.push(item.clone());
        }
    }
    let present_ids: Vec<String> = present.into_iter().collect();
    json!({
        "candidates": candidates,
        "present_ids": present_ids,
        "fresh": fresh,
    })
}

/// Format a bounded failure signature for snapshot read failure telemetry.
pub fn format_failure_signature(
    exc_type: &str,
    code: Option<&str>,
    filename: Option<&str>,
    func_name: Option<&str>,
) -> String {
    let mut sig = exc_type.to_owned();
    if let Some(c) = code {
        if let Ok(re) = Regex::new(r"^[a-z][a-z0-9_]{0,63}$") {
            if re.is_match(c) {
                sig.push(':');
                sig.push_str(c);
            }
        }
    }
    if let (Some(f), Some(fn_name)) = (filename, func_name) {
        sig.push('@');
        sig.push_str(f);
        sig.push(':');
        sig.push_str(fn_name);
    }
    sig.chars().take(200).collect()
}

/// Build standardized error JSON for `execute_manage_agents`.
pub fn build_retained_manage_error(is_storage: bool, message: &str, retryable: bool) -> String {
    let obj = if is_storage {
        json!({
            "status": "error",
            "code": "retained_agent_storage_unavailable",
            "retryable": retryable,
            "next_action": "Retry after durable storage is available.",
            "message": "The agent record could not be committed.",
        })
    } else {
        json!({
            "status": "error",
            "code": "retained_agent_error",
            "retryable": false,
            "next_action": "Correct the action or inspect the agent.",
            "message": message,
        })
    };
    serde_json::to_string(&obj).unwrap_or_else(|_| "{\"status\":\"error\"}".to_owned())
}

/// Build an unknown-submission read outcome dict for `retained_messages.read`.
pub fn build_retained_read_result(
    outcome: &Map<String, Value>,
    agent_id: &str,
    operation: &Value,
) -> Value {
    let mut out = outcome.clone();
    out.insert("retained_agent_id".to_owned(), json!(agent_id));
    out.insert(
        "message_id".to_owned(),
        operation.get("message_id").cloned().unwrap_or(json!("")),
    );
    let req = operation.get("request").unwrap_or(&Value::Null);
    for field in ["content", "kind", "intent"] {
        out.insert(
            field.to_owned(),
            req.get(field).cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(out)
}

/// Project one continuation turn header for `restart_recovery._continuation_header`.
pub fn project_continuation_header(row: &Value, external_blocker: Value) -> Value {
    let mut out = Map::new();
    if let Some(obj) = row.as_object() {
        for key in [
            "turnId",
            "laneId",
            "ordinal",
            "status",
            "actor",
            "kind",
            "parentTurnId",
            "currentAttemptId",
            "settlement",
        ] {
            if let Some(v) = obj.get(key) {
                out.insert(key.to_owned(), v.clone());
            }
        }
    }
    let mut proj = Map::new();
    if let Some(p) = row.get("projection").and_then(Value::as_object) {
        for key in [
            "origin",
            "_initiator",
            "_swarmAutoContinueCommandId",
            "_swarmFailureRecovery",
            "error",
        ] {
            if let Some(v) = p.get(key) {
                proj.insert(key.to_owned(), v.clone());
            }
        }
    }
    out.insert("projection".to_owned(), Value::Object(proj));
    out.insert("_externalBlocker".to_owned(), external_blocker);
    Value::Object(out)
}

/// Format `surviving_command_error` message.
pub fn format_surviving_command_error(
    is_os_error: bool,
    exc_type: &str,
    tool_call_id: &str,
    pgid: &Value,
    command_repr: &str,
) -> String {
    if is_os_error {
        return format!(
            "restart_command_still_running: command process records are unreadable ({exc_type}); confirm no command from the interrupted tool round is still running, then retry"
        );
    }
    let pgid_s = match pgid {
        Value::Null => "None".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    format!(
        "restart_command_still_running: the command of interrupted call {tool_call_id} may still be running (process group {pgid_s}: {command_repr}); stop it, then retry"
    )
}

/// Inspect filtered autocontinue updates and summarize completion/failure status evidence.
pub fn summarize_autocontinue_updates(updates: &[Value], expected_run_id: Option<&str>) -> Value {
    let mut statuses: Vec<String> = Vec::new();
    for item in updates {
        if let Some(run_id) = expected_run_id {
            if item.get("swarm_run_id").and_then(Value::as_str) != Some(run_id) {
                continue;
            }
        }
        statuses.push(
            item.get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        );
    }
    let has_failed = statuses.iter().any(|s| s == "failed");
    let has_completed = statuses.iter().any(|s| s == "completed");
    json!({
        "statuses": statuses,
        "has_failed": has_failed,
        "has_completed": has_completed,
        "has_evidence": has_failed || has_completed,
    })
}

/// Determine which newly returned tool result payloads still need to be staged into `_swarm_inject_pending`.
pub fn plan_stage_tool_results(
    pending: &[Value],
    payloads: &[Value],
    expected_run_id: &str,
    expected_epoch: i64,
) -> Vec<Value> {
    let matching = filter_delivery_hints(pending, Some(expected_run_id), expected_epoch);
    let mut known: HashSet<String> = matching
        .iter()
        .filter_map(|item| {
            item.get("agent_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect();
    let mut to_stage = Vec::new();
    for row in payloads {
        let Some(aid) = row.get("agent_id").and_then(Value::as_str) else {
            continue;
        };
        if known.insert(aid.to_owned()) {
            to_stage.push(row.clone());
        }
    }
    to_stage
}

/// Validate one persisted session row for `integration/_recovery.py:recover_agent_result`.
#[allow(clippy::too_many_arguments)]
pub fn validate_recover_session_row(
    row: &Value,
    row_owner: Option<i64>,
    owner: i64,
    conv_id: &str,
    task_id: &str,
    row_tenant_scope: &str,
    task_tenant_scope: &str,
    swarm_run_id: &str,
    agent_id: &str,
) -> Value {
    let Some(obj) = row.as_object() else {
        return json!({"action": "return_none"});
    };
    let Some(cfg) = obj.get("config").and_then(Value::as_object) else {
        return json!({"action": "return_none"});
    };
    if row_owner != Some(owner) {
        return json!({"action": "return_none"});
    }
    let row_conv = obj.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let row_task = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
    if (!conv_id.is_empty() && row_conv != conv_id) || (conv_id.is_empty() && row_task != task_id) {
        return json!({"action": "return_none"});
    }
    let parent_cfg = cfg.get("parent_cfg");
    if parent_cfg.is_some() && !parent_cfg.unwrap().is_object() && !parent_cfg.unwrap().is_null() {
        return json!({"action": "return_none"});
    }
    if row_tenant_scope != task_tenant_scope {
        return json!({"action": "return_none"});
    }
    if !swarm_run_id.is_empty() && row_task != swarm_run_id {
        if swarm_run_id != task_id {
            return json!({"action": "return_none"});
        }
        return json!({
            "action": "continue",
            "checkpoint": Value::Null,
            "source_task_id": task_id,
            "needs_log": true,
        });
    }
    let matches: Vec<&Value> = obj
        .get("agents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|a| a.get("agent_id").and_then(Value::as_str) == Some(agent_id))
                .collect()
        })
        .unwrap_or_default();
    if matches.len() > 1 {
        return json!({"action": "return_none"});
    }
    let checkpoint = matches.first().copied().cloned();
    let source_task_id = if checkpoint.is_some() && !row_task.is_empty() {
        row_task
    } else {
        task_id
    };
    if checkpoint.is_none() && !swarm_run_id.is_empty() && swarm_run_id != task_id {
        return json!({"action": "return_none"});
    }
    let needs_log = checkpoint
        .as_ref()
        .and_then(|c| c.get("result"))
        .and_then(|r| r.get("final_answer"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty();
    json!({
        "action": "continue",
        "checkpoint": checkpoint.unwrap_or(Value::Null),
        "source_task_id": source_task_id,
        "needs_log": needs_log,
    })
}

/// Check exact SQL lifecycle scope equality (`integration/_sql_lifecycle.py:matches_scope`).
pub fn check_sql_scope_match(
    identity: &Value,
    owner: i64,
    tenant: &str,
    conv_id: &str,
    norm_project: &str,
) -> bool {
    let Some(obj) = identity.as_object() else {
        return false;
    };
    obj.get("owner_id").and_then(Value::as_i64) == Some(owner)
        && obj.get("tenant_id").and_then(Value::as_str) == Some(tenant)
        && obj.get("conversation_id").and_then(Value::as_str) == Some(conv_id)
        && obj.get("project_path").and_then(Value::as_str) == Some(norm_project)
}

/// Normalize empty-output-dir sweep entry limit cleanly within `[1, hard_limit]`.
pub fn normalize_prune_entry_limit(
    raw: Option<&Value>,
    default_limit: i64,
    hard_limit: i64,
) -> i64 {
    let parsed = match raw {
        None | Some(Value::Null) => Some(default_limit),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        _ => None,
    };
    parsed.unwrap_or(default_limit).clamp(1, hard_limit.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_retired_aliases_and_timeout() {
        let mut aliases = Map::new();
        aliases.insert("a1".to_owned(), json!("k_dead"));
        aliases.insert("a2".to_owned(), json!("k_dead"));
        aliases.insert("a3".to_owned(), json!("k_live"));
        aliases.insert("a4".to_owned(), json!("k_dead"));
        let active: HashSet<String> = ["k_live".to_owned()].into_iter().collect();
        assert_eq!(retired_aliases_to_prune(&aliases, &active, 2), vec!["a1"]);
        assert_eq!(normalize_timeout(Some(&json!(-5)), 2.0), 0.0);
        assert_eq!(normalize_timeout(Some(&json!("bad")), 2.0), 2.0);
    }

    #[test]
    fn test_plan_retire_previous_run_and_stop_agent() {
        let id = json!({"swarm_key": "k", "run_id": "r2", "owner_id": 1});
        let prev = json!({"swarm_key": "k", "run_id": "r1", "owner_id": 1});
        let res = plan_retire_previous_run(
            "r2",
            &json!({"status": "terminated", "checkpoint_writer_epoch": 3}),
            Some(&id),
            Some(&prev),
        );
        assert_eq!(res["action"], "retire_exact");
        assert_eq!(res["epoch"], 3);

        let st = plan_stop_swarm_agent(true, "running", true);
        assert_eq!(st["outcome"], "stopped");
        let st2 = plan_stop_swarm_agent(true, "completed", false);
        assert_eq!(st2["outcome"], "not_running");
    }

    #[test]
    fn test_rehydrate_helpers() {
        assert_eq!(
            extract_session_owner_task(&json!({
                "task_id": "t1",
                "config": {"parent_cfg": {"_swarmParentTaskId": "p1"}}
            })),
            "p1"
        );
        assert!(!check_terminated_recovery_allowed(&json!({
            "status": "terminated",
            "specs": [{"id": "a1"}],
            "agents": [{"agent_id": "a1", "status": "running"}]
        })));
        let mut renamed = Map::new();
        renamed.insert("old_tool".to_owned(), json!("new_tool"));
        let out =
            validate_continue_tool_receipt(Some(&json!(["old_tool", "read_files"])), &renamed)
                .unwrap();
        assert_eq!(out, vec!["new_tool", "read_files"]);
    }

    #[test]
    fn test_persistence_validators() {
        assert_eq!(
            validate_rebind_continue_response(
                &json!({"rebound": true, "checkpoint_writer_epoch": 2}),
                false
            )
            .unwrap(),
            Some(2)
        );
        assert!(validate_rebind_continue_response(
            &json!({"rebound": true, "checkpoint_writer_epoch": 0}),
            false
        )
        .is_err());
        assert_eq!(
            validate_rebind_continue_response(&json!({"failed_activation_recorded": true}), true)
                .unwrap(),
            None
        );
        let row = validate_agent_state_row(
            &json!({"task_id": "t1", "agent": {"agent_id": "a1", "status": "completed"}}),
            "a1",
        )
        .unwrap()
        .unwrap();
        assert_eq!(row["agents"].as_array().unwrap().len(), 1);
        assert_eq!(
            classify_retirement_outcome(false, false, false, "", &json!({"deleted": true})),
            Some("committed".to_owned())
        );
        assert_eq!(
            classify_retirement_outcome(true, true, false, "database_conflict", &Value::Null),
            Some("refused".to_owned())
        );
    }

    #[test]
    fn test_snapshot_scan_and_stamp() {
        let snap = json!({
            "swarm_run_id": "r1",
            "version": 2,
            "agents": [{"id": "a1", "status": "done"}]
        });
        let round = json!({
            "toolName": "spawn_agents",
            "toolContent": "{\"swarm_run_id\":\"r1\",\"agents\":[{\"id\":\"a1\"}]}"
        });
        let turns = vec![json!({"projection": {"toolRounds": [round.clone()]}})];
        let wanted: HashSet<String> = ["a1".to_owned()].into_iter().collect();
        let scanned = scan_snapshot_turn_page(&turns, &snap, &wanted, &Map::new(), 0, 100);
        assert_eq!(scanned["matched_indices"], json!([0]));
        assert_eq!(scanned["matched_ids"], json!(["a1"]));

        let stamped =
            stamp_turn_projection(&json!({"toolRounds": [round]}), &snap, &wanted, &Map::new());
        assert_eq!(stamped["matched"], true);
        assert_eq!(stamped["changed"], true);
        assert_eq!(
            stamped["projection"]["toolRounds"][0]["_swarmSnapshot"]["version"],
            1
        );
    }

    #[test]
    fn test_messages_and_recovery_helpers() {
        let diff = diff_mailbox_messages(
            &[json!({"id": "m1", "state": "submitted"})],
            &[
                json!({"id": "m1", "state": "injected"}),
                json!({"id": "m2", "state": "submitted"}),
            ],
        );
        assert_eq!(diff.len(), 2);
        assert_eq!(diff[0]["messageSequence"], 1);
        assert_eq!(diff[1]["messageSequence"], 2);

        let plan = plan_inject_messages(
            &[
                json!({"id": "m1", "state": "submitted"}),
                json!({"id": "m2", "state": "submitted"}),
            ],
            &[json!({"_swarmMessageMailbox": "kb", "_swarmMessageIds": ["m1"]})],
            "kb",
        );
        assert_eq!(plan["fresh"].as_array().unwrap().len(), 1);
        assert_eq!(plan["fresh"][0]["id"], "m2");

        let sig = format_failure_signature(
            "StorageError",
            Some("database_busy"),
            Some("db.py"),
            Some("get"),
        );
        assert_eq!(sig, "StorageError:database_busy@db.py:get");

        let summary = summarize_autocontinue_updates(
            &[
                json!({"swarm_run_id": "r1", "status": "completed"}),
                json!({"swarm_run_id": "r2", "status": "failed"}),
            ],
            Some("r1"),
        );
        assert_eq!(summary["has_completed"], true);
        assert_eq!(summary["has_failed"], false);
    }
}
