//! Native Rust handlers for swarm configuration and durable status read routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-orchestration/src/{registry,persistence,restart_recovery,integration/_state}.py`):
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
    is_split_execution, percent_decode_segment, require_owner_id, v4_bad_request,
    v4_conditional_read_response, v4_not_found, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use tofu_storage_client::swarm_archive;

/// Exact ordered role list from `packages/tofu-orchestration/src`.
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
    if let Some(rest) = path
        .strip_prefix("/api/v4/swarm/abort/")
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

fn swarm_runtime_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "swarm_runtime_unavailable",
        "This swarm control needs the resident swarm runtime",
        path,
        request_id,
    )
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, principal, request_id,
    ))
}

async fn handle_inner(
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
                return Some(
                    control::dispatch(routes, method, path, &task, None, principal, request_id)
                        .await,
                );
            }
            if *method != Method::POST {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if is_split_execution() {
                return Some(swarm_runtime_unavailable(method, path, request_id));
            }
            Some(v4_not_found(method, "Swarm not found", path, request_id))
        }
        SwarmRoute::AgentStop { swarm, agent } => {
            if *method == Method::POST && routes.task_execution().is_some() {
                return Some(
                    control::dispatch(
                        routes,
                        method,
                        path,
                        &swarm,
                        Some(&agent),
                        principal,
                        request_id,
                    )
                    .await,
                );
            }
            if *method != Method::POST {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if is_split_execution() {
                return Some(swarm_runtime_unavailable(method, path, request_id));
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

async fn load_session(
    routes: &NativeRoutes,
    swarm_key: &str,
    owner: i64,
) -> Option<Map<String, Value>> {
    if swarm_key.is_empty() {
        return None;
    }
    let mut get_payload = Map::new();
    get_payload.insert("swarm_key".to_owned(), Value::String(swarm_key.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner));
    get_payload.insert("include_agents".to_owned(), Value::Bool(false));

    let row_val = routes
        .query("swarm.session.get", get_payload.clone())
        .await
        .ok()?;
    let row = row_val.as_object()?.clone();

    let stored_owner = row
        .get("config")
        .and_then(Value::as_object)
        .and_then(|config| parse_positive_i64(config.get("user_id")));
    if stored_owner != Some(owner) {
        return None;
    }

    let exact_cut = row.contains_key("checkpoint_writer_epoch")
        || routes.route_store().bound_sqlite_owner().is_some();
    let mut cut = Map::new();
    cut.insert("swarm_key".to_owned(), Value::String(swarm_key.to_owned()));
    cut.insert("user_id".to_owned(), Value::from(owner));
    if exact_cut {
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

async fn recorded_run_status(
    routes: &NativeRoutes,
    task_id: &str,
    swarm_run_id: &str,
    agent_ids: &[String],
    owner: i64,
) -> Result<Option<Value>, RouteStorageError> {
    if agent_ids.is_empty() {
        return Ok(None);
    }
    let payloads: Vec<Map<String, Value>> = agent_ids
        .iter()
        .map(|agent_id| {
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(swarm_archive::NAMESPACE.to_owned()),
            );
            payload.insert(
                "key".to_owned(),
                Value::String(swarm_archive::key(owner, swarm_run_id, agent_id)),
            );
            payload.insert("user_id".to_owned(), Value::from(owner));
            payload
        })
        .collect();
    let rows = routes.query_many("record.get", payloads).await?;
    let mut preloaded = std::collections::HashMap::with_capacity(agent_ids.len());
    for (agent_id, raw) in agent_ids.iter().zip(rows) {
        preloaded.insert((swarm_run_id.to_owned(), agent_id.clone()), raw);
    }
    recorded_run_status_from_records(task_id, swarm_run_id, agent_ids, owner, &preloaded)
}

fn recorded_run_status_from_records(
    task_id: &str,
    swarm_run_id: &str,
    agent_ids: &[String],
    owner: i64,
    preloaded: &std::collections::HashMap<(String, String), Value>,
) -> Result<Option<Value>, RouteStorageError> {
    let mut agents = Vec::new();
    for agent_id in agent_ids {
        let Some(raw) = preloaded.get(&(swarm_run_id.to_owned(), agent_id.clone())) else {
            continue;
        };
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
        if !swarm_archive::matches_identity(value, owner, swarm_run_id, agent_id) {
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
        let principal_for_call = principal.clone();
        let task = task_id.to_owned();
        let status =
            crate::spawn_blocking(move || execution.swarm_status(&principal_for_call, &task)).await;
        match status {
            Ok(Ok(Some(live)))
                if swarm_run_id.is_empty() || live["swarm_run_id"] == swarm_run_id =>
            {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &project_live_status(task_id, &live),
                    request_id,
                ));
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) if error.status == StatusCode::NOT_FOUND => {
                // Reject explicit cross-tenant mismatches against the bound
                // storage partition; otherwise fall back cleanly to durable
                // storage when the live resident lookup reports not-found.
                let bound_tenant = routes.store.bound_tenant_id().map(|id| id.to_string());
                let explicit_tenant = principal
                    .tenant_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(req_tenant), Some(authority_tenant)) = (explicit_tenant, bound_tenant)
                {
                    if req_tenant != authority_tenant {
                        return Some(crate::routes::v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        ));
                    }
                }
            }
            Ok(Err(error)) => {
                return Some(crate::routes::v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ))
            }
            Err(_) => {
                return Some(crate::routes::v4_service_unavailable(
                    method,
                    "The resident execution owner did not confirm the swarm status.",
                    path,
                    request_id,
                ))
            }
        }
    }

    let session = load_session(routes, task_id, owner).await;
    let mut persisted_status_val: Option<Value> = None;

    if let Some(row) = session {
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

fn unwrap_swarm_lookup_payload(map: &Map<String, Value>) -> Option<&Map<String, Value>> {
    let is_payload = |m: &Map<String, Value>| {
        m.get("swarm_key").is_some()
            || m.get("swarmKey").is_some()
            || m.get("agents").is_some()
            || m.get("spawned").is_some()
            || m.get("swarm_run_id").is_some()
            || m.get("task_id").is_some()
    };
    if is_payload(map) {
        return Some(map);
    }
    let is_v2 = map.get("contractVersion").and_then(Value::as_str) == Some("tofu.tool-result/v2")
        || (map.get("contractVersion").is_none() && map.get("summary").is_some());
    if !is_v2 {
        return Some(map);
    }
    map.get("items")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .filter_map(Value::as_object)
                .find(|item| is_payload(item))
        })
}

