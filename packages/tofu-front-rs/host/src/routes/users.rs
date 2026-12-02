//! Native Rust handlers for user profile, identity introspection, admin user
//! reads/updates/key-minting, and owner-scoped UI language mirror routes
//! (mirrors `routes/api_v1/users.py` + `lib/ui_language_settings.py`):
//! - `GET` / `HEAD` `/api/v4/users/me`
//! - `GET` / `HEAD` `/api/v4/users/me/ui-language`
//! - `POST` `/api/v4/users/me/ui-language`
//! - `PUT` `/api/v4/users/me/ui-language`
//! - `GET` / `HEAD` `/api/v4/users`
//! - `GET` / `HEAD` `/api/v4/users/{user_id}`
//! - `PATCH` `/api/v4/users/{user_id}`
//! - `POST` `/api/v4/users/{user_id}/keys`
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/users/signup`, `POST /api/v4/users/login`,
//!   `POST /api/v4/users/logout`, and `POST /api/v4/users` (bcrypt/PBKDF2
//!   password hashing, welcome-credit billing deposits, and `Set-Cookie`
//!   session cookie minting/clearing).

use crate::auth::{AuthContext, ADMIN_SCOPE, ALL_SCOPES};
use crate::routes::{
    now_seconds, optional_list_str, parse_json_body, percent_decode_segment, query_param,
    random_hex, require_owner_id, require_str, sha256_hex, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_json_response, v4_not_found, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::OnceLock;

const UI_LANGUAGES_JSON: &str = include_str!("../../../../../frontend/src/i18n/languages.json");
const UI_LANGUAGE_NAMESPACE: &str = "ui.language.mirror.v1";

const USER_ROLES: [&str; 2] = ["user", "admin"];
const USER_STATUSES: [&str; 3] = ["active", "suspended", "deleted"];
const RESERVED_USER_SEGMENTS: [&str; 4] = ["me", "login", "logout", "signup"];

fn ui_languages() -> &'static BTreeSet<String> {
    static LANGUAGES: OnceLock<BTreeSet<String>> = OnceLock::new();
    LANGUAGES.get_or_init(|| {
        let document: Value = serde_json::from_str(UI_LANGUAGES_JSON)
            .expect("frontend/src/i18n/languages.json must be valid JSON");
        let mut codes = BTreeSet::new();
        if let Some(entries) = document.get("languages").and_then(Value::as_array) {
            for entry in entries {
                if let Some(code) = entry.get("code").and_then(Value::as_str) {
                    if !code.is_empty() {
                        codes.insert(code.to_owned());
                    }
                }
            }
        }
        assert!(
            !codes.is_empty(),
            "frontend/src/i18n/languages.json must declare at least one language code"
        );
        codes
    })
}

fn match_user_id_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/users/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    let decoded = percent_decode_segment(rest)?;
    if RESERVED_USER_SEGMENTS.contains(&decoded.as_str()) {
        return None;
    }
    Some(decoded)
}

fn match_user_keys_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/users/")?;
    let raw_id = rest.strip_suffix("/keys")?;
    if raw_id.is_empty() || raw_id.contains('/') {
        return None;
    }
    let decoded = percent_decode_segment(raw_id)?;
    if RESERVED_USER_SEGMENTS.contains(&decoded.as_str()) {
        return None;
    }
    Some(decoded)
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if path == "/api/v4/users/logout" && *method == Method::POST {
        return true;
    }
    if path == "/api/v4/users/me/ui-language" && matches!(method, &Method::POST | &Method::PUT) {
        return true;
    }
    if method == Method::PATCH && match_user_id_path(path).is_some() {
        return true;
    }
    if method == Method::POST && match_user_keys_path(path).is_some() {
        return true;
    }
    false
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
    if path == "/api/v4/users/logout" {
        if *method != Method::POST {
            return None;
        }
        return Some(handle_logout(routes, method, headers, principal, request_id).await);
    }
    if path == "/api/v4/users/me" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        return Some(handle_me(routes, method, headers, principal, request_id).await);
    }
    if path == "/api/v4/users/me/ui-language" {
        return match *method {
            Method::GET | Method::HEAD => {
                Some(handle_read_ui_language(routes, method, headers, principal, request_id).await)
            }
            Method::POST => Some(
                handle_write_ui_language(
                    routes, method, headers, body, principal, request_id, false,
                )
                .await,
            ),
            Method::PUT => Some(
                handle_write_ui_language(
                    routes, method, headers, body, principal, request_id, true,
                )
                .await,
            ),
            _ => None,
        };
    }
    if path == "/api/v4/users" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        return Some(handle_list_users(routes, method, query, headers, request_id).await);
    }
    if let Some(user_id) = match_user_keys_path(path) {
        if method != Method::POST {
            return None;
        }
        return Some(
            handle_mint_user_key(routes, method, path, &user_id, headers, body, request_id).await,
        );
    }
    if let Some(user_id) = match_user_id_path(path) {
        return match *method {
            Method::GET | Method::HEAD => {
                Some(handle_get_user(routes, method, path, &user_id, headers, request_id).await)
            }
            Method::PATCH => Some(
                handle_patch_user(routes, method, path, &user_id, headers, body, request_id).await,
            ),
            _ => None,
        };
    }
    None
}

fn user_payload(row: &Value) -> Result<Value, RouteStorageError> {
    let Some(obj) = row.as_object() else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "tenant user row must be an object",
            false,
            None,
            None,
        ));
    };
    let id = obj.get("id").and_then(Value::as_str).ok_or_else(|| {
        RouteStorageError::new(
            "database_integrity",
            "tenant user missing id",
            false,
            None,
            None,
        )
    })?;
    let owner_id = json_exact_i64(obj.get("owner_user_id")).ok_or_else(|| {
        RouteStorageError::new(
            "database_integrity",
            "tenant user missing owner_user_id",
            false,
            None,
            None,
        )
    })?;
    let email = obj.get("email").and_then(Value::as_str).unwrap_or_default();
    let display_name = obj
        .get("display_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let role = obj.get("role").and_then(Value::as_str).unwrap_or("user");
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let created_at = json_exact_i64(obj.get("created_at")).unwrap_or(0);
    let last_login_at = json_exact_i64(obj.get("last_login_at")).unwrap_or(0);
    let email_verified = match obj.get("email_verified") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    };
    Ok(json!({
        "created_at": created_at,
        "display_name": display_name,
        "email": email,
        "email_verified": email_verified,
        "id": id,
        "last_login_at": last_login_at,
        "owner_id": owner_id,
        "role": role,
        "status": status,
    }))
}

fn json_exact_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn py_single_quote_repr(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

fn py_value_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_single_quote_repr(s),
        other => other.to_string(),
    }
}

async fn handle_logout(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users/logout";
    if let Some(ctx) = principal {
        if !ctx.key_id.is_empty() && !ctx.via_open_mode {
            if let Some(owner_user_id) = ctx.owner_user_id {
                let tenant_id = ctx.tenant_id.clone().unwrap_or_default();
                let suffix = match random_hex(8) {
                    Ok(hex) => hex,
                    Err(msg) => {
                        let err = RouteStorageError::new(
                            "database_unavailable",
                            msg,
                            true,
                            Some(100),
                            None,
                        );
                        return v4_storage_problem(method, &err, instance, request_id, false);
                    }
                };
                let mut cmd_payload = Map::new();
                cmd_payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
                cmd_payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
                cmd_payload.insert(
                    "credential_id".to_owned(),
                    Value::String(ctx.key_id.clone()),
                );
                cmd_payload.insert("revoked_at".to_owned(), Value::from(now_seconds()));
                if let Err(error) = routes
                    .command(
                        "credential.revoke",
                        cmd_payload,
                        Some(format!(
                            "credential.revoke:{owner_user_id}:{}:{suffix}",
                            ctx.key_id
                        )),
                    )
                    .await
                {
                    return v4_storage_problem(method, &error, instance, request_id, false);
                }
            }
        }
    }
    let is_secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let cookie = if is_secure {
        "tofu_session=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Secure; HttpOnly; Path=/; SameSite=Lax"
    } else {
        "tofu_session=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Path=/; SameSite=Lax"
    };
    let mut response = v4_json_response(method, StatusCode::OK, &json!({}), request_id);
    if let Ok(val) = http::HeaderValue::from_str(cookie) {
        response.headers_mut().append(http::header::SET_COOKIE, val);
    }
    response
}

async fn handle_me(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal.filter(|context| context.is_authenticated()) else {
        let data = json!({
            "authenticated": false,
            "ownerId": Value::Null,
            "user": Value::Null,
        });
        return v4_conditional_read_response(method, headers, &data, request_id);
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return v4_unauthorized(method, "/api/v4/users/me", request_id);
    };
    let account_id = ctx.account_user_id.trim();
    let user_value = if account_id.is_empty() {
        Value::Null
    } else {
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::String(account_id.to_owned()));
        match routes.query("tenant.user.get", payload).await {
            Ok(Value::Null) => Value::Null,
            Ok(row) => match user_payload(&row) {
                Ok(projected) => projected,
                Err(error) => {
                    return v4_storage_problem(
                        method,
                        &error,
                        "/api/v4/users/me",
                        request_id,
                        false,
                    );
                }
            },
            Err(error) => {
                return v4_storage_problem(method, &error, "/api/v4/users/me", request_id, false);
            }
        }
    };
    let scopes: Vec<String> = ctx.scopes.iter().cloned().collect();
    let data = json!({
        "authenticated": true,
        "ownerId": owner_id,
        "principal": {
            "key_id": ctx.key_id,
            "name": ctx.name,
            "scopes": scopes,
        },
        "user": user_value,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn read_ui_language_mirror(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<Value, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(UI_LANGUAGE_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner_id.to_string()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = routes.query("record.get", payload).await.map_err(|error| {
        RouteStorageError::new(
            error.code,
            "UI language storage operation failed",
            error.retryable,
            error.retry_after_ms,
            error.operation_id,
        )
    })?;
    if row.is_null() {
        return Ok(json!({
            "language": Value::Null,
            "ownerId": owner_id,
            "revision": 0,
        }));
    }
    let Some(obj) = row.as_object() else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid UI language mirror",
            false,
            None,
            None,
        ));
    };
    let value = obj.get("value").and_then(Value::as_object);
    let revision = json_exact_i64(obj.get("version"));
    let Some(value) = value else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid UI language mirror",
            false,
            None,
            None,
        ));
    };
    let stored_owner = json_exact_i64(value.get("owner"));
    let stored_lang = value.get("language").and_then(Value::as_str);
    let Some(revision) = revision.filter(|rev| *rev >= 1) else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid UI language mirror",
            false,
            None,
            None,
        ));
    };
    let Some(stored_lang) = stored_lang.filter(|lang| ui_languages().contains(*lang)) else {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid UI language mirror",
            false,
            None,
            None,
        ));
    };
    if stored_owner != Some(owner_id) {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid UI language mirror",
            false,
            None,
            None,
        ));
    }
    Ok(json!({
        "language": stored_lang,
        "ownerId": owner_id,
        "revision": revision,
    }))
}

async fn set_ui_language_mirror(
    routes: &NativeRoutes,
    owner_id: i64,
    language: &str,
    expected_revision: i64,
) -> Result<Value, RouteStorageError> {
    let current = read_ui_language_mirror(routes, owner_id).await?;
    let current_rev = current
        .get("revision")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if current_rev != expected_revision {
        return Err(RouteStorageError::new(
            "database_conflict",
            "UI language revision changed",
            false,
            None,
            None,
        ));
    }
    let cmd_suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(UI_LANGUAGE_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(owner_id.to_string()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "value".to_owned(),
        json!({"owner": owner_id, "language": language}),
    );
    payload.insert(
        "expected_version".to_owned(),
        Value::from(expected_revision),
    );
    let result = routes
        .command(
            "record.put",
            payload,
            Some(format!("ui-language:{cmd_suffix}")),
        )
        .await
        .map_err(|error| {
            RouteStorageError::new(
                error.code,
                "UI language storage operation failed",
                error.retryable,
                error.retry_after_ms,
                error.operation_id,
            )
        })?;
    let revision = result
        .as_object()
        .and_then(|obj| json_exact_i64(obj.get("version")));
    if revision != Some(expected_revision + 1) {
        return Err(RouteStorageError::new(
            "database_integrity",
            "Invalid UI language write receipt",
            false,
            None,
            None,
        ));
    }
    Ok(json!({
        "language": language,
        "ownerId": owner_id,
        "revision": expected_revision + 1,
    }))
}

async fn handle_read_ui_language(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users/me/ui-language";
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    match read_ui_language_mirror(routes, owner_id).await {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(error) => v4_storage_problem(method, &error, instance, request_id, true),
    }
}

async fn handle_write_ui_language(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
    require_revision: bool,
) -> Response<BoxBody> {
    let instance = "/api/v4/users/me/ui-language";
    let exact: &[&str] = if require_revision {
        &["expectedOwnerId", "language", "expectedRevision"]
    } else {
        &["expectedOwnerId", "language"]
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(exact)) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    let Some(expected_owner) = json_exact_i64(parsed.get("expectedOwnerId")).filter(|v| *v >= 1)
    else {
        return v4_bad_request(
            method,
            "expectedOwnerId must be a positive integer",
            instance,
            request_id,
        );
    };
    if expected_owner != owner_id {
        return v4_forbidden(method, "Authenticated owner changed", instance, request_id);
    }
    let Some(language) = parsed
        .get("language")
        .and_then(Value::as_str)
        .filter(|lang| ui_languages().contains(*lang))
    else {
        return v4_bad_request(method, "Unsupported UI language", instance, request_id);
    };
    let expected_revision = if require_revision {
        match json_exact_i64(parsed.get("expectedRevision")).filter(|v| *v >= 0) {
            Some(rev) => rev,
            None => {
                return v4_bad_request(
                    method,
                    "expectedRevision must be a nonnegative integer",
                    instance,
                    request_id,
                );
            }
        }
    } else {
        0
    };

    let outcome = if require_revision {
        set_ui_language_mirror(routes, owner_id, language, expected_revision).await
    } else {
        match read_ui_language_mirror(routes, owner_id).await {
            Ok(current) if current.get("revision").and_then(Value::as_i64).unwrap_or(0) != 0 => {
                Ok(current)
            }
            Ok(_) => match set_ui_language_mirror(routes, owner_id, language, 0).await {
                Ok(created) => Ok(created),
                Err(error) if error.code == "database_conflict" => {
                    read_ui_language_mirror(routes, owner_id).await
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        }
    };

    match outcome {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => v4_storage_problem(method, &error, instance, request_id, true),
    }
}

async fn handle_list_users(
    routes: &NativeRoutes,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users";
    let limit = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => 100i64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) => n.clamp(1, 1_000),
            Err(_) => {
                return v4_bad_request(
                    method,
                    "limit/offset must be integers",
                    instance,
                    request_id,
                );
            }
        },
    };
    let offset = match query_param(query, "offset").filter(|s| !s.is_empty()) {
        None => 0i64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(n) => n.max(0),
            Err(_) => {
                return v4_bad_request(
                    method,
                    "limit/offset must be integers",
                    instance,
                    request_id,
                );
            }
        },
    };
    let status = query_param(query, "status")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if !status.is_empty() && !USER_STATUSES.contains(&status.as_str()) {
        return v4_bad_request(
            method,
            &format!("Invalid status: {}", py_single_quote_repr(&status)),
            instance,
            request_id,
        );
    }

    let mut payload = Map::new();
    payload.insert("limit".to_owned(), Value::from(limit));
    payload.insert("offset".to_owned(), Value::from(offset));
    payload.insert("status".to_owned(), Value::String(status));
    let rows = match routes.query("tenant.user.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
    let mut users = Vec::with_capacity(rows.len());
    for row in &rows {
        match user_payload(row) {
            Ok(item) => users.push(item),
            Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
        }
    }
    let data = json!({
        "limit": limit,
        "offset": offset,
        "users": users,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

async fn handle_get_user(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    user_id: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
    match routes.query("tenant.user.get", payload).await {
        Ok(Value::Null) => v4_not_found(method, "user not found", path, request_id),
        Ok(row) => match user_payload(&row) {
            Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
            Err(error) => v4_storage_problem(method, &error, path, request_id, false),
        },
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn handle_patch_user(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    user_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["role", "status"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
    let mut current_row = match routes.query("tenant.user.get", get_payload).await {
        Ok(Value::Null) => return v4_not_found(method, "user not found", path, request_id),
        Ok(row) => row,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    if let Some(role_val) = parsed.get("role") {
        let Some(role) = role_val.as_str().filter(|role| USER_ROLES.contains(role)) else {
            return v4_bad_request(
                method,
                &format!("Invalid role: {}", py_value_repr(role_val)),
                path,
                request_id,
            );
        };
        let suffix = match random_hex(16) {
            Ok(hex) => hex,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut cmd_payload = Map::new();
        cmd_payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
        cmd_payload.insert("role".to_owned(), Value::String(role.to_owned()));
        match routes
            .command(
                "tenant.user.set_role",
                cmd_payload,
                Some(format!("tenant.user.set_role:{suffix}")),
            )
            .await
        {
            Ok(Value::Null) => {
                return v4_bad_request(
                    method,
                    &format!("No such user: {user_id}"),
                    path,
                    request_id,
                );
            }
            Ok(updated) => current_row = updated,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }

    if let Some(status_val) = parsed.get("status") {
        let Some(status) = status_val
            .as_str()
            .filter(|status| USER_STATUSES.contains(status))
        else {
            return v4_bad_request(
                method,
                &format!("Invalid status: {}", py_value_repr(status_val)),
                path,
                request_id,
            );
        };
        let suffix = match random_hex(16) {
            Ok(hex) => hex,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut cmd_payload = Map::new();
        cmd_payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
        cmd_payload.insert("status".to_owned(), Value::String(status.to_owned()));
        match routes
            .command(
                "tenant.user.set_status",
                cmd_payload,
                Some(format!("tenant.user.set_status:{suffix}")),
            )
            .await
        {
            Ok(Value::Null) => {
                return v4_bad_request(
                    method,
                    &format!("No such user: {user_id}"),
                    path,
                    request_id,
                );
            }
            Ok(updated) => current_row = updated,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }

    match user_payload(&current_row) {
        Ok(data) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;
const DEFAULT_USER_KEY_SCOPES: [&str; 5] =
    ["chat", "tasks", "conversations", "usage", "capabilities"];

fn model_relay_enabled(routes: &NativeRoutes) -> bool {
    if let Ok(raw) = std::env::var("TOFU_RELAY_MODEL") {
        if !raw.is_empty() {
            return matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
    }
    let relay_path = routes.config_dir().join("relay.json");
    if let Ok(text) = std::fs::read_to_string(relay_path) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
            if let Some(val) = map.get("model_relay_enabled") {
                return match val {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_i64().is_some_and(|v| v != 0),
                    Value::String(s) => !s.is_empty(),
                    Value::Null => false,
                    _ => true,
                };
            }
        }
    }
    true
}

fn parse_py_int_or_default(value: Option<&Value>, default: i64) -> Result<i64, String> {
    let Some(val) = value else {
        return Ok(default);
    };
    let parsed = match val {
        Value::Null => return Ok(default),
        Value::Bool(false) => return Ok(default),
        Value::Bool(true) => 1,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    return Ok(default);
                }
                i
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 {
                    return Ok(default);
                }
                f as i64
            } else {
                return Err("rate limit must be an integer".to_owned());
            }
        }
        Value::String(s) => {
            if s.is_empty() {
                return Ok(default);
            }
            s.trim()
                .parse::<i64>()
                .map_err(|_| "rate limit must be an integer".to_owned())?
        }
        _ => return Err("rate limit must be an integer".to_owned()),
    };
    if parsed == 0 {
        Ok(default)
    } else {
        Ok(parsed)
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_mint_user_key(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    user_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
    let user_row = match routes.query("tenant.user.get", get_payload).await {
        Ok(Value::Null) => return v4_not_found(method, "user not found", path, request_id),
        Ok(row) => row,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(user_obj) = user_row.as_object() else {
        let err = RouteStorageError::new(
            "database_integrity",
            "tenant user row must be an object",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };
    let Some(owner_user_id) = json_exact_i64(user_obj.get("owner_user_id")).filter(|v| *v > 0)
    else {
        let err = RouteStorageError::new(
            "database_integrity",
            "tenant user missing owner_user_id",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &err, path, request_id, false);
    };
    let account_user_id = user_obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(user_id)
        .to_owned();
    let user_email = user_obj
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["name", "rate_limit_rpm", "rate_limit_tpd", "scopes"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let name = match require_str(&parsed, "name", Some(80)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let rpm = match parse_py_int_or_default(parsed.get("rate_limit_rpm"), 60) {
        Ok(val) if val >= 0 => val,
        Ok(_) => return v4_bad_request(method, "rate_limit_rpm must be >= 0", path, request_id),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let tpd = match parse_py_int_or_default(parsed.get("rate_limit_tpd"), 0) {
        Ok(val) if val >= 0 => val,
        Ok(_) => return v4_bad_request(method, "rate_limit_tpd must be >= 0", path, request_id),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let requested_scopes = match optional_list_str(&parsed, "scopes") {
        Ok(list) => list,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let mut scopes: Vec<String> = if requested_scopes.is_empty() {
        DEFAULT_USER_KEY_SCOPES
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        requested_scopes
    };
    if !model_relay_enabled(routes) {
        scopes.retain(|s| s != "chat");
    }
    let scope_set: BTreeSet<String> = scopes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && (*s == ADMIN_SCOPE || ALL_SCOPES.contains(s)))
        .map(str::to_owned)
        .collect();
    if scope_set.is_empty() {
        return v4_bad_request(method, "at least one scope required", path, request_id);
    }

    let token_kind = if scope_set.contains(ADMIN_SCOPE) {
        "admin"
    } else {
        "live"
    };
    let token_rand = match random_hex(16) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let key_rand = match random_hex(8) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let plaintext = format!("tofu_{token_kind}_{token_rand}");
    let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let sorted_scopes: Vec<Value> = scope_set.into_iter().map(Value::String).collect();

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(String::new()));
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
    payload.insert("name".to_owned(), Value::String(name));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert("scopes".to_owned(), Value::Array(sorted_scopes));
    payload.insert("rate_limit_rpm".to_owned(), Value::from(rpm));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(tpd));
    payload.insert("created_at".to_owned(), Value::from(now_seconds()));
    payload.insert("expires_at".to_owned(), Value::Null);
    payload.insert(
        "metadata".to_owned(),
        json!({"origin": "admin_mint", "email": user_email}),
    );

    let row = match routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await
    {
        Ok(row) if !row.is_null() => row,
        Ok(_) => {
            let err = RouteStorageError::new(
                "database_integrity",
                "credential.create returned null",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({"key": row, "token": plaintext}),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_language_manifest_loads_from_repo() {
        let langs = ui_languages();
        assert!(langs.contains("en"));
        assert!(langs.contains("zh"));
    }

    #[test]
    fn reserved_user_segments_are_excluded_from_id_matching() {
        for reserved in ["me", "login", "logout", "signup"] {
            assert_eq!(
                match_user_id_path(&format!("/api/v4/users/{reserved}")),
                None
            );
        }
        assert_eq!(
            match_user_id_path("/api/v4/users/usr_123"),
            Some("usr_123".to_owned())
        );
        assert_eq!(match_user_id_path("/api/v4/users/usr_123/keys"), None);
    }
}
