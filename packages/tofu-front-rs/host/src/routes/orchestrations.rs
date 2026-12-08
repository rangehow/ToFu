//! Native Rust handlers for API v4 orchestration definition & durable-run routes
//! (mirrors `routes/api_v1/orchestration_definition_routes.py`,
//! `orchestration_task_routes.py`, and `orchestration_mutation_routes.py`):
//! - `GET` / `HEAD` `/api/v4/orchestrations/authoring-contract`
//! - `GET` / `HEAD` `/api/v4/orchestrations/builtin/{name}`
//! - `GET` / `HEAD` `/api/v4/orchestrations`
//! - `GET` / `HEAD` `/api/v4/orchestrations/{orch_id}` (emits strong
//!   `ETag: "<updatedAt>"` without conditional 304 when `updatedAt` is a safe int)
//! - `DELETE` `/api/v4/orchestrations/{orch_id}` (enforces `If-Match`)
//! - `GET` / `HEAD` `/api/v4/orchestrations/tasks`
//! - `GET` / `HEAD` `/api/v4/orchestrations/tasks/{run_id}`
//! - `GET` / `HEAD` `/api/v4/orchestrations/tasks/{run_id}/events`
//! - `DELETE` `/api/v4/orchestrations/tasks/{run_id}`
//!
//! Dynamic fallthroughs to Python:
//! - Any run whose embedded `definition.nodes` lack `pos.{x,y}` (runs Sugiyama
//!   layout repair in Python).
//!
//! Intentionally kept proxied to Python:
//! - Authoring/validation/layout/compose/plan/run/abort/human-approve/human-input
//!   and `POST`/`PUT` definitions (in-process flow runner & graph validator).

use crate::auth::AuthContext;
use crate::routes::{
    is_personal_deployment, is_strict_int, json_bytes_response, optional_bool, optional_str,
    parse_json_body, percent_decode_segment, query_param, random_hex, require_owner_id,
    sort_json_value, tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_conflict,
    v4_internal_error, v4_json_response, v4_json_response_with_headers, v4_not_found,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HeaderValue, ETAG, IF_MATCH};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

static AUTHORING_CONTRACT: OnceLock<Value> = OnceLock::new();
static BUILTINS_MAP: OnceLock<HashMap<String, Value>> = OnceLock::new();

fn authoring_contract_value() -> &'static Value {
    AUTHORING_CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!("orchestrations_authoring_contract.json"))
            .unwrap_or_else(|_| json!({}))
    })
}

fn builtins_map() -> &'static HashMap<String, Value> {
    BUILTINS_MAP.get_or_init(|| {
        serde_json::from_str(include_str!("orchestrations_builtins.json")).unwrap_or_default()
    })
}

const MAX_DEFINITION_VERSION: i64 = 9_007_199_254_740_991;
const MAX_RUN_LIST_LIMIT: i64 = 150;
const DEFAULT_RUN_LIST_LIMIT: i64 = 50;

const RESERVED_ORCH_SINGLE_SEGMENTS: [&str; 8] = [
    "tasks",
    "authoring-contract",
    "validate",
    "compose",
    "layout",
    "plan",
    "run",
    "builtin",
];

const VALID_RUN_STATUSES: [&str; 6] = ["pending", "running", "paused", "done", "error", "aborted"];
const TERMINAL_RUN_STATUSES: [&str; 3] = ["done", "error", "aborted"];
const INCOMPLETE_STOP_REASONS: [&str; 11] = [
    "max_iterations",
    "max_replans",
    "replan_exhausted",
    "stuck",
    "budget_exhausted",
    "no_progress",
    "stalled",
    "vu_blocked",
    "yielded_to_human",
    "aborted_mid_vu",
    "superseded",
];

enum OrchRoute {
    AuthoringContract,
    Builtin(String),
    Layout,
    ListDefs,
    GetOrDeleteDef(String),
    ListTasks,
    GetOrDeleteTask(String),
    TaskEvents(String),
    TaskAbort(String),
    TaskResume(String),
    RunPoll(String),
    RunAbort(String),
    RunHumanApprove,
    RunHumanInput,
}

fn match_route(path: &str) -> Option<OrchRoute> {
    if path == "/api/v4/orchestrations" {
        return Some(OrchRoute::ListDefs);
    }
    let rest = path.strip_prefix("/api/v4/orchestrations/")?;
    if rest.is_empty() {
        return None;
    }
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["authoring-contract"] => Some(OrchRoute::AuthoringContract),
        ["builtin", raw_name] => Some(OrchRoute::Builtin(percent_decode_segment(raw_name)?)),
        ["layout"] => Some(OrchRoute::Layout),
        ["tasks"] => Some(OrchRoute::ListTasks),
        ["tasks", raw_run_id] => Some(OrchRoute::GetOrDeleteTask(percent_decode_segment(
            raw_run_id,
        )?)),
        ["tasks", raw_run_id, "events"] => {
            Some(OrchRoute::TaskEvents(percent_decode_segment(raw_run_id)?))
        }
        ["tasks", raw_run_id, "abort"] => {
            Some(OrchRoute::TaskAbort(percent_decode_segment(raw_run_id)?))
        }
        ["tasks", raw_run_id, "resume"] => {
            Some(OrchRoute::TaskResume(percent_decode_segment(raw_run_id)?))
        }
        ["run", "poll", raw_task_id] => {
            if raw_task_id.is_empty() {
                return None;
            }
            Some(OrchRoute::RunPoll(percent_decode_segment(raw_task_id)?))
        }
        ["run", "abort", raw_task_id] => {
            if raw_task_id.is_empty() {
                return None;
            }
            Some(OrchRoute::RunAbort(percent_decode_segment(raw_task_id)?))
        }
        ["run", "human-approve"] => Some(OrchRoute::RunHumanApprove),
        ["run", "human-input"] => Some(OrchRoute::RunHumanInput),
        [raw_id] => {
            if RESERVED_ORCH_SINGLE_SEGMENTS.contains(raw_id) {
                return None;
            }
            Some(OrchRoute::GetOrDeleteDef(percent_decode_segment(raw_id)?))
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            OrchRoute::Layout
            | OrchRoute::TaskAbort(_)
            | OrchRoute::TaskResume(_)
            | OrchRoute::RunAbort(_)
            | OrchRoute::RunHumanApprove
            | OrchRoute::RunHumanInput,
        ) => method == Method::POST,
        Some(OrchRoute::GetOrDeleteDef(_) | OrchRoute::GetOrDeleteTask(_)) => {
            method == Method::DELETE
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        OrchRoute::Layout => {
            if method != Method::POST {
                return None;
            }
            Some(handle_layout(routes, method, path, headers, body, principal, request_id).await)
        }
        OrchRoute::AuthoringContract => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                authoring_contract_value(),
                request_id,
            ))
        }
        OrchRoute::Builtin(name) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            match builtins_map().get(&name) {
                Some(entry) => Some(v4_conditional_read_response(
                    method, headers, entry, request_id,
                )),
                None => Some(v4_not_found(
                    method,
                    &format!("Unknown built-in flow '{name}'"),
                    path,
                    request_id,
                )),
            }
        }
        OrchRoute::ListDefs => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_list_defs(routes, method, path, headers, principal, request_id).await)
        }
        OrchRoute::GetOrDeleteDef(orch_id) => match *method {
            Method::GET | Method::HEAD => Some(
                handle_get_def(
                    routes, &orch_id, method, path, headers, principal, request_id,
                )
                .await,
            ),
            Method::DELETE => Some(
                handle_delete_def(
                    routes, &orch_id, method, path, headers, principal, request_id,
                )
                .await,
            ),
            _ => None,
        },
        OrchRoute::ListTasks => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_list_tasks(routes, method, path, query, headers, principal, request_id).await
        }
        OrchRoute::GetOrDeleteTask(run_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_get_task(
                    routes, &run_id, method, path, headers, principal, request_id,
                )
                .await
            }
            Method::DELETE => {
                handle_delete_task(routes, &run_id, method, path, principal, request_id).await
            }
            _ => None,
        },
        OrchRoute::TaskEvents(run_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_task_events(
                routes, &run_id, method, path, query, headers, principal, request_id,
            )
            .await
        }
        OrchRoute::TaskAbort(run_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_abort_task(routes, &run_id, method, path, principal, request_id).await
        }
        OrchRoute::TaskResume(run_id) => {
            if *method != Method::POST {
                return None;
            }
            handle_resume_task(routes, &run_id, method, path, principal, request_id).await
        }
        OrchRoute::RunPoll(run_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let tenant = tenant_id_str(principal);
            let mut payload = boundary_payload(owner_id, &tenant);
            payload.insert("run_id".to_owned(), Value::String(run_id));
            match routes.query("orchestration.run.get", payload).await {
                Ok(Value::Object(row)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "run": Value::Object(row) }),
                    request_id,
                )),
                Ok(_) => Some(v4_not_found(method, "not_found", path, request_id)),
                Err(error) => Some(crate::routes::v4_storage_problem(
                    method, &error, path, request_id, false,
                )),
            }
        }
        OrchRoute::RunAbort(task_id) => {
            if *method != Method::POST {
                return None;
            }
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if !is_personal_deployment() {
                return Some(orchestration_runtime_unavailable(method, path, request_id));
            }
            let mutation = orch_mutation_envelope(
                "abort_run",
                false,
                "not_found",
                &task_id,
                "",
                None,
                Some(false),
                false,
                true,
            );
            Some(raw_mutation_error(
                method,
                StatusCode::NOT_FOUND,
                "Run not found",
                mutation,
                request_id,
            ))
        }
        OrchRoute::RunHumanApprove => {
            if *method != Method::POST {
                return None;
            }
            handle_run_human_approve(routes, method, path, headers, body, principal, request_id)
                .await
        }
        OrchRoute::RunHumanInput => {
            if *method != Method::POST {
                return None;
            }
            handle_run_human_input(routes, method, path, headers, body, principal, request_id).await
        }
    }
}

