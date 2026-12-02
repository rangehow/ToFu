//! Native Rust handlers for upload/media-capability & VLM-parse task routes
//! (mirrors `routes/upload.py`):
//! - `GET` / `HEAD` `/api/v4/images/models` (empty/no-offering fast-path directly
//!   over `model_routing.get`; populated offerings fall through cleanly to
//!   Python's `RouteCandidateCompiler`)
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-tasks` (gated by `!has_vlm_parse_start()`)
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-parse/{task_id}` (gated by `!has_vlm_parse_start()`)
//! - `DELETE` `/api/v4/pdf/vlm-parse/{task_id}` (gated by `!has_vlm_parse_start()`)

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, query_param, require_owner_id, tenant_id_str, v4_bad_request,
    v4_conditional_read_response, v4_not_found, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::DELETE {
        if let Some(raw_id) = path.strip_prefix("/api/v4/pdf/vlm-parse/") {
            return !raw_id.is_empty() && !raw_id.contains('/');
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/images/models" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner_user_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
        payload.insert(
            "tenant_id".to_owned(),
            Value::String(tenant_id_str(principal)),
        );
        return match routes.query("model_routing.get", payload).await {
            Ok(Value::Object(row)) => {
                let offerings = row
                    .get("document")
                    .and_then(Value::as_object)
                    .and_then(|doc| doc.get("offerings"))
                    .and_then(Value::as_array);
                if offerings.is_some_and(|arr| !arr.is_empty()) {
                    return None;
                }
                Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "models": [] }),
                    request_id,
                ))
            }
            Ok(Value::Null) => Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "models": [] }),
                request_id,
            )),
            Ok(_) | Err(_) => None,
        };
    }

    if path == "/api/v4/pdf/vlm-tasks" && matches!(method, &Method::GET | &Method::HEAD) {
        if require_owner_id(principal).is_none() {
            return Some(v4_unauthorized(method, path, request_id));
        }
        let filename = query_param(query, "filename").unwrap_or_default();
        if filename.is_empty() {
            return Some(v4_bad_request(
                method,
                "filename parameter required",
                path,
                request_id,
            ));
        }
        if routes.has_vlm_parse_start() {
            return None;
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "tasks": [] }),
            request_id,
        ));
    }

    if let Some(raw_id) = path.strip_prefix("/api/v4/pdf/vlm-parse/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let _task_id = percent_decode_segment(raw_id)?;
            if matches!(method, &Method::GET | &Method::HEAD | &Method::DELETE) {
                if require_owner_id(principal).is_none() {
                    return Some(v4_unauthorized(method, path, request_id));
                }
                if routes.has_vlm_parse_start() {
                    return None;
                }
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
        }
    }

    None
}
