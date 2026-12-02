//! Native Rust handlers for API v4 bootstrap & auth-mode metadata routes:
//! - `GET` / `HEAD` `/api/v4/meta` (mirrors `routes/api_v4/bootstrap.py:api_meta`)
//! - `GET` / `HEAD` `/api/v4/openapi.json`
//! - `GET` / `HEAD` `/api/v4/boot` (mirrors `routes/api_v4/bootstrap.py:boot_status`)
//! - `POST` `/api/v4/boot/retry` (mirrors `routes/api_v4/bootstrap.py:boot_retry`)
//! - `GET` / `HEAD` `/api/v4/auth/mode` (mirrors `routes/api_v1/auth_mode.py:get_auth_mode`)
//! - `PUT` `/api/v4/auth/mode` (mirrors `routes/api_v1/auth_mode.py:put_auth_mode`)
//!
//! Contract constants (`apiMajor`, `minDesktopBuild`, `minAndroidBuild`) are
//! derived at compile time from `contracts/api_v4.yaml`; `schemaVersion` comes
//! directly from `tofu_storage_client::contract().storage_schema_version`
//! (`contracts/storage_operations_v1.json`). No hand-copied constants.

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::auth_mode::{AuthMode, AuthModeState};
use crate::routes::{
    json_bytes_response, now_millis, now_seconds, parse_json_body, require_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_envelope_json,
    v4_forbidden, v4_internal_error, v4_json_response, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const API_V4_CONTRACT_YAML: &str = include_str!("../../../../../contracts/api_v4.yaml");
const API_V4_OPENAPI_JSON: &str = include_str!("api_v4_openapi.json");

const DESC_OPEN: &str =
    "No credential required. Best for local personal installs and frontend-only deployments.";
const DESC_PRIVATE: &str =
    "Bearer token / cookie required on every non-public route. First-boot bootstrap mints an admin key.";
const DESC_MULTI_USER: &str =
    "Bearer token / cookie required. Use the API Keys tab to issue per-user tokens.";

#[derive(Clone, Debug)]
struct ApiV4MetaContract {
    api_major: u64,
    min_desktop_build: String,
    min_android_build: u64,
}

fn api_v4_contract() -> &'static ApiV4MetaContract {
    static CONTRACT: OnceLock<ApiV4MetaContract> = OnceLock::new();
    CONTRACT.get_or_init(parse_api_v4_contract)
}

fn parse_api_v4_contract() -> ApiV4MetaContract {
    let mut api_major = None;
    let mut min_desktop = None;
    let mut min_android = None;
    let mut in_min_builds = false;

    for raw_line in API_V4_CONTRACT_YAML.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
        if !indented {
            in_min_builds = trimmed == "x-tofu-minimum-builds:";
            if let Some(rest) = trimmed.strip_prefix("x-tofu-api-major:") {
                api_major = rest.trim().parse::<u64>().ok();
            }
            continue;
        }
        if in_min_builds {
            if let Some(rest) = trimmed.strip_prefix("desktop:") {
                min_desktop = Some(rest.trim().trim_matches('"').trim_matches('\'').to_owned());
            } else if let Some(rest) = trimmed.strip_prefix("android:") {
                min_android = rest.trim().parse::<u64>().ok();
            }
        }
    }

    ApiV4MetaContract {
        api_major: api_major.expect("contracts/api_v4.yaml must declare x-tofu-api-major"),
        min_desktop_build: min_desktop
            .filter(|value| !value.is_empty())
            .expect("contracts/api_v4.yaml must declare x-tofu-minimum-builds.desktop"),
        min_android_build: min_android
            .expect("contracts/api_v4.yaml must declare x-tofu-minimum-builds.android"),
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == "/api/v4/auth/mode")
        || (*method == Method::POST && path == "/api/v4/boot/retry")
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
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/meta") => {
            Some(handle_meta(routes, method, request_id))
        }
        (&Method::GET | &Method::HEAD, "/api/v4/openapi.json") => Some(handle_openapi(method)),
        (&Method::GET | &Method::HEAD, "/api/v4/boot") => Some(json_bytes_response(
            method,
            StatusCode::OK,
            br#"{"ok":true,"phases":[],"status":"ready"}"#.to_vec(),
            Some("no-store"),
            &[],
        )),
        (&Method::POST, "/api/v4/boot/retry") => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "result": "ready",
                "status": "ready",
            }),
            request_id,
        )),
        (&Method::GET | &Method::HEAD, "/api/v4/auth/mode") => {
            Some(handle_auth_mode(routes, method, headers, request_id).await)
        }
        (&Method::PUT, "/api/v4/auth/mode") => Some(
            handle_put_auth_mode(routes, method, path, headers, body, principal, request_id).await,
        ),
        _ => None,
    }
}

fn handle_openapi(method: &Method) -> Response<BoxBody> {
    // OpenAPI tooling requires the raw document without the v4 {data, meta} wrapper
    // (mirrors `routes/api_v4/bootstrap.py:api_v4_openapi`).
    json_bytes_response(
        method,
        StatusCode::OK,
        API_V4_OPENAPI_JSON.as_bytes().to_vec(),
        Some("no-cache"),
        &[],
    )
}