fn boundary_payload(owner_id: i64, tenant_id: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload
}

fn safe_version_int(value: Option<&Value>) -> Option<i64> {
    value
        .and_then(is_strict_int)
        .filter(|v| (0..=MAX_DEFINITION_VERSION).contains(v))
}

fn raw_json_response(method: &Method, status: StatusCode, value: &Value) -> Response<BoxBody> {
    let sorted = sort_json_value(value);
    let mut bytes = serde_json::to_vec(&sorted).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    json_bytes_response(method, status, bytes, None, &[])
}

// ── Definition list, get, delete ──────────────────────────────────────

async fn handle_list_defs(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant = tenant_id_str(principal);
    let rows = match routes
        .query(
            "orchestration.definition.list",
            boundary_payload(owner_id, &tenant),
        )
        .await
    {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(_) => return v4_internal_error(method, "DefinitionServiceError", path, request_id),
    };
    let mut summaries: Vec<(Reverse<i64>, Reverse<i64>, String, Value)> = Vec::new();
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let def_obj = obj.get("definition").and_then(Value::as_object);
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| def_obj.and_then(|d| d.get("name")).and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        let node_count = def_obj
            .and_then(|d| d.get("nodes"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let created_at = safe_version_int(obj.get("createdAt"));
        let updated_at = safe_version_int(obj.get("updatedAt"));
        summaries.push((
            Reverse(updated_at.unwrap_or(-1)),
            Reverse(created_at.unwrap_or(-1)),
            id.to_owned(),
            json!({
                "id": id,
                "name": name,
                "nodeCount": node_count,
                "createdAt": created_at,
                "updatedAt": updated_at,
            }),
        ));
    }
    summaries.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    let items: Vec<Value> = summaries.into_iter().map(|(_, _, _, v)| v).collect();
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "format": "tofu.orchestration.definition-list/v1",
            "items": items,
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_get_def(
    routes: &NativeRoutes,
    orch_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if orch_id.is_empty() {
        return v4_not_found(method, "Orchestration not found", path, request_id);
    }
    let tenant = tenant_id_str(principal);
    let mut payload = boundary_payload(owner_id, &tenant);
    payload.insert(
        "orchestration_id".to_owned(),
        Value::String(orch_id.to_owned()),
    );
    let entry = match routes.query("orchestration.definition.get", payload).await {
        Ok(Value::Null) => {
            return v4_not_found(method, "Orchestration not found", path, request_id);
        }
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return v4_not_found(method, "Orchestration not found", path, request_id),
        Err(_) => return v4_internal_error(method, "DefinitionServiceError", path, request_id),
    };
    let updated_at = safe_version_int(entry.get("updatedAt"));
    let mut projected = entry;
    projected.insert(
        "format".to_owned(),
        Value::String("tofu.orchestration.definition-entry/v1".to_owned()),
    );
    let data = Value::Object(projected);
    if let Some(version) = updated_at {
        // Strong ETag `"<updatedAt>"` bypasses weak-ETag/Cache-Control/304 in
        // Python's `translate_v4_envelope`.
        if let Ok(etag_val) = HeaderValue::from_str(&format!("\"{version}\"")) {
            return v4_json_response_with_headers(
                method,
                StatusCode::OK,
                &data,
                request_id,
                None,
                &[(ETAG, etag_val)],
            );
        }
    }
    v4_conditional_read_response(method, headers, &data, request_id)
}

fn parse_if_match(headers: &HeaderMap) -> Result<i64, &'static str> {
    let Some(raw_header) = headers.get(IF_MATCH) else {
        return Err("If-Match is required");
    };
    let raw = raw_header
        .to_str()
        .map_err(|_| "If-Match must be a quoted updatedAt integer")?;
    let mut token = raw.trim();
    if let Some(rest) = token.strip_prefix("W/") {
        token = rest.trim();
    }
    if token.len() >= 2 && token.starts_with('"') && token.ends_with('"') {
        token = &token[1..token.len() - 1];
    }
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
        return Err("If-Match must be a quoted updatedAt integer");
    }
    let version = token
        .parse::<i64>()
        .map_err(|_| "If-Match version exceeds the safe integer range")?;
    if !(0..=MAX_DEFINITION_VERSION).contains(&version) {
        return Err("If-Match version exceeds the safe integer range");
    }
    Ok(version)
}

