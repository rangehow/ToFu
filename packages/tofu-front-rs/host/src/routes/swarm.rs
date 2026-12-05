//! Native Rust handlers for swarm configuration and durable status read routes
//! (mirrors `routes/api_v1/swarm.py` + `routes/api_v1/agents.py:swarm_status` +
//! `lib/swarm/{registry,persistence,restart_recovery,integration/_state}.py`):
//! - `GET` / `HEAD` `/api/v4/swarm/config`
//! - `GET` / `HEAD` `/api/v4/swarm/status/{task_id}`
//! - `GET` / `HEAD` `/api/v4/agents/swarm/status/{task_id}` (scope `agents:swarm`
//!   enforced by `AuthGate`)
//!
//! The resident owner answers live session reads. A durable session row or
//! exact agent run record can answer when the resident has no matching run.
//!
//! The composed API sends abort and per-agent stop to the authenticated
//! resident execution owner through the native command-control port.

mod control;

use crate::auth::AuthContext;
use crate::routes::{
    is_split_execution, percent_decode_segment, require_owner_id, sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// Exact ordered role list from `lib/swarm/registry.py:AGENT_ROLES`.
const AGENT_ROLES: [&str; 11] = [
    "researcher",
    "coder",
    "analyst",
    "browser",
    "reviewer",
    "writer",
    "general",
    "planner",
    "worker",
    "critic",
    "virtual_user",
];

const SWARM_RUN_RESULT_NAMESPACE: &str = "swarm.run_results.v1";
const SWARM_RUN_RESULT_FORMAT: &str = "tofu.swarm-run-result/v1";

const TERMINAL_SESSION_STATUSES: [&str; 2] = ["terminated", "quarantined:ownerless"];
const RESTART_REASONS: [&str; 6] = [
    "server_restart",
    "server_shutdown",
    "process_restart",
    "process_killed",
    "manual_restart",
    "boot_recovery",
];
const NON_SUCCESS_OUTCOMES: [&str; 5] =
    ["failed", "cancelled", "aborted", "stalled", "interrupted"];

enum SwarmRoute {
    Config,
    UiStatus(String),
    AgentsStatus(String),
    UiAbort(String),
    AgentStop { swarm: String, agent: String },
}

fn match_route(path: &str) -> Option<SwarmRoute> {
    if path == "/api/v4/swarm/config" {
        return Some(SwarmRoute::Config);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/swarm/status/") {
        if !rest.is_empty() && !rest.contains('/') {
            let task_id = percent_decode_segment(rest)?;
            return Some(SwarmRoute::UiStatus(task_id));
        }
        return None;
    }
        if let Some(rest) = path.strip_prefix("/api/v4/swarm/abort/")
        .or_else(|| path.strip_prefix("/api/v4/agents/swarm/abort/"))
    {
        if !rest.is_empty() && !rest.contains('/') {
            return Some(SwarmRoute::UiAbort(percent_decode_segment(rest)?));
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/swarm/runs/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if let [raw_swarm, "agents", raw_agent, "stop"] = parts.as_slice() {
            if !raw_swarm.is_empty() && !raw_agent.is_empty() {
                return Some(SwarmRoute::AgentStop {
                    swarm: percent_decode_segment(raw_swarm)?,
                    agent: percent_decode_segment(raw_agent)?,
                });
            }
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/agents/swarm/status/") {
        if !rest.is_empty() && !rest.contains('/') {
            let task_id = percent_decode_segment(rest)?;
            return Some(SwarmRoute::AgentsStatus(task_id));
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            match_route(path),
            Some(SwarmRoute::UiAbort(_) | SwarmRoute::AgentStop { .. })
        )
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        SwarmRoute::Config => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "available": true,
                    "version": "1.0.0",
                    "roles": AGENT_ROLES,
                }),
                request_id,
            ))
        }
        SwarmRoute::UiStatus(task_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_status(
                routes, method, path, &task_id, query, headers, principal, request_id, true,
            )
            .await
        }
        SwarmRoute::AgentsStatus(task_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_status(
                routes, method, path, &task_id, query, headers, principal, request_id, false,
            )
            .await
        }
        SwarmRoute::UiAbort(task) => {
            if *method == Method::POST && routes.task_execution().is_some() {
                return Some(control::dispatch(routes, method, path, &task, None, principal, request_id).await);
            }
            if *method != Method::POST {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if is_split_execution() || routes.has_execution_activity() {
                return None;
            }
            Some(v4_not_found(method, "Swarm not found", path, request_id))
        }
        SwarmRoute::AgentStop { swarm, agent } => {
            if *method == Method::POST && routes.task_execution().is_some() {
                return Some(control::dispatch(routes, method, path, &swarm, Some(&agent), principal, request_id).await);
            }
            if *method != Method::POST {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if is_split_execution() || routes.has_execution_activity() {
                return None;
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "swarm_agent_not_found",
                "No live swarm agent with this run and agent ID",
                path,
                request_id,
            ))
        }
    }
}