fn handle_meta(routes: &NativeRoutes, method: &Method, request_id: &str) -> Response<BoxBody> {
    let meta_contract = api_v4_contract();
    let schema_version = tofu_storage_client::contract::contract().storage_schema_version;
    let server_build =
        serde_json::to_string(routes.server_build()).unwrap_or_else(|_| "\"0.0.0-dev\"".to_owned());
    let min_desktop = serde_json::to_string(&meta_contract.min_desktop_build)
        .unwrap_or_else(|_| "\"0.0.0\"".to_owned());
    // Emit the exact `routes/api_v4/bootstrap.py:api_meta` field order so
    // differential black-box suites match byte-for-byte.
    let data_json = format!(
        "{{\"apiMajor\":{},\"schemaVersion\":{},\"serverBuild\":{},\"minDesktopBuild\":{},\"minAndroidBuild\":{}}}",
        meta_contract.api_major,
        schema_version,
        server_build,
        min_desktop,
        meta_contract.min_android_build,
    );
    let body = v4_envelope_json(&data_json, request_id, now_millis()).into_bytes();
    json_bytes_response(method, StatusCode::OK, body, Some("no-store"), &[])
}

fn read_auth_mode_file_at(path: &std::path::Path) -> Option<AuthModeState> {
    let text = std::fs::read_to_string(path).ok()?;
    let document: Value = serde_json::from_str(&text).ok()?;
    let obj = document.as_object()?;
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .and_then(AuthMode::parse)?;
    let since = match obj.get("since") {
        Some(Value::Number(num)) => num.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let since = if since.is_finite() { since } else { 0.0 };
    let set_by: String = match obj.get("set_by") {
        Some(Value::String(text)) => text.chars().take(80).collect(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().chars().take(80).collect(),
    };
    Some(AuthModeState {
        mode,
        since,
        set_by,
        source: "file",
    })
}

fn resolved_auth_mode_state(routes: &NativeRoutes) -> AuthModeState {
    let provider_state = routes.auth_mode_state();
    if provider_state.source == "env" {
        return provider_state;
    }
    if routes.has_data_dir_override() {
        if let Some(file_state) = read_auth_mode_file_at(&routes.config_dir().join("auth.json")) {
            return file_state;
        }
    }
    provider_state
}

#[allow(clippy::result_large_err)]
async fn build_auth_mode_payload(
    routes: &NativeRoutes,
    method: &Method,
    state: &AuthModeState,
    request_id: &str,
) -> Result<Value, Response<BoxBody>> {
    let mut query_payload = Map::new();
    query_payload.insert("owner_user_id".to_owned(), Value::from(PERSONAL_USER_ID));
    query_payload.insert("tenant_id".to_owned(), Value::String(String::new()));

    let has_any_key = match routes.query("credential.exists", query_payload).await {
        Ok(result) => result
            .get("exists")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Err(error) => {
            return Err(v4_storage_problem(
                method,
                &error,
                "/api/v4/auth/mode",
                request_id,
                false,
            ));
        }
    };

    let since_value = serde_json::Number::from_f64(state.since)
        .map(Value::Number)
        .unwrap_or_else(|| json!(0.0));
    Ok(json!({
        "descriptions": {
            "multi-user": DESC_MULTI_USER,
            "open": DESC_OPEN,
            "private": DESC_PRIVATE,
        },
        "env_locked": state.source == "env",
        "has_any_key": has_any_key,
        "mode": state.mode.as_str(),
        "modes": ["multi-user", "open", "private"],
        "set_by": state.set_by,
        "since": since_value,
        "source": state.source,
    }))
}

async fn handle_auth_mode(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let state = resolved_auth_mode_state(routes);
    match build_auth_mode_payload(routes, method, &state, request_id).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(resp) => resp,
    }
}

async fn handle_put_auth_mode(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    if !ctx.has_scope("admin") {
        return v4_forbidden(method, "Missing required scope: admin", path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["mode"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_mode = match require_str(&parsed, "mode", Some(20)) {
        Ok(s) => s,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let new_mode = raw_mode.trim().to_ascii_lowercase();
    let parsed_mode = match new_mode.as_str() {
        "open" => AuthMode::Open,
        "private" => AuthMode::Private,
        "multi-user" => AuthMode::MultiUser,
        _ => {
            return v4_bad_request(
                method,
                &format!("Unknown mode: '{new_mode}'. Valid: ['multi-user', 'open', 'private']"),
                path,
                request_id,
            );
        }
    };
    if routes.auth_mode_state().source == "env" {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "env_locked",
            "TOFU_AUTH_MODE environment variable is set; remove it before changing the mode at runtime.",
            path,
            request_id,
        );
    }
    let set_by: String = if !ctx.name.is_empty() {
        ctx.name.chars().take(80).collect()
    } else {
        ctx.key_id.chars().take(80).collect()
    };
    let since = now_seconds();
    let auth_path = routes.config_dir().join("auth.json");
    let doc = json!({
        "version": 1,
        "mode": parsed_mode.as_str(),
        "since": since,
        "set_by": set_by,
    });
    let write_res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(&auth_path, json!({}), false, |_| -> Result<_, ()> {
            Ok((Some(doc), ()))
        })
    })
    .await;
    match write_res {
        Ok(Ok(())) => {}
        Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
            return v4_internal_error(method, &msg, path, request_id);
        }
        Ok(Err(JsonFileError::Mutator(()))) | Err(_) => {
            return v4_internal_error(method, "Failed to save auth mode", path, request_id);
        }
    }
    let new_state = AuthModeState {
        mode: parsed_mode,
        since,
        set_by,
        source: "file",
    };
    match build_auth_mode_payload(routes, method, &new_state, request_id).await {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(resp) => resp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_v4_contract_parses_checked_in_yaml() {
        let contract = api_v4_contract();
        assert_eq!(contract.api_major, 4);
        assert_eq!(contract.min_desktop_build, "0.16.0");
        assert_eq!(contract.min_android_build, 17);
    }
}