#[allow(clippy::too_many_arguments)]
async fn handle_delete_def(
    routes: &NativeRoutes,
    orch_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let expected_updated_at = match parse_if_match(headers) {
        Ok(v) => v,
        Err(detail) => return v4_bad_request(method, detail, path, request_id),
    };
    let tenant = tenant_id_str(principal);
    let mut payload = boundary_payload(owner_id, &tenant);
    payload.insert(
        "orchestration_id".to_owned(),
        Value::String(orch_id.to_owned()),
    );
    payload.insert(
        "expected_updated_at".to_owned(),
        Value::from(expected_updated_at),
    );
    let suffix = match random_hex(16) {
        Ok(h) => h,
        Err(_) => return v4_internal_error(method, "DefinitionServiceError", path, request_id),
    };
    let result = match routes
        .command(
            "orchestration.definition.delete",
            payload,
            Some(format!(
                "orchestration.definition.delete:{orch_id}:{suffix}"
            )),
        )
        .await
    {
        Ok(Value::Object(obj)) => obj,
        _ => return v4_internal_error(method, "DefinitionServiceError", path, request_id),
    };
    if result.get("conflict").and_then(Value::as_bool) == Some(true) {
        return v4_conflict(
            method,
            "Orchestration changed since the client read it",
            path,
            request_id,
        );
    }
    if result.get("deleted").and_then(Value::as_bool) != Some(true) {
        return v4_not_found(method, "Orchestration not found", path, request_id);
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

// ── Durable run helpers (layout + outcome projection) ─────────────────

fn project_run_layout(run: &mut Map<String, Value>) {
    let Some(definition) = run.get_mut("definition").filter(|value| value.is_object()) else {
        return;
    };
    if !tofu_orchestration::graph::has_definition_layout(definition) {
        *definition = tofu_orchestration::graph::project_definition_layout(definition);
    }
}

/// Mirror `lib/orchestration/_layout.py:layout_definition` (BFS layering +
/// 4-sweep Sugiyama barycenter crossing minimization + centered coordinates).
fn layout_definition(defn: &mut Map<String, Value>) {
    const X_GAP: i64 = 230;
    const Y_GAP: i64 = 150;
    const X0: i64 = 40;
    const Y0: i64 = 30;

    let Some(nodes) = defn.get("nodes").and_then(Value::as_array) else {
        return;
    };
    if nodes.is_empty() {
        return;
    }
    let edges = defn
        .get("edges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut ids: Vec<String> = Vec::new();
    let mut node_kinds: HashMap<String, String> = HashMap::new();
    for n in nodes {
        if let Some(obj) = n.as_object() {
            if let Some(id) = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                ids.push(id.to_owned());
                if let Some(k) = obj.get("kind").and_then(Value::as_str) {
                    node_kinds.insert(id.to_owned(), k.to_owned());
                }
            }
        }
    }
    let id_set: HashSet<String> = ids.iter().cloned().collect();
    let mut indeg: HashMap<String, usize> = ids.iter().map(|id| (id.clone(), 0)).collect();
    let mut adj: HashMap<String, Vec<String>> =
        ids.iter().map(|id| (id.clone(), Vec::new())).collect();
    for e in &edges {
        let Some(obj) = e.as_object() else {
            continue;
        };
        let Some(s) = obj.get("from").and_then(Value::as_str) else {
            continue;
        };
        let Some(d) = obj.get("to").and_then(Value::as_str) else {
            continue;
        };
        if id_set.contains(s) && id_set.contains(d) {
            if let Some(list) = adj.get_mut(s) {
                list.push(d.to_owned());
            }
            if let Some(cnt) = indeg.get_mut(d) {
                *cnt += 1;
            }
        }
    }

    let mut seeds: Vec<String> = Vec::new();
    for nid in &ids {
        let is_start = node_kinds.get(nid).map(String::as_str) == Some("start");
        let zero_in = indeg.get(nid).copied().unwrap_or(0) == 0;
        if is_start || zero_in {
            seeds.push(nid.clone());
        }
    }
    if seeds.is_empty() && !ids.is_empty() {
        seeds.push(ids[0].clone());
    }

    let mut layer: HashMap<String, usize> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for sid in seeds {
        layer.insert(sid.clone(), 0);
        queue.push_back(sid);
    }
    while let Some(u) = queue.pop_front() {
        let u_lyr = layer[&u];
        if let Some(neighbors) = adj.get(&u) {
            for v in neighbors {
                if !layer.contains_key(v) {
                    layer.insert(v.clone(), u_lyr + 1);
                    queue.push_back(v.clone());
                }
            }
        }
    }
    let max_layer = layer.values().copied().max().unwrap_or(0);
    for nid in &ids {
        layer.entry(nid.clone()).or_insert(max_layer + 1);
    }

    let mut by_layer: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for nid in &ids {
        by_layer.entry(layer[nid]).or_default().push(nid.clone());
    }

    let mut undirected: HashMap<String, Vec<String>> =
        ids.iter().map(|id| (id.clone(), Vec::new())).collect();
    for e in &edges {
        let Some(obj) = e.as_object() else {
            continue;
        };
        let Some(s) = obj.get("from").and_then(Value::as_str) else {
            continue;
        };
        let Some(d) = obj.get("to").and_then(Value::as_str) else {
            continue;
        };
        if id_set.contains(s) && id_set.contains(d) && s != d {
            if let Some(list) = undirected.get_mut(s) {
                list.push(d.to_owned());
            }
            if let Some(list) = undirected.get_mut(d) {
                list.push(s.to_owned());
            }
        }
    }

    let mut order: HashMap<String, usize> = HashMap::new();
    for members in by_layer.values() {
        for (i, nid) in members.iter().enumerate() {
            order.insert(nid.clone(), i);
        }
    }

    let layers_sorted: Vec<usize> = by_layer.keys().copied().collect();
    for sweep in 0..4 {
        let going_down = sweep % 2 == 0;
        let seq: Vec<usize> = if going_down {
            layers_sorted.clone()
        } else {
            layers_sorted.iter().rev().copied().collect()
        };
        for lyr in seq {
            let adj_lyr: isize = if going_down {
                lyr as isize - 1
            } else {
                lyr as isize + 1
            };
            let members = by_layer.get(&lyr).cloned().unwrap_or_default();
            let mut keyed: Vec<(f64, usize, String)> = Vec::with_capacity(members.len());
            for nid in members {
                let mut refs_sum = 0usize;
                let mut refs_cnt = 0usize;
                if let Some(nbrs) = undirected.get(&nid) {
                    for v in nbrs {
                        if layer.get(v).map(|&l| l as isize) == Some(adj_lyr) {
                            refs_sum += order.get(v).copied().unwrap_or(0);
                            refs_cnt += 1;
                        }
                    }
                }
                let ord = order.get(&nid).copied().unwrap_or(0);
                let bary = if refs_cnt > 0 {
                    refs_sum as f64 / refs_cnt as f64
                } else {
                    ord as f64
                };
                keyed.push((bary, ord, nid));
            }
            keyed.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            let new_members: Vec<String> = keyed.into_iter().map(|(_, _, nid)| nid).collect();
            for (i, nid) in new_members.iter().enumerate() {
                order.insert(nid.clone(), i);
            }
            by_layer.insert(lyr, new_members);
        }
    }

    let widest = by_layer.values().map(Vec::len).max().unwrap_or(1) as i64;
    let mut positions: HashMap<String, (i64, i64)> = HashMap::new();
    for &lyr in &layers_sorted {
        let members = &by_layer[&lyr];
        let offset = (widest - members.len() as i64) * X_GAP / 2;
        for (i, nid) in members.iter().enumerate() {
            positions.insert(
                nid.clone(),
                (X0 + offset + (i as i64) * X_GAP, Y0 + (lyr as i64) * Y_GAP),
            );
        }
    }

    if let Some(nodes_mut) = defn.get_mut("nodes").and_then(Value::as_array_mut) {
        for node in nodes_mut.iter_mut() {
            if let Some(obj) = node.as_object_mut() {
                if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_owned) {
                    if let Some(&(x, y)) = positions.get(&id) {
                        obj.insert("pos".to_owned(), json!({"x": x, "y": y}));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_layout(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (mut defn, source) = if let Some(Value::Object(inline)) = parsed.get("definition") {
        (inline.clone(), "inline".to_owned())
    } else if let Some(stored_id) = parsed
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let tenant = tenant_id_str(principal);
        let mut get_payload = boundary_payload(owner_id, &tenant);
        get_payload.insert(
            "orchestration_id".to_owned(),
            Value::String(stored_id.trim().to_owned()),
        );
        match routes
            .query("orchestration.definition.get", get_payload)
            .await
        {
            Ok(Value::Object(entry)) => {
                if let Some(Value::Object(d)) = entry.get("definition") {
                    (d.clone(), stored_id.trim().to_owned())
                } else {
                    return v4_not_found(method, "Orchestration not found", path, request_id);
                }
            }
            Ok(_) => return v4_not_found(method, "Orchestration not found", path, request_id),
            Err(_) => {
                return v4_internal_error(method, "DefinitionServiceError", path, request_id);
            }
        }
    } else {
        return v4_bad_request(method, "definition or id is required", path, request_id);
    };
    layout_definition(&mut defn);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "definition": Value::Object(defn),
            "definitionSource": source,
        }),
        request_id,
    )
}

fn error_message(err: Option<&Value>) -> String {
    match err {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(obj)) => {
            for key in ["message", "detail", "error"] {
                if let Some(val) = obj.get(key) {
                    match val {
                        Value::String(s) if !s.is_empty() => return s.clone(),
                        Value::Number(n) => return n.to_string(),
                        _ => {}
                    }
                }
            }
            String::new()
        }
        Some(other) => other.to_string(),
    }
}

fn project_outcome_from_embedded(embedded: &Map<String, Value>, fallback_err: &str) -> Value {
    let category = embedded
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("failure");
    let (default_engine, default_life, default_chat, default_ok, default_stop, default_finish) =
        match category {
            "success" => ("completed", "done", "done", true, "completed", "stop"),
            "aborted" => ("aborted", "aborted", "aborted", false, "aborted", "aborted"),
            "incomplete" => (
                "completed",
                "error",
                "done",
                false,
                "incomplete",
                "incomplete",
            ),
            _ => ("failed", "error", "error", false, "failed", "error"),
        };
    let stop_reason = embedded
        .get("stop_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_stop);
    let err_text = embedded
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(if category == "failure" {
            fallback_err
        } else {
            ""
        });
    json!({
        "format": "tofu.orchestration.outcome/v1",
        "category": category,
        "engine_status": embedded.get("engine_status").and_then(Value::as_str).unwrap_or(default_engine),
        "lifecycle_status": embedded.get("lifecycle_status").and_then(Value::as_str).unwrap_or(default_life),
        "chat_status": embedded.get("chat_status").and_then(Value::as_str).unwrap_or(default_chat),
        "ok": embedded.get("ok").and_then(Value::as_bool).unwrap_or(default_ok),
        "stop_reason": stop_reason,
        "finish_reason": embedded.get("finish_reason").and_then(Value::as_str).unwrap_or(default_finish),
        "error": err_text,
    })
}

fn project_run_outcome(run: &mut Map<String, Value>) {
    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_terminal = run.get("terminal").and_then(Value::as_bool) == Some(true)
        || TERMINAL_RUN_STATUSES.contains(&status.as_str());
    if !is_terminal {
        return;
    }
    let detail = error_message(run.get("error"));
    let outcome = if let Some(embedded) = run
        .get("error")
        .and_then(Value::as_object)
        .and_then(|e| e.get("outcome"))
        .and_then(Value::as_object)
    {
        project_outcome_from_embedded(embedded, &detail)
    } else if status == "done" {
        json!({
            "format": "tofu.orchestration.outcome/v1",
            "category": "success",
            "engine_status": "completed",
            "lifecycle_status": "done",
            "chat_status": "done",
            "ok": true,
            "stop_reason": "completed",
            "finish_reason": "stop",
            "error": "",
        })
    } else if status == "aborted" {
        json!({
            "format": "tofu.orchestration.outcome/v1",
            "category": "aborted",
            "engine_status": "aborted",
            "lifecycle_status": "aborted",
            "chat_status": "aborted",
            "ok": false,
            "stop_reason": "aborted",
            "finish_reason": "aborted",
            "error": "",
        })
    } else if INCOMPLETE_STOP_REASONS.contains(&detail.as_str()) {
        json!({
            "format": "tofu.orchestration.outcome/v1",
            "category": "incomplete",
            "engine_status": "completed",
            "lifecycle_status": "error",
            "chat_status": "done",
            "ok": false,
            "stop_reason": detail,
            "finish_reason": "incomplete",
            "error": "",
        })
    } else {
        json!({
            "format": "tofu.orchestration.outcome/v1",
            "category": "failure",
            "engine_status": "failed",
            "lifecycle_status": "error",
            "chat_status": "error",
            "ok": false,
            "stop_reason": "failed",
            "finish_reason": "error",
            "error": detail,
        })
    };
    run.insert("outcome".to_owned(), outcome);
}

// ── Durable task list, detail, events, delete ─────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_list_tasks(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let status_filter = query_param(query, "status")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if !status_filter.is_empty() && !VALID_RUN_STATUSES.contains(&status_filter.as_str()) {
        return Some(v4_bad_request(
            method,
            "Invalid orchestration run status",
            path,
            request_id,
        ));
    }
    let orch_id_filter = query_param(query, "orch_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let limit = match query_param(query, "limit") {
        None => DEFAULT_RUN_LIST_LIMIT,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                DEFAULT_RUN_LIST_LIMIT
            } else {
                trimmed.parse::<i64>().unwrap_or(0)
            }
        }
    };
    if !(1..=MAX_RUN_LIST_LIMIT).contains(&limit) {
        return Some(v4_bad_request(
            method,
            "Invalid orchestration run list limit",
            path,
            request_id,
        ));
    }

    let tenant = tenant_id_str(principal);
    let mut payload = boundary_payload(owner_id, &tenant);
    payload.insert("status".to_owned(), Value::String(status_filter));
    payload.insert("orch_id".to_owned(), Value::String(orch_id_filter));
    payload.insert("limit".to_owned(), Value::from(limit + 1));
    let rows = match routes.query("orchestration.run.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "RunServiceError",
                path,
                request_id,
            ));
        }
    };

    let mut runs = Vec::with_capacity(rows.len());
    let limit_usize = limit as usize;
    for row in rows {
        let Some(mut obj) = row.as_object().cloned() else {
            continue;
        };
        if runs.len() < limit_usize {
            if let Err(error) = observe_human_gate_expiry(routes, owner_id, &tenant, &mut obj).await
            {
                return Some(crate::routes::v4_storage_problem(
                    method, &error, path, request_id, false,
                ));
            }
            project_run_layout(&mut obj);
        }
        project_run_outcome(&mut obj);
        runs.push(Value::Object(obj));
    }
    let has_more = runs.len() > limit_usize;
    let visible: Vec<Value> = runs.into_iter().take(limit_usize).collect();
    let next_limit = if has_more && limit < MAX_RUN_LIST_LIMIT {
        Some((limit + 50).min(MAX_RUN_LIST_LIMIT))
    } else {
        None
    };
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "runs": visible,
            "page": {
                "limit": limit,
                "has_more": has_more,
                "next_limit": next_limit,
            },
        }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_get_task(
    routes: &NativeRoutes,
    run_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = tenant_id_str(principal);
    let mut payload = boundary_payload(owner_id, &tenant);
    payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    let mut run = match routes.query("orchestration.run.get", payload).await {
        Ok(Value::Null) => return Some(v4_not_found(method, "Run not found", path, request_id)),
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_not_found(method, "Run not found", path, request_id)),
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "RunServiceError",
                path,
                request_id,
            ));
        }
    };
    if let Err(error) = observe_human_gate_expiry(routes, owner_id, &tenant, &mut run).await {
        return Some(crate::routes::v4_storage_problem(
            method, &error, path, request_id, false,
        ));
    }
    project_run_layout(&mut run);
    project_run_outcome(&mut run);
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"run": Value::Object(run)}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_task_events(
    routes: &NativeRoutes,
    run_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let cursor = query_param(query, "cursor")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(0);
    let tenant = tenant_id_str(principal);

    let mut get_payload = boundary_payload(owner_id, &tenant);
    get_payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    let run_opt = match routes.query("orchestration.run.get", get_payload).await {
        Ok(Value::Null) => None,
        Ok(Value::Object(obj)) => Some(obj),
        Ok(_) => None,
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "RunServiceError",
                path,
                request_id,
            ));
        }
    };

    let Some(mut run) = run_opt else {
        // Mirrors `api_payload(body, 404)` -> raw application/json (NOT RFC 7807).
        let mut body = Map::new();
        body.insert(
            "format".to_owned(),
            Value::String("tofu.task-replay/v1".to_owned()),
        );
        body.insert("ok".to_owned(), Value::Bool(false));
        body.insert("events".to_owned(), Value::Array(Vec::new()));
        body.insert("next_cursor".to_owned(), Value::from(cursor));
        body.insert("status".to_owned(), Value::String(String::new()));
        body.insert("done".to_owned(), Value::Bool(true));
        body.insert(
            "cursor".to_owned(),
            json!({"requested": cursor, "next": cursor, "reset": false}),
        );
        body.insert("error".to_owned(), Value::String("not_found".to_owned()));
        body.insert(
            "message".to_owned(),
            Value::String("Run not found".to_owned()),
        );
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        return Some(raw_json_response(
            method,
            StatusCode::NOT_FOUND,
            &Value::Object(body),
        ));
    };

    if let Err(error) = observe_human_gate_expiry(routes, owner_id, &tenant, &mut run).await {
        return Some(crate::routes::v4_storage_problem(
            method, &error, path, request_id, false,
        ));
    }
    project_run_outcome(&mut run);

    let mut ev_payload = boundary_payload(owner_id, &tenant);
    ev_payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    ev_payload.insert("cursor".to_owned(), Value::from(cursor));
    let page = match routes.query("orchestration.event.page", ev_payload).await {
        Ok(Value::Object(obj)) => obj,
        _ => {
            return Some(v4_internal_error(
                method,
                "RunServiceError",
                path,
                request_id,
            ));
        }
    };

    let status = run
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("pending")
        .to_owned();
    let done = run.get("terminal").and_then(Value::as_bool) == Some(true)
        || TERMINAL_RUN_STATUSES.contains(&status.as_str());
    let events = page
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let next_cursor = page
        .get("next_cursor")
        .and_then(Value::as_i64)
        .unwrap_or(cursor);
    let cursor_reset = page
        .get("cursor_reset")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let caught_up = page
        .get("caught_up")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut data = Map::new();
    data.insert(
        "format".to_owned(),
        Value::String("tofu.task-replay/v1".to_owned()),
    );
    data.insert("events".to_owned(), Value::Array(events));
    data.insert("next_cursor".to_owned(), Value::from(next_cursor));
    data.insert("status".to_owned(), Value::String(status));
    data.insert("done".to_owned(), Value::Bool(done));
    data.insert("caught_up".to_owned(), Value::Bool(caught_up));
    data.insert(
        "cursor".to_owned(),
        json!({"requested": cursor, "next": next_cursor, "reset": cursor_reset}),
    );
    if done && caught_up {
        project_run_layout(&mut run);
        data.insert("run".to_owned(), Value::Object(run));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(data),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
fn orch_mutation_envelope(
    action: &str,
    ok: bool,
    reason: &str,
    target_id: &str,
    resource_status: &str,
    resource_terminal: Option<bool>,
    target_exists: Option<bool>,
    retryable: bool,
    reconcile_required: bool,
) -> Value {
    json!({
        "format": "tofu.orchestration.mutation/v1",
        "ok": ok,
        "action": action,
        "reason": reason,
        "target_id": target_id,
        "resource_status": resource_status,
        "resource_terminal": resource_terminal,
        "target_exists": target_exists,
        "retryable": retryable,
        "reconcile_required": reconcile_required,
    })
}

#[allow(clippy::too_many_arguments)]
fn delete_run_mutation_envelope(
    ok: bool,
    reason: &str,
    run_id: &str,
    resource_status: &str,
    resource_terminal: Option<bool>,
    target_exists: Option<bool>,
    retryable: bool,
    reconcile_required: bool,
) -> Value {
    orch_mutation_envelope(
        "delete_run",
        ok,
        reason,
        run_id,
        resource_status,
        resource_terminal,
        target_exists,
        retryable,
        reconcile_required,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_abort_task(
    routes: &NativeRoutes,
    run_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = tenant_id_str(principal);
    let mut get_payload = boundary_payload(owner_id, &tenant);
    get_payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    let run_opt = match routes.query("orchestration.run.get", get_payload).await {
        Ok(Value::Null) => None,
        Ok(Value::Object(obj)) => Some(obj),
        Ok(_) => None,
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "RunServiceError",
                path,
                request_id,
            ));
        }
    };
    let Some(mut run) = run_opt else {
        let mutation = orch_mutation_envelope(
            "abort_run",
            false,
            "not_found",
            run_id,
            "",
            None,
            Some(false),
            false,
            true,
        );
        return Some(raw_mutation_error(
            method,
            StatusCode::NOT_FOUND,
            "Run not found",
            mutation,
            request_id,
        ));
    };
    if let Err(error) = observe_human_gate_expiry(routes, owner_id, &tenant, &mut run).await {
        return Some(crate::routes::v4_storage_problem(
            method, &error, path, request_id, false,
        ));
    }
    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_terminal = run.get("terminal").and_then(Value::as_bool) == Some(true)
        || TERMINAL_RUN_STATUSES.contains(&status.as_str());
    if is_terminal {
        let mutation = orch_mutation_envelope(
            "abort_run",
            false,
            "terminal",
            run_id,
            &status,
            Some(true),
            Some(true),
            false,
            true,
        );
        return Some(raw_mutation_error(
            method,
            StatusCode::CONFLICT,
            "Run is already terminal",
            mutation,
            request_id,
        ));
    }
    if tenant.is_empty() && status == "paused" {
        match stop_paused_human_gate(routes, owner_id, run_id, &Value::Object(run)).await {
            Ok(Some(receipt)) if receipt["status"] == "aborted" => {
                let mutation = orch_mutation_envelope(
                    "abort_run",
                    true,
                    "accepted",
                    run_id,
                    "aborted",
                    Some(true),
                    Some(true),
                    false,
                    false,
                );
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"mutation":mutation,"request_id":request_id}),
                    request_id,
                ));
            }
            Ok(Some(_)) => {
                return Some(v4_internal_error(
                    method,
                    "RunServiceError",
                    path,
                    request_id,
                ))
            }
            Ok(None) => {}
            Err(error) => {
                return Some(crate::routes::v4_storage_problem(
                    method, &error, path, request_id, false,
                ))
            }
        }
    }
    use super::orchestrations_ext::durable_role;
    if tenant.is_empty() && durable_role::is_run_id(run_id) {
        let receipt = match durable_role::request_cancel(routes, owner_id, run_id).await {
            Ok(receipt) => receipt,
            Err(error) => {
                return Some(crate::routes::v4_storage_problem(
                    method, &error, path, request_id, false,
                ));
            }
        };
        if receipt["accepted"] == true {
            let mut mutation = orch_mutation_envelope(
                "abort_run",
                true,
                "",
                run_id,
                "aborting",
                Some(false),
                Some(true),
                false,
                false,
            );
            mutation["request_id"] = json!(request_id);
            return Some(raw_json_response(method, StatusCode::OK, &mutation));
        }
        if receipt["alreadyTerminal"] == true {
            let terminal_status = receipt["taskStatus"].as_str().unwrap_or(&status);
            let mutation = orch_mutation_envelope(
                "abort_run",
                false,
                "terminal",
                run_id,
                terminal_status,
                Some(true),
                Some(true),
                false,
                true,
            );
            return Some(raw_mutation_error(
                method,
                StatusCode::CONFLICT,
                "Run is already terminal",
                mutation,
                request_id,
            ));
        }
    }
    Some(orchestration_runtime_unavailable(method, path, request_id))
}

