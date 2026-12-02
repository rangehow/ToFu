//! Native Rust handlers for remaining Research Foundry write & resume routes
//! (mirrors `routes/api_v1/research.py`):
//! - `PUT` `/api/v4/research/workspace`
//! - `POST` `/api/v4/research/manuscript/scaffold`
//! - `POST` `/api/v4/research/workspace/draft-protocol`
//! - `POST` `/api/v4/research/records/{task_id}/resume`
//! - `POST` `/api/v4/research/actions/{task_id}/resume`

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, parse_json_body, percent_decode_segment, require_owner_id, v4_bad_request,
    v4_internal_error, v4_not_found, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{Map, Value};

const RUNS_NAMESPACE: &str = "research.runs.v1";

enum ResearchExtRoute {
    WorkspacePut,
    ManuscriptScaffold,
    DraftProtocol,
    RecordResume(String),
    ActionResume(String),
}

fn match_route(method: &Method, path: &str) -> Option<ResearchExtRoute> {
    match (method, path) {
        (&Method::PUT, "/api/v4/research/workspace") => Some(ResearchExtRoute::WorkspacePut),
        (&Method::POST, "/api/v4/research/manuscript/scaffold") => {
            Some(ResearchExtRoute::ManuscriptScaffold)
        }
        (&Method::POST, "/api/v4/research/workspace/draft-protocol") => {
            Some(ResearchExtRoute::DraftProtocol)
        }
        (&Method::POST, _) => {
            if let Some(rest) = path.strip_prefix("/api/v4/research/records/") {
                if let Some(raw_id) = rest.strip_suffix("/resume") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(ResearchExtRoute::RecordResume(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                }
            }
            if let Some(rest) = path.strip_prefix("/api/v4/research/actions/") {
                if let Some(raw_id) = rest.strip_suffix("/resume") {
                    if !raw_id.is_empty() && !raw_id.contains('/') {
                        return Some(ResearchExtRoute::ActionResume(percent_decode_segment(
                            raw_id,
                        )?));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match_route(method, path).is_some()
}

fn valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 160
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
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

    match route {
        ResearchExtRoute::WorkspacePut | ResearchExtRoute::ManuscriptScaffold => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let direction = parsed
                .get("direction")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if direction.is_empty() || !parsed.get("workspace").is_some_and(Value::is_object) {
                return Some(v4_bad_request(
                    method,
                    "direction and workspace are required",
                    path,
                    request_id,
                ));
            }
            let Some(exp_rev) = parsed.get("expected_revision") else {
                return Some(v4_bad_request(
                    method,
                    "expected_revision must be a non-negative integer",
                    path,
                    request_id,
                ));
            };
            if is_strict_int(exp_rev).is_none_or(|v| v < 0) {
                return Some(v4_bad_request(
                    method,
                    "expected_revision must be a non-negative integer",
                    path,
                    request_id,
                ));
            }
            None
        }
        ResearchExtRoute::DraftProtocol => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let direction = parsed
                .get("direction")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let idea_id = parsed
                .get("idea_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if direction.is_empty() || idea_id.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "direction and idea_id are required",
                    path,
                    request_id,
                ));
            }
            if let Some(stid) = parsed.get("source_task_id") {
                if !stid.as_str().is_some_and(|s| !s.is_empty()) {
                    return Some(v4_bad_request(
                        method,
                        "source_task_id must identify a saved research task",
                        path,
                        request_id,
                    ));
                }
            }
            None
        }
        ResearchExtRoute::RecordResume(task_id) => {
            if !valid_task_id(&task_id) {
                return Some(v4_bad_request(method, "invalid task_id", path, request_id));
            }
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(RUNS_NAMESPACE.to_owned()),
            );
            payload.insert(
                "key".to_owned(),
                Value::String(format!("{owner}:{task_id}")),
            );
            match routes.query("record.get", payload).await {
                Ok(Value::Null) => Some(v4_internal_error(method, "ValueError", path, request_id)),
                Ok(_) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ResearchExtRoute::ActionResume(task_id) => {
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if !parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Resume uses the original task policy; replacement fields are not accepted",
                    path,
                    request_id,
                ));
            }
            if !valid_task_id(&task_id) {
                return Some(v4_not_found(method, "Action not found", path, request_id));
            }
            let mut payload = Map::new();
            payload.insert(
                "namespace".to_owned(),
                Value::String(RUNS_NAMESPACE.to_owned()),
            );
            payload.insert(
                "key".to_owned(),
                Value::String(format!("{owner}:{task_id}")),
            );
            match routes.query("record.get", payload).await {
                Ok(Value::Null) => Some(v4_not_found(method, "Action not found", path, request_id)),
                Ok(_) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
    }
}
