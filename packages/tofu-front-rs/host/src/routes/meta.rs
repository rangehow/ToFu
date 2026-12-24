//! Native Rust handlers for API v4 bootstrap & auth-mode metadata routes:
//! - `GET` / `HEAD` `/api/v4/meta` (mirrors `packages/tofu-front-rs/host/src/routes`)
//! - `GET` / `HEAD` `/api/v4/openapi.json`
//! - `GET` / `HEAD` `/api/v4/boot` (mirrors `packages/tofu-front-rs/host/src/routes`)
//! - `POST` `/api/v4/boot/retry` (mirrors `packages/tofu-front-rs/host/src/routes`)
//! - `GET` / `HEAD` `/api/v4/auth/mode` (mirrors `packages/tofu-front-rs/host/src/routes`)
//! - `PUT` `/api/v4/auth/mode` (mirrors `packages/tofu-front-rs/host/src/routes`)
//! - `POST` `/api/v4/auth/owner-credentials` (owner-authenticated personal email/password set & reset)
//!
//! The OpenAPI response and minimum client builds use the same embedded
//! `contracts/api_v4.yaml`. `schemaVersion` comes
//! directly from `tofu_storage_client::contract().storage_schema_version`
//! (`contracts/storage_operations_v1.json`). No hand-copied constants.

use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::auth_mode::{AuthMode, AuthModeState};
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::{
    json_bytes_response, now_millis, now_seconds, parse_json_body, require_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_envelope_json,
    v4_forbidden, v4_internal_error, v4_json_response, v4_json_response_with_headers,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const API_V4_CONTRACT_YAML: &str = include_str!("../../../../../contracts/api_v4.yaml");
const API_V1_FULL_CONTRACT_YAML: &str = include_str!("../../../../../contracts/api_v1.yaml");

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
    openapi_json: Vec<u8>,
}