fn parse_status_scope(query: Option<&str>) -> Result<(String, Vec<String>), &'static str> {
    let mut runs = Vec::new();
    let mut agents_raw = Vec::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "run" {
                runs.push(v.into_owned());
            } else if k == "agent" {
                agents_raw.push(v.into_owned());
            }
        }
    }
    if runs.len() > 1
        || (!agents_raw.is_empty() && runs.is_empty())
        || runs.iter().any(|v| v.trim().is_empty())
        || agents_raw.iter().any(|v| v.trim().is_empty())
    {
        return Err(
            "A status probe names at most one non-empty run, and non-empty agents only together with their run",
        );
    }
    let run = runs
        .first()
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let mut seen = HashSet::new();
    let mut agents = Vec::new();
    for raw in agents_raw {
        let trimmed = raw.trim().to_owned();
        if seen.insert(trimmed.clone()) {
            agents.push(trimmed);
        }
    }
    Ok((run, agents))
}

fn parse_positive_i64(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64().filter(|v| *v > 0),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|v| *v > 0),
        _ => None,
    }
}

fn is_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn load_session(routes: &NativeRoutes, swarm_key: &str) -> Option<Map<String, Value>> {
    if swarm_key.is_empty() {
        return None;
    }
    let mut get_payload = Map::new();
    get_payload.insert("swarm_key".to_owned(), Value::String(swarm_key.to_owned()));
    get_payload.insert("include_agents".to_owned(), Value::Bool(false));

    let row_val = routes
        .query("swarm.session.get", get_payload.clone())
        .await
        .ok()?;
    let row = row_val.as_object()?.clone();

    let exact_cut = row.contains_key("checkpoint_writer_epoch");
    let mut cut = Map::new();
    cut.insert("swarm_key".to_owned(), Value::String(swarm_key.to_owned()));
    if exact_cut {
        let owner_id = parse_positive_i64(
            row.get("config")
                .and_then(Value::as_object)
                .and_then(|c| c.get("user_id")),
        )?;
        cut.insert("user_id".to_owned(), Value::from(owner_id));
        if let Some(task_id) = row.get("task_id") {
            cut.insert("expected_task_id".to_owned(), task_id.clone());
        }
        if let Some(updated_at) = row.get("updated_at") {
            cut.insert("expected_updated_at".to_owned(), updated_at.clone());
        }
    }

    let mut agents = Vec::new();
    let mut page_req = cut.clone();
    loop {
        let page_val = routes
            .query("swarm.agents.page", page_req.clone())
            .await
            .ok()?;
        let page = page_val.as_object()?;
        let rows = page.get("agents").and_then(Value::as_array)?;
        let cursor = page.get("next_after_agent_id");
        if exact_cut {
            let token = page.get("snapshot_cut").and_then(Value::as_str)?;
            if !is_hex_64(token) {
                return None;
            }
            if let Some(prev) = cut.get("snapshot_cut").and_then(Value::as_str) {
                if prev != token {
                    return None;
                }
            } else {
                cut.insert("snapshot_cut".to_owned(), Value::String(token.to_owned()));
            }
        }
        agents.extend(rows.iter().cloned());
        let Some(next_cursor) = cursor.and_then(Value::as_str) else {
            break;
        };
        let last_agent_id = rows
            .last()
            .and_then(Value::as_object)
            .and_then(|a| a.get("agent_id"))
            .and_then(Value::as_str);
        if last_agent_id != Some(next_cursor)
            || page_req.get("after_agent_id").and_then(Value::as_str) == Some(next_cursor)
        {
            return None;
        }
        page_req = cut.clone();
        page_req.insert(
            "after_agent_id".to_owned(),
            Value::String(next_cursor.to_owned()),
        );
    }

    if exact_cut {
        let reread = routes.query("swarm.session.get", get_payload).await.ok()?;
        if reread.as_object() != Some(&row) {
            return None;
        }
    }

    let mut snapshot = row;
    snapshot.insert("agents".to_owned(), Value::Array(agents));
    Some(snapshot)
}

