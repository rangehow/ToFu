//! Native Rust handlers for orchestration authoring, definition CRUD, and
//! runtime start routes (mirrors `packages/tofu-front-rs/host/src/routes/orchestration_*_routes.py`):
//! - `POST` `/api/v4/orchestrations` (100% native via `orchestration.definition.create`)
//! - `PUT` `/api/v4/orchestrations/{orch_id}` (100% native via `orchestration.definition.update`)
//! - `POST` `/api/v4/orchestrations/validate` (100% native DAG/node/edge validator)
//! - `POST` `/api/v4/orchestrations/compose` (100% native LLM composer + validation/layout)
//! - `POST` `/api/v4/orchestrations/plan` (100% native inspection + dry-run plan compiler)
//! - `POST` `/api/v4/orchestrations/run` (ephemeral linear control flow execution)
//! - `POST` `/api/v4/orchestrations/tasks` (durable linear control flow execution)

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, parse_json_body, percent_decode_segment, random_hex, require_owner_id,
    tenant_id_str, v4_bad_request, v4_conflict, v4_internal_error, v4_json_response,
    v4_json_response_with_headers, v4_not_found, v4_status_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{HeaderValue, ETAG, IF_MATCH};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};

mod control_start;
pub(super) mod durable_role;
mod live_replay;
mod text_role;

pub(super) fn task_alias_id(path: &str) -> Option<String> {
    [
        "/api/v4/tasks/",
        "/api/v4/chat/abort/",
        "/api/v4/chat/interrupt-command/",
        "/api/v4/chat/background-command/",
    ]
    .iter()
    .find_map(|prefix| path.strip_prefix(prefix))
    .and_then(|tail| percent_decode_segment(tail.split('/').next()?))
}

pub(super) fn hides_text_role_task_alias(task: &str, tenant_labeled: bool) -> bool {
    task.starts_with(durable_role::WORKER_PREFIX)
        || task.starts_with(tofu_contracts::orchestration_role_chain::TASK_PREFIX)
        || (tenant_labeled && task.starts_with(text_role::ID_PREFIX))
}

pub(super) use live_replay::{poll_completed, CompletedReplays};

const MAX_DEFINITION_VERSION: i64 = 9_007_199_254_740_991;

const RESERVED_ORCH_IDS: [&str; 8] = [
    "tasks",
    "authoring-contract",
    "validate",
    "compose",
    "layout",
    "plan",
    "run",
    "builtin",
];

enum OrchExtRoute {
    CreateDef,
    UpdateDef(String),
    Validate,
    Compose,
    Plan,
    Run,
    CreateTask,
}