async fn handle_resume_task(
    routes: &NativeRoutes,
    run_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use tofu_contracts::orchestration_control_recovery::{
        original_control_history, ControlSourceHistory, FIELD,
    };
    use tofu_orchestration::engine_runtime::{execute_control_flow, ControlFlowRunError};
    use tofu_orchestration::journal::read_journal_segment;
    use tofu_orchestration::recovery_runtime::{
        build_begin_events, is_interrupted_run, recovery_run_id,
    };

    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = tenant_id_str(principal);
    let scoped = |id| {
        let mut payload = boundary_payload(owner_id, &tenant);
        payload.insert("run_id".into(), json!(id));
        payload
    };
    let storage_problem = |error: &crate::routes::RouteStorageError| {
        crate::routes::v4_storage_problem(method, error, path, request_id, false)
    };
    let unsupported = || {
        crate::routes::v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "orchestration_runtime_unavailable",
            "This run requires a different orchestration recovery authority",
            path,
            request_id,
        )
    };
    let history_conflict = || {
        v4_conflict(
            method,
            "The run has no unambiguous deterministic recovery history",
            path,
            request_id,
        )
    };
    let source = match routes.query("orchestration.run.get", scoped(run_id)).await {
        Ok(source) if source.is_object() => source,
        Ok(_) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Err(error) => return Some(storage_problem(&error)),
    };
    if matches!(
        source["created_by"].as_str(),
        Some("goal_run" | "chat_goal_mode")
    ) || !tenant.is_empty()
    {
        return Some(unsupported());
    }

    if !is_interrupted_run(&source) {
        return Some(v4_conflict(
            method,
            "Only a run interrupted by restart or continuation handoff can be resumed",
            path,
            request_id,
        ));
    }
    let Some(input) = source["input"].as_str() else {
        return Some(history_conflict());
    };
    let definition = &source["definition"];
    let flow = match execute_control_flow(definition, input) {
        Ok(flow) => flow,
        Err(ControlFlowRunError::RequiresResidentExecutor) => return Some(unsupported()),
        Err(ControlFlowRunError::InvalidDefinition(_)) => return Some(history_conflict()),
    };
    let mut boundary = scoped(run_id);
    boundary.insert("cursor".into(), json!(0));
    let page = match routes.query("orchestration.event.page", boundary).await {
        Ok(page) => page,
        Err(error) => return Some(storage_problem(&error)),
    };
    let Some(events) = page["events"]
        .as_array()
        .filter(|_| page["caught_up"] == true && page["cursor_reset"] == false)
    else {
        return Some(history_conflict());
    };
    let Some(history) = original_control_history(events) else {
        return Some(history_conflict());
    };
    if !read_journal_segment(events, definition, input, None)
        .is_ok_and(|journal| journal["ready"] == true)
    {
        return Some(history_conflict());
    }
    let successor_id = recovery_run_id(run_id);
    let already_claimed = matches!(history, ControlSourceHistory::Claimed(_));
    if let ControlSourceHistory::Claimed(claimed) = history {
        if claimed != successor_id {
            return Some(history_conflict());
        }
    } else {
        let opening = build_begin_events(definition, input, &Map::new(), run_id, false, None);
        let mut terminal_event = flow.events[1].clone();
        // Both simultaneous HTTP requests must submit the same receipt bytes.
        terminal_event["elapsed"] = json!(0.0);
        let mut payload = scoped(run_id);
        payload.insert(
            FIELD.into(),
            json!({
                "successor_run_id":successor_id,"source_created_at":source["created_at"],
                "source_cursor":page["next_cursor"],"final_text":flow.result["final"],
                "events":[opening[0],opening[1],flow.events[0],terminal_event],
            }),
        );
        match routes
            .command(
                "orchestration.run.update_status",
                payload,
                Some(format!("orchestration-control-resume:{successor_id}")),
            )
            .await
        {
            Ok(receipt) if receipt["successor_run_id"] == successor_id => {}
            Ok(_) => return Some(history_conflict()),
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "database_protocol_error" | "database_unsupported"
                ) =>
            {
                return Some(unsupported());
            }
            Err(error) => return Some(storage_problem(&error)),
        }
    }
    let mut recovered = match routes
        .query("orchestration.run.get", scoped(&successor_id))
        .await
    {
        Ok(Value::Object(run))
            if run.get("definition") == Some(definition)
                && run.get("input") == Some(&source["input"]) =>
        {
            run
        }
        Ok(_) => return Some(history_conflict()),
        Err(error) => return Some(storage_problem(&error)),
    };
    if already_claimed {
        let mut successor_page = scoped(&successor_id);
        successor_page.insert("cursor".into(), json!(0));
        match routes
            .query("orchestration.event.page", successor_page)
            .await
        {
            Ok(page)
                if page["events"][0]["type"] == "execution_journal_start"
                    && page["events"][0]["parent_run_id"] == run_id => {}
            Ok(_) => return Some(history_conflict()),
            Err(error) => return Some(storage_problem(&error)),
        }
    }
    project_run_outcome(&mut recovered);
    Some(crate::routes::v4_json_response(
        method,
        StatusCode::OK,
        &json!({"run":recovered}),
        request_id,
    ))
}