fn swarm_round_lookup_keys(round: &Map<String, Value>) -> Option<(String, String, Vec<String>)> {
    let tool_name = round.get("toolName").and_then(Value::as_str)?;
    if !matches!(tool_name, "spawn_agents" | "wait_agents") {
        return None;
    }
    let result_obj = round.get("result").and_then(Value::as_object);
    let content_obj = result_obj
        .and_then(|r| r.get("content"))
        .and_then(Value::as_object)
        .or_else(|| round.get("toolContent").and_then(Value::as_object));
    let parsed_content: Option<Value>;
    let content_obj = match content_obj {
        Some(obj) => Some(obj),
        None => {
            let raw = result_obj
                .and_then(|r| r.get("content"))
                .and_then(Value::as_str)
                .or_else(|| round.get("toolContent").and_then(Value::as_str))?;
            if raw.trim_start().starts_with('{') {
                parsed_content = serde_json::from_str::<Value>(raw).ok();
                parsed_content.as_ref().and_then(Value::as_object)
            } else {
                None
            }
        }
    }
    .and_then(unwrap_swarm_lookup_payload);
    let non_empty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    // Prefer the session key persisted in the tool result. The spawning round's
    // `taskId` is the producing attempt, not the Swarm session key.
    let task_id = non_empty(content_obj.and_then(|c| c.get("swarm_key")))
        .or_else(|| non_empty(content_obj.and_then(|c| c.get("swarmKey"))))
        .or_else(|| non_empty(round.get("_swarmKey")))
        .or_else(|| non_empty(round.get("taskId")))
        .or_else(|| non_empty(content_obj.and_then(|c| c.get("task_id"))))?;
    let swarm_run_id = content_obj
        .and_then(|c| {
            c.get("swarm_run_id")
                .or_else(|| c.get("swarmRunId"))
                .or_else(|| c.get("run_id"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let mut agent_ids: Vec<String> = Vec::new();
    if let Some(arr) = content_obj
        .and_then(|c| {
            c.get("agents")
                .or_else(|| c.get("spawned"))
                .or_else(|| c.get("agent_ids"))
        })
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(id) = item
                .as_str()
                .or_else(|| {
                    item.as_object()
                        .and_then(|o| o.get("id").or_else(|| o.get("agent_id")))
                        .and_then(Value::as_str)
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !agent_ids.iter().any(|existing| existing == id) {
                    agent_ids.push(id.to_owned());
                }
            }
        }
    }
    Some((task_id, swarm_run_id, agent_ids))
}

/// Batch-hydrate authoritative server-persisted or live `_swarmSnapshot` onto
/// `spawn_agents` / `wait_agents` rounds across an entire slice of Turns (used
/// by `/sync` and `/turns/history`), deduplicating live/session lookups and
/// fetching all archive `record.get` entries in one `query_many_results` batch
/// instead of nested `Turns × Rounds × Agents` sequential RPCs.
pub(crate) async fn hydrate_turns_swarm_snapshots(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    turns: &mut [Value],
) {
    struct RoundLookup {
        turn_idx: usize,
        round_idx: usize,
        call_id: String,
        task_id: String,
        swarm_run_id: String,
        agent_ids: Vec<String>,
    }

    let mut lookups: Vec<RoundLookup> = Vec::new();
    for (turn_idx, turn) in turns.iter().enumerate() {
        let Some(rounds) = turn
            .get("projection")
            .and_then(|p| p.get("toolRounds"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (round_idx, round) in rounds.iter().enumerate() {
            let Some(round_obj) = round.as_object() else {
                continue;
            };
            let already_settled = round_obj
                .get("_swarmSnapshot")
                .and_then(Value::as_object)
                .is_some_and(|snap| {
                    snap.get("known").and_then(Value::as_bool) == Some(true)
                        && snap.get("active").and_then(Value::as_bool) == Some(false)
                });
            if already_settled {
                continue;
            }
            if let Some((task_id, swarm_run_id, agent_ids)) = swarm_round_lookup_keys(round_obj) {
                let call_id = round_obj
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                lookups.push(RoundLookup {
                    turn_idx,
                    round_idx,
                    call_id,
                    task_id,
                    swarm_run_id,
                    agent_ids,
                });
            }
        }
    }
    if lookups.is_empty() {
        return;
    }

    // Deduplicate per-`task_id` live and persisted session checks across all turns/rounds.
    let mut live_by_task: std::collections::HashMap<String, Option<Value>> =
        std::collections::HashMap::new();
    let mut session_by_task: std::collections::HashMap<String, Option<Map<String, Value>>> =
        std::collections::HashMap::new();
    let mut unique_tasks: Vec<String> = Vec::new();
    for lookup in &lookups {
        if !lookup.task_id.is_empty() && !live_by_task.contains_key(&lookup.task_id) {
            live_by_task.insert(lookup.task_id.clone(), None);
            unique_tasks.push(lookup.task_id.clone());
        }
    }
    if let (Some(execution), Some(principal)) = (routes.task_execution().cloned(), principal) {
        let p = principal.clone();
        let tasks = unique_tasks.clone();
        if let Ok(results) = crate::spawn_blocking(move || {
            tasks
                .into_iter()
                .map(|tid| {
                    let live = execution.swarm_status(&p, &tid).ok().flatten();
                    (tid, live)
                })
                .collect::<Vec<_>>()
        })
        .await
        {
            for (tid, live) in results {
                live_by_task.insert(tid, live);
            }
        }
    }

    // Identify which lookups still need persisted session / archive records.
    let mut resolved: Vec<Option<Value>> = vec![None; lookups.len()];
    let mut session_tasks_needed: Vec<String> = Vec::new();
    let mut session_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (pos, lookup) in lookups.iter().enumerate() {
        if let Some(Some(live)) = live_by_task.get(&lookup.task_id) {
            if lookup.swarm_run_id.is_empty() || live["swarm_run_id"] == lookup.swarm_run_id {
                let mut proj = project_live_status(&lookup.task_id, live);
                if let Some(obj) = proj.as_object_mut() {
                    let is_active = obj.get("active").and_then(Value::as_bool) == Some(true);
                    obj.insert("settled".to_owned(), Value::Bool(!is_active));
                }
                resolved[pos] = Some(proj);
                continue;
            }
        }
        if !lookup.task_id.is_empty() && session_seen.insert(lookup.task_id.clone()) {
            session_tasks_needed.push(lookup.task_id.clone());
        }
    }

    // Batch-check `swarm.session.get` headers across all unresolved unique task_ids so
    // non-existent sessions never issue serial RPCs; only load agent pages for present sessions.
    if !session_tasks_needed.is_empty() {
        let session_payloads: Vec<Map<String, Value>> = session_tasks_needed
            .iter()
            .map(|tid| {
                let mut p = Map::new();
                p.insert("swarm_key".to_owned(), Value::String(tid.clone()));
                p.insert("user_id".to_owned(), Value::from(owner));
                p.insert("include_agents".to_owned(), Value::Bool(false));
                p
            })
            .collect();
        let header_results = routes
            .query_many_results("swarm.session.get", session_payloads)
            .await;
        for (tid, header_res) in session_tasks_needed.into_iter().zip(header_results) {
            let exists = matches!(header_res, Ok(Value::Object(_)));
            if exists {
                let loaded = load_session(routes, &tid, owner).await;
                session_by_task.insert(tid, loaded);
            } else {
                session_by_task.insert(tid, None);
            }
        }
    }

    // Resolve from preloaded persisted sessions, and collect all remaining archive
    // `(swarm_run_id, agent_id)` keys to fetch in ONE single `record.get` batch!
    let mut archive_keys: Vec<(String, String)> = Vec::new();
    let mut archive_seen: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for (pos, lookup) in lookups.iter().enumerate() {
        if resolved[pos].is_some() {
            continue;
        }
        if let Some(Some(row)) = session_by_task.get(&lookup.task_id) {
            if let Some(snap) = project_persisted_session_snapshot(
                routes,
                owner,
                &lookup.task_id,
                &lookup.swarm_run_id,
                row,
            )
            .await
            {
                resolved[pos] = Some(snap);
                continue;
            }
        }
        if !lookup.swarm_run_id.is_empty() {
            for agent_id in &lookup.agent_ids {
                let pair = (lookup.swarm_run_id.clone(), agent_id.clone());
                if archive_seen.insert(pair.clone()) {
                    archive_keys.push(pair);
                }
            }
        }
    }

    if !archive_keys.is_empty() {
        let payloads: Vec<Map<String, Value>> = archive_keys
            .iter()
            .map(|(run_id, agent_id)| {
                let mut p = Map::new();
                p.insert(
                    "namespace".to_owned(),
                    Value::String(swarm_archive::NAMESPACE.to_owned()),
                );
                p.insert(
                    "key".to_owned(),
                    Value::String(swarm_archive::key(owner, run_id, agent_id)),
                );
                p.insert("user_id".to_owned(), Value::from(owner));
                p
            })
            .collect();
        let results = routes.query_many_results("record.get", payloads).await;
        let mut preloaded: std::collections::HashMap<(String, String), Value> =
            std::collections::HashMap::with_capacity(archive_keys.len());
        for (pair, res) in archive_keys.into_iter().zip(results) {
            if let Ok(val) = res {
                preloaded.insert(pair, val);
            }
        }
        for (pos, lookup) in lookups.iter().enumerate() {
            if resolved[pos].is_some()
                || lookup.swarm_run_id.is_empty()
                || lookup.agent_ids.is_empty()
            {
                continue;
            }
            if let Ok(Some(mut recorded)) = recorded_run_status_from_records(
                &lookup.task_id,
                &lookup.swarm_run_id,
                &lookup.agent_ids,
                owner,
                &preloaded,
            ) {
                if let Some(obj) = recorded.as_object_mut() {
                    let is_active = obj.get("active").and_then(Value::as_bool) == Some(true);
                    obj.insert("settled".to_owned(), Value::Bool(!is_active));
                }
                resolved[pos] = Some(recorded);
            }
        }
    }

    // Apply hydrated snapshots back onto each Turn's `toolRounds` and `segments[]._round`.
    let mut by_turn: std::collections::HashMap<
        usize,
        (
            Vec<(usize, Value)>,
            std::collections::HashMap<String, Value>,
        ),
    > = std::collections::HashMap::new();
    for (lookup, snap_opt) in lookups.into_iter().zip(resolved) {
        let Some(snapshot) = snap_opt else {
            continue;
        };
        let entry = by_turn.entry(lookup.turn_idx).or_default();
        if !lookup.call_id.is_empty() {
            entry.1.insert(lookup.call_id, snapshot.clone());
        }
        entry.0.push((lookup.round_idx, snapshot));
    }
    for (turn_idx, (hydrated_by_idx, hydrated_by_call)) in by_turn {
        let Some(projection) = turns[turn_idx]
            .get_mut("projection")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(Value::Array(rounds)) = projection.get_mut("toolRounds") {
            for (idx, snapshot) in hydrated_by_idx {
                if let Some(round_obj) = rounds.get_mut(idx).and_then(Value::as_object_mut) {
                    round_obj.insert("_swarmSnapshot".to_owned(), snapshot);
                }
            }
        }
        if !hydrated_by_call.is_empty() {
            if let Some(Value::Array(segments)) = projection.get_mut("segments") {
                for seg in segments.iter_mut() {
                    let Some(seg_obj) = seg.as_object_mut() else {
                        continue;
                    };
                    if seg_obj.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let call_id = seg_obj
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if let Some(snapshot) = hydrated_by_call.get(&call_id) {
                        if let Some(round_obj) =
                            seg_obj.get_mut("_round").and_then(Value::as_object_mut)
                        {
                            round_obj.insert("_swarmSnapshot".to_owned(), snapshot.clone());
                        }
                    }
                }
            }
        }
    }
}

async fn project_persisted_session_snapshot(
    routes: &NativeRoutes,
    owner: i64,
    task_id: &str,
    swarm_run_id: &str,
    row: &Map<String, Value>,
) -> Option<Value> {
    let row_run_id = row
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !(swarm_run_id.is_empty() || row_run_id == swarm_run_id) {
        return None;
    }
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
    let created_at = row.get("created_at").cloned().unwrap_or_else(|| json!(0));
    if row_status == "running" && restart_source_attempt_interrupted(routes, row, owner).await {
        for agent in &mut agents {
            if let Some(obj) = agent.as_object_mut() {
                if matches!(
                    obj.get("status").and_then(Value::as_str),
                    Some("pending" | "running" | "retrying")
                ) {
                    obj.insert("status".to_owned(), Value::String("interrupted".to_owned()));
                }
            }
        }
        let (running, pending, completed) = agent_status_counts(&agents);
        return Some(json!({
            "active": false,
            "known": true,
            "settled": true,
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
    }
    if TERMINAL_SESSION_STATUSES.contains(&row_status) || !agents.is_empty() {
        let (running, pending, completed) = agent_status_counts(&agents);
        return Some(json!({
            "active": row_status == "running",
            "known": true,
            "settled": row_status != "running",
            "terminated": TERMINAL_SESSION_STATUSES.contains(&row_status),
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
    }
    None
}

/// Hydrate authoritative server-persisted or live `_swarmSnapshot` onto
/// `spawn_agents` / `wait_agents` rounds in a Turn projection (mirroring onto
/// `segments[]._round`) so the frontend renders settled swarm state directly
/// without cross-round stitching or stuck-swarm self-rescue polling.
pub(crate) async fn hydrate_turn_swarm_snapshots(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    owner: i64,
    turn: &mut Value,
) {
    hydrate_turns_swarm_snapshots(routes, principal, owner, std::slice::from_mut(turn)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct CountingSwarmStore {
        records: HashMap<String, Value>,
        single_queries: AtomicUsize,
        batch_calls: Mutex<Vec<(String, usize)>>,
    }

    impl ApiStoragePort for CountingSwarmStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.single_queries.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }

        fn query_many_results(
            &self,
            operation: &str,
            payloads: Vec<Map<String, Value>>,
        ) -> Vec<Result<Value, RouteStorageError>> {
            self.batch_calls
                .lock()
                .unwrap()
                .push((operation.to_owned(), payloads.len()));
            payloads
                .into_iter()
                .map(|payload| match operation {
                    "swarm.session.get" => Ok(Value::Null),
                    "record.get" => {
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        Ok(self.records.get(key).cloned().unwrap_or(Value::Null))
                    }
                    _ => Ok(Value::Null),
                })
                .collect()
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn hydrate_turns_swarm_snapshots_batches_sessions_and_archive_records_across_turns() {
        let owner = 7_i64;
        let mut records = HashMap::new();
        let mut turns = Vec::new();
        for t in 0..4 {
            let mut rounds = Vec::new();
            let mut segments = Vec::new();
            for r in 0..2 {
                let task_id = format!("swarm:{owner}:conv-{t}");
                let run_id = format!("run-{t}-{r}");
                let call_id = format!("call-{t}-{r}");
                let mut spawned = Vec::new();
                for a in 0..3 {
                    let agent_id = format!("agent-{a}");
                    spawned
                        .push(json!({"agent_id": agent_id, "role": "coder", "status": "pending"}));
                    let rec_key = swarm_archive::key(owner, &run_id, &agent_id);
                    records.insert(
                        rec_key,
                        json!({
                            "value": {
                                "format": swarm_archive::FORMAT,
                                "ownerId": owner,
                                "swarmRunId": run_id,
                                "agentId": agent_id,
                                "swarmKey": task_id,
                                "role": "coder",
                                "objective": "implement optimization",
                                "status": "completed",
                                "result": {"status": "completed"}
                            }
                        }),
                    );
                }
                let round = json!({
                    "toolCallId": call_id,
                    "toolName": "spawn_agents",
                    "taskId": task_id,
                    "toolContent": {
                        "ok": true,
                        "swarm_key": task_id,
                        "swarm_run_id": run_id,
                        "spawned": spawned,
                    }
                });
                rounds.push(round.clone());
                segments.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "_round": round,
                }));
            }
            turns.push(json!({
                "turnId": format!("turn-{t}"),
                "projection": {
                    "toolRounds": rounds,
                    "segments": segments,
                }
            }));
        }

        let store = Arc::new(CountingSwarmStore {
            records,
            single_queries: AtomicUsize::new(0),
            batch_calls: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        hydrate_turns_swarm_snapshots(&routes, None, owner, &mut turns).await;

        assert_eq!(
            store.single_queries.load(Ordering::SeqCst),
            0,
            "multi-turn swarm hydration must not issue serial single queries"
        );
        let batches = store.batch_calls.lock().unwrap().clone();
        assert_eq!(
            batches,
            vec![
                ("swarm.session.get".to_owned(), 4),
                ("record.get".to_owned(), 24),
            ],
            "expected exactly 1 deduplicated session batch (4 unique tasks) + 1 archive batch (24 agent records)"
        );

        for turn in &turns {
            let rounds = turn["projection"]["toolRounds"].as_array().unwrap();
            let segments = turn["projection"]["segments"].as_array().unwrap();
            for r in 0..2 {
                let snap = &rounds[r]["_swarmSnapshot"];
                assert_eq!(snap["source"], "run_record");
                assert_eq!(snap["settled"], true);
                assert_eq!(snap["agent_count"], 3);
                assert_eq!(snap["completed"], 3);
                assert_eq!(segments[r]["_round"]["_swarmSnapshot"], *snap);
            }
        }
    }

    #[test]
    fn swarm_round_lookup_prefers_tool_swarm_key_and_reads_spawned_roster() {
        let round = json!({
            "toolName": "spawn_agents",
            "taskId": "conversation-attempt:producer",
            "toolContent": {
                "ok": true,
                "swarm_key": "swarm:1:conv-a",
                "swarm_run_id": "run-123",
                "spawned": [
                    {"agent_id": "coder-1", "role": "coder", "status": "pending"},
                    {"agent_id": "verifier-1", "role": "verifier", "status": "pending"}
                ]
            }
        });
        let (task_id, run_id, agents) =
            swarm_round_lookup_keys(round.as_object().unwrap()).expect("lookup keys");
        assert_eq!(task_id, "swarm:1:conv-a");
        assert_eq!(run_id, "run-123");
        assert_eq!(agents, vec!["coder-1".to_owned(), "verifier-1".to_owned()]);
    }

    #[test]
    fn swarm_round_lookup_supports_legacy_agents_and_v2_envelope() {
        let round = json!({
            "toolName": "wait_agents",
            "taskId": "conversation-attempt:producer",
            "toolContent": {
                "contractVersion": "tofu.tool-result/v2",
                "summary": "waited",
                "items": [{
                    "swarm_key": "swarm:1:conv-b",
                    "swarm_run_id": "run-legacy",
                    "agents": [{"id": "a1"}, {"agent_id": "a2"}]
                }]
            }
        });
        let (task_id, run_id, agents) =
            swarm_round_lookup_keys(round.as_object().unwrap()).expect("lookup keys");
        assert_eq!(task_id, "swarm:1:conv-b");
        assert_eq!(run_id, "run-legacy");
        assert_eq!(agents, vec!["a1".to_owned(), "a2".to_owned()]);
    }
}