fn match_route(method: &Method, path: &str) -> Option<OrchExtRoute> {
    match (method, path) {
        (&Method::POST, "/api/v4/orchestrations") => Some(OrchExtRoute::CreateDef),
        (&Method::POST, "/api/v4/orchestrations/validate") => Some(OrchExtRoute::Validate),
        (&Method::POST, "/api/v4/orchestrations/compose") => Some(OrchExtRoute::Compose),
        (&Method::POST, "/api/v4/orchestrations/plan") => Some(OrchExtRoute::Plan),
        (&Method::POST, "/api/v4/orchestrations/run") => Some(OrchExtRoute::Run),
        (&Method::POST, "/api/v4/orchestrations/tasks") => Some(OrchExtRoute::CreateTask),
        (&Method::PUT, _) => {
            let raw_id = path.strip_prefix("/api/v4/orchestrations/")?;
            if raw_id.is_empty() || raw_id.contains('/') || RESERVED_ORCH_IDS.contains(&raw_id) {
                return None;
            }
            Some(OrchExtRoute::UpdateDef(percent_decode_segment(raw_id)?))
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match_route(method, path).is_some()
}

fn boundary_payload(owner_id: i64, tenant_id: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload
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

fn validate_definition_graph(def: &Map<String, Value>) -> Vec<String> {
    let mut errors = Vec::new();
    let mut node_ids: HashSet<String> = HashSet::new();
    match def.get("nodes").and_then(Value::as_array) {
        None => errors.push("definition.nodes must be a non-empty array".to_owned()),
        Some(nodes) if nodes.is_empty() => {
            errors.push("definition.nodes must contain at least one node".to_owned());
        }
        Some(nodes) => {
            for (idx, node) in nodes.iter().enumerate() {
                let Some(obj) = node.as_object() else {
                    errors.push(format!("nodes[{idx}] must be an object"));
                    continue;
                };
                let nid = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if nid.is_empty() {
                    errors.push(format!("nodes[{idx}].id is required"));
                } else if !node_ids.insert(nid.to_owned()) {
                    errors.push(format!("duplicate node id '{nid}'"));
                }
            }
        }
    }
    let mut indeg: HashMap<String, usize> = node_ids.iter().map(|id| (id.clone(), 0)).collect();
    let mut adj: HashMap<String, Vec<String>> =
        node_ids.iter().map(|id| (id.clone(), Vec::new())).collect();
    if let Some(edges_val) = def.get("edges") {
        let Some(edges) = edges_val.as_array() else {
            errors.push("definition.edges must be an array".to_owned());
            return errors;
        };
        for (idx, edge) in edges.iter().enumerate() {
            let Some(eobj) = edge.as_object() else {
                errors.push(format!("edges[{idx}] must be an object"));
                continue;
            };
            let from = eobj
                .get("from")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let to = eobj
                .get("to")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if from.is_empty() || to.is_empty() {
                errors.push(format!("edges[{idx}] requires non-empty 'from' and 'to'"));
                continue;
            }
            if !node_ids.contains(from) {
                errors.push(format!(
                    "edges[{idx}].from references unknown node '{from}'"
                ));
            }
            if !node_ids.contains(to) {
                errors.push(format!("edges[{idx}].to references unknown node '{to}'"));
            }
            if node_ids.contains(from) && node_ids.contains(to) {
                if let Some(list) = adj.get_mut(from) {
                    list.push(to.to_owned());
                }
                if let Some(c) = indeg.get_mut(to) {
                    *c += 1;
                }
            }
        }
    }
    if errors.is_empty() && !node_ids.is_empty() {
        // Kahn's algorithm cycle detection (unless definition explicitly uses loop edges).
        let mut q: VecDeque<String> = indeg
            .iter()
            .filter(|&(_, &v)| v == 0)
            .map(|(k, _)| k.clone())
            .collect();
        let mut visited = 0usize;
        while let Some(u) = q.pop_front() {
            visited += 1;
            if let Some(nbrs) = adj.get(&u) {
                for v in nbrs {
                    if let Some(d) = indeg.get_mut(v) {
                        *d = d.saturating_sub(1);
                        if *d == 0 {
                            q.push_back(v.clone());
                        }
                    }
                }
            }
        }
        let allows_cycles = def
            .get("edges")
            .and_then(Value::as_array)
            .is_some_and(|es| {
                es.iter()
                    .any(|e| e.get("kind").and_then(Value::as_str) == Some("loop"))
            });
        if visited < node_ids.len() && !allows_cycles {
            errors.push("orchestration graph contains a cycle".to_owned());
        }
    }
    errors
}

fn entry_response_with_etag(
    method: &Method,
    status: StatusCode,
    mut entry: Map<String, Value>,
    request_id: &str,
) -> Response<BoxBody> {
    let updated_at = entry
        .get("updatedAt")
        .and_then(Value::as_i64)
        .filter(|&v| (0..=MAX_DEFINITION_VERSION).contains(&v));
    entry.insert(
        "format".to_owned(),
        Value::String("tofu.orchestration.definition-entry/v1".to_owned()),
    );
    let data = Value::Object(entry);
    if let Some(ver) = updated_at {
        if let Ok(etag) = HeaderValue::from_str(&format!("\"{ver}\"")) {
            return v4_json_response_with_headers(
                method,
                status,
                &data,
                request_id,
                None,
                &[(ETAG, etag)],
            );
        }
    }
    v4_json_response(method, status, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = tenant_id_str(principal);

    match route {
        OrchExtRoute::Validate => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let def_obj = parsed
                .get("definition")
                .and_then(Value::as_object)
                .unwrap_or(&parsed);
            let errors = validate_definition_graph(def_obj);
            let diagnostics: Vec<Value> = errors
                .iter()
                .map(|e| json!({"severity": "error", "code": "invalid_definition", "message": e}))
                .collect();
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "valid": errors.is_empty(),
                    "errors": errors,
                    "warnings": [],
                    "diagnostics": diagnostics,
                    "contract": "tofu.orchestration/v1",
                }),
                request_id,
            ))
        }
        OrchExtRoute::Compose => Some(
            handle_compose(
                routes, method, path, headers, body, owner, &tenant_id, request_id,
            )
            .await,
        ),
        OrchExtRoute::CreateDef => {
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let mut def_obj = parsed
                .get("definition")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| parsed.clone());
            if let Some(name) = parsed
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                def_obj
                    .entry("name".to_owned())
                    .or_insert_with(|| Value::String(name.trim().to_owned()));
            }
            let errors = validate_definition_graph(&def_obj);
            if !errors.is_empty() {
                return Some(v4_bad_request(method, &errors[0], path, request_id));
            }
            let suffix = match random_hex(8) {
                Ok(h) => h,
                Err(_) => {
                    return Some(v4_internal_error(
                        method,
                        "DefinitionServiceError",
                        path,
                        request_id,
                    ));
                }
            };
            let orch_id = parsed
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !RESERVED_ORCH_IDS.contains(s))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("orch_{suffix}"));
            let mut payload = boundary_payload(owner, &tenant_id);
            payload.insert(
                "orchestration_id".to_owned(),
                Value::String(orch_id.clone()),
            );
            payload.insert("definition".to_owned(), Value::Object(def_obj));
            payload.insert("now_ms".to_owned(), Value::from(now_millis()));
            match routes
                .command(
                    "orchestration.definition.create",
                    payload,
                    Some(format!(
                        "orchestration.definition.create:{orch_id}:{suffix}"
                    )),
                )
                .await
            {
                Ok(Value::Object(entry)) => Some(entry_response_with_etag(
                    method,
                    StatusCode::CREATED,
                    entry,
                    request_id,
                )),
                Ok(_) => Some(v4_internal_error(
                    method,
                    "Failed to create orchestration definition",
                    path,
                    request_id,
                )),
                Err(err) if err.code == "database_conflict" => Some(v4_conflict(
                    method,
                    "Orchestration definition id already exists",
                    path,
                    request_id,
                )),
                Err(_) => Some(v4_internal_error(
                    method,
                    "DefinitionServiceError",
                    path,
                    request_id,
                )),
            }
        }
        OrchExtRoute::UpdateDef(orch_id) => {
            let expected_updated_at = match parse_if_match(headers) {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let mut def_obj = parsed
                .get("definition")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| parsed.clone());
            if let Some(name) = parsed
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                def_obj
                    .entry("name".to_owned())
                    .or_insert_with(|| Value::String(name.trim().to_owned()));
            }
            let errors = validate_definition_graph(&def_obj);
            if !errors.is_empty() {
                return Some(v4_bad_request(method, &errors[0], path, request_id));
            }
            let suffix = match random_hex(8) {
                Ok(h) => h,
                Err(_) => {
                    return Some(v4_internal_error(
                        method,
                        "DefinitionServiceError",
                        path,
                        request_id,
                    ));
                }
            };
            let mut payload = boundary_payload(owner, &tenant_id);
            payload.insert(
                "orchestration_id".to_owned(),
                Value::String(orch_id.clone()),
            );
            payload.insert("definition".to_owned(), Value::Object(def_obj));
            payload.insert(
                "expected_updated_at".to_owned(),
                Value::from(expected_updated_at),
            );
            payload.insert("now_ms".to_owned(), Value::from(now_millis()));
            let result = match routes
                .command(
                    "orchestration.definition.update",
                    payload,
                    Some(format!(
                        "orchestration.definition.update:{orch_id}:{suffix}"
                    )),
                )
                .await
            {
                Ok(Value::Object(obj)) => obj,
                _ => {
                    return Some(v4_internal_error(
                        method,
                        "DefinitionServiceError",
                        path,
                        request_id,
                    ));
                }
            };
            if result.get("conflict").and_then(Value::as_bool) == Some(true) {
                return Some(v4_conflict(
                    method,
                    "Orchestration changed since the client read it",
                    path,
                    request_id,
                ));
            }
            let Some(Value::Object(entry)) = result.get("entry").cloned() else {
                return Some(v4_not_found(
                    method,
                    "Orchestration not found",
                    path,
                    request_id,
                ));
            };
            Some(entry_response_with_etag(
                method,
                StatusCode::OK,
                entry,
                request_id,
            ))
        }
        kind @ (OrchExtRoute::CreateTask | OrchExtRoute::Run) => Some(
            control_start::handle(
                routes,
                method,
                path,
                headers,
                body,
                owner,
                &tenant_id,
                principal.map_or("", |auth| auth.key_id.as_str()),
                matches!(kind, OrchExtRoute::CreateTask),
                request_id,
            )
            .await,
        ),
        OrchExtRoute::Plan => Some(
            handle_plan(
                routes, method, path, headers, body, owner, &tenant_id, request_id,
            )
            .await,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_plan(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    owner: i64,
    tenant_id: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let (definition, definition_source) =
        if let Some(inline) = parsed.get("definition").filter(|v| v.is_object()) {
            (inline.clone(), "inline".to_owned())
        } else if let Some(stored_id) = parsed
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut q = boundary_payload(owner, tenant_id);
            q.insert(
                "orchestration_id".to_owned(),
                Value::String(stored_id.to_owned()),
            );
            match routes.query("orchestration.definition.get", q).await {
                Ok(Value::Object(mut row)) => {
                    let Some(def) = row.remove("definition").filter(Value::is_object) else {
                        return v4_not_found(method, "Orchestration not found", path, request_id);
                    };
                    (def, format!("stored:{stored_id}"))
                }
                Ok(_) => {
                    return v4_not_found(method, "Orchestration not found", path, request_id);
                }
                Err(_) => {
                    return v4_internal_error(method, "DefinitionServiceError", path, request_id);
                }
            }
        } else {
            return v4_bad_request(
                method,
                "Provide either 'definition' or stored 'id'",
                path,
                request_id,
            );
        };

    let inspection = tofu_orchestration::validation::inspect_definition(&definition, true);
    let plan = inspection.get("plan").cloned().unwrap_or_else(|| {
        json!({
            "ok": false,
            "steps": [],
            "error": "Plan compilation unavailable",
        })
    });
    let mut response =
        tofu_orchestration::contracts::inspection_response_fields(&inspection, false);
    if let Some(obj) = response.as_object_mut() {
        obj.insert(
            "ok".to_owned(),
            plan.get("ok").cloned().unwrap_or(Value::Bool(false)),
        );
        obj.insert(
            "steps".to_owned(),
            plan.get("steps").cloned().unwrap_or_else(|| json!([])),
        );
        obj.insert(
            "error".to_owned(),
            plan.get("error").cloned().unwrap_or(Value::Null),
        );
        obj.insert(
            "definitionSource".to_owned(),
            Value::String(definition_source),
        );
    }
    v4_json_response(method, StatusCode::OK, &response, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_compose(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    owner: i64,
    tenant_id: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let req = match parsed.get("requirement") {
        None | Some(Value::Null) => {
            return v4_bad_request(method, "requirement is required", path, request_id);
        }
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return v4_bad_request(method, "requirement is required", path, request_id);
            }
            if trimmed.chars().count() > tofu_orchestration::specs::MAX_COMPOSE_REQUIREMENT_LENGTH {
                return v4_bad_request(
                    method,
                    &format!(
                        "requirement exceeds max length ({})",
                        tofu_orchestration::specs::MAX_COMPOSE_REQUIREMENT_LENGTH
                    ),
                    path,
                    request_id,
                );
            }
            trimmed
        }
        Some(_) => {
            return v4_bad_request(method, "requirement must be a string", path, request_id);
        }
    };
    let current = match parsed.get("current") {
        None | Some(Value::Null) => None,
        Some(value) if value.is_object() => Some(value),
        Some(_) => {
            return v4_bad_request(method, "current must be an object", path, request_id);
        }
    };
    let history = match parsed.get("history") {
        None | Some(Value::Null) => &Value::Null,
        Some(value) if value.is_array() => value,
        Some(_) => {
            return v4_bad_request(method, "history must be an array", path, request_id);
        }
    };

    let messages = tofu_orchestration::specs::build_composer_messages(req, current, history);
    let target = match crate::routes::myday::decomposition::resolve_authorized_text_target(
        routes, owner, tenant_id,
    )
    .await
    {
        Ok(target) => target,
        Err(status) => {
            return v4_status_problem(
                method,
                status,
                "No configured text model is available for orchestration composition.",
                path,
                request_id,
            );
        }
    };
    let raw_text = match target.complete(routes, &messages).await {
        Ok(text) => text,
        Err(status) => {
            return v4_status_problem(
                method,
                status,
                "The configured model could not compose an orchestration graph.",
                path,
                request_id,
            );
        }
    };
    let payload = finalize_compose_output(&raw_text);
    v4_json_response(method, StatusCode::OK, &payload, request_id)
}

