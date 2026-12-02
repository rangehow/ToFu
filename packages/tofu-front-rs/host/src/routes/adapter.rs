//! Native Rust handlers for subscription-adapter status reads
//! (mirrors `routes/api_v1/adapter.py:adapter_status_route`):
//! - `GET` / `HEAD` `/api/v4/adapter/status` (when no recent desktop bridge
//!   poll has been observed and the owner has zero persisted egress-capable
//!   desktop nodes in `desktop.node.v1`, returns `{"agents": [], "ensure_tasks": {}}`
//!   directly; any live desktop presence or egress-capable node falls through
//!   cleanly to Python's live CLIProxyAPI bridge).

use crate::auth::AuthContext;
use crate::routes::{
    require_owner_id, v4_conditional_read_response, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

const DESKTOP_NODE_NAMESPACE: &str = "desktop.node.v1";

pub async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != "/api/v4/adapter/status" || !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if routes.has_recent_desktop_poll() {
        return None;
    }

    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DESKTOP_NODE_NAMESPACE.to_owned()),
    );
    payload.insert(
        "prefix".to_owned(),
        Value::String(format!("{owner_user_id}:")),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("limit".to_owned(), Value::from(100));

    let rows = match routes.query("record.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(Value::Object(obj)) => obj
            .get("records")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Null) => Vec::new(),
        Ok(_) | Err(_) => return None,
    };

    let has_egress_node = rows.iter().any(|row| {
        row.as_object()
            .and_then(|o| o.get("value"))
            .and_then(Value::as_object)
            .and_then(|v| v.get("capabilities"))
            .and_then(Value::as_object)
            .and_then(|c| c.get("egress"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    if has_egress_node {
        return None;
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "agents": [],
            "ensure_tasks": {},
        }),
        request_id,
    ))
}
