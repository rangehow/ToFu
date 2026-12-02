//! Native Rust handlers for upload/media-capability read routes
//! (mirrors `routes/upload.py:list_image_models`):
//! - `GET` / `HEAD` `/api/v4/images/models` (empty/no-offering fast-path directly
//!   over `model_routing.get`; populated offerings fall through cleanly to
//!   Python's `RouteCandidateCompiler` so effective media profile resolution
//!   stays 100% identical).

use crate::auth::AuthContext;
use crate::routes::{
    require_owner_id, tenant_id_str, v4_conditional_read_response, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != "/api/v4/images/models" || !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id_str(principal)),
    );
    match routes.query("model_routing.get", payload).await {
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
    }
}