fn orchestration_runtime_unavailable(
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "orchestration_runtime_unavailable",
        "This orchestration action needs the resident flow runner",
        path,
        request_id,
    )
}

async fn handle_run_human_approve(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let gate_id = match optional_str(&parsed, "requestId", "", Some(256)) {
        Ok(s) => s.trim().to_owned(),
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if gate_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "requestId is required",
            path,
            request_id,
        ));
    }
    let approved = match optional_bool(&parsed, "approved", false) {
        Ok(v) => v,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if gate_id.starts_with("dg.") {
        return Some(
            resolve_durable_human_gate(
                routes,
                method,
                path,
                principal,
                request_id,
                &gate_id,
                "approve",
                json!(approved),
            )
            .await,
        );
    }
    let mutation = orch_mutation_envelope(
        "approve_gate",
        false,
        "not_found",
        &gate_id,
        "",
        None,
        Some(false),
        false,
        true,
    );
    Some(raw_mutation_error(
        method,
        StatusCode::NOT_FOUND,
        "Approval request not found or expired",
        mutation,
        request_id,
    ))
}

async fn handle_run_human_input(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let gate_id = match optional_str(&parsed, "requestId", "", Some(256)) {
        Ok(s) => s.trim().to_owned(),
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if gate_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "requestId is required",
            path,
            request_id,
        ));
    }
    let response_text = match optional_str(&parsed, "response", "", Some(8000)) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if response_text.is_empty() {
        return Some(v4_bad_request(
            method,
            "response is required",
            path,
            request_id,
        ));
    }
    if gate_id.starts_with("dg.") {
        return Some(
            resolve_durable_human_gate(
                routes,
                method,
                path,
                principal,
                request_id,
                &gate_id,
                "input",
                json!(response_text),
            )
            .await,
        );
    }
    let mutation = orch_mutation_envelope(
        "input_gate",
        false,
        "not_found",
        &gate_id,
        "",
        None,
        Some(false),
        false,
        true,
    );
    Some(raw_mutation_error(
        method,
        StatusCode::NOT_FOUND,
        "Input request not found or expired",
        mutation,
        request_id,
    ))
}

