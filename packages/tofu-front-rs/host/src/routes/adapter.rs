//! Native Rust handlers for subscription-adapter management & status routes
//! (mirrors `routes/api_v1/adapter.py`):
//! - `GET` / `HEAD` `/api/v4/adapter/status`
//! - `GET` / `HEAD` `/api/v4/adapter/oauth/status`
//! - `POST` `/api/v4/adapter/ensure`
//! - `POST` `/api/v4/adapter/stop`
//! - `POST` `/api/v4/adapter/oauth/start`
//! - `POST` `/api/v4/adapter/oauth/callback`
//! - `DELETE` `/api/v4/adapter/accounts`
//!
//! When no recent desktop bridge poll has been observed and the target agent
//! has no persisted node record in `desktop.node.v1`, validation and
//! `unknown agent_id` refusals (and empty `status`) execute natively with zero
//! upstream hops; any live desktop presence or known node falls through cleanly
//! to Python's CLIProxyAPI sidecar bridge.

use crate::auth::AuthContext;
use crate::routes::{
    parse_json_body, query_param, require_owner_id, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

const DESKTOP_NODE_NAMESPACE: &str = "desktop.node.v1";

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        (method, path),
        (
            &Method::POST,
            "/api/v4/adapter/ensure"
                | "/api/v4/adapter/stop"
                | "/api/v4/adapter/oauth/start"
                | "/api/v4/adapter/oauth/callback"
        ) | (&Method::DELETE, "/api/v4/adapter/accounts")
    )
}

fn valid_oauth_state(state: &str) -> bool {
    !state.is_empty()
        && state.len() <= 128
        && !state.contains("..")
        && state
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn require_str_field(map: &Map<String, Value>, key: &str) -> Result<String, String> {
    match map.get(key) {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(format!("{key} is required"))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        None | Some(Value::Null) => Err(format!("{key} is required")),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn value_as_trimmed_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_owned()
            } else {
                "False".to_owned()
            }
        }
        _ => String::new(),
    }
}