async fn restart_source_attempt_interrupted(
    routes: &NativeRoutes,
    session: &Map<String, Value>,
    user_id: i64,
) -> bool {
    let Some(config) = session.get("config").and_then(Value::as_object) else {
        return false;
    };
    if parse_positive_i64(config.get("user_id")) != Some(user_id) {
        return false;
    }
    if session.get("status").and_then(Value::as_str) != Some("running") {
        return false;
    }
    let Some(parent) = config.get("parent_cfg").and_then(Value::as_object) else {
        return false;
    };
    let Some(parent_turn_id) = parent
        .get("_swarmParentTurnId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let Some(parent_attempt_id) = parent
        .get("_swarmParentAttemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };

    let mut attempt_payload = Map::new();
    attempt_payload.insert(
        "attempt_id".to_owned(),
        Value::String(parent_attempt_id.to_owned()),
    );
    attempt_payload.insert("user_id".to_owned(), Value::from(user_id));
    let Ok(source_val) = routes.query("turn.attempt.get", attempt_payload).await else {
        return false;
    };
    let Some(source) = source_val.as_object() else {
        return false;
    };
    let task_id = parent
        .get("_swarmParentTaskId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| session.get("task_id").and_then(Value::as_str))
        .unwrap_or("");
    if source.get("turnId").and_then(Value::as_str) != Some(parent_turn_id)
        || source.get("taskId").and_then(Value::as_str) != Some(task_id)
    {
        return false;
    }

    let Some(conv_id) = session.get("conv_id").and_then(Value::as_str) else {
        return false;
    };
    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    turn_payload.insert(
        "turn_id".to_owned(),
        Value::String(parent_turn_id.to_owned()),
    );
    turn_payload.insert("user_id".to_owned(), Value::from(user_id));
    let Ok(turn_val) = routes.query("turn.get", turn_payload).await else {
        return false;
    };
    let Some(turn) = turn_val.as_object() else {
        return false;
    };
    if turn.get("currentAttemptId").and_then(Value::as_str) != Some(parent_attempt_id) {
        return false;
    }
    let turn_status = turn.get("status").and_then(Value::as_str);
    let source_status = source.get("status").and_then(Value::as_str);
    if turn_status != source_status {
        return false;
    }
    let cause = turn
        .get("settlement")
        .and_then(Value::as_object)
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str);

    let failed = parent
        .get("_swarmRecoveryFailedAttempt")
        .and_then(Value::as_object);
    let failed_empty = failed.is_none_or(Map::is_empty);

    if failed_empty
        && source_status == Some("interrupted")
        && cause.is_some_and(|c| RESTART_REASONS.contains(&c))
    {
        return true;
    }
    if source_status == Some("failed") && cause.is_some_and(|c| !c.is_empty()) {
        if let Some(f) = failed {
            if f.len() == 2
                && f.get("attemptId").and_then(Value::as_str) == Some(parent_attempt_id)
                && f.get("taskId").and_then(Value::as_str) == Some(task_id)
            {
                return true;
            }
        }
    }
    false
}

fn agent_status_counts(agents: &[Value]) -> (usize, usize, usize) {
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
    (running, pending, completed)
}

fn checkpoint_outcome(status: Option<&str>, result: Option<&Map<String, Value>>) -> String {
    let st = status.filter(|s| !s.is_empty()).unwrap_or("unknown");
    if NON_SUCCESS_OUTCOMES.contains(&st) {
        return st.to_owned();
    }
    if st != "completed" {
        return "unknown".to_owned();
    }
    if let Some(res) = result {
        if let Some(rs) = res.get("status").and_then(Value::as_str) {
            if NON_SUCCESS_OUTCOMES.contains(&rs) {
                return rs.to_owned();
            }
        }
        if res
            .get("error_message")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return "failed".to_owned();
        }
        if let Some(rs) = res.get("status").and_then(Value::as_str) {
            if !rs.is_empty() && rs != "completed" {
                return "unknown".to_owned();
            }
        } else if res.get("status").is_some_and(|v| !v.is_null()) {
            return "unknown".to_owned();
        }
    }
    "completed".to_owned()
}

fn run_result_key(owner: i64, swarm_run_id: &str, agent_id: &str) -> String {
    let run_digest = sha256_hex(swarm_run_id.as_bytes());
    let agent_digest = sha256_hex(agent_id.as_bytes());
    format!("{owner}:{run_digest}:{agent_digest}")
}

async fn recorded_run_status(
    routes: &NativeRoutes,
    task_id: &str,
    swarm_run_id: &str,
    agent_ids: &[String],
    owner: i64,
) -> Result<Option<Value>, RouteStorageError> {
    let mut agents = Vec::new();
    for agent_id in agent_ids {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(SWARM_RUN_RESULT_NAMESPACE.to_owned()),
        );
        payload.insert(
            "key".to_owned(),
            Value::String(run_result_key(owner, swarm_run_id, agent_id)),
        );
        payload.insert("user_id".to_owned(), Value::from(owner));
        let raw = routes.query("record.get", payload).await?;
        if raw.is_null() {
            continue;
        }
        let Some(value) = raw
            .as_object()
            .and_then(|r| r.get("value"))
            .and_then(Value::as_object)
        else {
            return Err(RouteStorageError::new(
                "database_integrity",
                "Invalid swarm run result record",
                false,
                None,
                None,
            ));
        };
        if value.get("format").and_then(Value::as_str) != Some(SWARM_RUN_RESULT_FORMAT)
            || value.get("ownerId").and_then(Value::as_i64) != Some(owner)
            || value.get("swarmRunId").and_then(Value::as_str) != Some(swarm_run_id)
            || value.get("agentId").and_then(Value::as_str) != Some(agent_id.as_str())
            || !value.get("result").is_some_and(Value::is_object)
        {
            return Err(RouteStorageError::new(
                "database_integrity",
                "Invalid swarm run result record",
                false,
                None,
                None,
            ));
        }
        let matches_conv = value.get("swarmKey").and_then(Value::as_str) == Some(task_id)
            || value.get("conversationId").and_then(Value::as_str) == Some(task_id);
        if !matches_conv {
            continue;
        }
        let result_obj = value.get("result").and_then(Value::as_object);
        let status = checkpoint_outcome(value.get("status").and_then(Value::as_str), result_obj);
        if status == "unknown" {
            continue;
        }
        let error = result_obj
            .and_then(|r| r.get("error_message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let objective: String = value
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(120)
            .collect();
        agents.push(json!({
            "id": agent_id,
            "role": value.get("role").and_then(Value::as_str).unwrap_or(""),
            "objective": objective,
            "status": status,
            "error": error,
        }));
    }
    if agents.is_empty() {
        return Ok(None);
    }
    let (running, pending, completed) = agent_status_counts(&agents);
    Ok(Some(json!({
        "active": false,
        "known": true,
        "terminated": true,
        "source": "run_record",
        "task_id": task_id,
        "swarm_run_id": swarm_run_id,
        "agents": agents,
        "agent_count": agents.len(),
        "running": running,
        "pending": pending,
        "completed": completed,
    })))
}

fn project_live_status(task_id: &str, live: &Value) -> Value {
    let agents: Vec<_> = live["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|agent| {
            json!({
                "id": agent["agent_id"],
                "role": agent["role"],
                "status": agent["status"],
                "aborted": agent["aborted"],
            })
        })
        .collect();
    let (running, pending, completed) = agent_status_counts(&agents);
    json!({
        "task_id": task_id,
        "swarm_key": live["swarm_id"],
        "swarm_run_id": live["swarm_run_id"],
        "active": live["active"],
        "known": true,
        "terminated": live["terminated"],
        "awaitingContinue": live["awaitingContinue"],
        "source": "live",
        "agents": agents,
        "agent_count": agents.len(),
        "running": running,
        "pending": pending,
        "completed": completed,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
    include_missing_message: bool,
) -> Option<Response<BoxBody>> {
    let Some((principal, owner)) = principal.zip(require_owner_id(principal)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let (swarm_run_id, agent_ids) = match parse_status_scope(query) {
        Ok(scope) => scope,
        Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
    };

    if let Some(execution) = routes.task_execution().cloned() {
        let principal = principal.clone();
        let task = task_id.to_owned();
        let status = tokio::task::spawn_blocking(move || execution.swarm_status(&principal, &task))
            .await;
        match status {
            Ok(Ok(Some(live))) if swarm_run_id.is_empty() || live["swarm_run_id"] == swarm_run_id => {
                return Some(v4_conditional_read_response(
                    method, headers, &project_live_status(task_id, &live), request_id,
                ));
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Some(crate::routes::v4_problem(
                method, error.status, &error.code, &error.title, &error.detail, path, request_id,
            )),
            Err(_) => return Some(crate::routes::v4_service_unavailable(
                method, "The resident execution owner did not confirm the swarm status.",
                path, request_id,
            )),
        }
    }

    let session = load_session(routes, task_id).await;
    let mut persisted_status_val: Option<Value> = None;

    if let Some(row) = session {
        let owner_matches = row
            .get("config")
            .and_then(Value::as_object)
            .and_then(|c| parse_positive_i64(c.get("user_id")))
            == Some(owner);
        if owner_matches {
            let mut agents = Vec::new();
            if let Some(raw_agents) = row.get("agents").and_then(Value::as_array) {
                for a in raw_agents {
                    let Some(a_obj) = a.as_object() else {
                        continue;
                    };
                    let error = a_obj
                        .get("result")
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("error_message"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut st = a_obj
                        .get("status")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("pending")
                        .to_owned();
                    if st == "completed" && !error.is_empty() {
                        st = "failed".to_owned();
                    }
                    let objective: String = a_obj
                        .get("objective")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(120)
                        .collect();
                    agents.push(json!({
                        "id": a_obj.get("agent_id").cloned().unwrap_or(Value::Null),
                        "role": a_obj.get("role").and_then(Value::as_str).unwrap_or(""),
                        "objective": objective,
                        "status": st,
                        "error": error,
                    }));
                }
            }
            let row_status = row.get("status").and_then(Value::as_str).unwrap_or("");
            let row_run_id = row
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let created_at = row.get("created_at").cloned().unwrap_or_else(|| json!(0));

            if row_status == "running" {
                if restart_source_attempt_interrupted(routes, &row, owner).await {
                    for agent in &mut agents {
                        if let Some(obj) = agent.as_object_mut() {
                            if matches!(
                                obj.get("status").and_then(Value::as_str),
                                Some("pending" | "running" | "retrying")
                            ) {
                                obj.insert(
                                    "status".to_owned(),
                                    Value::String("interrupted".to_owned()),
                                );
                            }
                        }
                    }
                    let (running, pending, completed) = agent_status_counts(&agents);
                    persisted_status_val = Some(json!({
                        "active": false,
                        "known": true,
                        "terminated": false,
                        "awaitingContinue": true,
                        "recoveryReason": "server_restart",
                        "source": "persisted",
                        "task_id": task_id,
                        "swarm_key": task_id,
                        "swarm_run_id": row_run_id,
                        "agents": agents,
                        "agent_count": agents.len(),
                        "created_at": created_at,
                        "running": running,
                        "pending": pending,
                        "completed": completed,
                    }));
                } else {
                    // Check if a live execution worker holds this swarm; if so,
                    // proxy to Python for live in-memory progress.
                    let conv_id = row.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    let mut live_ids = vec![task_id];
                    if !row_run_id.is_empty() {
                        live_ids.push(row_run_id.as_str());
                    }
                    if !conv_id.is_empty() {
                        live_ids.push(conv_id);
                    }
                    if has_live_worker_job(routes, owner, &live_ids).await {
                        return None;
                    }
                    persisted_status_val = Some(json!({
                        "active": Value::Null,
                        "known": false,
                        "persisted_status": row.get("status").cloned().unwrap_or(Value::Null),
                        "task_id": task_id,
                        "swarm_run_id": row_run_id,
                        "agents": agents,
                        "agent_count": agents.len(),
                    }));
                }
            } else if TERMINAL_SESSION_STATUSES.contains(&row_status) {
                persisted_status_val = Some(json!({
                    "active": false,
                    "known": true,
                    "terminated": true,
                    "source": "persisted",
                    "task_id": task_id,
                    "swarm_run_id": row_run_id,
                    "agents": agents,
                    "agent_count": agents.len(),
                    "created_at": created_at,
                }));
            } else {
                persisted_status_val = Some(json!({
                    "active": Value::Null,
                    "known": false,
                    "persisted_status": row.get("status").cloned().unwrap_or(Value::Null),
                    "task_id": task_id,
                    "swarm_run_id": row_run_id,
                    "agents": agents,
                    "agent_count": agents.len(),
                }));
            }
        }
    }

    let answers = |status: &Option<Value>| -> bool {
        let Some(val) = status else {
            return false;
        };
        swarm_run_id.is_empty()
            || val.get("swarm_run_id").and_then(Value::as_str) == Some(swarm_run_id.as_str())
    };

    let answer = if answers(&persisted_status_val) {
        persisted_status_val
    } else if swarm_run_id.is_empty() || agent_ids.is_empty() {
        None
    } else {
        match recorded_run_status(routes, task_id, &swarm_run_id, &agent_ids, owner).await {
            Ok(result) => result,
            Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
        }
    };

    let data = match answer {
        Some(value) => value,
        None if include_missing_message => json!({
            "active": Value::Null,
            "known": false,
            "message": "No swarm record for this task",
        }),
        None => json!({
            "active": Value::Null,
            "known": false,
        }),
    };
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}
