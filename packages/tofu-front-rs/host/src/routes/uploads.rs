//! Native Rust handlers for upload/media-capability & VLM-parse task routes
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/images/models`
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-tasks`
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-parse/{task_id}`
//! - `DELETE` `/api/v4/pdf/vlm-parse/{task_id}`

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, percent_decode_segment, query_param, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug)]
pub(crate) struct VlmParseTask {
    pub(crate) task_id: String,
    pub(crate) owner_user_id: i64,
    pub(crate) filename: String,
    pub(crate) status: String,
    pub(crate) pages: usize,
    pub(crate) text: String,
    pub(crate) created_at: f64,
}

impl VlmParseTask {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "task_id": self.task_id,
            "filename": self.filename,
            "status": self.status,
            "pages": self.pages,
            "text": self.text,
            "created_at": self.created_at,
        })
    }
}

fn vlm_tasks_store() -> &'static Mutex<HashMap<String, VlmParseTask>> {
    static TASKS: OnceLock<Mutex<HashMap<String, VlmParseTask>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register_vlm_task(task: VlmParseTask) {
    let mut guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(task.task_id.clone(), task);
}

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
        let mut models = Vec::new();
        if let Ok(Value::Object(row)) = routes.query("model_routing.get", payload).await {
            if let Some(offerings) = row
                .get("document")
                .and_then(Value::as_object)
                .and_then(|doc| doc.get("offerings"))
                .and_then(Value::as_array)
            {
                for item in offerings.iter().filter_map(Value::as_object) {
                    if item.get("enabled").and_then(Value::as_bool) == Some(false) {
                        continue;
                    }
                    let is_img = item
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .is_some_and(|a| a.iter().any(|c| c.as_str() == Some("image_gen")))
                        || item
                            .get("capabilities")
                            .and_then(Value::as_object)
                            .is_some_and(|m| {
                                m.get("image_gen").and_then(Value::as_bool) == Some(true)
                            })
                        || item.get("kind").and_then(Value::as_str) == Some("image_gen");
                    if is_img {
                        let id = item
                            .get("model_id")
                            .or_else(|| item.get("wire_model"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let provider_id = item
                            .get("provider_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !id.is_empty() {
                            models.push(json!({
                                "id": id,
                                "model": id,
                                "provider_id": provider_id,
                                "name": item.get("display_name").and_then(Value::as_str).unwrap_or(id),
                            }));
                        }
                    }
                }
            }
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "models": models }),
            request_id,
        ));
    }

    if path == "/api/v4/pdf/vlm-tasks" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let filename = query_param(query, "filename").unwrap_or_default();
        if filename.is_empty() {
            return Some(v4_bad_request(
                method,
                "filename parameter required",
                path,
                request_id,
            ));
        }
        let tasks: Vec<Value> = {
            let guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|t| t.owner_user_id == owner_id && t.filename == filename)
                .map(VlmParseTask::to_json)
                .collect()
        };
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "tasks": tasks }),
            request_id,
        ));
    }

    if let Some(raw_id) = path.strip_prefix("/api/v4/pdf/vlm-parse/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let task_id = percent_decode_segment(raw_id)?;
            if matches!(method, &Method::GET | &Method::HEAD) {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                let found = {
                    let guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .get(&task_id)
                        .filter(|t| t.owner_user_id == owner_id)
                        .map(VlmParseTask::to_json)
                };
                return match found {
                    Some(t) => Some(v4_conditional_read_response(
                        method, headers, &t, request_id,
                    )),
                    None => Some(v4_not_found(method, "Task not found", path, request_id)),
                };
            }
            if *method == Method::DELETE {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                let removed = {
                    let mut guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
                    if guard
                        .get(&task_id)
                        .is_some_and(|t| t.owner_user_id == owner_id)
                    {
                        guard.remove(&task_id).is_some()
                    } else {
                        false
                    }
                };
                return if removed {
                    Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({ "deleted": true, "task_id": task_id, "at": now_seconds() }),
                        request_id,
                    ))
                } else {
                    Some(v4_not_found(method, "Task not found", path, request_id))
                };
            }
        }
    }

    None
}