fn durable_human_effect(
    run_id: &str,
    source: &Value,
    flow: &tofu_orchestration::engine_runtime::HumanGateFlow,
    opening: &[Value],
    gate: &Value,
) -> Option<String> {
    use tofu_contracts::orchestration_human_gate::same_branch_events;
    use tofu_orchestration::journal::read_journal_segment;
    use tofu_orchestration::recovery_runtime::build_human_request;

    let (effect_key, digest) = flow.effect_identity();
    let expected =
        build_human_request(run_id, &effect_key, &flow.node, &flow.context, &digest, 0.0);
    if !same_branch_events(
        flow.before_gate(),
        opening.get(3..opening.len().checked_sub(2)?)?,
    ) || !["request_id", "node_id", "name", "mode"]
        .into_iter()
        .all(|field| expected[field] == gate[field])
        || !["key", "input_hash", "context"]
            .into_iter()
            .all(|field| expected["continuation"][field] == gate["continuation"][field])
        || !read_journal_segment(
            opening,
            &source["definition"],
            source["input"].as_str()?,
            None,
        )
        .is_ok_and(|journal| {
            journal["ready"] == true
                && journal["pending"]
                    .as_object()
                    .is_some_and(|pending| pending.len() == 1 && pending.contains_key(&effect_key))
        })
    {
        return None;
    }
    Some(effect_key)
}

