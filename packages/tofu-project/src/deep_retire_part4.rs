//! Pure-Rust domain logic for Wave 4B-3C-4 deep Python retirement across
//! `lib/project_dispatch/` and `lib/project_mod/`.

use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::{ProjectError, ProjectResult};

fn is_strict_int(v: &Value) -> bool {
    v.is_i64() || v.is_u64()
}

fn truthy_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

// ============================================================================
// 1. project_dispatch/dependencies.py
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub fn pd_dep_check_evidence(
    row: &Value,
    attempt: &Value,
    turn: &Value,
    owner_ok: bool,
    unsettled_tool: bool,
) -> (String, String) {
    let assoc = match row.get("execution").and_then(Value::as_object) {
        Some(a) => a,
        None => return ("invalid".into(), "result_changed".into()),
    };
    let (att, trn) = match (attempt.as_object(), turn.as_object()) {
        (Some(a), Some(t)) => (a, t),
        _ => return ("unknown".into(), "evidence_unavailable".into()),
    };
    let recipient = row
        .get("request")
        .and_then(|r| r.get("recipientId"))
        .and_then(Value::as_str);
    let assoc_att = assoc.get("attemptId").and_then(Value::as_str);
    let assoc_turn = assoc.get("turnId").and_then(Value::as_str);
    let proj_rev_is_int = trn
        .get("projectionRevision")
        .map(is_strict_int)
        .unwrap_or(false);
    if att.get("attemptId").and_then(Value::as_str) != assoc_att
        || att.get("turnId").and_then(Value::as_str) != assoc_turn
        || att.get("conversationId").and_then(Value::as_str) != recipient
        || !truthy_str(att.get("taskId"))
        || att.get("status").and_then(Value::as_str) != Some("completed")
        || trn.get("turnId").and_then(Value::as_str) != assoc_turn
        || trn.get("conversationId").and_then(Value::as_str) != recipient
        || trn.get("actor").and_then(Value::as_str) != Some("assistant")
        || !proj_rev_is_int
        || !owner_ok
    {
        return ("invalid".into(), "result_changed".into());
    }
    let has_intent = row
        .get("modelAttempts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .any(|item| item.get("phase").and_then(Value::as_str) == Some("dispatch_intent"))
        })
        .unwrap_or(false);
    if has_intent || unsettled_tool {
        return ("unknown".into(), "evidence_unavailable".into());
    }
    ("ready".into(), "ready".into())
}