fn build_unified_v4_openapi(v4_doc: &Value) -> Vec<u8> {
    let mut full: Map<String, Value> =
        serde_yaml::from_str(API_V1_FULL_CONTRACT_YAML).expect("valid contracts/api_v1.yaml");
    full.remove("x-tofu-unpublished-routes");
    if let Some(paths) = full.get_mut("paths").and_then(Value::as_object_mut) {
        for item in paths.values_mut().filter_map(Value::as_object_mut) {
            for operation in item.values_mut().filter_map(Value::as_object_mut) {
                operation.remove("x-tofu-route");
            }
        }
        // Overlay any rich typed operations defined specifically in api_v4.yaml
        // (such as project-dispatch DAG and bootstrap meta routes).
        if let Some(v4_paths) = v4_doc.get("paths").and_then(Value::as_object) {
            for (path, item) in v4_paths {
                paths.insert(path.clone(), item.clone());
            }
        }
    }
    // Preserve v4 top-level contract identity and minimum-build metadata.
    for key in [
        "openapi",
        "x-tofu-contract",
        "x-tofu-api-major",
        "x-tofu-release-stage",
        "x-tofu-minimum-builds",
        "info",
    ] {
        if let Some(val) = v4_doc.get(key) {
            full.insert(key.to_owned(), val.clone());
        }
    }
    // Merge components.schemas/responses/parameters/securitySchemes from api_v4.yaml
    // onto the full OpenAPI 3.1 component library.
    if let Some(v4_components) = v4_doc.get("components").and_then(Value::as_object) {
        let full_components = full
            .entry("components".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(fc_obj) = full_components.as_object_mut() {
            for (section, section_val) in v4_components {
                if let Some(v4_map) = section_val.as_object() {
                    let target = fc_obj
                        .entry(section.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(target_map) = target.as_object_mut() {
                        for (k, v) in v4_map {
                            target_map.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
    }
    Value::Object(full).to_string().into_bytes()
}

fn api_v4_contract() -> &'static ApiV4MetaContract {
    static CONTRACT: OnceLock<ApiV4MetaContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let document: Value =
            serde_yaml::from_str(API_V4_CONTRACT_YAML).expect("valid contracts/api_v4.yaml");
        let minimum_builds = &document["x-tofu-minimum-builds"];
        ApiV4MetaContract {
            api_major: document["x-tofu-api-major"]
                .as_u64()
                .expect("contracts/api_v4.yaml must declare x-tofu-api-major"),
            min_desktop_build: minimum_builds["desktop"]
                .as_str()
                .filter(|value| !value.is_empty())
                .expect("contracts/api_v4.yaml must declare x-tofu-minimum-builds.desktop")
                .to_owned(),
            min_android_build: minimum_builds["android"]
                .as_u64()
                .expect("contracts/api_v4.yaml must declare x-tofu-minimum-builds.android"),
            openapi_json: build_unified_v4_openapi(&document),
        }
    })
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == "/api/v4/auth/mode")
        || (*method == Method::POST && path == "/api/v4/auth/owner-credentials")
        || (*method == Method::POST && path == "/api/v4/boot/retry")
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
            Some(handle_auth_mode(routes, method, headers, principal, request_id).await)
        }
        (&Method::PUT, "/api/v4/auth/mode") => Some(
            handle_put_auth_mode(routes, method, path, headers, body, principal, request_id).await,
        ),
        (&Method::POST, "/api/v4/auth/owner-credentials") => Some(
            handle_post_owner_credentials(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        _ => None,
    }
}

fn handle_openapi(method: &Method) -> Response<BoxBody> {
    // OpenAPI tooling requires the raw document without the v4 {data, meta} wrapper
    // (mirrors `packages/tofu-front-rs/host/src/routes`).
    json_bytes_response(
        method,
        StatusCode::OK,
        api_v4_contract().openapi_json.clone(),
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
    // Emit the exact `packages/tofu-front-rs/host/src/routes` field order so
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
    let text =
        read_regular_nofollow_to_string_bounded(path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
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

async fn build_auth_mode_payload(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    state: &AuthModeState,
    request_id: &str,
) -> Result<Value, Response<BoxBody>> {
    let owner_state = crate::routes::owner_auth::state(routes);
    let owner_setup_available = crate::routes::owner_auth::setup_available(routes, headers);
    let owner_authenticated = crate::routes::owner_auth::is_authenticated_owner(principal);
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
    let mut payload = json!({
        "descriptions": {
            "multi-user": DESC_MULTI_USER,
            "open": DESC_OPEN,
            "private": DESC_PRIVATE,
        },
        "env_locked": state.source == "env",
        "has_any_key": has_any_key,
        "mode": state.mode.as_str(),
        "modes": ["multi-user", "open", "private"],
        "owner_password_configured": owner_state.configured(),
        "owner_password_invalid": matches!(
            owner_state,
            crate::routes::owner_auth::OwnerAuthState::Invalid(_)
        ),
        "owner_setup_available": owner_setup_available,
        "set_by": state.set_by,
        "since": since_value,
        "source": state.source,
    });
    if owner_authenticated {
        if let Some(obj) = payload.as_object_mut() {
            let email = match &owner_state {
                crate::routes::owner_auth::OwnerAuthState::Ready(record) => {
                    Value::String(record.email.clone())
                }
                _ => Value::Null,
            };
            obj.insert("owner_email".to_owned(), email);
            obj.insert("owner_credentials_manageable".to_owned(), Value::Bool(true));
        }
    }
    Ok(payload)
}

async fn handle_auth_mode(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let state = resolved_auth_mode_state(routes);
    match build_auth_mode_payload(routes, method, headers, principal, &state, request_id).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(resp) => resp,
    }
}

async fn handle_post_owner_credentials(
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
    if !crate::routes::owner_auth::is_authenticated_owner(Some(ctx)) {
        return v4_forbidden(
            method,
            "Owner credential management requires an authenticated owner administrator session.",
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["email", "password"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let supplied_email = match parsed.get("email") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_ascii_lowercase())
            }
        }
        Some(_) => return v4_bad_request(method, "email must be a string", path, request_id),
    };
    let resolved_email = match supplied_email {
        Some(email) => {
            if !crate::routes::owner_auth::valid_email(&email) {
                return v4_bad_request(method, "Invalid email", path, request_id);
            }
            email
        }
        None => match crate::routes::owner_auth::state(routes) {
            crate::routes::owner_auth::OwnerAuthState::Ready(existing) => existing.email,
            _ => return v4_bad_request(method, "Invalid email", path, request_id),
        },
    };
    let password = match parsed.get("password").and_then(Value::as_str) {
        Some(pw) => pw,
        None => return v4_bad_request(method, "password is required", path, request_id),
    };
    if let Some(problem) = crate::routes::owner_auth::password_problem(password) {
        return v4_bad_request(method, problem, path, request_id);
    }
    let password_hash = match crate::routes::owner_auth::hash(password).await {
        Ok(hash) => hash,
        Err(message) => return v4_internal_error(method, &message, path, request_id),
    };
    let record =
        match crate::routes::owner_auth::upsert(routes, &resolved_email, &password_hash).await {
            Ok(record) => record,
            Err(message) => return v4_internal_error(method, &message, path, request_id),
        };
    v4_json_response_with_headers(
        method,
        StatusCode::OK,
        &json!({
            "owner_email": record.email,
            "owner_password_configured": true,
            "owner_password_invalid": false,
            "owner_setup_available": false,
            "updated_at": record.updated_at,
        }),
        request_id,
        Some("no-store"),
        &[(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        )],
    )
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
    let write_res = crate::spawn_blocking(move || {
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
    match build_auth_mode_payload(routes, method, headers, principal, &new_state, request_id).await
    {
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

    #[test]
    fn bounded_nofollow_read_auth_mode_file_at_rejects_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("auth.json");
        assert_eq!(read_auth_mode_file_at(&path), None);

        let valid = r#"{"mode":"private","since":42.5,"set_by":"owner"}"#;
        std::fs::write(&path, valid).unwrap();
        let loaded = read_auth_mode_file_at(&path).expect("valid auth.json loads");
        assert_eq!(loaded.mode, AuthMode::Private);
        assert_eq!(loaded.set_by, "owner");

        let mut oversized = valid.as_bytes().to_vec();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&path, &oversized).unwrap();
        assert_eq!(
            read_auth_mode_file_at(&path),
            None,
            "oversized auth.json must be rejected"
        );
        std::fs::remove_file(&path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-auth.json");
            std::fs::write(&outside, valid).unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            assert_eq!(
                read_auth_mode_file_at(&path),
                None,
                "symlink auth.json must be rejected"
            );
            std::fs::remove_file(&path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            let path_bg = path.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(read_auth_mode_file_at(&path_bg).is_none());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_none) => assert!(is_none, "FIFO auth.json must be rejected"),
                Err(_) => {
                    let _ = open(
                        &path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("read_auth_mode_file_at blocked on FIFO");
                }
            }
        }
    }
}