fn validation_summary(inspection: &Value) -> Value {
    json!({
        "ok": inspection.get("ok").and_then(Value::as_bool).unwrap_or(false),
        "errors": inspection.get("errors").cloned().unwrap_or_else(|| json!([])),
        "warnings": inspection.get("warnings").cloned().unwrap_or_else(|| json!([])),
        "diagnostics": inspection.get("diagnostics").cloned().unwrap_or_else(|| json!([])),
    })
}

fn joined_inspection_errors(inspection: &Value, fallback: &str) -> String {
    let joined = inspection
        .get("errors")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default();
    if joined.is_empty() {
        fallback.to_owned()
    } else {
        joined
    }
}

fn finalize_compose_output(raw_text: &str) -> Value {
    let Some(Value::Object(obj)) =
        tofu_knowledge_studio::daily_report::llm::extract_json(raw_text, true)
    else {
        return json!({
            "ok": false,
            "reply": "",
            "definition": Value::Null,
            "inspection": Value::Null,
            "validation": Value::Null,
            "error": "Composer model did not return a valid JSON object",
        });
    };
    let reply = obj
        .get("reply")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let Some(raw_def) = obj.get("definition").filter(|v| v.is_object()) else {
        return json!({
            "ok": false,
            "reply": reply,
            "definition": Value::Null,
            "inspection": Value::Null,
            "validation": Value::Null,
            "error": "Composer response did not include a definition object",
        });
    };
    let (prepared_opt, initial_inspection) =
        tofu_orchestration::validation::prepare_definition(raw_def, false);
    let Some(prepared) = prepared_opt else {
        let err_msg = joined_inspection_errors(
            &initial_inspection,
            "Generated orchestration definition failed validation",
        );
        return json!({
            "ok": false,
            "reply": reply,
            "definition": Value::Null,
            "inspection": initial_inspection,
            "validation": validation_summary(&initial_inspection),
            "error": err_msg,
        });
    };
    let laid_out = tofu_orchestration::graph::project_definition_layout(&prepared);
    let inspection = tofu_orchestration::validation::inspect_definition(&laid_out, true);
    let is_ok = inspection
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let validation = validation_summary(&inspection);
    if is_ok {
        json!({
            "ok": true,
            "reply": reply,
            "definition": laid_out,
            "inspection": inspection,
            "validation": validation,
            "error": Value::Null,
        })
    } else {
        let err_msg = joined_inspection_errors(
            &inspection,
            "Generated orchestration definition failed validation",
        );
        json!({
            "ok": false,
            "reply": reply,
            "definition": Value::Null,
            "inspection": inspection,
            "validation": validation,
            "error": err_msg,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct OrchTestStore {
        stored: HashMap<(i64, String, String), Value>,
    }

    impl ApiStoragePort for OrchTestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "orchestration.definition.get" => {
                    let owner = payload
                        .get("user_id")
                        .or_else(|| payload.get("owner_user_id"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let tenant = payload
                        .get("tenant_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let id = payload
                        .get("orchestration_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    Ok(self
                        .stored
                        .get(&(owner, tenant, id))
                        .cloned()
                        .unwrap_or(Value::Null))
                }
                "model_routing.get" => Ok(Value::Null),
                other => panic!("unexpected query in orchestrations_ext test: {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            panic!("unexpected command in orchestrations_ext test: {operation}")
        }
    }

    fn test_principal(owner: i64, tenant: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: "orch-test-key".to_owned(),
            name: "orch-test".to_owned(),
            scopes: ["chat".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: tenant.map(str::to_owned),
        }
    }

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers
    }

    fn valid_flow_definition() -> Value {
        json!({
            "schema": tofu_orchestration::specs::SCHEMA_ID,
            "name": "Review Pipeline",
            "nodes": [
                {"id": "start", "type": "control", "kind": "start"},
                {"id": "worker1", "type": "role", "role": "worker", "params": {"objective": "Draft solution"}},
                {"id": "stop", "type": "control", "kind": "stop"}
            ],
            "edges": [
                {"from": "start", "to": "worker1"},
                {"from": "worker1", "to": "stop"}
            ]
        })
    }

    async fn read_body_json(response: Response<BoxBody>) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn plan_inline_valid_definition_returns_steps_and_inspection() {
        let store = Arc::new(OrchTestStore {
            stored: HashMap::new(),
        });
        let routes = NativeRoutes::with_store(store);
        let principal = test_principal(7, Some("team"));
        let body = serde_json::to_vec(&json!({ "definition": valid_flow_definition() })).unwrap();

        let response = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/plan",
            &json_headers(),
            &body,
            Some(&principal),
            "req-plan-valid",
        )
        .await
        .expect("plan route matched");

        let (status, parsed) = read_body_json(response).await;
        assert_eq!(status, StatusCode::OK, "{parsed}");
        let data = &parsed["data"];
        assert_eq!(data["ok"], json!(true));
        assert!(data["error"].is_null());
        assert_eq!(data["definitionSource"], json!("inline"));
        let steps = data["steps"].as_array().expect("plan steps array");
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0]["node_id"], json!("start"));
        assert_eq!(steps[0]["action"], json!("start"));
        assert_eq!(steps[1]["node_id"], json!("worker1"));
        assert_eq!(steps[1]["action"], json!("run-agent"));
        assert_eq!(steps[2]["node_id"], json!("stop"));
        assert_eq!(steps[2]["action"], json!("stop"));
        assert_eq!(
            data["inspection"]["format"],
            json!(tofu_orchestration::validation::INSPECTION_FORMAT)
        );
        assert_eq!(data["inspection"]["ok"], json!(true));
        assert!(data["warnings"].is_array());
        assert_eq!(data["contract"]["nodes"], json!(3));
        assert_eq!(data["contract"]["edges"], json!(2));
    }

    #[tokio::test]
    async fn plan_inline_invalid_definition_returns_ok_false_and_error() {
        let store = Arc::new(OrchTestStore {
            stored: HashMap::new(),
        });
        let routes = NativeRoutes::with_store(store);
        let principal = test_principal(7, Some("team"));
        let invalid = json!({
            "nodes": [{"id": "start", "type": "control", "kind": "start"}],
            "edges": [{"from": "start", "to": "missing_node"}]
        });
        let body = serde_json::to_vec(&json!({ "definition": invalid })).unwrap();

        let response = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/plan",
            &json_headers(),
            &body,
            Some(&principal),
            "req-plan-invalid",
        )
        .await
        .expect("plan route matched");

        let (status, parsed) = read_body_json(response).await;
        assert_eq!(status, StatusCode::OK, "{parsed}");
        let data = &parsed["data"];
        assert_eq!(data["ok"], json!(false));
        assert_eq!(data["steps"], json!([]));
        assert!(data["error"].as_str().is_some_and(|e| !e.is_empty()));
        assert_eq!(data["inspection"]["ok"], json!(false));
        assert_eq!(data["definitionSource"], json!("inline"));
    }

    #[tokio::test]
    async fn plan_stored_definition_resolves_via_storage_and_404s_when_missing() {
        let mut stored = HashMap::new();
        stored.insert(
            (7, "team".to_owned(), "orch_saved".to_owned()),
            json!({
                "id": "orch_saved",
                "name": "Review Pipeline",
                "definition": valid_flow_definition(),
                "createdAt": 100,
                "updatedAt": 100,
            }),
        );
        let store = Arc::new(OrchTestStore { stored });
        let routes = NativeRoutes::with_store(store);
        let principal = test_principal(7, Some("team"));

        let body = serde_json::to_vec(&json!({ "id": "orch_saved" })).unwrap();
        let response = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/plan",
            &json_headers(),
            &body,
            Some(&principal),
            "req-plan-stored",
        )
        .await
        .expect("plan route matched");

        let (status, parsed) = read_body_json(response).await;
        assert_eq!(status, StatusCode::OK, "{parsed}");
        let data = &parsed["data"];
        assert_eq!(data["ok"], json!(true));
        assert_eq!(data["definitionSource"], json!("stored:orch_saved"));
        assert_eq!(data["steps"].as_array().map(Vec::len), Some(3));
        assert_eq!(data["inspection"]["ok"], json!(true));

        let missing_body = serde_json::to_vec(&json!({ "id": "orch_missing" })).unwrap();
        let missing_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/plan",
            &json_headers(),
            &missing_body,
            Some(&principal),
            "req-plan-missing",
        )
        .await
        .expect("plan route matched");
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

        let empty_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/plan",
            &json_headers(),
            b"{}",
            Some(&principal),
            "req-plan-empty",
        )
        .await
        .expect("plan route matched");
        assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn compose_validates_inputs_and_finalizes_model_output() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(OrchTestStore {
            stored: HashMap::new(),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(temp.path().to_path_buf());
        let principal = test_principal(7, Some("team"));

        for invalid_payload in [
            json!({}),
            json!({"requirement": "   "}),
            json!({"requirement": "build flow", "current": "not-an-object"}),
            json!({"requirement": "build flow", "history": "not-an-array"}),
        ] {
            let body = serde_json::to_vec(&invalid_payload).unwrap();
            let resp = handle(
                &routes,
                &Method::POST,
                "/api/v4/orchestrations/compose",
                &json_headers(),
                &body,
                Some(&principal),
                "req-compose-bad",
            )
            .await
            .expect("compose route matched");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{invalid_payload}");
        }

        // Without any configured text model, compose returns 503 Service Unavailable.
        let body = serde_json::to_vec(&json!({
            "requirement": "Create a researcher and writer pipeline",
            "history": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let unavail = handle(
            &routes,
            &Method::POST,
            "/api/v4/orchestrations/compose",
            &json_headers(),
            &body,
            Some(&principal),
            "req-compose-503",
        )
        .await
        .expect("compose route matched");
        assert_eq!(unavail.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Verify JSON extraction, canonicalization, layout, and inspection shaping.
        let fenced = format!(
            "```json\n{}\n```",
            json!({
                "reply": "Built a simple worker pipeline.",
                "definition": valid_flow_definition(),
            })
        );
        let ok_result = finalize_compose_output(&fenced);
        assert_eq!(ok_result["ok"], json!(true));
        assert_eq!(ok_result["reply"], json!("Built a simple worker pipeline."));
        assert!(ok_result["error"].is_null());
        assert_eq!(ok_result["inspection"]["ok"], json!(true));
        assert_eq!(ok_result["validation"]["ok"], json!(true));
        assert!(tofu_orchestration::graph::has_definition_layout(
            &ok_result["definition"]
        ));

        let bad_def = finalize_compose_output(
            &json!({
                "reply": "Broken graph",
                "definition": {"nodes": [], "edges": [{"from": "a", "to": "b"}]}
            })
            .to_string(),
        );
        assert_eq!(bad_def["ok"], json!(false));
        assert!(bad_def["definition"].is_null());
        assert_eq!(bad_def["inspection"]["ok"], json!(false));
        assert!(bad_def["error"].as_str().is_some_and(|e| !e.is_empty()));

        let non_json = finalize_compose_output("not json at all");
        assert_eq!(non_json["ok"], json!(false));
        assert!(non_json["definition"].is_null());
        assert!(non_json["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
}
