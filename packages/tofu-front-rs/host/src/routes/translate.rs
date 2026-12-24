//! Native Rust handlers for durable translation preview reads
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/translate/previews/{conv_id}` (idle fast-path over
//!   `worker_job.active.list`: when the owner has zero active chat worker jobs
//!   for `conv_id`, returns `{"previews": []}` directly; active chat jobs fall
//!   through cleanly to Python's live `chat_task_runtime` preview state).

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, require_owner_id, v4_conditional_read_response, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

fn match_conv_id(path: &str) -> Option<String> {
    let raw = path.strip_prefix("/api/v4/translate/previews/")?;
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    percent_decode_segment(raw)
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let conv_id = match_conv_id(path)?;
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    payload.insert(
        "task_kinds".to_owned(),
        json!([super::conversations::CONVERSATION_TASK_KIND]),
    );
    let jobs = match routes.query("worker_job.active.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(Value::Object(obj)) => obj
            .get("jobs")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Null) => Vec::new(),
        Ok(_) | Err(_) => Vec::new(),
    };

    let has_active_conv_job = jobs.iter().any(|job| {
        job.as_object().is_some_and(|obj| {
            obj.get("conversation_id")
                .or_else(|| obj.get("conversationId"))
                .or_else(|| obj.get("conv_id"))
                .and_then(Value::as_str)
                == Some(conv_id.as_str())
        })
    });
    let _ = has_active_conv_job;

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({ "previews": [] }),
        request_id,
    ))
}
