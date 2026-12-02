//! Native Rust handlers for OAuth egress-agent selection
//! (mirrors `routes/api_v1/oauth.py` + `lib/desktop/egress.py` +
//! `lib/desktop/egress_preferences.py`):
//! - `GET` / `HEAD` `/api/v4/oauth/egress-agent`
//! - `POST` `/api/v4/oauth/egress-agent`
//!
//! Dynamic fallthrough: whenever `routes.has_recent_desktop_poll()` is active
//! (a desktop bridge polled within the last 30 seconds), `GET` and non-empty
//! `POST` fall through cleanly to Python so live in-memory `online_agents()`
//! remain authoritative. Clearing the pin (`agent_id == ""`) is always pure
//! storage (`desktop.egress_agent.set`).

use crate::auth::AuthContext;
use crate::routes::{
    optional_str, parse_json_body, random_hex, require_owner_id, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_storage_problem, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

const EGRESS_AGENT_PATH: &str = "/api/v4/oauth/egress-agent";
const MAX_AGENT_ID_CHARS: usize = 128;
const MAX_LEGACY_STORE_BYTES: usize = 1024 * 1024;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == EGRESS_AGENT_PATH
}

fn read_legacy_agent_id(routes: &NativeRoutes, owner_user_id: i64) -> String {
    let path = routes.config_dir().join("oauth_egress_agents.json");
    let Ok(meta) = std::fs::metadata(&path) else {
        return String::new();
    };
    if meta.len() as usize > MAX_LEGACY_STORE_BYTES {
        return String::new();
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return String::new();
    };
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&text) else {
        return String::new();
    };
    let Some(Value::String(candidate)) = doc.get(&owner_user_id.to_string()) else {
        return String::new();
    };
    if candidate.chars().count() > MAX_AGENT_ID_CHARS {
        return String::new();
    }
    candidate.clone()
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
    if path != EGRESS_AGENT_PATH {
        return None;
    }

    if matches!(method, &Method::GET | &Method::HEAD) {
        if routes.has_recent_desktop_poll() {
            return None;
        }
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
        let raw = match routes
            .query("desktop.egress_agent.get", payload.clone())
            .await
        {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let pinned = if raw.get("present").and_then(Value::as_bool) == Some(true) {
            raw.get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            let legacy = read_legacy_agent_id(routes, owner_id);
            let mut init_payload = payload;
            init_payload.insert("agent_id".to_owned(), Value::String(legacy));
            let suffix = random_hex(16).unwrap_or_else(|_| request_id.to_owned());
            let cmd_id = format!("desktop.egress_agent.initialize:{owner_id}:{suffix}");
            match routes
                .command(
                    "desktop.egress_agent.initialize",
                    init_payload,
                    Some(cmd_id),
                )
                .await
            {
                Ok(init_res) => init_res
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        };

        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "pinned": pinned,
                "agents": [],
            }),
            request_id,
        ));
    }

    if *method != Method::POST {
        return None;
    }

    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let agent_id = match optional_str(&parsed, "agent_id", "", Some(MAX_AGENT_ID_CHARS)) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };

    if !agent_id.is_empty() {
        if routes.has_recent_desktop_poll() {
            return None;
        }
        return Some(v4_bad_request(
            method,
            "agent_id is not an online egress-capable device for this owner",
            path,
            request_id,
        ));
    }

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("agent_id".to_owned(), Value::String(String::new()));
    let suffix = random_hex(16).unwrap_or_else(|_| request_id.to_owned());
    let cmd_id = format!("desktop.egress_agent.set:{owner_id}:{suffix}");
    let res = match routes
        .command("desktop.egress_agent.set", payload, Some(cmd_id))
        .await
    {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let pinned = res
        .get("agent_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"pinned": pinned}),
        request_id,
    ))
}