/// Returns `Ok(true)` if the agent is definitely absent (safe to answer `400 unknown agent_id`),
/// or `Ok(false)` / `Err(())` to fall through to Python.
async fn agent_definitely_absent(
    routes: &NativeRoutes,
    owner_user_id: i64,
    agent_id: &str,
) -> bool {
    if routes.has_recent_desktop_poll() {
        return false;
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(DESKTOP_NODE_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("{owner_user_id}:{agent_id}")),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    matches!(routes.query("record.get", payload).await, Ok(Value::Null))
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
    if !path.starts_with("/api/v4/adapter/") {
        return None;
    }

    if path == "/api/v4/adapter/status" && matches!(method, &Method::GET | &Method::HEAD) {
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
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "agents": [],
                "ensure_tasks": {},
            }),
            request_id,
        ));
    }

    // Remaining routes all require admin scope.
    #[allow(clippy::result_large_err)]
    let require_admin = |principal: Option<&AuthContext>| -> Result<i64, Response<BoxBody>> {
        let Some(ctx) = principal else {
            return Err(v4_unauthorized(method, path, request_id));
        };
        let Some(owner_id) = require_owner_id(principal) else {
            return Err(v4_unauthorized(method, path, request_id));
        };
        if !ctx.has_scope("admin") {
            return Err(v4_forbidden(
                method,
                "Admin scope required",
                path,
                request_id,
            ));
        }
        Ok(owner_id)
    };

    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/adapter/oauth/status") => {
            let owner_id = match require_admin(principal) {
                Ok(id) => id,
                Err(resp) => return Some(resp),
            };
            let agent_id = query_param(query, "agent_id")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            let state = query_param(query, "state")
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            if agent_id.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "agent_id is required",
                    path,
                    request_id,
                ));
            }
            if !valid_oauth_state(&state) {
                return Some(v4_bad_request(
                    method,
                    "invalid OAuth state",
                    path,
                    request_id,
                ));
            }
            if agent_definitely_absent(routes, owner_id, &agent_id).await {
                return Some(v4_bad_request(method, "unknown agent_id", path, request_id));
            }
            None
        }
        (&Method::POST, "/api/v4/adapter/ensure" | "/api/v4/adapter/stop") => {
            let owner_id = match require_admin(principal) {
                Ok(id) => id,
                Err(resp) => return Some(resp),
            };
            let parsed = match parse_json_body(body, headers, false, false, Some(&["agent_id"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let agent_id = match require_str_field(&parsed, "agent_id") {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            if agent_definitely_absent(routes, owner_id, &agent_id).await {
                return Some(v4_bad_request(method, "unknown agent_id", path, request_id));
            }
            None
        }
        (&Method::POST, "/api/v4/adapter/oauth/start") => {
            let owner_id = match require_admin(principal) {
                Ok(id) => id,
                Err(resp) => return Some(resp),
            };
            let parsed =
                match parse_json_body(body, headers, false, false, Some(&["agent_id", "provider"]))
                {
                    Ok(m) => m,
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                };
            let agent_id = match require_str_field(&parsed, "agent_id") {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let provider = match require_str_field(&parsed, "provider") {
                Ok(v) => v.to_ascii_lowercase(),
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            if provider != "claude" && provider != "codex" {
                return Some(v4_bad_request(
                    method,
                    "provider must be claude or codex",
                    path,
                    request_id,
                ));
            }
            if agent_definitely_absent(routes, owner_id, &agent_id).await {
                return Some(v4_bad_request(method, "unknown agent_id", path, request_id));
            }
            None
        }
        (&Method::POST, "/api/v4/adapter/oauth/callback") => {
            let owner_id = match require_admin(principal) {
                Ok(id) => id,
                Err(resp) => return Some(resp),
            };
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "agent_id",
                    "code",
                    "error",
                    "provider",
                    "redirect_url",
                    "state",
                ]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let agent_id = match require_str_field(&parsed, "agent_id") {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let provider = match require_str_field(&parsed, "provider") {
                Ok(v) => v.to_ascii_lowercase(),
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let state = match require_str_field(&parsed, "state") {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            if provider != "claude" && provider != "codex" {
                return Some(v4_bad_request(
                    method,
                    "provider must be claude or codex",
                    path,
                    request_id,
                ));
            }
            if !valid_oauth_state(&state) {
                return Some(v4_bad_request(
                    method,
                    "invalid OAuth state",
                    path,
                    request_id,
                ));
            }
            let code = value_as_trimmed_string(parsed.get("code"));
            let redirect_url = value_as_trimmed_string(parsed.get("redirect_url"));
            let error = value_as_trimmed_string(parsed.get("error"));
            if code.is_empty() && redirect_url.is_empty() && error.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "code, redirect_url, or error is required",
                    path,
                    request_id,
                ));
            }
            if code
                .chars()
                .count()
                .max(redirect_url.chars().count())
                .max(error.chars().count())
                > 8192
            {
                return Some(v4_bad_request(
                    method,
                    "OAuth callback payload is too long",
                    path,
                    request_id,
                ));
            }
            if agent_definitely_absent(routes, owner_id, &agent_id).await {
                return Some(v4_bad_request(method, "unknown agent_id", path, request_id));
            }
            None
        }
        (&Method::DELETE, "/api/v4/adapter/accounts") => {
            let owner_id = match require_admin(principal) {
                Ok(id) => id,
                Err(resp) => return Some(resp),
            };
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["agent_id", "auth_index", "name"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let agent_id = match require_str_field(&parsed, "agent_id") {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            if let Err(detail) = require_str_field(&parsed, "name") {
                return Some(v4_bad_request(method, &detail, path, request_id));
            }
            if agent_definitely_absent(routes, owner_id, &agent_id).await {
                return Some(v4_bad_request(method, "unknown agent_id", path, request_id));
            }
            None
        }
        _ => None,
    }
}