enum HumanGateSettlement<'a> {
    Answer(&'a Value),
    Expiry { event: &'a Value, legacy: bool },
    Stop,
}

fn human_gate_decision_payload(
    run: &Value,
    page: &Value,
    gate: &Value,
    flow: &tofu_orchestration::engine_runtime::HumanGateFlow,
    now: f64,
    settlement: HumanGateSettlement<'_>,
) -> Option<(Value, String)> {
    use tofu_orchestration::engine_runtime::execution_finish_plan;
    use tofu_orchestration::journal::fingerprint;
    use tofu_orchestration::lifecycle::classify_terminal_outcome;
    use tofu_orchestration::recovery_runtime::{
        plan_cancel_human_wait, plan_continuation_resolution,
    };

    let gate_id = gate["request_id"].as_str()?;
    let mode = gate["mode"].as_str()?;
    let generation = fingerprint(&json!(gate_id));
    let answer = match settlement {
        HumanGateSettlement::Answer(answer) => answer,
        _ => &Value::Null,
    };
    let decision = if matches!(settlement, HumanGateSettlement::Stop) {
        plan_cancel_human_wait(gate, &generation[..32])?
    } else {
        plan_continuation_resolution(
            gate_id,
            answer,
            mode,
            "paused",
            page["events"].as_array()?,
            now,
            &generation[..32],
        )
    };
    if decision["action"] != "claim" {
        return None;
    }
    let engine_status = if decision["record"]["result"]["aborted"] == true {
        "aborted"
    } else {
        "completed"
    };
    let outcome = classify_terminal_outcome(engine_status, "", "", "", None, &[], &[]);
    let context = decision["record"]["result"]["context"].as_str()?;
    let finish = execution_finish_plan(&outcome.as_dict(), 0, 0.0, context, &Value::Null);
    let resolved = match settlement {
        HumanGateSettlement::Expiry { event, .. } => event,
        _ => &decision["resolved_request"],
    };
    let mut events = vec![decision["claim"].clone(), resolved.clone()];
    if engine_status == "completed" {
        events.extend_from_slice(flow.after_gate());
    }
    events.push(finish["flow_complete_event"].clone());
    let mut proof = json!({
        "source_created_at":run["created_at"],"source_cursor":page["next_cursor"],
        "request_id":gate_id,"mode":mode,"answer":answer,
        "events":events,
    });
    if flow.has_branches() {
        proof["first_edge_branch"] = json!(true);
    }
    match settlement {
        HumanGateSettlement::Expiry { legacy: true, .. } => proof["legacy_expiry"] = json!(true),
        HumanGateSettlement::Stop => proof["owner_cancel"] = json!(true),
        _ => {}
    }
    let receipt_id = format!("orchestration-human-decision:{}", fingerprint(&proof));
    Some((proof, receipt_id))
}

async fn stop_paused_human_gate(
    routes: &NativeRoutes,
    owner: i64,
    run_id: &str,
    run: &Value,
) -> Result<Option<Value>, crate::routes::RouteStorageError> {
    use tofu_contracts::orchestration_human_gate::{pause, FIELD};
    use tofu_orchestration::engine_runtime::prepare_human_gate_continuation;

    if matches!(
        run["created_by"].as_str(),
        Some("goal_run" | "chat_goal_mode")
    ) {
        return Ok(None);
    }
    let Some(input) = run["input"].as_str() else {
        return Ok(None);
    };
    let Ok(flow) = prepare_human_gate_continuation(&run["definition"], input) else {
        return Ok(None);
    };
    let mut scope = boundary_payload(owner, "");
    scope.insert("run_id".into(), json!(run_id));
    let page = routes
        .query("orchestration.event.page", scope.clone())
        .await?;
    let Some(opening) = page["events"]
        .as_array()
        .filter(|_| page["caught_up"] == true && page["cursor_reset"] == false)
    else {
        return Ok(None);
    };
    // If a reply won before this page was read, report the terminal conflict.
    if opening
        .last()
        .is_some_and(|event| event["type"] == "flow_complete")
    {
        return Err(crate::routes::RouteStorageError::new(
            "database_conflict",
            "The human wait has already settled",
            false,
            None,
            None,
        ));
    }
    let Some(gate) = pause(opening) else {
        return Ok(None);
    };
    if durable_human_effect(run_id, run, &flow, opening, gate).is_none() {
        return Ok(None);
    }
    let now = crate::routes::now_millis() as f64 / 1000.0;
    let Some((proof, receipt)) =
        human_gate_decision_payload(run, &page, gate, &flow, now, HumanGateSettlement::Stop)
    else {
        return Ok(None);
    };
    scope.insert(FIELD.into(), proof);
    routes
        .command("orchestration.run.update_status", scope, Some(receipt))
        .await
        .map(Some)
}

async fn observe_human_gate_expiry(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    run: &mut Map<String, Value>,
) -> Result<(), crate::routes::RouteStorageError> {
    use tofu_contracts::orchestration_human_gate::{legacy_expiry_pause, pause, FIELD};
    use tofu_orchestration::engine_runtime::prepare_human_gate_continuation;
    use tofu_orchestration::recovery_runtime::plan_expire_wait;

    if !tenant.is_empty() || run.get("status").and_then(Value::as_str) != Some("paused") {
        return Ok(());
    }
    let Some(run_id) = run.get("id").and_then(Value::as_str) else {
        return Ok(());
    };
    let mut scope = boundary_payload(owner, tenant);
    scope.insert("run_id".into(), json!(run_id));
    let page = routes
        .query("orchestration.event.page", scope.clone())
        .await?;
    let Some(events) = page["events"]
        .as_array()
        .filter(|_| page["caught_up"] == true && page["cursor_reset"] == false)
    else {
        return Ok(());
    };
    let Some(last) = events.last() else {
        return Ok(());
    };
    let now = crate::routes::now_millis() as f64 / 1000.0;
    let expiry = plan_expire_wait(last, now);
    let mut latest;
    let legacy = expiry["action"] == "update_only";
    if legacy || expiry["action"] == "claim_and_update" {
        let opening = if legacy {
            &events[..events.len() - 1]
        } else {
            events
        };
        let gate = if legacy {
            legacy_expiry_pause(events)
        } else {
            pause(events)
        };
        let Some(gate) = gate else {
            return Ok(());
        };
        if legacy && plan_expire_wait(gate, now)["action"] != "claim_and_update" {
            return Ok(());
        }
        latest = if run.contains_key("definition") {
            Value::Object(run.clone())
        } else {
            routes.query("orchestration.run.get", scope.clone()).await?
        };
        if latest["status"] == "paused" {
            if matches!(
                latest["created_by"].as_str(),
                Some("goal_run" | "chat_goal_mode")
            ) {
                return Ok(());
            }
            let Some(input) = latest["input"].as_str() else {
                return Ok(());
            };
            let Ok(flow) = prepare_human_gate_continuation(&latest["definition"], input) else {
                return Ok(());
            };
            if durable_human_effect(run_id, &latest, &flow, opening, gate).is_none() {
                return Ok(());
            }
            let expiry_event = if legacy { last } else { &expiry["event"] };
            let Some((proof, receipt)) = human_gate_decision_payload(
                &latest,
                &page,
                gate,
                &flow,
                now,
                HumanGateSettlement::Expiry {
                    event: expiry_event,
                    legacy,
                },
            ) else {
                return Ok(());
            };
            let mut command = scope.clone();
            command.insert(FIELD.into(), proof);
            match routes
                .command("orchestration.run.update_status", command, Some(receipt))
                .await
            {
                Ok(_) => {}
                Err(error) if error.code == "database_conflict" => {}
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "database_protocol_error" | "database_unsupported"
                    ) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
            latest = routes.query("orchestration.run.get", scope).await?;
        }
    } else if last["type"] == "flow_complete" {
        // An answer may have settled the run between the header and event reads.
        latest = routes.query("orchestration.run.get", scope).await?;
    } else {
        return Ok(());
    }
    if latest.get("created_at") == run.get("created_at") {
        for (key, value) in run {
            if let Some(current) = latest.get(key) {
                *value = current.clone();
            }
        }
    }
    Ok(())
}

async fn resolve_durable_human_gate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
    gate_id: &str,
    mode: &str,
    answer: Value,
) -> Response<BoxBody> {
    use tofu_contracts::orchestration_human_gate::{pause, FIELD};
    use tofu_orchestration::engine_runtime::prepare_human_gate_continuation;
    use tofu_orchestration::recovery_runtime::parse_and_validate_resolve_args;

    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant = tenant_id_str(principal);
    let unsupported = || {
        crate::routes::v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "orchestration_runtime_unavailable",
            "The human gate needs a different orchestration continuation",
            path,
            request_id,
        )
    };
    let conflict = || {
        v4_conflict(
            method,
            "The durable human decision no longer matches the gate",
            path,
            request_id,
        )
    };
    let storage_problem = |error: &crate::routes::RouteStorageError| {
        crate::routes::v4_storage_problem(method, error, path, request_id, false)
    };
    if !tenant.is_empty() {
        return unsupported();
    }
    let parsed = match parse_and_validate_resolve_args(gate_id, &answer, mode, 8000) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(run_id) = parsed["run_id"].as_str().filter(|id| !id.is_empty()) else {
        return v4_bad_request(method, "Malformed durable human request", path, request_id);
    };
    let mut scope = boundary_payload(owner_id, &tenant);
    scope.insert("run_id".into(), json!(run_id));
    let run = match routes.query("orchestration.run.get", scope.clone()).await {
        Ok(run) if run.is_object() => run,
        Ok(_) => return v4_not_found(method, "Human request not found", path, request_id),
        Err(error) => return storage_problem(&error),
    };
    let Some(input) = run["input"].as_str() else {
        return unsupported();
    };
    let definition = &run["definition"];
    let Ok(flow) = prepare_human_gate_continuation(definition, input) else {
        return unsupported();
    };
    if matches!(
        run["created_by"].as_str(),
        Some("goal_run" | "chat_goal_mode")
    ) {
        return unsupported();
    }
    let mut query = scope.clone();
    query.insert("cursor".into(), json!(0));
    let page = match routes.query("orchestration.event.page", query).await {
        Ok(page) => page,
        Err(error) => return storage_problem(&error),
    };
    let Some(events) = page["events"]
        .as_array()
        .filter(|_| page["caught_up"] == true && page["cursor_reset"] == false)
    else {
        return unsupported();
    };
    let opening_len = flow.opening_event_count();
    let Some(opening) = events.get(..opening_len) else {
        return unsupported();
    };
    let Some(gate) = pause(opening) else {
        return unsupported();
    };
    if gate["request_id"] != gate_id || gate["mode"] != mode {
        return conflict();
    }
    let Some(effect_key) = durable_human_effect(run_id, &run, &flow, opening, gate) else {
        return conflict();
    };
    let action = if mode == "approve" {
        "approve_gate"
    } else {
        "input_gate"
    };
    let accepted = |status: &str| {
        v4_json_response(
            method,
            StatusCode::OK,
            &json!({"request_id":request_id,"mutation":
                orch_mutation_envelope(action, true, "accepted", gate_id, status, Some(true), Some(true), false, false)
            }),
            request_id,
        )
    };
    let tail = &events[opening_len..];
    if let [decision, resolved, picks @ .., complete] = tail {
        if decision["type"] != "execution_effect_completed"
            || decision["kind"] != "human"
            || decision["key"] != effect_key
            || decision["decision_request_id"] != gate_id
            || resolved["type"] != "human_resolved"
            || resolved["request_id"] != gate_id
            || complete["type"] != "flow_complete"
            || decision["decision_answer"] != answer
        {
            return conflict();
        }
        let Some(status @ ("done" | "aborted")) = complete["lifecycle_status"].as_str() else {
            return conflict();
        };
        let expected = if status == "done" {
            flow.after_gate()
        } else {
            &[]
        };
        if !tofu_contracts::orchestration_human_gate::same_branch_events(expected, picks) {
            return conflict();
        }
        return match routes.query("orchestration.run.get", scope).await {
            Ok(settled)
                if settled["created_at"] == run["created_at"] && settled["status"] == status =>
            {
                accepted(status)
            }
            Ok(_) => conflict(),
            Err(error) => storage_problem(&error),
        };
    }
    if !tail.is_empty() || run["status"] != "paused" {
        return conflict();
    }
    let now = crate::routes::now_millis() as f64 / 1000.0;
    let Some((proof, receipt_id)) = human_gate_decision_payload(
        &run,
        &page,
        gate,
        &flow,
        now,
        HumanGateSettlement::Answer(&answer),
    ) else {
        return conflict();
    };
    scope.insert(FIELD.into(), proof);
    match routes
        .command("orchestration.run.update_status", scope, Some(receipt_id))
        .await
    {
        Ok(value) if matches!(value["status"].as_str(), Some("done" | "aborted")) => {
            accepted(value["status"].as_str().unwrap_or_default())
        }
        Ok(_) => conflict(),
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_protocol_error" | "database_unsupported"
            ) =>
        {
            unsupported()
        }
        Err(error) => storage_problem(&error),
    }
}

