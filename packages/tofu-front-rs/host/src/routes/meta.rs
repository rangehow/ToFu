//! Native Rust handlers for API v4 bootstrap & auth-mode metadata routes:
//! - `GET` / `HEAD` `/api/v4/meta` (mirrors `routes/api_v4/bootstrap.py:api_meta`)
//! - `GET` / `HEAD` `/api/v4/auth/mode` (mirrors `routes/api_v1/auth_mode.py:get_auth_mode`)
//!
//! Contract constants (`apiMajor`, `minDesktopBuild`, `minAndroidBuild`) are
//! derived at compile time from `contracts/api_v4.yaml`; `schemaVersion` comes
//! directly from `tofu_storage_client::contract().storage_schema_version`
//! (`contracts/storage_operations_v1.json`). No hand-copied constants.

use crate::auth::PERSONAL_USER_ID;
use crate::routes::{
    json_bytes_response, now_millis, v4_conditional_read_response, v4_envelope_json,
    v4_storage_problem, NativeRoutes,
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

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    match path {
        "/api/v4/meta" => Some(handle_meta(routes, method, request_id)),
        "/api/v4/openapi.json" => Some(handle_openapi(method)),
        "/api/v4/auth/mode" => Some(handle_auth_mode(routes, method, headers, request_id).await),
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

async fn handle_auth_mode(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let state = routes.auth_mode_state();
    let mut query_payload = Map::new();
    query_payload.insert("owner_user_id".to_owned(), Value::from(PERSONAL_USER_ID));
    query_payload.insert("tenant_id".to_owned(), Value::String(String::new()));

    let has_any_key = match routes.query("credential.exists", query_payload).await {
        Ok(result) => result
            .get("exists")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Err(error) => {
            return v4_storage_problem(method, &error, "/api/v4/auth/mode", request_id, false);
        }
    };

    // Match Quart `jsonify` (`sort_keys=True`) + `translate_v4_envelope`:
    // `serde_json::Map` preserves exact UTF-8/ASCII sorted key order, and
    // `serde_json::Number::from_f64` emits `0.0` like Python `float`.
    let since_value = serde_json::Number::from_f64(state.since)
        .map(Value::Number)
        .unwrap_or_else(|| json!(0.0));
    let data = json!({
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
    });
    v4_conditional_read_response(method, headers, &data, request_id)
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