#[allow(clippy::too_many_arguments)]
pub fn pd_dep_eval_edge(
    row: &Value,
    reference: &Value,
    ev_status: &str,
    ev_reason: &str,
    turn_rev: &Value,
    files: bool,
    delivery: &Value,
    workspace: &Value,
    owner: i64,
    expected_admission: &Value,
    admission_key: &str,
) -> (String, String) {
    let grant = row.get("grant").and_then(Value::as_object);
    if grant
        .and_then(|g| g.get("revoked"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return ("invalid".into(), "revoked".into());
    }
    if grant.and_then(|g| g.get("revision")) != reference.get("grantRevision") {
        return ("invalid".into(), "dependency_changed".into());
    }
    if ev_status != "ready" {
        return (ev_status.to_owned(), ev_reason.to_owned());
    }
    if Some(turn_rev) != reference.get("resultRevision") {
        return ("invalid".into(), "result_changed".into());
    }
    let review = row.get("review").and_then(Value::as_object);
    if let Some(rev) = review {
        if rev.get("resultRevision") != reference.get("resultRevision") {
            return ("invalid".into(), "result_changed".into());
        }
        if rev.get("decision").and_then(Value::as_str) != Some("accept") {
            return ("invalid".into(), "review_rejected".into());
        }
    }
    let mut origin_map: Option<&Map<String, Value>> = None;
    let mut pub_map: Option<&Map<String, Value>> = None;
    let checkpoint = reference.get("checkpointSha");
    if files {
        let (del_obj, ws_obj) = match (delivery.as_object(), workspace.as_object()) {
            (Some(d), Some(w)) => (d, w),
            _ => return ("unknown".into(), "evidence_unavailable".into()),
        };
        let ws_uid_ok = ws_obj
            .get("user_id")
            .and_then(Value::as_i64)
            .map(|u| u == owner)
            .unwrap_or(false);
        if !ws_uid_ok || ws_obj.get("state").and_then(Value::as_str) == Some("discarded") {
            return ("invalid".into(), "dependency_changed".into());
        }
        let origin = ws_obj.get("origin").and_then(Value::as_object);
        if origin.and_then(|o| o.get(admission_key)) != Some(expected_admission) {
            return ("invalid".into(), "dependency_changed".into());
        }
        if ws_obj.get("checkpoint_sha") != checkpoint || del_obj.get("checkpointSha") != checkpoint
        {
            return ("invalid".into(), "checkpoint_changed".into());
        }
        pub_map = row.get("publication").and_then(Value::as_object);
        if let Some(p) = pub_map {
            if p.get("grantRevision") != reference.get("grantRevision")
                || p.get("resultRevision") != reference.get("resultRevision")
                || p.get("checkpointSha") != checkpoint
            {
                return ("invalid".into(), "checkpoint_changed".into());
            }
        }
        origin_map = origin;
    }
    if review.is_none() {
        return ("waiting_review".into(), "review_required".into());
    }
    if files {
        let receipt = origin_map
            .and_then(|o| o.get("delivery"))
            .and_then(Value::as_object);
        let del_status = delivery.get("status").and_then(Value::as_str);
        if pub_map.is_none()
            || del_status != Some("delivered")
            || receipt.and_then(|r| r.get("checkpointSha")) != checkpoint
        {
            return ("waiting_delivery".into(), "delivery_required".into());
        }
    }
    ("ready".into(), "ready".into())
}

// ============================================================================
// 2. project_dispatch/delegation.py
// ============================================================================

pub fn pd_del_extract_prior_policy(prior: &Value) -> Value {
    let request = prior.get("request").unwrap_or(&Value::Null);
    let policy = request
        .get("delegation")
        .and_then(|d| d.get("policy"))
        .unwrap_or(&Value::Null);
    let controls = policy.get("continuation").and_then(Value::as_object);
    let profile = request.get("profile").unwrap_or(&Value::Null);
    let fallback_model = request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let tools = controls
        .and_then(|c| c.get("workerTools"))
        .or_else(|| profile.get("tools"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mcp_servers = controls
        .and_then(|c| c.get("workerMcpServers"))
        .or_else(|| profile.get("mcpServers"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let coordinator_tools = controls
        .and_then(|c| c.get("tools"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let coordinator_model = controls
        .and_then(|c| c.get("model"))
        .and_then(Value::as_str)
        .unwrap_or(&fallback_model)
        .to_owned();
    let config = policy.get("config").cloned().unwrap_or_else(|| json!({}));
    json!({
        "tools": tools,
        "config": config,
        "coordinator_tools": coordinator_tools,
        "coordinator_model": coordinator_model,
        "mcp_servers": mcp_servers,
        "fallback_model": fallback_model,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn pd_del_check_worker_control(
    row: &Value,
    source: &Value,
    origin: &Value,
    owner: i64,
    tenant_id: &Value,
    session: bool,
    is_continuation: bool,
) -> ProjectResult<bool> {
    let request = row.get("request").unwrap_or(&Value::Null);
    let grant = row.get("grant").unwrap_or(&Value::Null);
    if request.get("coordinatorId") != source.get("conversationId")
        || request
            .get("profile")
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            != Some("project")
        || grant.get("owner").and_then(Value::as_i64) != Some(owner)
        || grant.get("tenant") != Some(tenant_id)
    {
        return Err(ProjectError::permission(
            "Worker belongs to another Coordinator or owner",
        ));
    }
    let delegation = request.get("delegation").and_then(Value::as_object);
    let has_owner_delegation = source
        .as_object()
        .map(|s| s.contains_key("ownerDelegation"))
        .unwrap_or(false);
    let needs_steer_check = !session
        && is_continuation
        && (delegation.and_then(|d| d.get("attemptId")) != origin.get("attemptId")
            || delegation.and_then(|d| d.get("taskId")) != origin.get("taskId")
            || request.get("authorizationSource") != Some(source))
        && !has_owner_delegation;
    Ok(needs_steer_check)
}

#[allow(clippy::too_many_arguments)]
pub fn pd_del_build_policy(
    config: &Value,
    shared_id: Option<&str>,
    tools: &[String],
    coordinator_tools: &[String],
    coordinator_model: &str,
    model: Option<&str>,
    mcp_servers: &[String],
    max_stalled_turns: i64,
) -> Value {
    let mut result = Map::new();
    result.insert("config".into(), config.clone());
    if let Some(sid) = shared_id {
        result.insert("requestBudgetId".into(), Value::String(sid.to_owned()));
    }
    let coord_set: HashSet<&str> = coordinator_tools.iter().map(String::as_str).collect();
    if [
        "delegate_project_work",
        "get_project_workers",
        "finish_project_request",
        "report_to_user",
    ]
    .iter()
    .all(|req| coord_set.contains(req))
    {
        let mut cont = Map::new();
        cont.insert("version".into(), json!(1));
        cont.insert("model".into(), json!(coordinator_model));
        let wmodel = model.filter(|s| !s.is_empty()).unwrap_or(coordinator_model);
        cont.insert("workerModel".into(), json!(wmodel));
        cont.insert("workerTools".into(), json!(tools));
        if !mcp_servers.is_empty() {
            cont.insert("workerMcpServers".into(), json!(mcp_servers));
        }
        cont.insert("tools".into(), json!(coordinator_tools));
        cont.insert("maxStalledTurns".into(), json!(max_stalled_turns));
        result.insert("continuation".into(), Value::Object(cont));
    }
    Value::Object(result)
}

#[allow(clippy::too_many_arguments)]
pub fn pd_del_validate_source_attempt(
    scope_conv_id: &str,
    turn_id: &Value,
    attempt_id: &Value,
    task_id: &Value,
    turn: &Value,
    attempt: &Value,
    issued: bool,
) -> ProjectResult<()> {
    let (t, a) = match (turn.as_object(), attempt.as_object()) {
        (Some(t), Some(a)) => (t, a),
        _ => {
            return Err(ProjectError::permission(
                "Delegation source is not the current owned Coordinator attempt",
            ))
        }
    };
    let status = a.get("status").and_then(Value::as_str).unwrap_or("");
    let live = if issued {
        matches!(status, "pending" | "running" | "completed")
    } else {
        matches!(status, "pending" | "running")
    };
    if t.get("actor").and_then(Value::as_str) != Some("assistant")
        || t.get("conversationId").and_then(Value::as_str) != Some(scope_conv_id)
        || t.get("turnId") != Some(turn_id)
        || !live
        || a.get("attemptId") != Some(attempt_id)
        || a.get("taskId") != Some(task_id)
        || a.get("turnId") != t.get("turnId")
        || a.get("conversationId") != t.get("conversationId")
    {
        return Err(ProjectError::permission(
            "Delegation source is not the current owned Coordinator attempt",
        ));
    }
    Ok(())
}

pub fn pd_del_filter_steered_candidates(records: &[Value], steer_block_prefix: &str) -> Vec<Value> {
    let mut states: HashMap<Option<String>, HashSet<Option<String>>> = HashMap::new();
    for rec in records {
        if let Some(obj) = rec.as_object() {
            let bid = obj
                .get("blockId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let ds = obj
                .get("deliveryState")
                .and_then(Value::as_str)
                .map(str::to_owned);
            states.entry(bid).or_default().insert(ds);
        }
    }
    let mut out = Vec::new();
    for rec in records {
        let Some(obj) = rec.as_object() else { continue };
        let Some(steer_id) = obj.get("commandId").and_then(Value::as_str) else {
            continue;
        };
        let expected_bid = format!("{steer_block_prefix}{steer_id}");
        if obj.get("blockId").and_then(Value::as_str) != Some(expected_bid.as_str()) {
            continue;
        }
        let st = states.get(&Some(expected_bid));
        let has_delivered = st
            .map(|s| s.contains(&Some("delivered".to_owned())))
            .unwrap_or(false);
        let has_queued = st
            .map(|s| s.contains(&Some("queued".to_owned())))
            .unwrap_or(false);
        if !has_delivered || has_queued {
            continue;
        }
        let Some(author) = obj.get("author").filter(|a| a.is_object()) else {
            continue;
        };
        out.push(json!({"steer_id": steer_id, "author": author}));
    }
    out
}

pub fn pd_del_review_changed_payload(
    requested: &Value,
    current: &Value,
    checkpoint_sha: Option<&str>,
) -> Value {
    let req_s = match requested {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let cur_s = match current {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let message = format!(
        "Review requires the exact current completed worker result: result_revision {req_s} is stale, the current result_revision is {cur_s}"
    );
    let ckpt_part = match checkpoint_sha.filter(|s| !s.is_empty()) {
        Some(c) => format!(" and checkpoint_sha={c}"),
        None => String::new(),
    };
    let recovery = format!(
        "Nothing was recorded. The completed Worker result advanced to revision {cur_s} \
         (e.g. late background-command output). Re-read it with get_project_assignment \
         if it may have changed, then repeat review_project_work with result_revision={cur_s}{ckpt_part}."
    );
    json!({
        "message": message,
        "details": {
            "requested_result_revision": requested,
            "current_result_revision": current,
            "checkpoint_sha": checkpoint_sha,
        },
        "recovery": recovery,
    })
}

pub fn pd_del_lead_source_payload(
    conv_id: &str,
    turn_id: &str,
    attempt_id: &str,
    project: &str,
    human_turn_id: Option<&str>,
    words: &str,
) -> Value {
    let mut trigger = Map::new();
    trigger.insert("kind".into(), json!("owner_delegation"));
    trigger.insert("turnId".into(), json!(turn_id));
    trigger.insert("text".into(), json!(words));
    if let Some(ht) = human_turn_id {
        trigger.insert("triggerTurnId".into(), json!(ht));
    }
    json!({
        "target": {
            "kind": "project_request",
            "conversationId": conv_id,
            "turnId": turn_id,
            "attemptId": attempt_id,
            "path": project,
        },
        "key": format!("lead-turn:{attempt_id}"),
        "reason": "A lead Turn without an owner message of its own acts on Workers under the owner\u{2019}s delegation to every lead.",
        "trigger": Value::Object(trigger),
    })
}

// ============================================================================
// 3. project_dispatch/service.py
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub fn pd_svc_follow_up_check(
    execution: &Value,
    turn_id: &str,
    attempt_id: &str,
    expected_revision: &Value,
    command_id: &str,
    current_attempt: &Value,
    prev_attempt: &Value,
    turn: &Value,
) -> Value {
    let exec_turn = execution.get("turnId").and_then(Value::as_str);
    let exec_att = execution.get("attemptId").and_then(Value::as_str);
    if exec_turn != Some(turn_id) || exec_att != Some(attempt_id) {
        let cur = current_attempt.as_object();
        if cur.and_then(|c| c.get("commandId")).and_then(Value::as_str) != Some(command_id) {
            let shown_turn = match execution.get("turnId") {
                Some(Value::String(s)) => s.clone(),
                None | Some(Value::Null) => "None".to_owned(),
                Some(other) => other.to_string(),
            };
            return json!({
                "action": "refuse",
                "message": format!(
                    "This Worker session moved on since you read it: its assignment now continues from Turn {shown_turn}. Read get_conversation_status and pin its latest settled Turn."
                ),
            });
        }
        let cur = cur.unwrap();
        let status = cur.get("status").and_then(Value::as_str);
        if status != Some("pending") || truthy_str(cur.get("taskId")) {
            return json!({"action": "replay"});
        }
        return json!({"action": "proceed", "follows": Value::Null});
    }
    let prev = prev_attempt.as_object();
    let prev_status = prev.and_then(|p| p.get("status")).and_then(Value::as_str);
    if prev.is_none() || matches!(prev_status, Some("pending" | "running")) {
        return json!({
            "action": "refuse",
            "message": "The Worker is still running this assignment. follow_up continues a settled session; send_project_message reaches a running Worker at its next step.",
        });
    }
    let trn = turn.as_object();
    if trn.and_then(|t| t.get("projectionRevision")) != Some(expected_revision) {
        return json!({
            "action": "refuse",
            "message": "The Worker result changed since you read it; read get_conversation_status and pin its current projectionRevision.",
        });
    }
    let prev = prev.unwrap();
    let task_id = prev
        .get("taskId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    json!({
        "action": "proceed",
        "follows": {
            "execution": execution,
            "source": {
                "attemptId": attempt_id,
                "turnId": turn_id,
                "taskId": task_id,
                "status": prev.get("status").cloned().unwrap_or(Value::Null),
            },
        },
    })
}

pub fn pd_svc_check_rework(old: &Value, reference: &Value) -> ProjectResult<()> {
    let review = old.get("review").and_then(Value::as_object);
    let exec = old.get("execution").and_then(Value::as_object);
    if old.get("grantRevision") != reference.get("grantRevision")
        || review.is_none()
        || review
            .and_then(|r| r.get("decision"))
            .and_then(Value::as_str)
            != Some("rework")
        || exec.is_none()
        || exec.and_then(|e| e.get("status")).and_then(Value::as_str) != Some("completed")
        || exec.and_then(|e| e.get("resultRevision")) != reference.get("resultRevision")
    {
        return Err(ProjectError::value(
            "Linked rework requires the exact current reviewed result",
        ));
    }
    Ok(())
}

pub fn pd_svc_restart_refusal_message(
    turn_id: &str,
    superseded_by: Option<&str>,
    review_desc: Option<&str>,
) -> String {
    let tail = if let Some(sup) = superseded_by.filter(|s| !s.is_empty()) {
        format!("superseded by Turn {sup}")
    } else if let Some(desc) = review_desc.filter(|s| !s.is_empty()) {
        format!("{desc}, then continue it with control_conversation")
    } else {
        "its settlement offers no continue/checkpoint resume".to_owned()
    };
    format!("Restart-paused Turn {turn_id} does not continue in place: {tail}")
}

pub fn pd_svc_continuation_body(
    assignment_id: &str,
    attempt_id: &str,
    option: &Value,
    projection_revision: &Value,
) -> Value {
    let mut body = Map::new();
    body.insert(
        "commandId".into(),
        json!(format!(
            "project-dispatch-resume:{assignment_id}:{attempt_id}"
        )),
    );
    body.insert(
        "operation".into(),
        option.get("operation").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "expectedProjectionRevision".into(),
        projection_revision.clone(),
    );
    body.insert("config".into(), json!({}));
    if let Some(anchor) = option.get("anchor").filter(|v| !v.is_null()) {
        body.insert("resumeAnchor".into(), anchor.clone());
    }
    Value::Object(body)
}

pub fn pd_svc_check_review_precheck(result: &Value, result_revision: &Value) -> ProjectResult<()> {
    let res = result.as_object();
    if res.is_none()
        || res.and_then(|r| r.get("status")).and_then(Value::as_str) != Some("completed")
        || res.and_then(|r| r.get("resultRevision")) != Some(result_revision)
    {
        return Err(ProjectError::value(
            "Review requires the current completed execution result",
        ));
    }
    Ok(())
}

pub fn pd_svc_plan_history_evidence(
    rows: &[Value],
    previous_identities: &[(String, String)],
    include_previews: bool,
) -> Value {
    let prev_set: HashSet<(&str, &str)> = previous_identities
        .iter()
        .map(|(c, t)| (c.as_str(), t.as_str()))
        .collect();
    let mut by_owner: BTreeMap<i64, Vec<&Value>> = BTreeMap::new();
    for row in rows {
        if row.get("execution").and_then(Value::as_object).is_none() {
            continue;
        }
        if let Some(owner) = row
            .get("grant")
            .and_then(|g| g.get("owner"))
            .and_then(Value::as_i64)
        {
            by_owner.entry(owner).or_default().push(row);
        }
    }
    let mut plans = Vec::new();
    for (owner, mine) in by_owner {
        let mut id_set: BTreeSet<(String, String)> = BTreeSet::new();
        let mut att_set: BTreeSet<String> = BTreeSet::new();
        for row in &mine {
            let rec = row
                .get("request")
                .and_then(|r| r.get("recipientId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let tid = row
                .get("execution")
                .and_then(|e| e.get("turnId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let aid = row
                .get("execution")
                .and_then(|e| e.get("attemptId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            id_set.insert((rec, tid));
            att_set.insert(aid);
        }
        let identities: Vec<Value> = id_set.iter().map(|(c, t)| json!([c, t])).collect();
        let reads: Vec<Value> = id_set
            .iter()
            .map(|(c, t)| {
                let preview = include_previews && !prev_set.contains(&(c.as_str(), t.as_str()));
                json!([c, t, preview])
            })
            .collect();
        let attempts: Vec<String> = att_set.into_iter().collect();
        plans.push(json!({
            "owner": owner,
            "identities": identities,
            "reads": reads,
            "attempts": attempts,
        }));
    }
    Value::Array(plans)
}

// ============================================================================
// 4. project_dispatch/continuation.py
// ============================================================================

pub fn pd_cont_check_observed(
    phases: &[(Value, String)],
    reported: Option<&Map<String, Value>>,
    predecessor_status: Option<&str>,
) -> Value {
    let has_pending = phases
        .iter()
        .any(|(_, p)| matches!(p.as_str(), "running" | "delivering"));
    if !has_pending {
        return json!({"action": "false"});
    }
    if predecessor_status == Some("failed") {
        return json!({"action": "durable_failed"});
    }
    let Some(rep) = reported else {
        if predecessor_status == Some("completed") {
            return json!({"action": "durable_completed"});
        }
        return json!({"action": "false"});
    };
    let all_seen = phases
        .iter()
        .filter(|(_, p)| {
            matches!(
                p.as_str(),
                "needs_review" | "held" | "interrupted" | "ended"
            )
        })
        .all(|(summary, _)| {
            let aid = summary
                .get("assignment_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let expected_att = summary.get("attempt_id").cloned().unwrap_or(Value::Null);
            let expected_del = summary
                .get("delivery")
                .and_then(|d| d.get("status"))
                .cloned()
                .unwrap_or(Value::Null);
            match rep.get(aid).and_then(Value::as_array) {
                Some(pair) if pair.len() == 2 => pair[0] == expected_att && pair[1] == expected_del,
                _ => false,
            }
        });
    json!({"action": if all_seen { "true" } else { "false" }})
}

pub fn pd_cont_durable_turn_candidates(
    before: &Value,
    later: &[Value],
    predecessor_attempt_id: &str,
    include_predecessor: bool,
    causes: &[Value],
) -> Value {
    let Some(bobj) = before.as_object() else {
        return json!({"valid": false, "candidates": []});
    };
    let lane = bobj.get("laneId").and_then(Value::as_str).unwrap_or("");
    let ordinal = match bobj.get("ordinal").and_then(Value::as_i64) {
        Some(o) => o,
        None => return json!({"valid": false, "candidates": []}),
    };
    if lane.is_empty()
        || bobj.get("currentAttemptId").and_then(Value::as_str) != Some(predecessor_attempt_id)
    {
        return json!({"valid": false, "candidates": []});
    }
    let mut turns: Vec<(&Value, bool)> = Vec::new();
    if include_predecessor {
        turns.push((before, true));
    }
    for t in later {
        turns.push((t, false));
    }
    let mut candidates = Vec::new();
    for (turn, is_pred) in turns.into_iter().rev() {
        let Some(tobj) = turn.as_object() else {
            continue;
        };
        let observed = tobj
            .get("settlement")
            .and_then(|s| s.get("coordinatorWorkerObservations"))
            .and_then(Value::as_object);
        let t_ord = tobj.get("ordinal").and_then(Value::as_i64);
        let ord_bad = match t_ord {
            Some(o) => {
                if is_pred {
                    o < ordinal
                } else {
                    o <= ordinal
                }
            }
            None => true,
        };
        if tobj.get("status").and_then(Value::as_str) != Some("completed")
            || tobj.get("laneId").and_then(Value::as_str) != Some(lane)
            || ord_bad
            || !truthy_str(tobj.get("currentAttemptId"))
            || observed.map(|o| o.is_empty()).unwrap_or(true)
        {
            continue;
        }
        let obs = observed.unwrap();
        let mut checks = Vec::new();
        let mut ok = true;
        for row in causes {
            let aid = row
                .get("assignment_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let witness = obs.get(aid).and_then(Value::as_object);
            let del_status = row
                .get("delivery")
                .and_then(|d| d.get("status"))
                .cloned()
                .unwrap_or(Value::Null);
            let w_att = witness.and_then(|w| w.get("attemptId"));
            let w_del = witness
                .and_then(|w| w.get("deliveryStatus"))
                .cloned()
                .unwrap_or(Value::Null);
            if w_att != row.get("attempt_id") || w_del != del_status {
                ok = false;
                break;
            }
            checks.push(json!({
                "attempt_id": row.get("attempt_id").cloned().unwrap_or(Value::Null),
                "conversation_id": row.get("conversation_id").cloned().unwrap_or(Value::Null),
                "expected_rev": witness.and_then(|w| w.get("resultRevision")).cloned().unwrap_or(Value::Null),
            }));
        }
        if ok {
            candidates.push(json!({
                "is_predecessor": is_pred,
                "checks": checks,
            }));
        }
    }
    json!({"valid": true, "candidates": candidates})
}

pub fn pd_cont_filter_commitments(
    scope: &Value,
    coord_id: &str,
    binding_rev: &Value,
    rows: &[Value],
    due: &[Value],
) -> Value {
    if scope.get("coordinatorId").and_then(Value::as_str) != Some(coord_id)
        || scope.get("bindingRevision") != Some(binding_rev)
    {
        return json!({"scope_ok": false, "due": []});
    }
    let mut woken: HashSet<(String, String)> = HashSet::new();
    for prior in rows {
        if prior
            .get("request")
            .and_then(|r| r.get("profile"))
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            != Some("coordinator")
        {
            continue;
        }
        if let Some(items) = prior
            .get("request")
            .and_then(|r| r.get("coordinatorWake"))
            .and_then(|w| w.get("commitments"))
            .and_then(Value::as_array)
        {
            for item in items {
                let t = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let d = item.get("dueAt").map(|v| v.to_string()).unwrap_or_default();
                woken.insert((t, d));
            }
        }
    }
    let filtered: Vec<Value> = due
        .iter()
        .filter(|item| {
            let t = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let d = item.get("dueAt").map(|v| v.to_string()).unwrap_or_default();
            !woken.contains(&(t, d))
        })
        .cloned()
        .collect();
    json!({"scope_ok": true, "due": filtered})
}

pub fn pd_cont_witness_phase(
    states: &[Value],
    withdrawn_reasons: &[String],
    has_withdrawn_prereq: Option<bool>,
) -> Value {
    let withdrawn_set: HashSet<&str> = withdrawn_reasons.iter().map(String::as_str).collect();
    if states.iter().any(|s| {
        s.get("status").and_then(Value::as_str) == Some("invalid")
            && s.get("reason")
                .and_then(Value::as_str)
                .map(|r| withdrawn_set.contains(r))
                .unwrap_or(false)
    }) {
        return json!({"phase": "blocked"});
    }
    let statuses: HashSet<&str> = states
        .iter()
        .filter_map(|s| s.get("status").and_then(Value::as_str))
        .collect();
    let has_other = statuses
        .iter()
        .any(|s| !matches!(*s, "ready" | "waiting_review" | "waiting_delivery"));
    if has_other {
        match has_withdrawn_prereq {
            None => return json!({"phase": "need_prereq_check"}),
            Some(true) => return json!({"phase": "blocked"}),
            Some(false) => {}
        }
    }
    if statuses.iter().all(|s| *s == "ready") {
        json!({"phase": "ready"})
    } else if !has_other {
        json!({"phase": "blocked"})
    } else {
        json!({"phase": "unknown"})
    }
}

pub fn pd_cont_validate_attempt(
    execution: &Value,
    attempt: &Value,
    recipient_id: &str,
) -> ProjectResult<()> {
    let Some(att) = attempt.as_object() else {
        return Err(ProjectError::project_dispatch(
            "Coordinator wake has no exact owned attempt evidence",
        ));
    };
    if att.get("attemptId") != execution.get("attemptId")
        || att.get("turnId") != execution.get("turnId")
        || att.get("conversationId").and_then(Value::as_str) != Some(recipient_id)
    {
        return Err(ProjectError::project_dispatch(
            "Coordinator wake has no exact owned attempt evidence",
        ));
    }
    Ok(())
}

pub fn pd_cont_stop_report_payload(
    owner: i64,
    project: &str,
    source: &Value,
    receipt: &Value,
) -> Value {
    let report_reason = receipt
        .get("stopReport")
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = if report_reason == "automatic_retry_blocked" {
        "The failed Coordinator Turn is marked unsafe to retry automatically, and there is no new Worker \
         evidence to act on. Completed results are retained; review the failure and reply with how to proceed."
    } else {
        "Automatic continuation retried with increasing delays, but repeated turns produced no new worker \
         work or verification evidence. Completed results are retained; review the conversation \
         and reply with how to proceed."
    };
    let source_attempt = receipt
        .get("sourceAttemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    json!({
        "scope": {
            "owner": owner,
            "projectPath": project,
            "coordinatorId": source.get("request").and_then(|r| r.get("coordinatorId")).cloned().unwrap_or(Value::Null),
            "bindingRevision": source.get("grant").and_then(|g| g.get("bindingRevision")).cloned().unwrap_or(Value::Null),
        },
        "payload": {
            "kind": "blocked",
            "title": "Coordinator needs your guidance",
            "message": message,
            "idempotency_key": format!("coordinator-stop:{source_attempt}:{report_reason}"),
        },
    })
}

pub fn pd_cont_report_limit_plan(proposal: &Value) -> Value {
    let source = proposal.get("source").unwrap_or(&Value::Null);
    let origin = source
        .get("request")
        .and_then(|r| r.get("delegation"))
        .unwrap_or(&Value::Null);
    let identity = origin.get("attemptId").cloned().unwrap_or(Value::Null);
    let mut fences: Vec<Value> = proposal
        .get("worker_fences")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|ident| json!(["assignments", ident]))
                .collect()
        })
        .unwrap_or_default();
    if let Some(pin_id) = proposal
        .get("request")
        .and_then(|r| r.get("coordinatorWake"))
        .and_then(|w| w.get("predecessor"))
        .and_then(|p| p.get("assignmentId"))
        .filter(|v| !v.is_null())
    {
        fences.push(json!(["assignments", pin_id]));
    }
    if let Some(budget) = origin
        .get("policy")
        .and_then(|p| p.get("requestBudgetId"))
        .filter(|v| truthy_str(Some(v)))
    {
        fences.push(json!(["requestBudgets", budget]));
    }
    let stop_report = if proposal
        .get("retry_blocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "automatic_retry_blocked"
    } else {
        "no_progress"
    };
    json!({
        "fences": fences,
        "receipt": {
            "sourceAttemptId": identity,
            "turnId": origin.get("turnId").cloned().unwrap_or(Value::Null),
            "attemptId": identity,
            "taskId": origin.get("taskId").cloned().unwrap_or(Value::Null),
            "reason": "no_progress",
            "stopReport": stop_report,
        },
    })
}

pub fn pd_cont_select_closing_origin(
    origin: &Value,
    rows: &[Value],
    coordinator: Option<&str>,
) -> Value {
    let mut last_del: Option<&Value> = None;
    for row in rows {
        let req = row.get("request").unwrap_or(&Value::Null);
        if req.get("coordinatorId").and_then(Value::as_str) == coordinator {
            if let Some(del) = req
                .get("delegation")
                .filter(|d| truthy_str(d.get("attemptId")))
            {
                last_del = Some(del);
            }
        }
    }
    let Some(del) = last_del else {
        return origin.clone();
    };
    let mut merged = origin.as_object().cloned().unwrap_or_default();
    for k in ["turnId", "attemptId", "taskId"] {
        if let Some(v) = del.get(k) {
            merged.insert(k.into(), v.clone());
        }
    }
    Value::Object(merged)
}

pub fn pd_cont_worker_blocks_check(
    row: &Value,
    attempt: &Value,
    turn: &Value,
    turn_rev: &Value,
    unsettled_tool: bool,
    delivery: &Value,
) -> bool {
    let Some(t) = turn.as_object() else {
        return true;
    };
    let recipient = row
        .get("request")
        .and_then(|r| r.get("recipientId"))
        .and_then(Value::as_str);
    let att_turn = attempt.get("turnId").and_then(Value::as_str);
    let rev_expected = row.get("review").and_then(|r| r.get("resultRevision"));
    if t.get("turnId").and_then(Value::as_str) != att_turn
        || t.get("conversationId").and_then(Value::as_str) != recipient
        || t.get("actor").and_then(Value::as_str) != Some("assistant")
        || Some(turn_rev) != rev_expected
        || unsettled_tool
    {
        return true;
    }
    delivery.get("status").and_then(Value::as_str) != Some("delivered")
}

// ============================================================================
// 5. project_dispatch/shared_files.py
// ============================================================================

pub fn pd_sf_check_candidate_workspace(
    row: &Value,
    owner: i64,
    project: &str,
    task_id: &str,
    stored_root: &str,
) -> ProjectResult<()> {
    let Some(r) = row.as_object() else {
        return Err(ProjectError::permission(
            "Candidate workspace ownership changed",
        ));
    };
    if r.get("user_id").and_then(Value::as_i64) != Some(owner)
        || r.get("project_root").and_then(Value::as_str) != Some(project)
        || r.get("task_id").and_then(Value::as_str) != Some(task_id)
        || r.get("workspace_path").and_then(Value::as_str) != Some(stored_root)
        || r.get("state").and_then(Value::as_str) == Some("discarded")
    {
        return Err(ProjectError::permission(
            "Candidate workspace ownership changed",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn pd_sf_build_register_entry(
    entries: &[Value],
    identity_key: &str,
    expected_revision: i64,
    max_entries: usize,
    path: &str,
    purpose: &str,
    content_digest: &str,
    content_len: i64,
    source: &Value,
    checkpoint: &Value,
    knowledge_state: &str,
    now: &Value,
    root: &str,
    root_identity: &Value,
    command_id: &str,
    request_digest: &str,
    tenant_id: &Value,
) -> ProjectResult<Value> {
    let old_idx = entries.iter().position(|s| {
        s.get("entry")
            .and_then(|e| e.get("id"))
            .and_then(Value::as_str)
            == Some(identity_key)
    });
    let expected = old_idx
        .and_then(|i| entries[i].get("entry"))
        .and_then(|e| e.get("revision"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if expected_revision != expected {
        return Err(ProjectError::value("Stale shared-file expected revision"));
    }
    if old_idx.is_none() && entries.len() >= max_entries {
        return Err(ProjectError::value(
            "Shared-file capacity reached; no evidence evicted",
        ));
    }
    let entry = json!({
        "id": identity_key,
        "revision": expected + 1,
        "path": path,
        "purpose": purpose,
        "digest": content_digest,
        "byteLength": content_len,
        "source": source,
        "checkpointSha": checkpoint,
        "knowledgeState": knowledge_state,
        "status": "current",
        "observedDigest": content_digest,
        "replacementPath": Value::Null,
        "updatedAt": now,
    });
    let stored = json!({
        "entry": entry,
        "root": root,
        "rootIdentity": root_identity,
        "commandId": command_id,
        "requestDigest": request_digest,
        "tenant": tenant_id,
    });
    Ok(json!({
        "replace_index": old_idx,
        "entry": entry,
        "stored": stored,
    }))
}

// ============================================================================
// 6. project_dispatch/repository.py
// ============================================================================

pub fn pd_repo_select_restart_resume(
    turn: &Value,
    verdict: &Value,
    has_review: bool,
    resume_operations: &[String],
) -> Value {
    let Some(tobj) = turn.as_object() else {
        return Value::Null;
    };
    if tobj.get("status").and_then(Value::as_str) != Some("interrupted")
        || tobj
            .get("settlement")
            .and_then(|s| s.get("cause"))
            .and_then(Value::as_str)
            != Some("server_restart")
    {
        return Value::Null;
    }
    let ops: HashSet<&str> = resume_operations.iter().map(String::as_str).collect();
    let option = tobj
        .get("settlement")
        .and_then(|s| s.get("resumeOptions"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find(|opt| {
                opt.as_object()
                    .and_then(|o| o.get("operation"))
                    .and_then(Value::as_str)
                    .map(|op| ops.contains(op))
                    .unwrap_or(false)
            })
        })
        .cloned();
    let superseded = verdict
        .get("supersededBy")
        .map(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            _ => true,
        })
        .unwrap_or(false);
    let selected = if !superseded && !has_review {
        option
    } else {
        None
    };
    json!({
        "option": selected,
    })
}

pub fn pd_repo_check_conversation(
    metadata: &Value,
    normalized_project_path: &str,
    expected_project: &str,
    owner_matches: bool,
) -> ProjectResult<()> {
    let mobj = metadata.as_object();
    let settings = mobj
        .and_then(|m| m.get("settings"))
        .and_then(Value::as_object);
    let flag = |m: Option<&Map<String, Value>>, k: &str| {
        m.and_then(|o| o.get(k))
            .map(|v| match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::Number(n) => n.as_i64() != Some(0),
                Value::String(s) => !s.is_empty(),
                _ => true,
            })
            .unwrap_or(false)
    };
    if settings.is_none()
        || normalized_project_path != expected_project
        || flag(settings, "archived")
        || flag(settings, "readOnly")
        || flag(mobj, "archived")
        || flag(mobj, "readOnly")
    {
        return Err(ProjectError::project_dispatch(
            "Conversation unavailable in owned project",
        ));
    }
    if !owner_matches {
        return Err(ProjectError::project_dispatch("Conversation owner changed"));
    }
    Ok(())
}

pub fn pd_repo_check_binding(
    binding: &Value,
    project: &str,
    coordinator_id: &str,
    expected_revision: Option<&Value>,
) -> ProjectResult<i64> {
    let Some(b) = binding.as_object() else {
        return Err(ProjectError::project_dispatch(
            "Current coordination binding epoch does not authorize dispatch",
        ));
    };
    let rev = b
        .get("revision")
        .and_then(|v| if is_strict_int(v) { v.as_i64() } else { None });
    let exp_bad = match expected_revision {
        None | Some(Value::Null) => false,
        Some(ev) => !is_strict_int(ev) || ev.as_i64() != rev,
    };
    if b.get("projectPath").and_then(Value::as_str) != Some(project)
        || b.get("conversationId").and_then(Value::as_str) != Some(coordinator_id)
        || b.get("availability").and_then(Value::as_str) != Some("available")
        || rev.map(|r| r < 1).unwrap_or(true)
        || exp_bad
    {
        return Err(ProjectError::project_dispatch(
            "Current coordination binding epoch does not authorize dispatch",
        ));
    }
    Ok(rev.unwrap())
}

pub fn pd_repo_check_live_request(
    request: &Value,
    project: &str,
    check_deadline: bool,
    now: f64,
) -> ProjectResult<()> {
    if request.get("projectPath").and_then(Value::as_str) != Some(project) {
        return Err(ProjectError::project_dispatch(
            "Dispatch project must match canonical project exactly",
        ));
    }
    let mode = request
        .get("profile")
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str);
    if request.get("coordinatorId") == request.get("recipientId") && mode != Some("coordinator") {
        return Err(ProjectError::project_dispatch(
            "Coordinator and recipient must be distinct",
        ));
    }
    if check_deadline {
        if let Some(deadline) = request
            .get("budget")
            .and_then(|b| b.get("deadline"))
            .and_then(Value::as_f64)
        {
            if deadline <= now {
                return Err(ProjectError::project_dispatch("Dispatch grant expired"));
            }
        }
    }
    Ok(())
}

pub fn pd_repo_check_source_turn(
    source: &Value,
    turn: &Value,
    owner_matches: bool,
    kind: &str,
) -> Value {
    let Some(tobj) = turn.as_object() else {
        return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source changed or is not human"});
    };
    if kind == "steered" {
        if tobj.get("conversationId") != source.get("conversationId")
            || tobj.get("turnId") != source.get("turnId")
            || tobj.get("actor").and_then(Value::as_str) != Some("assistant")
        {
            return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source changed or is not human"});
        }
        if !owner_matches {
            return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source owner changed"});
        }
        return json!({"ok": true});
    }
    let proj_rev_ok = tobj
        .get("projectionRevision")
        .map(|v| is_strict_int(v) && Some(v) == source.get("projectionRevision"))
        .unwrap_or(false);
    if tobj.get("conversationId") != source.get("conversationId")
        || tobj.get("turnId") != source.get("turnId")
        || !proj_rev_ok
    {
        return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source changed or is not human"});
    }
    if tobj.get("actor").and_then(Value::as_str) != Some("human") {
        return json!({"ok": false, "err_kind": "synthetic", "message": "Authorization source changed or is not human"});
    }
    if !owner_matches {
        return json!({"ok": false, "err_kind": "dispatch", "message": "Authorization source owner changed"});
    }
    json!({"ok": true})
}

// ============================================================================
// 7. project_dispatch/admission.py
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub fn pd_adm_build_capture_config(
    base_config: &Value,
    binding: &Value,
    assignment: &Value,
    profile: &Value,
    task_id: &str,
    execution_limits: &Value,
    asks_human: bool,
    admission_key: &str,
    workspace_task_key: &str,
) -> Value {
    let mode = profile.get("mode").and_then(Value::as_str).unwrap_or("");
    let mut cfg = if matches!(mode, "project" | "coordinator") {
        assignment
            .get("request")
            .and_then(|r| r.get("delegation"))
            .and_then(|d| d.get("policy"))
            .and_then(|p| p.get("config"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        base_config.as_object().cloned().unwrap_or_default()
    };
    let proj = binding.get("projectPath").cloned().unwrap_or(Value::Null);
    let tenant = binding
        .get("tenant")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let read_only = if mode == "consult" {
        json!([proj])
    } else {
        json!([])
    };
    cfg.insert(admission_key.into(), binding.clone());
    cfg.insert(workspace_task_key.into(), json!(task_id));
    cfg.insert("_turnPrincipalTenantId".into(), json!(tenant));
    cfg.insert("canonicalProjectPath".into(), proj.clone());
    cfg.insert("projectPath".into(), proj);
    cfg.insert("projectPaths".into(), json!([]));
    cfg.insert("readOnlyPaths".into(), read_only);
    cfg.insert(
        "model".into(),
        assignment
            .get("request")
            .and_then(|r| r.get("model"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    cfg.insert("executionLimits".into(), execution_limits.clone());
    cfg.insert("planMode".into(), json!(false));
    cfg.insert("autopilot".into(), json!(false));
    cfg.insert("activeFlow".into(), json!(""));
    cfg.insert("humanGuidanceEnabled".into(), json!(asks_human));
    cfg.insert("autoTranslate".into(), json!(false));
    Value::Object(cfg)
}

pub fn pd_adm_finalize_capture_config(
    config: &Value,
    mode: &str,
    follows_source: Option<&Value>,
    follow_up_key: &str,
) -> Value {
    let mut cfg = config.as_object().cloned().unwrap_or_default();
    if let Some(fs) = follows_source.filter(|v| !v.is_null()) {
        cfg.insert(follow_up_key.into(), fs.clone());
    }
    if mode != "project" {
        let mut tools = cfg
            .get("tools")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        tools.insert("programmaticCalling".into(), json!("off"));
        cfg.insert("tools".into(), Value::Object(tools));
    }
    if !matches!(mode, "project" | "coordinator") {
        for k in [
            "searchEnabled",
            "fetchEnabled",
            "codeExecEnabled",
            "browserEnabled",
            "desktopEnabled",
        ] {
            cfg.insert(k.into(), json!(false));
        }
    }
    Value::Object(cfg)
}

pub fn pd_adm_parse_presentation(presentation: Option<&str>) -> Option<String> {
    let p = presentation?;
    let prefix = "project-dispatch:";
    let suffix = ":output";
    if !p.starts_with(prefix) || !p.ends_with(suffix) || p.len() <= prefix.len() + suffix.len() {
        return None;
    }
    Some(p[prefix.len()..p.len() - suffix.len()].to_owned())
}

pub fn pd_adm_workspace_unavailable_recovery(code: &str) -> String {
    match code {
        "ambiguous_project_root" => {
            "No worker was created and nothing was written into the folder. Only the owner \
             can answer this: ask them the question in details (recommended answer: shared) \
             and report it as a blocker; once Tofu has prepared the folder with their answer, \
             delegate again. Delegating before that fails the same way."
                .to_owned()
        }
        "volume_stalled" => {
            "No worker was created. The project folder's storage stopped responding while Tofu \
             prepared it; delegate again once it responds, and preparation resumes where it \
             stopped. If it keeps stalling, report the blocker to the human."
                .to_owned()
        }
        _ => "No worker was created. Delegating again fails the same way until the human \
              changes the project root; report this blocker and its remedy to the human \
              instead of retrying."
            .to_owned(),
    }
}

// ============================================================================
// 8. project_mod/checkout_landing.py
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub fn cl_entry_of(
    kind: &str,
    data_b64: &str,
    executable: bool,
    oid: &str,
    file_mode: bool,
    old_mode: Option<&str>,
    new_mode: Option<&str>,
    use_sha256: bool,
) -> ProjectResult<Option<Value>> {
    if kind == "link" {
        let data = base64::engine::general_purpose::STANDARD
            .decode(data_b64)
            .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))?;
        let header = format!("blob {}\0", data.len());
        let hex = if use_sha256 {
            let mut h = Sha256::new();
            h.update(header.as_bytes());
            h.update(&data);
            format!("{:x}", h.finalize())
        } else {
            let mut buf = Vec::with_capacity(header.len() + data.len());
            buf.extend_from_slice(header.as_bytes());
            buf.extend_from_slice(&data);
            let digest = crate::dispatch_changes_budget::sha1_bytes(&buf);
            let mut out = String::with_capacity(40);
            for b in digest {
                out.push_str(&format!("{b:02x}"));
            }
            out
        };
        return Ok(Some(json!({"mode": "120000", "oid": hex})));
    }
    if kind != "file" {
        return Ok(None);
    }
    let mode = if file_mode {
        if executable {
            "100755"
        } else {
            "100644"
        }
    } else {
        old_mode
            .filter(|m| *m != "120000")
            .or_else(|| new_mode.filter(|m| *m != "120000"))
            .unwrap_or("100644")
    };
    Ok(Some(json!({"mode": mode, "oid": oid})))
}

pub fn cl_filter_plan_changes(changes: &[Value]) -> Value {
    let mut kept = Vec::new();
    let mut refusals = Vec::new();
    for row in changes {
        let Some(arr) = row.as_array() else { continue };
        if arr.len() != 3 {
            continue;
        }
        let path = arr[0].as_str().unwrap_or("");
        let bad_mode = [1usize, 2usize].iter().any(|&idx| {
            arr[idx]
                .as_object()
                .and_then(|o| o.get("mode"))
                .and_then(Value::as_str)
                .map(|m| !matches!(m, "100644" | "100755" | "120000"))
                .unwrap_or(false)
        });
        if path.contains('\n') || bad_mode {
            refusals.push(json!([
                path,
                "submodules and newline paths are not supported"
            ]));
        } else {
            kept.push(row.clone());
        }
    }
    json!({"kept": kept, "refusals": refusals})
}

pub fn cl_finish_generated_prep(
    observed_files_b64: &Map<String, Value>,
    observed_in_families: &[String],
    steps: &[Value],
    before_b64: &Map<String, Value>,
) -> Value {
    let mut combined = observed_files_b64.clone();
    let fam_set: HashSet<&str> = observed_in_families.iter().map(String::as_str).collect();
    for step in steps {
        let path = step.get("path").and_then(Value::as_str).unwrap_or("");
        if step
            .get("in_families")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let action = step.get("action").and_then(Value::as_str).unwrap_or("");
        let in_observed = step
            .get("in_observed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if action == "write" && in_observed {
            if let Some(d) = step.get("data_b64") {
                combined.insert(path.to_owned(), d.clone());
            }
        } else if action == "delete" {
            combined.remove(path);
        }
    }
    let mut dirty_outputs: Vec<String> = fam_set
        .into_iter()
        .filter(|path| observed_files_b64.get(*path) != before_b64.get(*path))
        .map(str::to_owned)
        .collect();
    dirty_outputs.sort();
    json!({
        "combined_b64": Value::Object(combined),
        "dirty_outputs": dirty_outputs,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn cl_finish_generated_steps(
    output_paths: &[String],
    observed_meta: &Map<String, Value>,
    existing_steps: &Map<String, Value>,
    before_entries: &Map<String, Value>,
    committed_entries: &Map<String, Value>,
    outputs_b64: &Map<String, Value>,
    current_b64: &Map<String, Value>,
    committed_b64: &Map<String, Value>,
    before_b64: &Map<String, Value>,
) -> Value {
    let mut actions = Vec::new();
    for path in output_paths {
        let Some(state) = observed_meta.get(path).and_then(Value::as_object) else {
            continue;
        };
        let kind = state.get("kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "file" | "missing") {
            return json!({
                "ok": false,
                "reason": "generated output has an unsafe file type",
                "paths": [path],
            });
        }
        let is_new = !existing_steps.contains_key(path);
        if is_new
            && outputs_b64.get(path) == current_b64.get(path)
            && committed_b64.get(path) == before_b64.get(path)
        {
            continue;
        }
        let (old_mode, new_mode) = if is_new {
            (
                before_entries
                    .get(path)
                    .and_then(|e| e.get("mode"))
                    .and_then(Value::as_str),
                committed_entries
                    .get(path)
                    .and_then(|e| e.get("mode"))
                    .and_then(Value::as_str),
            )
        } else {
            let st = existing_steps.get(path).unwrap();
            (
                st.get("old_mode").and_then(Value::as_str),
                st.get("new_mode").and_then(Value::as_str),
            )
        };
        let state_exec = state
            .get("executable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let base_exec = old_mode == Some("100755");
        let new_exec = new_mode == Some("100755");
        let executable = if kind == "file" && state_exec != base_exec {
            state_exec
        } else {
            new_exec
        };
        let data = outputs_b64.get(path);
        let carried = data != committed_b64.get(path) || executable != new_exec;
        let action = if data == current_b64.get(path) && executable == state_exec {
            "keep"
        } else if data.is_none() {
            "delete"
        } else {
            "write"
        };
        actions.push(json!({
            "path": path,
            "is_new": is_new,
            "executable": executable,
            "carried": carried,
            "data_b64": data.and_then(Value::as_str).unwrap_or(""),
            "action": action,
        }));
    }
    json!({"ok": true, "actions": actions})
}

// ============================================================================
// 9. project_mod/green_spine.py
// ============================================================================

pub fn gs_candidate_binaries(
    override_bin: &str,
    code_root: &str,
    repo_path: Option<&str>,
    which_bin: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed = override_bin.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
    let mut roots = vec![code_root.to_owned()];
    if let Some(rp) = repo_path {
        if rp != code_root {
            roots.push(rp.to_owned());
        }
    }
    for r in roots {
        let r_clean = r.trim_end_matches('/');
        out.push(format!(
            "{r_clean}/packages/tofu-workspace/target/release/tofu-land"
        ));
        out.push(format!(
            "{r_clean}/packages/tofu-workspace/target/debug/tofu-land"
        ));
    }
    if let Some(w) = which_bin.filter(|s| !s.is_empty()) {
        out.push(w.to_owned());
    }
    out
}

pub fn gs_classify_probe_run(
    failed: bool,
    usable: bool,
    has_case_selector: bool,
    output: &str,
) -> String {
    if failed {
        return "fail".into();
    }
    if usable {
        return "pass".into();
    }
    let lower = output.to_lowercase();
    if has_case_selector && (lower.contains("not found:") || lower.contains("no tests ran")) {
        return "pass".into();
    }
    "skip".into()
}

pub fn gs_plan_verdict_action(plan: &Value, verdict: &Value, top: &str) -> Value {
    let base_sha = plan.get("baseSha").and_then(Value::as_str).unwrap_or("");
    let head_sha = plan.get("headSha").and_then(Value::as_str).unwrap_or("");
    let resolved_target = plan.get("targetRef").and_then(Value::as_str).unwrap_or("");
    let commits_len = plan
        .get("commits")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let v_status = verdict.get("status").and_then(Value::as_str).unwrap_or("");
    let failing: Vec<String> = verdict
        .get("failingNodeids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| match v {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if matches!(v_status, "passed" | "skipped")
        || (v_status != "regressed" && v_status != "unavailable" && failing.is_empty())
    {
        let mut args = vec![
            "advance-verified".to_owned(),
            "--target-sha".to_owned(),
            head_sha.to_owned(),
            "--target".to_owned(),
            resolved_target.to_owned(),
            "--detail".to_owned(),
            format!("{commits_len} commit(s) verified green"),
        ];
        if !plan
            .get("diverged")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            args.push("--expected-base".to_owned());
            args.push(base_sha.to_owned());
        }
        return json!({
            "action": "advance",
            "args": args,
            "commits_len": commits_len,
            "failing_nodeids": failing,
        });
    }
    if v_status == "unavailable" || failing.is_empty() {
        let summary = verdict
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("verification unavailable");
        let detail: String = summary.chars().take(400).collect();
        return json!({
            "action": "unavailable",
            "args": [
                "record-status", "--status", "blocked", "--kind", "verification-unavailable",
                "--sha", head_sha, "--detail", detail, "--target", resolved_target,
            ],
            "response": {
                "status": "unavailable",
                "repo": top,
                "headSha": head_sha,
                "detail": detail,
            },
            "failing_nodeids": failing,
        });
    }
    let mut bisect_args = vec![
        "bisect-start".to_owned(),
        "--base".to_owned(),
        base_sha.to_owned(),
        "--head".to_owned(),
        head_sha.to_owned(),
        "--target".to_owned(),
        resolved_target.to_owned(),
    ];
    for node in &failing {
        bisect_args.push("--nodeid".to_owned());
        bisect_args.push(node.clone());
    }
    json!({
        "action": "bisect",
        "args": bisect_args,
        "failing_nodeids": failing,
    })
}

pub fn gs_format_revert_result(
    top: &str,
    resolved_target: &str,
    culprit: &Value,
    prepared: &Value,
    failing_nodeids: &[String],
    probes_run: i64,
) -> Value {
    let culprit_sha = culprit.get("sha").and_then(Value::as_str).unwrap_or("");
    if !prepared.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let conflict_paths: Vec<String> = prepared
            .get("conflicts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|c| {
                        c.get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let preview = conflict_paths
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return json!({
            "reverted": false,
            "conflict_paths": conflict_paths,
            "record_args": [
                "record-status", "--status", "blocked", "--kind", "revert-conflict",
                "--sha", culprit_sha,
                "--detail", format!("auto-revert conflicted at {preview}"),
                "--target", resolved_target,
            ],
            "response_base": {
                "status": "revert-conflict",
                "repo": top,
                "culprit": culprit,
                "conflicts": conflict_paths,
                "probesRun": probes_run,
            },
        });
    }
    let revert_commit = prepared
        .get("revertCommit")
        .and_then(Value::as_str)
        .unwrap_or("");
    let repair_branch = prepared
        .get("repairBranch")
        .and_then(Value::as_str)
        .unwrap_or("");
    let short_sha = culprit
        .get("shortSha")
        .and_then(Value::as_str)
        .unwrap_or("None");
    let label = culprit
        .get("branch")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            culprit
                .get("subject")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("None");
    let short_rev: String = revert_commit.chars().take(12).collect();
    json!({
        "reverted": true,
        "revert_commit": revert_commit,
        "repair_branch": repair_branch,
        "record_args": [
            "record-status", "--status", "idle", "--kind", "auto-reverted",
            "--sha", revert_commit,
            "--detail", format!("reverted {short_sha} ({label}) -> {short_rev}"),
            "--target", resolved_target,
        ],
        "response_base": {
            "status": "reverted",
            "repo": top,
            "culprit": culprit,
            "revertCommit": revert_commit,
            "repairBranch": repair_branch,
            "failingNodeids": failing_nodeids,
            "probesRun": probes_run,
        },
    })
}

// ============================================================================
// 10. project_mod/network_command.py
// ============================================================================

pub fn netcmd_classify_http_probe(
    status: i64,
    query: &str,
    location: &str,
    content_type_lower: &str,
) -> Value {
    if status == 407 {
        return json!({"kind": "proxy_auth", "quality": Value::Null});
    }
    if status <= 0 {
        return json!({"kind": "network_fail", "quality": Value::Null});
    }
    let mut quality = 1i64;
    if query.contains("service=git-upload-pack") {
        let lower_loc = location.to_ascii_lowercase();
        let is_auth_redir =
            (300..400).contains(&status) && contains_auth_redirect_token(&lower_loc);
        if is_auth_redir {
            quality = 1;
        } else if content_type_lower.starts_with("application/x-git-upload-pack-advertisement") {
            quality = 3;
        } else {
            quality = 2;
        }
    }
    json!({"kind": "ok", "quality": quality})
}

fn contains_auth_redirect_token(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let is_delim = |b: u8| matches!(b, b'.' | b'/' | b'?' | b'&' | b'=' | b'_' | b'-');
    for word in ["sso", "login", "signin", "oauth", "authorize"] {
        let wb = word.as_bytes();
        let mut start = 0;
        while let Some(rel) = lower[start..].find(word) {
            let idx = start + rel;
            let end = idx + wb.len();
            let left_ok = idx == 0 || is_delim(bytes[idx - 1]);
            let right_ok = end == bytes.len() || is_delim(bytes[end]);
            if left_ok && right_ok {
                return true;
            }
            start = idx + 1;
        }
    }
    false
}

pub fn netcmd_proxy_topology_epoch(route_ids: &[String]) -> Option<i64> {
    let mut best: Option<i64> = None;
    for rid in route_ids {
        if let Some(pos) = rid.rfind(":g") {
            let digits = &rid[pos + 2..];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(val) = digits.parse::<i64>() {
                    best = Some(best.map_or(val, |b| b.max(val)));
                }
            }
        }
    }
    best
}

pub fn netcmd_decide_route(mode: &str, route_modes: &[String], aborted: bool) -> Value {
    let direct_idx = route_modes.iter().position(|m| m == "direct");
    let first_proxy_idx = route_modes.iter().position(|m| m == "proxy");
    if mode == "direct" {
        return match direct_idx {
            Some(i) => {
                json!({"action": "select", "index": i, "reason": "forced_direct", "error": ""})
            }
            None => {
                json!({"action": "error", "reason": "forced_direct", "error": "No direct route is eligible for this destination."})
            }
        };
    }
    if mode == "proxy" {
        return match first_proxy_idx {
            Some(i) => {
                json!({"action": "select", "index": i, "reason": "forced_proxy", "error": ""})
            }
            None => {
                json!({"action": "error", "reason": "forced_proxy", "error": "No configured proxy route is eligible for this destination."})
            }
        };
    }
    if direct_idx.is_none() || first_proxy_idx.is_none() {
        return json!({"action": "none"});
    }
    if aborted {
        return json!({"action": "error", "reason": "aborted", "error": "Command aborted before network route selection."});
    }
    json!({"action": "race"})
}

#[allow(clippy::too_many_arguments)]
pub fn netcmd_apply_env_plan(
    scheme: &str,
    route_mode: &str,
    proxy_url: &str,
    command_kind: &str,
    existing_ssh: &str,
    connector_path: &str,
    python_exe: &str,
    connect_timeout_s: f64,
) -> Value {
    const PROXY_ENV: [&str; 6] = [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
    ];
    const NO_PROXY_ENV: [&str; 2] = ["no_proxy", "NO_PROXY"];
    let mut set_map = Map::new();
    let mut unset_list: Vec<String> = Vec::new();
    let is_pkg = command_kind.starts_with("package:");
    if matches!(scheme, "http" | "https") {
        if route_mode == "direct" {
            for name in PROXY_ENV {
                unset_list.push(name.to_owned());
            }
            if !is_pkg {
                for name in NO_PROXY_ENV {
                    set_map.insert(name.into(), json!("*"));
                }
            }
        } else {
            for name in PROXY_ENV {
                set_map.insert(name.into(), json!(proxy_url));
            }
            if !is_pkg {
                for name in NO_PROXY_ENV {
                    set_map.insert(name.into(), json!(""));
                }
            }
        }
    } else if scheme == "ssh" && route_mode == "proxy" {
        let connector = format!(
            "{} -I -S {} %h %p",
            crate::shlex_compat::shlex_quote(python_exe),
            crate::shlex_compat::shlex_quote(connector_path)
        );
        let base_ssh = if existing_ssh.trim().is_empty() {
            "ssh"
        } else {
            existing_ssh.trim()
        };
        let proxy_opt = crate::shlex_compat::shlex_quote(&format!("ProxyCommand={connector}"));
        set_map.insert(
            "GIT_SSH_COMMAND".into(),
            json!(format!("{base_ssh} -o {proxy_opt}")),
        );
        set_map.insert("TOFU_COMMAND_PROXY_URL".into(), json!(proxy_url));
        set_map.insert(
            "TOFU_COMMAND_PROXY_CONNECT_TIMEOUT".into(),
            json!(format_py_float(connect_timeout_s)),
        );
    }
    json!({"set": Value::Object(set_map), "unset": unset_list})
}

fn format_py_float(v: f64) -> String {
    if v.fract() == 0.0 && v.is_finite() {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

// ============================================================================
// 11. project_mod/landing_verification.py
// ============================================================================

pub fn lv_classify_attribution(
    merged_failed: &[String],
    failing_at_tip: &[String],
    confirm_failed: Option<&[String]>,
    confirm_usable: Option<bool>,
) -> Value {
    let tip_set: HashSet<&str> = failing_at_tip.iter().map(String::as_str).collect();
    let preexisting: Vec<String> = merged_failed
        .iter()
        .filter(|t| tip_set.contains(t.as_str()))
        .cloned()
        .collect();
    let candidates: Vec<String> = merged_failed
        .iter()
        .filter(|t| !tip_set.contains(t.as_str()))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return json!({
            "need_confirm": false,
            "status": "passed",
            "reason": "only tests already failing on the current branch failed",
            "preexisting": preexisting,
            "regressions": [],
            "flaky": [],
            "candidates": [],
        });
    }
    let Some(c_failed) = confirm_failed else {
        return json!({
            "need_confirm": true,
            "preexisting": preexisting,
            "candidates": candidates,
        });
    };
    let usable = confirm_usable.unwrap_or(false);
    let c_set: HashSet<&str> = c_failed.iter().map(String::as_str).collect();
    let reproduced: HashSet<&str> = candidates
        .iter()
        .filter(|t| c_set.contains(t.as_str()))
        .map(String::as_str)
        .collect();
    if !usable && reproduced.is_empty() {
        return json!({
            "need_confirm": false,
            "status": "unavailable",
            "reason": "the failing tests could not be rerun on the merged result",
            "preexisting": preexisting,
            "regressions": [],
            "flaky": [],
            "use_confirm_evidence": true,
        });
    }
    let regressions: Vec<String> = candidates
        .iter()
        .filter(|t| reproduced.contains(t.as_str()))
        .cloned()
        .collect();
    let flaky: Vec<String> = if usable {
        candidates
            .iter()
            .filter(|t| !reproduced.contains(t.as_str()))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if !regressions.is_empty() {
        return json!({
            "need_confirm": false,
            "status": "regressed",
            "reason": "tests that pass on the current branch tip fail on the merged result",
            "preexisting": preexisting,
            "regressions": regressions,
            "flaky": flaky,
            "use_confirm_evidence": true,
        });
    }
    json!({
        "need_confirm": false,
        "status": "passed",
        "reason": "failures on the merged result did not reproduce",
        "preexisting": preexisting,
        "regressions": [],
        "flaky": flaky,
        "use_confirm_evidence": false,
    })
}

pub fn lv_native_engine_candidates(
    env_test_bin: &str,
    env_bin: &str,
    checkouts: &[String],
    which_bin: &str,
    is_nt: bool,
) -> Vec<String> {
    let name = if is_nt { "tofu-db.exe" } else { "tofu-db" };
    let mut out = Vec::new();
    if !env_test_bin.is_empty() {
        out.push(env_test_bin.to_owned());
    }
    if !env_bin.is_empty() {
        out.push(env_bin.to_owned());
    }
    for ck in checkouts {
        let base = ck.trim_end_matches('/');
        for build in ["certified", "release"] {
            out.push(format!("{base}/packages/tofu-db/target/{build}/{name}"));
        }
    }
    if !which_bin.is_empty() {
        out.push(which_bin.to_owned());
    }
    out
}

pub fn lv_format_cli_output(command: &str, root: &str, result: &Value, json_mode: bool) -> Value {
    let mut stdout_lines = Vec::new();
    let mut stderr_lines = Vec::new();
    if command == "check" {
        let status = result.get("status").and_then(Value::as_str).unwrap_or("");
        if !json_mode {
            let rev: String = result
                .get("revision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(12)
                .collect();
            let sel_len = result
                .get("selected")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let skipped = result
                .get("skipped_files")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let reason = result.get("reason").and_then(Value::as_str).unwrap_or("");
            stdout_lines.push(format!(
                "Incremental verification {status} at {rev}: {sel_len} files executed, {skipped} reused; {reason}"
            ));
            if let Some(ev) = result
                .get("evidence")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                stderr_lines.push(ev.to_owned());
            }
        }
        let exit_code = if matches!(status, "passed" | "skipped") {
            0
        } else {
            1
        };
        return json!({
            "stdout_lines": stdout_lines,
            "stderr_lines": stderr_lines,
            "exit_code": exit_code,
        });
    }
    let recorded = result.get("recorded").and_then(Value::as_i64).unwrap_or(0);
    let tests = result.get("tests").and_then(Value::as_i64).unwrap_or(0);
    let failed = result.get("failed").and_then(Value::as_i64).unwrap_or(0);
    let seconds = result
        .get("seconds")
        .map(|v| match v {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => "0.0".to_owned(),
        })
        .unwrap_or_else(|| "0.0".to_owned());
    let head: String = result
        .get("head")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(12)
        .collect();
    stdout_lines.push(format!(
        "Recorded {recorded} of {tests} test files ({failed} failing) in {seconds} s at {head} from {root}."
    ));
    if let Some(cases) = result.get("failed_cases").and_then(Value::as_array) {
        for c in cases {
            if let Some(s) = c.as_str() {
                stderr_lines.push(format!("Failing case: {s}"));
            }
        }
    }
    let err = result.get("error").and_then(Value::as_str).unwrap_or("");
    let exit_code = if !err.is_empty() {
        stdout_lines.push(format!("Verification incomplete: {err}"));
        1
    } else if failed != 0 {
        1
    } else {
        0
    };
    json!({
        "stdout_lines": stdout_lines,
        "stderr_lines": stderr_lines,
        "exit_code": exit_code,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn lv_finalize_run(
    tests: &[String],
    sessions_len: usize,
    output: &str,
    evidence: &[String],
    failed: &[String],
    collected: &[String],
    executed: &[String],
    obs_errors: &[String],
    usable: bool,
) -> Value {
    let mut final_out = output.to_owned();
    if sessions_len > 1 && !evidence.is_empty() {
        final_out.push('\n');
        final_out.push_str(&evidence.join("\n"));
        final_out.push('\n');
    }
    let mut seen_failed = HashSet::new();
    let mut dedup_failed = Vec::new();
    for f in failed {
        if seen_failed.insert(f.as_str()) {
            dedup_failed.push(f.clone());
        }
    }
    let mut errs: BTreeSet<&str> = BTreeSet::new();
    for e in obs_errors {
        if !e.is_empty() {
            errs.insert(e.as_str());
        }
    }
    if !errs.is_empty() {
        let joined: Vec<&str> = errs.into_iter().collect();
        final_out.push_str("\nDependency observation unavailable: ");
        final_out.push_str(&joined.join(", "));
        final_out.push('\n');
    }
    let col_set: HashSet<&str> = collected.iter().map(String::as_str).collect();
    let exe_set: HashSet<&str> = executed.iter().map(String::as_str).collect();
    let mut missing: Vec<String> = tests
        .iter()
        .filter(|t| t.contains("::"))
        .filter(|t| !(col_set.contains(t.as_str()) && exe_set.contains(t.as_str())))
        .cloned()
        .collect();
    missing.sort();
    missing.dedup();
    let final_usable = if !missing.is_empty() {
        final_out.push_str("\nRequested cases lack collection/execution receipts:\n");
        final_out.push_str(&missing.join("\n"));
        false
    } else {
        usable
    };
    json!({
        "usable": final_usable,
        "failed": dedup_failed,
        "output": final_out,
    })
}

// ============================================================================
// 12. project_mod/read_tools.py
// ============================================================================

pub fn rt_format_grep_timeout(
    rel_target: &str,
    io_timeout: i64,
    formatted_partial: Option<&str>,
    footer: &str,
) -> String {
    if let Some(formatted) = formatted_partial {
        return format!(
            "[partial results — grep timed out after {io_timeout}s \
             searching \"{rel_target}\"; some matches may be missing. \
             Narrow with a subdirectory path or include= glob to get \
             complete results.]\n\n{formatted}{footer}"
        );
    }
    format!(
        "Grep timed out after {io_timeout}s searching \"{rel_target}\". \
         Try a more specific subdirectory path or narrower file glob (include parameter).{footer}"
    )
}

pub fn rt_tree_index_freshness_notice(evidence: &Value) -> String {
    let Some(ev) = evidence.as_object() else {
        return String::new();
    };
    let age_f = ev.get("ageSeconds").and_then(Value::as_f64).unwrap_or(0.0);
    let sched_f = ev
        .get("scheduledRefreshSeconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let age = ((age_f + 0.999) as i64).max(1);
    let scheduled = ((sched_f + 0.999) as i64).max(1);
    format!(
        "[tree index age {age}s/{scheduled}s; existing contents are read live \
         and Tofu tool writes are synced; external path/size changes may not \
         yet be reflected]"
    )
}

pub fn rt_index_chunk_env_override(
    has_jobs: bool,
    has_chunk: bool,
    jobs_raw: &str,
    chunk_raw: &str,
) -> ProjectResult<Option<[i64; 2]>> {
    if !has_jobs && !has_chunk {
        return Ok(None);
    }
    let jobs_s = if jobs_raw.is_empty() { "4" } else { jobs_raw };
    let chunk_s = if chunk_raw.is_empty() {
        "1500"
    } else {
        chunk_raw
    };
    let jobs: i64 = jobs_s
        .parse()
        .map_err(|_| ProjectError::value(format!("invalid literal for int(): {jobs_s:?}")))?;
    let cap: i64 = chunk_s
        .parse()
        .map_err(|_| ProjectError::value(format!("invalid literal for int(): {chunk_s:?}")))?;
    Ok(Some([jobs.max(1), cap.clamp(1, 100_000)]))
}

pub fn rt_withheld_from_result(
    limit_reached: bool,
    remainder_complete: bool,
    remainder_total: i64,
    remainder_files: &[Value],
    remainder_capped: bool,
) -> Value {
    if !limit_reached || (remainder_complete && remainder_total == 0) {
        return Value::Null;
    }
    json!({
        "limit_hit": true,
        "total": remainder_total,
        "files": remainder_files,
        "capped": remainder_capped,
    })
}

pub fn rt_check_attachment_error(
    tool: &str,
    path: &str,
    resolved_present: bool,
    resolved_kind: &str,
    has_path: bool,
) -> Value {
    let py_repr = format!("'{}'", path.replace('\\', "\\\\").replace('\'', "\\'"));
    if tool == "image" {
        if !resolved_present {
            return json!({
                "ok": false,
                "text": format!("Error: could not resolve attachment reference {py_repr}. The uploaded file may no longer be available."),
            });
        }
        if resolved_kind != "image" {
            return json!({
                "ok": false,
                "text": format!("Error: reference {py_repr} is a text attachment, not an image; inspect_image only works on images."),
            });
        }
        return json!({"ok": true});
    }
    if !resolved_present {
        return json!({
            "ok": false,
            "code": "video_attachment_unresolved",
            "message": format!("Could not resolve attachment reference {py_repr}."),
            "next_action": "Use the exact att_media_<id> reference shown with the chat attachment; the upload may be deleted or still processing.",
        });
    }
    if resolved_kind != "video" || !has_path {
        let shown_kind = if resolved_kind.is_empty() {
            "non-video"
        } else {
            resolved_kind
        };
        return json!({
            "ok": false,
            "code": "video_not_a_video",
            "message": format!("Reference {py_repr} is a {shown_kind} attachment, not a video."),
            "next_action": "Use inspect_image for image attachments and read_files for documents.",
        });
    }
    json!({"ok": true})
}

// ============================================================================
// 13. project_mod/managed_repository.py
// ============================================================================

pub fn mr_error_payload(kind: &str, root: &str, detail: &str, step: &str) -> Value {
    match kind {
        "failure" => json!({
            "reason": format!("Tofu could not prepare {root} for isolated workers ({detail})."),
            "remedy": "Check that the folder is writable and has free disk space and that Git is installed on the Tofu server, then delegate the work again.",
            "remedy_zh": "请确认该文件夹可写、磁盘空间充足且 Tofu 服务器已安装 Git，然后重新委派。",
            "code": "preparation_failed",
        }),
        "stalled" => json!({
            "reason": format!("The storage holding {root} stopped responding while Tofu prepared it for isolated workers ({step}: {detail})."),
            "remedy": "Check that the project folder is reachable, then delegate the work again; preparation resumes the folder walk where it stopped.",
            "remedy_zh": "请确认项目文件夹所在存储可以访问，然后重新委派；准备工作会从中断处继续。",
            "code": "volume_stalled",
        }),
        "not_local_folder" => json!({
            "reason": format!("Project root {root} is not a local folder."),
            "remedy": "Open a local folder as the project.",
            "remedy_zh": "请将本地文件夹作为项目打开。",
            "code": "not_local_folder",
        }),
        "folder_missing" => json!({
            "reason": format!("Project root {root} is not an existing local directory."),
            "remedy": "Open an existing local folder as the project.",
            "remedy_zh": "请将一个存在的本地文件夹作为项目打开。",
            "code": "folder_missing",
        }),
        "folder_not_writable" => json!({
            "reason": format!("Tofu cannot write to the project folder {root}, so it cannot prepare it for isolated workers."),
            "remedy": "Make the folder writable for Tofu, then delegate the work again.",
            "remedy_zh": "请让 Tofu 对该文件夹有写权限，然后重新委派。",
            "code": "folder_not_writable",
        }),
        "unreadable_git_data" => {
            let trimmed: String = detail.chars().take(300).collect();
            json!({
                "reason": format!("Project root {root} contains Git data that cannot be read ({trimmed})."),
                "remedy": "Open a folder whose Git data is intact as the project.",
                "remedy_zh": "请将 Git 数据完好的文件夹作为项目打开。",
                "code": "unreadable_git_data",
            })
        }
        _ => json!({
            "reason": format!("Tofu could not prepare {root} for isolated workers ({detail})."),
            "remedy": "Delegate the work again.",
            "remedy_zh": "请重新委派。",
            "code": kind,
        }),
    }
}

pub fn mr_build_manifest(
    shared: &[String],
    skipped: &[String],
    baseline: &str,
    large_file_bytes: i64,
    bulk_directory_files: i64,
    nested_projects: Option<&str>,
    shared_folders: &[String],
) -> Value {
    let mut data = Map::new();
    data.insert("version".into(), json!(1));
    data.insert("baseline".into(), json!(baseline));
    data.insert("shared".into(), json!(shared));
    data.insert("skipped".into(), json!(skipped));
    data.insert(
        "policy".into(),
        json!({
            "largeFileBytes": large_file_bytes,
            "bulkDirectoryFiles": bulk_directory_files,
        }),
    );
    if let Some(np) = nested_projects {
        data.insert("nestedProjects".into(), json!(np));
    }
    if !shared_folders.is_empty() {
        data.insert("sharedFolders".into(), json!(shared_folders));
    }
    Value::Object(data)
}

pub fn mr_finalize_boundaries(
    units: &Map<String, Value>,
    projects: &[String],
    project_shares: &Map<String, Value>,
    named_shared: &[String],
    nested_projects: Option<&str>,
) -> Value {
    let named: HashSet<&str> = named_shared.iter().map(String::as_str).collect();
    let covered = |path: &str| -> bool {
        if named.contains(path) {
            return true;
        }
        let mut cur = path;
        while let Some(pos) = cur.rfind('/') {
            cur = &cur[..pos];
            if named.contains(cur) {
                return true;
            }
        }
        false
    };
    let mut shares = units.clone();
    let mut undecided: Vec<String> = Vec::new();
    if nested_projects == Some("shared") {
        for (path, reason) in project_shares {
            if !covered(path) {
                shares.insert(path.clone(), reason.clone());
            }
        }
    } else {
        for path in projects {
            if !covered(path) {
                undecided.push(path.clone());
            }
        }
    }
    json!({"shares": Value::Object(shares), "undecided": undecided})
}

// ============================================================================
// 14. project_mod/modifications.py
// ============================================================================

pub fn mc_check_tail_growth(before: &[Value], after: &[Value]) -> Value {
    if before.len() < 4 || after.len() < 4 {
        return json!({"ok": false});
    }
    if before[0] != after[0] || before[2] != after[2] {
        return json!({"ok": false});
    }
    if before[1] == after[1] {
        return json!({"ok": true, "need_read_tail": false});
    }
    let Some(cur) = after[1].as_array() else {
        return json!({"ok": false});
    };
    if cur.len() < 3 {
        return json!({"ok": false});
    }
    let mut offset = 0i64;
    if let Some(prev) = before[1].as_array() {
        if prev.len() < 3 || cur[0] != prev[0] || cur[1] != prev[1] {
            return json!({"ok": false});
        }
        let cur_size = cur[2].as_i64().unwrap_or(-1);
        let prev_size = prev[2].as_i64().unwrap_or(-1);
        if cur_size < prev_size {
            return json!({"ok": false});
        }
        offset = prev_size;
    }
    json!({
        "ok": true,
        "need_read_tail": true,
        "offset": offset,
        "target_size": cur[2],
        "expected_dev_ino": [cur[0], cur[1]],
    })
}

pub fn mc_dedup_appended_rows(
    before_names: &[String],
    after_names: &[String],
    appended_rows: &[Value],
) -> Value {
    let known: HashSet<&str> = before_names.iter().map(String::as_str).collect();
    let present: HashSet<&str> = after_names.iter().map(String::as_str).collect();
    let slice_id = |name: &str| -> String { name.chars().skip(34).take(32).collect() };
    let known_ids: HashSet<String> = known.iter().map(|n| slice_id(n)).collect();
    let logged_ids: HashSet<Option<&str>> = appended_rows
        .iter()
        .map(|row| row.get("changeId").and_then(Value::as_str))
        .collect();
    for name in &known {
        if !present.contains(name) {
            let cid = slice_id(name);
            if !logged_ids.contains(&Some(cid.as_str())) {
                return json!({"ok": false});
            }
        }
    }
    let filtered_appended: Vec<Value> = appended_rows
        .iter()
        .filter(|row| {
            row.get("changeId")
                .and_then(Value::as_str)
                .map(|c| !known_ids.contains(c))
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    let new_names: Vec<String> = after_names
        .iter()
        .filter(|n| !known.contains(n.as_str()))
        .cloned()
        .collect();
    json!({
        "ok": true,
        "filtered_appended": filtered_appended,
        "new_names": new_names,
    })
}

pub fn mc_dedup_by_change_id(rows: &[Value]) -> Vec<Value> {
    let mut seen: HashSet<Option<String>> = HashSet::new();
    let mut unique = Vec::with_capacity(rows.len());
    for row in rows {
        let cid = row
            .get("changeId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if seen.insert(cid) {
            unique.push(row.clone());
        }
    }
    unique
}

pub fn mc_plan_undo_step(mod_val: &Value, target_exists: bool) -> Value {
    let mod_type = mod_val.get("type").and_then(Value::as_str).unwrap_or("");
    let existed = mod_val
        .get("existed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let has_orig = mod_val
        .as_object()
        .map(|m| m.contains_key("originalContent"))
        .unwrap_or(false);
    let has_rev = mod_val
        .as_object()
        .map(|m| m.contains_key("reversePatch"))
        .unwrap_or(false);
    let action = mod_val.get("action").and_then(Value::as_str);
    match mod_type {
        "write_file" => {
            if !existed {
                if target_exists {
                    json!({"op": "delete"})
                } else {
                    json!({"op": "noop"})
                }
            } else if has_orig && target_exists {
                json!({"op": "restore"})
            } else {
                json!({"op": "refuse", "reason": "No original content available"})
            }
        }
        "apply_diff" => {
            if has_rev && target_exists {
                json!({"op": "reverse_patch"})
            } else {
                json!({"op": "refuse", "reason": "No reverse patch available"})
            }
        }
        "run_command" => {
            if !existed && action != Some("created") {
                json!({"op": "refuse", "reason": "Legacy command record does not prove file creation"})
            } else if !existed {
                if target_exists {
                    json!({"op": "delete_cmd"})
                } else {
                    json!({"op": "already_gone"})
                }
            } else if has_orig {
                json!({"op": "restore_cmd"})
            } else {
                json!({"op": "refuse", "reason": "No original content saved for run_command change"})
            }
        }
        _ => json!({"op": "noop"}),
    }
}

// ============================================================================
// 15. project_mod/branch_landing.py
// ============================================================================

pub fn bl_conflict_plan(partial_tree: &str, stage_records: &[String]) -> Value {
    let mut path_set: BTreeSet<String> = BTreeSet::new();
    for rec in stage_records {
        if let Some((_, p)) = rec.split_once('\t') {
            path_set.insert(p.to_owned());
        }
    }
    let paths: Vec<String> = path_set.into_iter().collect();
    let zero = "0".repeat(partial_tree.len());
    let mut removals = String::new();
    for p in &paths {
        removals.push_str(&format!("0 {zero}\t{p}\0"));
    }
    let mut stage_stdin = String::new();
    for rec in stage_records {
        stage_stdin.push_str(rec);
        stage_stdin.push('\0');
    }
    json!({
        "paths": paths,
        "removals": removals,
        "stage_stdin": stage_stdin,
    })
}

pub fn bl_conflict_advice(all_generated: bool) -> String {
    if all_generated {
        "Only generated files conflict. Merge the current branch into the worktree branch, \
         regenerate these files from the merged sources with their generators (never hand-merge \
         them), run their checks, commit there, then rerun."
            .to_owned()
    } else {
        "Merge the current branch into the worktree branch, resolve and commit there, then rerun."
            .to_owned()
    }
}

pub fn bl_classify_merge_tree(returncode: i64, stdout: &str, stderr: &str) -> Value {
    if returncode == 0 {
        let tree = stdout.split('\0').next().unwrap_or("").trim();
        return json!({"status": "ok", "tree": tree});
    }
    if returncode == 1 {
        let tokens: Vec<String> = stdout
            .split('\0')
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect();
        if tokens.is_empty() {
            return json!({"status": "error", "detail": "git merge-tree reported a conflict with empty output"});
        }
        return json!({
            "status": "conflict",
            "partial_tree": tokens[0].trim(),
            "stage_records": tokens[1..],
        });
    }
    let err_raw = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let lower = err_raw.to_lowercase();
    if lower.contains("unrelated histories") {
        return json!({"status": "unrelated"});
    }
    if returncode == 129 || lower.contains("unknown option") {
        return json!({"status": "unsupported"});
    }
    let clipped: String = err_raw.chars().take(800).collect();
    json!({"status": "error", "detail": format!("git merge-tree failed: {clipped}")})
}

#[allow(clippy::too_many_arguments)]
pub fn bl_verdict_dict(
    status: &str,
    reason: &str,
    regressions: &[String],
    preexisting: &[String],
    flaky: &[String],
    selected: &[String],
    seconds: f64,
    evidence: &str,
) -> Value {
    let chars: Vec<char> = evidence.chars().collect();
    let tail: String = if chars.len() > 4000 {
        chars[chars.len() - 4000..].iter().collect()
    } else {
        evidence.to_owned()
    };
    json!({
        "status": status,
        "reason": reason,
        "regressions": regressions,
        "preexisting": preexisting,
        "flaky": flaky,
        "selected": selected,
        "seconds": seconds,
        "evidence": tail,
    })
}

// ============================================================================
// 16. project_mod/workspace_lease.py
// ============================================================================

pub fn wl_blocking_owners(
    writer_thread: Option<i64>,
    active: &str,
    readers: &[i64],
    file_writers: &[i64],
) -> Vec<Value> {
    if let Some(wt) = writer_thread {
        return vec![json!(["write", wt])];
    }
    if active == "read" {
        return readers.iter().map(|t| json!(["read", t])).collect();
    }
    if !file_writers.is_empty() {
        return file_writers
            .iter()
            .map(|t| json!(["file-write", t]))
            .collect();
    }
    Vec::new()
}

#[allow(clippy::too_many_arguments)]
pub fn wl_build_admission_wait(
    started: f64,
    ended: f64,
    mode: &str,
    domain: &str,
    root_label: &str,
    outcome: &str,
    waiter: &Value,
    call_id: &str,
    round_num: Option<i64>,
    holder: &Value,
    dominant_last: f64,
    waiter_claims: &str,
    holder_claims: &str,
) -> Value {
    let hobj = holder.as_object();
    let has_holder = hobj.map(|m| !m.is_empty()).unwrap_or(false);
    let holder_tool = hobj
        .and_then(|h| h.get("tool"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let holder_task = hobj
        .and_then(|h| h.get("task"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let holder_conv = hobj
        .and_then(|h| h.get("conversation"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let holder_held_ms: Value = if has_holder {
        let since = hobj
            .and_then(|h| h.get("since"))
            .and_then(Value::as_f64)
            .unwrap_or(dominant_last);
        json!((((dominant_last - since) * 1000.0) as i64).max(0))
    } else {
        Value::Null
    };
    let raw_mode = hobj
        .and_then(|h| h.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let queued = hobj
        .and_then(|h| h.get("queued"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let holder_mode = if queued && !raw_mode.is_empty() {
        format!("queued-{raw_mode}")
    } else {
        raw_mode.to_owned()
    };
    let same_owner = hobj
        .and_then(|h| h.get("owner"))
        .and_then(Value::as_str)
        .unwrap_or("")
        == waiter.get("owner").and_then(Value::as_str).unwrap_or("");
    let purpose = hobj
        .and_then(|h| h.get("request"))
        .and_then(|r| r.get("purpose"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let holder_command = if has_holder && same_owner {
        purpose
    } else {
        ""
    };
    json!({
        "started_monotonic": started,
        "ended_monotonic": started.max(ended),
        "mode": mode,
        "lock_domain": domain,
        "lock_root": root_label,
        "outcome": outcome,
        "waiter_tool": waiter.get("tool").and_then(Value::as_str).unwrap_or(""),
        "tool_call_id": call_id,
        "round_num": round_num,
        "holder_tool": holder_tool,
        "holder_task": holder_task,
        "holder_conversation": holder_conv,
        "holder_held_ms": holder_held_ms,
        "waiter_claims": waiter_claims,
        "holder_mode": holder_mode,
        "holder_claims": holder_claims,
        "holder_command": holder_command,
    })
}

// ============================================================================
// 17. project_mod/run_command.py
// ============================================================================

pub fn rc_credential_markers(credential_env: &Map<String, Value>) -> Value {
    let mut keys: Vec<&String> = credential_env.keys().collect();
    keys.sort();
    let mut markers: HashMap<String, String> = HashMap::new();
    for name in keys {
        if let Some(val) = credential_env.get(name).and_then(Value::as_str) {
            if !val.is_empty() && !markers.contains_key(val) {
                markers.insert(val.to_owned(), format!("[redacted credential: {name}]"));
            }
        }
    }
    let (pairs, b64_pairs) = crate::run_cmd_core::credential_pairs(&markers);
    let markers_obj: Map<String, Value> = markers
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    let text_pairs: Vec<Value> = pairs.into_iter().map(|(v, m)| json!([v, m])).collect();
    let b64_pairs: Vec<Value> = b64_pairs.into_iter().map(|(v, m)| json!([v, m])).collect();
    json!({
        "markers": Value::Object(markers_obj),
        "text_pairs": text_pairs,
        "b64_pairs": b64_pairs,
    })
}

pub fn rc_filter_snapshot_targets(
    targets: &[String],
    sep: &str,
    ignore_dirs: &[String],
    extra_ignore: &[String],
    max_depth: usize,
) -> Value {
    let mut sorted = targets.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut ignore_set: HashSet<&str> = ignore_dirs.iter().map(String::as_str).collect();
    for ex in extra_ignore {
        ignore_set.insert(ex.as_str());
    }
    let mut selected: Vec<String> = Vec::new();
    let mut items = Vec::new();
    for rel in sorted {
        if selected
            .iter()
            .any(|p| rel.starts_with(&format!("{p}{sep}")))
        {
            continue;
        }
        selected.push(rel.clone());
        let parts: Vec<&str> = rel.split(sep).collect();
        let depth_exceeded = parts.len().saturating_sub(1) > max_depth;
        let ancestor_ignored = parts[..parts.len().saturating_sub(1)]
            .iter()
            .any(|p| ignore_set.contains(*p));
        let leaf_ignored = parts
            .last()
            .map(|p| ignore_set.contains(*p))
            .unwrap_or(false);
        items.push(json!({
            "relative": rel,
            "parts_len": parts.len(),
            "depth_exceeded": depth_exceeded,
            "ancestor_ignored": ancestor_ignored,
            "leaf_ignored": leaf_ignored,
        }));
    }
    Value::Array(items)
}

// ============================================================================
// 18. Final polish: lanes.py / delivery.py / task_delta_delivery.py helpers
// ============================================================================

pub fn ln_remove_precheck(
    branch: &str,
    trunk: &str,
    tip: &str,
    checkout: Option<&str>,
    is_lane: bool,
    ahead: i64,
    saved: &str,
) -> ProjectResult<()> {
    if tip.is_empty() {
        return Err(ProjectError::runtime(format!(
            "branch {branch} does not exist"
        )));
    }
    let Some(co) = checkout else {
        return Err(ProjectError::runtime(format!(
            "branch {branch} has no lane checkout; give it one with \
             `python3 scripts/lane.py restore {branch}` first"
        )));
    };
    if !is_lane {
        return Err(ProjectError::runtime(format!(
            "branch {branch} is checked out in {co}, which is not a lane"
        )));
    }
    if ahead != 0 {
        let plural = if ahead > 1 { "s" } else { "" };
        let trunk_short = trunk.strip_prefix("refs/heads/").unwrap_or(trunk);
        return Err(ProjectError::runtime(format!(
            "lane {branch} has {ahead} commit{plural} {trunk_short} does not contain; \
             land it with `python3 scripts/git_land.py {branch}`"
        )));
    }
    if !saved.is_empty() {
        let short = &saved[..saved.len().min(12)];
        return Err(ProjectError::runtime(format!(
            "lane {branch} has saved uncommitted work at refs/tofu/lanes/{branch}; \
             inspect it with `git show {short}`"
        )));
    }
    Ok(())
}

pub fn ln_restore_status_message(
    wip: &str,
    recovered: bool,
    wip_parent_matches_tip: bool,
    replayed: Option<&str>,
) -> Value {
    if wip.is_empty() {
        let msg = if recovered {
            "recovered the branch from its saved work; no working tree was saved"
        } else {
            "restored; no uncommitted work was saved"
        };
        return json!({"apply": false, "message": msg});
    }
    let wshort = &wip[..wip.len().min(12)];
    if !wip_parent_matches_tip {
        return json!({
            "apply": false,
            "message": format!(
                "restored; the saved uncommitted work ({wshort}) predates the \
                 branch tip, inspect it with `git show {wshort}`"
            ),
        });
    }
    if let Some(rep) = replayed {
        let rshort = &rep[..rep.len().min(12)];
        return json!({
            "apply": false,
            "message": format!(
                "restored; the saved work ({wshort}) reproduces the tree of \
                 {rshort}, a state this lane already left, so it was not applied"
            ),
        });
    }
    let msg = if recovered {
        "recovered the branch and its saved uncommitted work"
    } else {
        "restored with its saved uncommitted work"
    };
    json!({"apply": true, "message": msg})
}

pub fn ln_cleanup_guard_entry(
    branch: &str,
    checkout: &str,
    checkout_real: &str,
    cwd_real: &str,
    in_skip: bool,
    in_active: bool,
) -> Value {
    let cwd_inside = cwd_real == checkout_real
        || (!checkout_real.is_empty()
            && cwd_real.starts_with(checkout_real)
            && (checkout_real.ends_with('/')
                || cwd_real.as_bytes().get(checkout_real.len()) == Some(&b'/')));
    let reason = if cwd_inside {
        Some("current-checkout")
    } else if in_skip {
        Some("requested")
    } else if in_active {
        Some("active-binding")
    } else {
        None
    };
    match reason {
        Some(r) => json!({"branch": branch, "checkout": checkout, "reason": r}),
        None => Value::Null,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn ln_cleanup_finalize_entry(
    branch: &str,
    checkout: &str,
    outcome: &str,
    wip_unmerged: bool,
    saved_wip: &str,
    wip: &str,
    delete_rc: i64,
    delete_stderr: &str,
) -> Value {
    if outcome == "kept" {
        return json!({
            "bucket": "kept",
            "entry": {"branch": branch, "checkout": checkout, "reason": "retire-kept"},
            "drop_wip": false,
        });
    }
    if wip_unmerged {
        let chosen = if !saved_wip.is_empty() {
            saved_wip
        } else {
            wip
        };
        let short = &chosen[..chosen.len().min(12)];
        let reason = if !saved_wip.is_empty() {
            "unmerged-working-tree"
        } else {
            "unmerged-wip"
        };
        return json!({
            "bucket": "saved",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "wip": short,
                "outcome": outcome,
                "reason": reason,
            },
            "drop_wip": false,
        });
    }
    if delete_rc != 0 {
        let trimmed = delete_stderr.trim();
        let detail: String = trimmed.chars().take(300).collect();
        return json!({
            "bucket": "kept",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "reason": "branch-delete-failed",
                "detail": detail,
            },
            "drop_wip": false,
        });
    }
    json!({
        "bucket": "cleaned",
        "entry": {"branch": branch, "checkout": checkout, "outcome": outcome},
        "drop_wip": !wip.is_empty() || !saved_wip.is_empty(),
    })
}

fn is_final_delivery_state(s: &str) -> bool {
    matches!(s, "delivered" | "preserved" | "superseded")
}

pub fn dlv_settle_phase1(
    row: &Value,
    receipt: &Value,
    frozen: bool,
    identity_matches: bool,
) -> Value {
    let automatic = row
        .get("origin")
        .and_then(|o| o.get("executionMode"))
        .and_then(Value::as_str)
        == Some("isolated-task");
    if frozen && !identity_matches {
        return json!({"action": "raise_changed", "automatic": automatic});
    }
    let rstate = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    if rstate == "working" {
        return json!({"action": "return_receipt", "automatic": automatic});
    }
    if is_final_delivery_state(rstate) {
        let action = if rstate == "delivered" {
            "check_pub_hold"
        } else {
            "return_receipt"
        };
        return json!({"action": action, "automatic": automatic});
    }
    if row.get("state").and_then(Value::as_str) == Some("discarded") {
        return json!({"action": "check_discarded_bg", "automatic": automatic});
    }
    if automatic {
        return json!({"action": "check_automatic_bg", "automatic": automatic});
    }
    json!({"action": "proceed_capture", "automatic": automatic})
}

pub fn dlv_settle_capture_needed(
    row: &Value,
    receipt: &Value,
    automatic: bool,
    recapture_transient: bool,
    failed_capture: bool,
    retry_legacy_capture: bool,
) -> String {
    let row_state = row.get("state").and_then(Value::as_str).unwrap_or("");
    let ckpt = row
        .get("checkpoint_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rckpt = receipt
        .get("checkpointSha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let captured_task = automatic
        && !recapture_transient
        && !failed_capture
        && row_state == "checkpointed"
        && rckpt == ckpt
        && !ckpt.is_empty();
    let skip_state = matches!(
        row_state,
        "ready" | "integrating" | "merged" | "quarantined" | "failed"
    );
    if !captured_task && !skip_state {
        if failed_capture && !retry_legacy_capture {
            return "return_receipt".to_owned();
        }
        return "run_capture".to_owned();
    }
    "skip_capture".to_owned()
}

pub fn dlv_deliver_pre_canonical(
    receipt: &Value,
    identity_matches: bool,
    branch: &str,
    conversation_id: &str,
) -> Value {
    let outcome = receipt
        .get("taskOutcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rstate = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    if outcome != "completed" || is_final_delivery_state(rstate) || rstate == "failed" {
        return json!({"action": "return_receipt"});
    }
    if !identity_matches {
        return json!({
            "action": "save",
            "state": "blocked",
            "phase": "adoption",
            "reason": "checkpoint_changed_during_validation",
        });
    }
    let tref = receipt
        .get("targetRef")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cid = receipt
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tref != branch || cid != conversation_id {
        return json!({
            "action": "save",
            "state": "blocked",
            "phase": "adoption",
            "reason": "target_branch_changed",
        });
    }
    json!({"action": "check_canonical"})
}

pub fn dlv_deliver_post_persist(
    canonical_in_use: bool,
    conflict: &str,
    passed: bool,
    detail: &str,
    head: &str,
) -> Value {
    if canonical_in_use {
        return json!({
            "action": "save",
            "state": "blocked",
            "phase": "adoption",
            "reason": "workspace_busy",
            "headSha": head,
        });
    }
    if !conflict.is_empty() {
        let clip: String = conflict.chars().take(700).collect();
        return json!({
            "action": "save",
            "state": "blocked",
            "phase": "adoption",
            "reason": format!("merge_conflict: {clip}"),
            "headSha": head,
        });
    }
    if !passed {
        let clip: String = detail.chars().take(700).collect();
        return json!({
            "action": "save",
            "state": "failed",
            "phase": "adoption",
            "reason": format!("Gate failed: {clip}"),
            "headSha": head,
        });
    }
    json!({"action": "proceed"})
}

pub fn dlv_retry_admitted(row: &Value, receipt: &Value) -> bool {
    let exec_mode = row
        .get("origin")
        .and_then(|o| o.get("executionMode"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let outcome = receipt
        .get("taskOutcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rstate = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    let row_state = row.get("state").and_then(Value::as_str).unwrap_or("");
    let ckpt = row
        .get("checkpoint_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    exec_mode == "isolated-task"
        && outcome == "completed"
        && !is_final_delivery_state(rstate)
        && row_state != "discarded"
        && !ckpt.is_empty()
}

pub fn tdd_retire_identity_ok(
    latest: &Value,
    workspace_path: &str,
    checkpoint: &str,
    baseline: &str,
) -> bool {
    let origin = latest.get("origin").and_then(Value::as_object);
    let managed = latest
        .get("managed")
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false);
    let dlv_state = origin
        .and_then(|o| o.get("delivery"))
        .and_then(|d| d.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    latest.get("state").and_then(Value::as_str) != Some("discarded")
        && managed
        && latest.get("workspace_path").and_then(Value::as_str) == Some(workspace_path)
        && latest.get("checkpoint_sha").and_then(Value::as_str) == Some(checkpoint)
        && origin
            .and_then(|o| o.get("sourceSnapshot"))
            .and_then(Value::as_str)
            == Some(baseline)
        && dlv_state == "delivered"
}

pub fn tdd_commit_entangled_result(
    branch: &str,
    head: &str,
    conflict: &str,
    evidence: &Value,
) -> Value {
    let clip: String = conflict.chars().take(700).collect();
    let mut out = Map::new();
    out.insert("status".into(), json!("entangled"));
    out.insert("branchRef".into(), json!(branch));
    out.insert("headSha".into(), json!(head));
    out.insert("reason".into(), json!(clip));
    for key in [
        "conflictPaths",
        "conflictPathCount",
        "conflictPathsTruncated",
    ] {
        if let Some(v) = evidence.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    Value::Object(out)
}

// ============================================================================
// 19. segmented.py & tools.py final polish
// ============================================================================

fn seg_record_identity<'a>(field: &str, record: &'a Map<String, Value>) -> Option<&'a str> {
    let key = match field {
        "coordinatorSettlements" => "sourceAttemptId",
        "scopeChanges" => "changeId",
        _ => "id",
    };
    record.get(key).and_then(Value::as_str)
}

pub fn pd_seg_validate_index_page(
    page: &Value,
    after: &str,
    max_rows: usize,
) -> ProjectResult<Value> {
    let Some(arr) = page.as_array() else {
        return Err(ProjectError::value("Invalid dispatch page"));
    };
    if arr.len() > max_rows {
        return Err(ProjectError::value("Invalid dispatch page"));
    }
    let mut cur = after;
    let mut values = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(k) = row.get("key").and_then(Value::as_str) else {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        };
        if k <= cur {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        }
        cur = k;
        values.push(row.get("value").cloned().unwrap_or(Value::Null));
    }
    Ok(json!({"after": cur, "values": values}))
}

pub fn pd_seg_validate_loaded_row(field: &str, ident: &str, row: &Value) -> ProjectResult<Value> {
    let env = row.get("value").and_then(Value::as_object);
    let rec = env.and_then(|e| e.get("record")).and_then(Value::as_object);
    let seq = env.and_then(|e| e.get("sequence")).and_then(Value::as_i64);
    let Some(r) = rec else {
        return Err(ProjectError::value(
            "Dispatch document identity/order changed",
        ));
    };
    if seg_record_identity(field, r) != Some(ident) || seq.map(|s| s < 1).unwrap_or(true) {
        return Err(ProjectError::value(
            "Dispatch document identity/order changed",
        ));
    }
    Ok(Value::Object(r.clone()))
}

pub fn pd_seg_check_indexed_row(
    found: &Value,
    item: &Value,
    budget: Option<&str>,
    source: Option<&str>,
) -> ProjectResult<()> {
    let Some(fobj) = found.as_object() else {
        return Err(ProjectError::value(
            "Dispatch index has dangling/changed evidence",
        ));
    };
    let fseq = fobj
        .get("value")
        .and_then(|v| v.get("sequence"))
        .and_then(Value::as_i64);
    let iseq = item.get("sequence").and_then(Value::as_i64);
    if fseq.is_none() || fseq != iseq {
        return Err(ProjectError::value(
            "Dispatch index has dangling/changed evidence",
        ));
    }
    let deleg = fobj
        .get("value")
        .and_then(|v| v.get("record"))
        .and_then(|r| r.get("request"))
        .and_then(|q| q.get("delegation"))
        .and_then(Value::as_object);
    if let Some(b) = budget {
        let got = deleg
            .and_then(|d| d.get("policy"))
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str);
        if got != Some(b) {
            return Err(ProjectError::value(
                "Dispatch index belongs to another request",
            ));
        }
    }
    if let Some(s) = source {
        let got = deleg
            .and_then(|d| d.get("attemptId"))
            .and_then(Value::as_str);
        if got != Some(s) {
            return Err(ProjectError::value(
                "Dispatch index belongs to another request",
            ));
        }
    }
    Ok(())
}

pub fn pd_seg_check_cohort_count(
    count: i64,
    row: &Value,
    kind: &str,
    source: Option<&str>,
) -> ProjectResult<()> {
    let expected = if row.is_null() {
        Some(0)
    } else {
        row.get("value")
            .and_then(|v| v.get("assignmentCount"))
            .and_then(Value::as_i64)
    };
    if kind == "budget" {
        if expected != Some(count) {
            return Err(ProjectError::value("Request allowance index is incomplete"));
        }
        return Ok(());
    }
    let bad_source = !row.is_null()
        && row
            .get("value")
            .and_then(|v| v.get("sourceAttemptId"))
            .and_then(Value::as_str)
            != source;
    if expected != Some(count) || bad_source {
        return Err(ProjectError::value("Source allowance index is incomplete"));
    }
    Ok(())
}

pub fn pd_seg_collect_dep_fetches(row: &Value, include_policy: bool) -> Value {
    let mut assign_ids: Vec<String> = Vec::new();
    let req = row.get("request").and_then(Value::as_object);
    if let Some(deps) = req
        .and_then(|q| q.get("dependencies"))
        .and_then(Value::as_array)
    {
        for dep in deps {
            if let Some(id) = dep.get("assignmentId").and_then(Value::as_str) {
                assign_ids.push(id.to_owned());
            }
        }
    }
    if let Some(rw_id) = req
        .and_then(|q| q.get("reworkOf"))
        .and_then(|r| r.get("assignmentId"))
        .and_then(Value::as_str)
    {
        assign_ids.push(rw_id.to_owned());
    }
    let mut settlement_id = Value::Null;
    let mut budget_id = Value::Null;
    if include_policy {
        if let Some(deleg) = req
            .and_then(|q| q.get("delegation"))
            .and_then(Value::as_object)
        {
            if let Some(aid) = deleg.get("attemptId").and_then(Value::as_str) {
                settlement_id = json!(aid);
            }
            if let Some(bid) = deleg
                .get("policy")
                .and_then(|p| p.get("requestBudgetId"))
                .and_then(Value::as_str)
            {
                if !bid.is_empty() {
                    budget_id = json!(bid);
                }
            }
        }
    }
    json!({
        "assignments": assign_ids,
        "settlement": settlement_id,
        "budget": budget_id,
    })
}

pub fn pd_seg_validate_discover_row(item: &Value, row: &Value) -> ProjectResult<Value> {
    let env = row.get("value").and_then(Value::as_object);
    let rec = env.and_then(|e| e.get("record")).and_then(Value::as_object);
    let item_id = item.get("id").and_then(Value::as_str);
    let item_seq = item.get("sequence").and_then(Value::as_i64);
    let Some(r) = rec else {
        return Err(ProjectError::value(
            "Dispatch index has dangling/changed evidence",
        ));
    };
    let env_seq = env.and_then(|e| e.get("sequence")).and_then(Value::as_i64);
    if r.get("id").and_then(Value::as_str) != item_id || env_seq.is_none() || env_seq != item_seq {
        return Err(ProjectError::value(
            "Dispatch index has dangling/changed evidence",
        ));
    }
    Ok(Value::Object(r.clone()))
}

pub fn pd_seg_validate_settled_stop(item: &Value, row: &Value) -> ProjectResult<bool> {
    let rec = row
        .get("value")
        .and_then(|v| v.get("record"))
        .and_then(Value::as_object);
    let item_id = item.get("id").and_then(Value::as_str);
    let has_stop = rec
        .and_then(|r| r.get("stopReport"))
        .map(|v| !v.is_null() && v != &Value::Bool(false))
        .unwrap_or(false);
    if rec
        .and_then(|r| r.get("sourceAttemptId"))
        .and_then(Value::as_str)
        != item_id
        || !has_stop
    {
        return Err(ProjectError::value(
            "Dispatch stop report evidence is missing",
        ));
    }
    let has_turn = rec
        .and_then(|r| r.get("reportTurnId"))
        .map(|v| match v {
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            Value::Bool(b) => *b,
            _ => true,
        })
        .unwrap_or(false);
    Ok(has_turn)
}

pub fn pd_seg_ensure_ready_plan(
    current: &Value,
    marker: &Value,
    has_original: bool,
    format_tag: &str,
    fields: &[String],
) -> ProjectResult<Value> {
    if !current.is_null() {
        let cur_dig = current
            .get("value")
            .and_then(|v| v.get("state"))
            .and_then(|s| s.get("legacyDigest"))
            .and_then(Value::as_str);
        let mk_dig = marker.get("digest").and_then(Value::as_str);
        if cur_dig != mk_dig {
            return Err(ProjectError::value("Dispatch migration source changed"));
        }
    }
    let state = if !current.is_null() {
        current
            .get("value")
            .and_then(|v| v.get("state"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        let mut counts = Map::new();
        for f in fields {
            counts.insert(f.clone(), json!(0));
        }
        json!({
            "format": format_tag,
            "phase": "copying",
            "legacyDigest": marker.get("digest").cloned().unwrap_or(Value::Null),
            "nextSequence": 0,
            "copiedRows": 0,
            "counts": counts,
        })
    };
    let revision = current.get("version").and_then(Value::as_i64).unwrap_or(0);
    let phase = state.get("phase").and_then(Value::as_str).unwrap_or("");
    if phase == "copied" {
        return Ok(json!({"action": "finish", "state": state, "revision": revision}));
    }
    if !has_original {
        return Err(ProjectError::value("Dispatch import lost frozen evidence"));
    }
    Ok(json!({"action": "copy", "state": state, "revision": revision}))
}

pub fn tl_classify_read_specs(reads: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(reads.len());
    for (i, spec) in reads.iter().enumerate() {
        if let Some(obj) = spec.as_object() {
            if let Some(path_v) = obj.get("path") {
                out.push(json!({
                    "kind": "dict",
                    "index": i,
                    "path": path_v,
                    "start_line": obj.get("start_line").cloned().unwrap_or(Value::Null),
                    "end_line": obj.get("end_line").cloned().unwrap_or(Value::Null),
                }));
                continue;
            }
        }
        if let Some(s) = spec.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                let preview: String = s.chars().take(80).collect();
                out.push(json!({
                    "kind": "str",
                    "index": i,
                    "path": trimmed,
                    "preview": preview,
                }));
                continue;
            }
        }
        out.push(json!({"kind": "invalid", "index": i}));
    }
    out
}

pub fn ops_compute_diff_batch(content: &str, ops: &[Value]) -> Value {
    let mut current = content.to_owned();
    let mut results: Vec<Value> = Vec::with_capacity(ops.len());
    let mut comp_failures: i64 = 0;
    for op in ops {
        let rel_path = op.get("rel_path").and_then(Value::as_str).unwrap_or("");
        let search = op.get("search").and_then(Value::as_str).unwrap_or("");
        let replace = op.get("replace").and_then(Value::as_str).unwrap_or("");
        let replace_all = op
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let comp = crate::edit_text::compute_diff(&current, rel_path, search, replace, replace_all);
        if comp.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(next) = comp.get("new_content").and_then(Value::as_str) {
                current = next.to_owned();
            }
        } else {
            comp_failures += 1;
        }
        results.push(comp);
    }
    json!({
        "final_content": current,
        "results": results,
        "comp_failures": comp_failures,
    })
}

pub fn tidx_plan_note_write(
    abs_path: &str,
    roots: &[String],
    ignore_rule_files: &[String],
) -> Vec<Value> {
    let sep = std::path::MAIN_SEPARATOR;
    let ignore_set: HashSet<&str> = ignore_rule_files.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for root in roots {
        let prefix = if root.ends_with(sep) {
            root.clone()
        } else {
            format!("{root}{sep}")
        };
        if abs_path != root && !abs_path.starts_with(&prefix) {
            continue;
        }
        let rel_raw = if abs_path == root {
            ".".to_owned()
        } else {
            abs_path[prefix.len()..].to_owned()
        };
        let rel = if sep == '/' {
            rel_raw
        } else {
            rel_raw.replace(sep, "/")
        };
        let base_name = rel.rsplit('/').next().unwrap_or("");
        if ignore_set.contains(base_name) || rel == ".git/info/exclude" {
            out.push(json!({
                "root": root,
                "rel": rel,
                "invalidate": true,
            }));
            break;
        }
        match std::fs::metadata(abs_path) {
            Ok(meta) => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                out.push(json!({
                    "root": root,
                    "rel": rel,
                    "invalidate": false,
                    "remove": false,
                    "size": meta.len() as i64,
                    "mtime": mtime,
                }));
            }
            Err(_) => {
                out.push(json!({
                    "root": root,
                    "rel": rel,
                    "invalidate": false,
                    "remove": true,
                    "size": 0,
                    "mtime": 0,
                }));
            }
        }
    }
    out
}

pub fn ta_parse_admission_timeout(raw: &str) -> ProjectResult<Option<f64>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: f64 = trimmed.parse().map_err(|_| {
        ProjectError::value("TOFU_WORKSPACE_TOOL_WAIT_SECONDS must be nonnegative and finite")
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(ProjectError::value(
            "TOFU_WORKSPACE_TOOL_WAIT_SECONDS must be nonnegative and finite",
        ));
    }
    Ok(Some(val))
}

pub fn sd_resolve_owning_interpreter(
    python: &str,
    prefix: &str,
    pth_name: &str,
    is_nt: bool,
) -> String {
    let prefix_path = Path::new(prefix);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(prefix_path) {
        let mut top: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("lib"))
            .collect();
        top.sort();
        for libdir in top {
            let p = prefix_path.join(&libdir);
            if let Ok(rd2) = std::fs::read_dir(&p) {
                let mut py_dirs: Vec<String> = rd2
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with("python"))
                    .collect();
                py_dirs.sort();
                for pydir in py_dirs {
                    let cand = p.join(&pydir).join("site-packages").join(pth_name);
                    if cand.is_file() {
                        candidates.push(cand);
                    }
                }
            }
        }
    }
    let win_cand = prefix_path.join("Lib").join("site-packages").join(pth_name);
    if win_cand.is_file() {
        candidates.push(win_cand);
    }
    let rel_py = if is_nt {
        "Scripts/python.exe"
    } else {
        "bin/python3"
    };
    for bridge in candidates {
        let Ok(text) = std::fs::read_to_string(&bridge) else {
            continue;
        };
        if let Some(pos) = text.find("addsitedir(") {
            let after = &text[pos + "addsitedir(".len()..];
            let bytes = after.as_bytes();
            if bytes.first() == Some(&b'\'') || bytes.first() == Some(&b'"') {
                let quote = bytes[0];
                if let Some(end) = after[1..].find(quote as char) {
                    let site_dir = &after[1..1 + end];
                    for anc in Path::new(site_dir).ancestors().skip(1) {
                        if anc.join("pyvenv.cfg").is_file() {
                            return anc.join(rel_py).to_string_lossy().into_owned();
                        }
                    }
                }
            }
        }
    }
    python.to_owned()
}

pub fn uf_valid_postimage(value: &Value) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let is_valid_root = |v: Option<&Value>| -> bool {
        let Some(arr) = v.and_then(Value::as_array) else {
            return false;
        };
        arr.len() == 2
            && arr
                .iter()
                .all(|x| !x.is_boolean() && x.as_i64().map(|n| n >= 0).unwrap_or(false))
    };
    match obj.get("kind").and_then(Value::as_str) {
        Some("unavailable") => obj.len() == 1,
        Some("absent") => obj.len() == 2 && is_valid_root(obj.get("root")),
        Some("content") => {
            if obj.len() != 4 || !is_valid_root(obj.get("root")) {
                return false;
            }
            let bytes_ok = obj
                .get("bytes")
                .map(|b| !b.is_boolean() && b.as_i64().map(|n| n >= 0).unwrap_or(false))
                .unwrap_or(false);
            let digest_ok = obj
                .get("digest")
                .and_then(Value::as_str)
                .map(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                })
                .unwrap_or(false);
            bytes_ok && digest_ok
        }
        _ => false,
    }
}

pub fn rr_normalize_paths(raw_paths: &Value, max_chars: usize) -> ProjectResult<Vec<String>> {
    let Some(arr) = raw_paths.as_array() else {
        return Err(ProjectError::value(
            "project_paths must be a non-empty list",
        ));
    };
    if arr.is_empty() {
        return Err(ProjectError::value(
            "project_paths must be a non-empty list",
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr {
        let s = match item {
            Value::Null => String::new(),
            Value::String(st) => st.trim().to_owned(),
            other => other.to_string().trim().to_owned(),
        };
        if s.is_empty() || s.chars().count() > max_chars {
            return Err(ProjectError::value("project_path is required and bounded"));
        }
        if seen.insert(s.clone()) {
            out.push(s);
        }
    }
    Ok(out)
}

pub fn oi_parse_status_result(returncode: i64, stdout: &str, stderr: &str) -> ProjectResult<Value> {
    if returncode != 0 {
        let raw_err = stderr.trim();
        let mut error_kind = String::new();
        let mut message = String::new();
        if !raw_err.is_empty() {
            if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(raw_err) {
                error_kind = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                message = parsed
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }
        let diagnostic = if !message.is_empty() {
            message
        } else if !raw_err.is_empty() {
            raw_err.to_owned()
        } else {
            "tofu-sql-authority integration-status failed".to_owned()
        };
        if error_kind == "FileNotFoundError" {
            return Err(ProjectError::not_found(diagnostic));
        }
        return Err(ProjectError::runtime(diagnostic));
    }
    let payload: Value = serde_json::from_str(stdout)
        .map_err(|e| ProjectError::value(format!("invalid json: {e}")))?;
    let valid = payload.as_object().is_some_and(|o| {
        o.get("rows").and_then(Value::as_array).is_some()
            && o.get("events").and_then(Value::as_array).is_some()
    });
    if !valid {
        return Err(ProjectError::runtime(
            "invalid integration-status response from tofu-sql-authority",
        ));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ln_and_dlv_final_polish() {
        assert!(ln_remove_precheck("feat", "refs/heads/main", "", None, false, 0, "").is_err());
        assert!(
            ln_remove_precheck("feat", "refs/heads/main", "abc", Some("/w"), true, 0, "").is_ok()
        );
        let msg = ln_restore_status_message("abcdef1234567890", false, false, None);
        assert_eq!(msg["apply"], false);
        assert!(msg["message"].as_str().unwrap().contains("abcdef123456"));
        let p1 = dlv_settle_phase1(
            &json!({"state": "checkpointed", "origin": {"executionMode": "isolated-task"}}),
            &json!({"state": "pending"}),
            false,
            true,
        );
        assert_eq!(p1["action"], "check_automatic_bg");
        assert!(tdd_retire_identity_ok(
            &json!({
                "state": "checkpointed",
                "managed": true,
                "workspace_path": "/w",
                "checkpoint_sha": "c1",
                "origin": {"sourceSnapshot": "b1", "delivery": {"state": "delivered"}},
            }),
            "/w",
            "c1",
            "b1"
        ));
    }

    #[test]
    fn test_dep_eval_edge_waiting_and_ready() {
        let row = json!({
            "grant": {"revoked": false, "revision": 2},
            "review": {"resultRevision": 3, "decision": "accept"},
            "publication": {"grantRevision": 2, "resultRevision": 3, "checkpointSha": "abc"},
        });
        let reference = json!({"grantRevision": 2, "resultRevision": 3, "checkpointSha": "abc"});
        let delivery = json!({"status": "delivered", "checkpointSha": "abc"});
        let ws = json!({
            "user_id": 7,
            "state": "active",
            "checkpoint_sha": "abc",
            "origin": {"_adm": {"id": 1}, "delivery": {"checkpointSha": "abc"}},
        });
        assert_eq!(
            pd_dep_eval_edge(
                &row,
                &reference,
                "ready",
                "ready",
                &json!(3),
                true,
                &delivery,
                &ws,
                7,
                &json!({"id": 1}),
                "_adm"
            ),
            ("ready".into(), "ready".into())
        );
    }

    #[test]
    fn test_netcmd_probe_and_epoch() {
        assert_eq!(
            netcmd_proxy_topology_epoch(&["r:g2".into(), "r:g11".into(), "direct".into()]),
            Some(11)
        );
        let r = netcmd_classify_http_probe(
            302,
            "service=git-upload-pack",
            "https://host/login?next=1",
            "text/html",
        );
        assert_eq!(r["kind"], "ok");
        assert_eq!(r["quality"], 1);
    }

    #[test]
    fn test_gs_and_lv_helpers() {
        assert_eq!(
            gs_classify_probe_run(false, false, true, "ERROR: not found: test_x"),
            "pass"
        );
        let attr = lv_classify_attribution(
            &["a".into(), "b".into()],
            &["a".into()],
            Some(&["b".into()]),
            Some(true),
        );
        assert_eq!(attr["status"], "regressed");
        assert_eq!(attr["regressions"], json!(["b"]));
    }

    #[test]
    fn test_cl_entry_of_symlink_sha1() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"target/path");
        let e = cl_entry_of("link", &b64, false, "", true, None, None, false)
            .unwrap()
            .unwrap();
        assert_eq!(e["mode"], "120000");
        assert_eq!(e["oid"].as_str().unwrap().len(), 40);
    }

    #[test]
    fn test_mc_tail_and_undo_plan() {
        let g = mc_check_tail_growth(
            &[json!(1), json!([1, 2, 10]), json!(null), json!([])],
            &[json!(1), json!([1, 2, 25]), json!(null), json!([])],
        );
        assert_eq!(g["ok"], true);
        assert_eq!(g["offset"], 10);
        let plan = mc_plan_undo_step(&json!({"type": "write_file", "existed": false}), true);
        assert_eq!(plan["op"], "delete");
    }
}