pub(super) fn completed_live_abort(
    method: &Method,
    task_id: &str,
    exists: bool,
    request_id: &str,
) -> Response<BoxBody> {
    let (status, reason, run_status, detail) = if exists {
        (
            StatusCode::CONFLICT,
            "terminal",
            "done",
            "Run is already terminal",
        )
    } else {
        (StatusCode::NOT_FOUND, "not_found", "", "Run not found")
    };
    let mutation = orch_mutation_envelope(
        "abort_run",
        false,
        reason,
        task_id,
        run_status,
        exists.then_some(true),
        Some(exists),
        false,
        true,
    );
    raw_mutation_error(method, status, detail, mutation, request_id)
}

fn raw_mutation_error(
    method: &Method,
    status: StatusCode,
    error: &str,
    mutation: Value,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(false));
    body.insert("error".to_owned(), Value::String(error.to_owned()));
    body.insert("mutation".to_owned(), mutation);
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    raw_json_response(method, status, &Value::Object(body))
}

#[allow(clippy::too_many_arguments)]
async fn handle_delete_task(
    routes: &NativeRoutes,
    run_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = tenant_id_str(principal);
    let mut get_payload = boundary_payload(owner_id, &tenant);
    get_payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    let run_opt = match routes.query("orchestration.run.get", get_payload).await {
        Ok(Value::Null) => None,
        Ok(Value::Object(obj)) => Some(obj),
        Ok(_) => None,
        Err(_) => {
            return Some(v4_internal_error(
                method,
                "RunServiceError",
                path,
                request_id,
            ));
        }
    };

    let Some(run) = run_opt else {
        let mutation = delete_run_mutation_envelope(
            false,
            "not_found",
            run_id,
            "",
            None,
            Some(false),
            false,
            true,
        );
        return Some(raw_mutation_error(
            method,
            StatusCode::NOT_FOUND,
            "Run not found",
            mutation,
            request_id,
        ));
    };

    if run.get("status").and_then(Value::as_str) == Some("paused") {
        return Some(v4_conflict(
            method,
            "Resume the run before deleting it",
            path,
            request_id,
        ));
    }

    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_terminal = run.get("terminal").and_then(Value::as_bool) == Some(true)
        || TERMINAL_RUN_STATUSES.contains(&status.as_str());
    if !is_terminal {
        let mutation = delete_run_mutation_envelope(
            false,
            "active",
            run_id,
            &status,
            Some(false),
            Some(true),
            false,
            true,
        );
        return Some(raw_mutation_error(
            method,
            StatusCode::CONFLICT,
            "Active run must be aborted before deletion",
            mutation,
            request_id,
        ));
    }

    let mut del_payload = boundary_payload(owner_id, &tenant);
    del_payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    let cmd_id = random_hex(16)
        .ok()
        .map(|h| format!("orchestration.run.delete:{h}"));
    let deleted = match routes
        .command("orchestration.run.delete", del_payload, cmd_id)
        .await
    {
        Ok(Value::Object(obj)) => obj.get("deleted").and_then(Value::as_bool) == Some(true),
        _ => false,
    };
    if deleted {
        let mutation = delete_run_mutation_envelope(
            true,
            "accepted",
            run_id,
            &status,
            Some(true),
            Some(false),
            false,
            false,
        );
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"mutation": mutation}),
            request_id,
        ));
    }

    let mutation = delete_run_mutation_envelope(
        false,
        "persistence_failed",
        run_id,
        &status,
        Some(true),
        None,
        true,
        true,
    );
    Some(raw_mutation_error(
        method,
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to delete orchestration run",
        mutation,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_match_parser_matches_python_precondition_rules() {
        let mut h = HeaderMap::new();
        assert_eq!(parse_if_match(&h), Err("If-Match is required"));

        h.insert(IF_MATCH, HeaderValue::from_static("\"1733097600000\""));
        assert_eq!(parse_if_match(&h), Ok(1_733_097_600_000));

        h.insert(IF_MATCH, HeaderValue::from_static("W/\"42\""));
        assert_eq!(parse_if_match(&h), Ok(42));

        h.insert(IF_MATCH, HeaderValue::from_static("\"abc\""));
        assert_eq!(
            parse_if_match(&h),
            Err("If-Match must be a quoted updatedAt integer")
        );

        h.insert(IF_MATCH, HeaderValue::from_static("\"9007199254740992\""));
        assert_eq!(
            parse_if_match(&h),
            Err("If-Match version exceeds the safe integer range")
        );
    }
}
