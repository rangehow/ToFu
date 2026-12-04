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
//! The status surface reads paired nodes through the native desktop command
//! queue and projects their account inventory and the owner’s model catalog.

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
async fn live_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant = super::tenant_id_str(principal);
    let agents = match super::devices::online_adapter_agents(routes, owner, &tenant).await {
        Ok(agents) => agents,
        Err(error) => return super::v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut reads = tokio::task::JoinSet::new();
    for agent in agents {
        let Some((node, credential)) = adapter_identity(&agent) else {
            continue;
        };
        let desktop = routes.desktop_commands.clone();
        let tenant = tenant.clone();
        reads.spawn(async move {
            let status = desktop
                .read_adapter_status(owner, &tenant, &node, &credential)
                .await;
            ((node, credential), status)
        });
    }
    let mut replies = std::collections::HashMap::new();
    while let Some(result) = reads.join_next().await {
        if let Ok((binding, status)) = result {
            replies.insert(binding, status);
        }
    }
    let mut agents = Vec::new();
    if !replies.is_empty() {
        let routing = if replies
            .values()
            .flatten()
            .any(|reply| reply["running"] == true)
        {
            let query = json!({"owner_user_id":owner,"tenant_id":tenant});
            routes
                .query(
                    "model_routing.get",
                    query.as_object().cloned().expect("catalog lookup"),
                )
                .await
                .ok()
                .and_then(|row| {
                    if row.is_null() {
                        Some(json!({}))
                    } else {
                        super::model_routing::validate_stored_document(&row)
                            .map(|(_, document)| Value::Object(document.clone()))
                    }
                })
        } else {
            None
        };
        let current = match super::devices::online_adapter_agents(routes, owner, &tenant).await {
            Ok(agents) => agents,
            Err(error) => {
                return super::v4_storage_problem(method, &error, path, request_id, false)
            }
        };
        // A credential, owner scope or ceiling can change while a node replies.
        // Only project a result for the binding still eligible at readback.
        for agent in current {
            let Some(binding) = adapter_identity(&agent) else {
                continue;
            };
            if let Some(status) = replies.remove(&binding) {
                let (adapter, policy) =
                    project_adapter(&binding.0, status.as_ref(), routing.as_ref());
                agents.push(
                    json!({"agent_id":binding.0,"name":agent["name"],"platform":agent["platform"],
                    "online":true,"adapter":adapter,"policy":policy}),
                );
            }
        }
    }
    v4_conditional_read_response(
        method,
        headers,
        &json!({"agents":agents,"ensure_tasks":{}}),
        request_id,
    )
}

fn adapter_identity(agent: &Value) -> Option<(String, String)> {
    Some((
        agent["agent_id"].as_str()?.to_owned(),
        agent["key_id"].as_str()?.to_owned(),
    ))
}

fn project_adapter(agent: &str, status: Option<&Value>, catalog: Option<&Value>) -> (Value, Value) {
    use tofu_desktop::adapter_operation as adapter;
    let Some(status) =
        status.filter(|status| status["installed"].is_boolean() && status["running"].is_boolean())
    else {
        return (
            json!({"ok":false,"error":"Desktop adapter status is unavailable"}),
            json!({}),
        );
    };
    let policy = adapter(
        "desktop_adapter_policy_public",
        &json!({"policy":status["policy"]}),
    )
    .unwrap_or_else(|_| json!({}));
    let mut out = json!({"ok":true});
    for field in [
        "installed",
        "running",
        "version",
        "port",
        "pid",
        "uptime_s",
        "auto_update",
        "active",
        "last_update_check",
        "update_available",
    ] {
        if let Some(value) = status
            .get(field)
            .filter(|value| value.is_boolean() || value.is_number() || value.is_string())
        {
            out[field] = value.clone();
        }
    }
    if status["running"] == true {
        let accounts = status["accounts"].as_array().and_then(|files| {
            adapter(
                "desktop_adapter_normalize_accounts",
                &json!({"data":{"files":files}}),
            )
            .ok()
        });
        if let Some(accounts) = accounts {
            if let Ok(summary) = adapter(
                "desktop_adapter_status_summary",
                &json!({"accounts":accounts}),
            ) {
                out["provider_counts"] = summary["provider_counts"].clone();
            }
            out["accounts"] = accounts;
        } else {
            out["accounts_error"] = json!("Adapter account inventory is unavailable");
            if let Some(count) = status["accounts"].as_u64() {
                out["account_file_count"] = json!(count);
            }
        }
        if let Some(state) = catalog.and_then(|doc| {
            adapter(
                "desktop_adapter_provider_status",
                &json!({"agent_id":agent,"document":doc}),
            )
            .ok()
        }) {
            for field in ["provider_id", "provider_ready", "model_count"] {
                out[field] = state[field].clone();
            }
        } else {
            out["catalog_error"] = json!("Adapter model catalog is unavailable");
        }
    } else if let Some(count) = status["accounts"].as_u64() {
        out["accounts"] = json!(count);
    }
    (out, policy)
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
        return Some(live_status(routes, method, path, headers, principal, request_id).await);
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
