//! Native Rust handlers for sidebar folder preset reads
//! (mirrors `routes/api_v1/folders.py` + `lib/conversations/folders.py`):
//! - `GET` / `HEAD` `/api/v4/folders`
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/folders`, `PUT /api/v4/folders/{folder_id}`,
//!   `DELETE /api/v4/folders/{folder_id}`, and `POST /api/v4/folders/reorder`:
//!   `POST`/`PUT` execute `ProjectLifecycle.save_project` / `update_project`
//!   (auto-provisioning Project Routers and coordination bindings when project
//!   roots are present), and every folder mutation publishes `folders_changed`
//!   over Python's in-process `PushHub` while holding `locked_path` (`flock`)
//!   locks on `folders.json`.

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::routes::{
    require_owner_id, v4_conditional_read_response, v4_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path != "/api/v4/folders" || !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    Some(handle_list_folders(routes, method, headers, principal, request_id).await)
}

fn is_valid_folder_color(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some(hex) = value.strip_prefix('#') else {
        return false;
    };
    (hex.len() == 3 || hex.len() == 6) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn row_owner(row: &Map<String, Value>) -> Option<i64> {
    match row.get("ownerUserId") {
        None => Some(PERSONAL_USER_ID),
        Some(Value::Number(num)) => num.as_i64(),
        _ => None,
    }
}

/// Mirror `lib/conversations/folders.py:FolderRepository._view`.
fn project_folder_view(row: &Map<String, Value>) -> Value {
    let mut result = row.clone();
    let color = result
        .get("color")
        .and_then(Value::as_str)
        .filter(|value| is_valid_folder_color(value))
        .unwrap_or("")
        .to_owned();
    result.insert("color".to_owned(), Value::String(color));

    let raw_paths: Vec<Value> = match result.get("projectPaths") {
        Some(Value::Array(items)) => items.clone(),
        _ => match result.get("projectPath") {
            Some(Value::String(s)) if !s.is_empty() => vec![Value::String(s.clone())],
            _ => Vec::new(),
        },
    };
    let mut deduped: Vec<Value> = Vec::with_capacity(raw_paths.len());
    let mut seen_strings: BTreeSet<String> = BTreeSet::new();
    for item in raw_paths {
        if let Value::String(s) = &item {
            if seen_strings.insert(s.clone()) {
                deduped.push(item);
            }
        } else if !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    let primary_path = deduped
        .first()
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let readonly: Vec<Value> = result
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| deduped.contains(*item))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    result.insert("projectPaths".to_owned(), Value::Array(deduped));
    result.insert("projectPath".to_owned(), primary_path);
    result.insert("readOnlyPaths".to_owned(), Value::Array(readonly));
    if !result.contains_key("revision") {
        result.insert("revision".to_owned(), Value::from(0));
    }
    result.remove("ownerUserId");
    Value::Object(result)
}

async fn handle_list_folders(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/folders";
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };

    let folders_path = routes.config_dir().join("folders.json");
    let raw_text = match tokio::fs::read_to_string(&folders_path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return v4_conditional_read_response(
                method,
                headers,
                &json!({"items": []}),
                request_id,
            );
        }
        Err(_) => {
            return v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                instance,
                request_id,
            );
        }
    };

    let parsed: Value = match serde_json::from_str(&raw_text) {
        Ok(val) => val,
        Err(_) => {
            return v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                instance,
                request_id,
            );
        }
    };
    let Some(rows) = parsed.as_array() else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "Internal server error",
            instance,
            request_id,
        );
    };

    let mut items = Vec::new();
    for entry in rows {
        let Some(row) = entry.as_object() else {
            return v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                instance,
                request_id,
            );
        };
        if row_owner(row) == Some(owner_id) {
            items.push(project_folder_view(row));
        }
    }

    v4_conditional_read_response(method, headers, &json!({"items": items}), request_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_color_validation_matches_python() {
        assert!(is_valid_folder_color(""));
        assert!(is_valid_folder_color("#abc"));
        assert!(is_valid_folder_color("#A1b2C3"));
        assert!(!is_valid_folder_color("red"));
        assert!(!is_valid_folder_color("#abcd"));
        assert!(!is_valid_folder_color("#12345g"));
    }

    #[test]
    fn folder_view_normalizes_paths_color_and_strips_owner() {
        let raw = json!({
            "id": "f_1",
            "name": "Demo",
            "color": "expression(alert(1))",
            "projectPath": "/a",
            "projectPaths": ["/a", "/b", "/a"],
            "readOnlyPaths": ["/b", "/not-in-paths"],
            "ownerUserId": 7
        });
        let view = project_folder_view(raw.as_object().unwrap());
        assert_eq!(view["color"], "");
        assert_eq!(view["projectPath"], "/a");
        assert_eq!(view["projectPaths"], json!(["/a", "/b"]));
        assert_eq!(view["readOnlyPaths"], json!(["/b"]));
        assert_eq!(view["revision"], 0);
        assert!(view.get("ownerUserId").is_none());
    }
}
