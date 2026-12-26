//! Native Rust handlers for user profile, identity introspection, admin user
//! reads/updates/key-minting, and owner-scoped UI language mirror routes
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-core-utils/src`):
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
use crate::auth_mode::browser_request_is_cross_site;
use crate::routes::fernet::{hash_password_pbkdf2, verify_password_pbkdf2};
use crate::routes::owner_auth::{self, OwnerAuthState, OwnerLoginCheck};
use crate::routes::{
    now_seconds, optional_list_str, optional_str, parse_json_body, percent_decode_segment,
    query_param, random_hex, read_json_file_bounded, require_owner_id, require_str, sha256_hex,
    v4_bad_request, v4_conditional_read_response, v4_conflict, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use tofu_contracts::account_patch::{
    AccountPatch, AccountPatchActor, ADMIN_USER_PATCH, USER_ROLES, USER_STATUSES,
};
use tofu_contracts::account_read::{
    AccountReadAccess, AccountReadScope, ADMIN_USER_GET, ADMIN_USER_LIST, ADMIN_USER_SCOPE_FIELD,
};
use tofu_contracts::ui_language::{ui_languages, UI_LANGUAGE_NAMESPACE};

const RESERVED_USER_SEGMENTS: [&str; 4] = ["me", "login", "logout", "signup"];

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
    if matches!(
        path,
        "/api/v4/users" | "/api/v4/users/signup" | "/api/v4/users/login" | "/api/v4/users/logout"
    ) && *method == Method::POST
    {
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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/users/signup" {
        if *method != Method::POST {
            return None;
        }
        return Some(handle_signup(routes, method, headers, body, request_id).await);
    }
    if path == "/api/v4/users/login" {
        if *method != Method::POST {
            return None;
        }
        return handle_login(routes, method, headers, body, request_id).await;
    }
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
        return match *method {
            Method::GET | Method::HEAD => {
                Some(handle_list_users(routes, method, query, headers, principal, request_id).await)
            }
            Method::POST => Some(
                handle_admin_create_user(routes, method, headers, body, principal, request_id)
                    .await,
            ),
            _ => None,
        };
    }
    if let Some(user_id) = match_user_keys_path(path) {
        if method != Method::POST {
            return None;
        }
        return Some(
            handle_mint_user_key(
                routes, method, path, &user_id, headers, body, principal, request_id,
            )
            .await,
        );
    }
    if let Some(user_id) = match_user_id_path(path) {
        return match *method {
            Method::GET | Method::HEAD => Some(
                handle_get_user(
                    routes, method, path, &user_id, headers, principal, request_id,
                )
                .await,
            ),
            Method::PATCH => Some(
                handle_patch_user(
                    routes, method, path, &user_id, headers, body, principal, request_id,
                )
                .await,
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

async fn put_ui_language_mirror(
    routes: &NativeRoutes,
    owner_id: i64,
    language: &str,
    expected_revision: i64,
) -> Result<Value, RouteStorageError> {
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
    put_ui_language_mirror(routes, owner_id, language, expected_revision).await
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
            Ok(_) => match put_ui_language_mirror(routes, owner_id, language, 0).await {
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
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users";
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    if principal.is_none_or(|actor| !actor.has_scope(ADMIN_SCOPE)) {
        return v4_forbidden(
            method,
            "Missing required scope: admin",
            instance,
            request_id,
        );
    }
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
    if routes.store.bound_sqlite_owner().is_some() {
        payload.insert("user_id".to_owned(), Value::from(owner));
        payload.insert(
            ADMIN_USER_SCOPE_FIELD.into(),
            sqlite_admin_user_scope(owner),
        );
    }
    let rows = match routes.query(ADMIN_USER_LIST, payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => {
            let error = RouteStorageError::new(
                "database_integrity",
                "tenant.user.list returned non-array",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &error, instance, request_id, false);
        }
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

fn admin_user_lookup_payload(
    routes: &NativeRoutes,
    owner: i64,
    user_id: &str,
) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
    if routes.store.bound_sqlite_owner().is_some() {
        payload.insert(
            ADMIN_USER_SCOPE_FIELD.into(),
            sqlite_admin_user_scope(owner),
        );
    }
    payload
}

fn sqlite_admin_user_scope(owner: i64) -> Value {
    json!(AccountReadScope {
        owner_user_id: owner as u64,
        access: AccountReadAccess::Admin,
    })
}

async fn handle_get_user(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    user_id: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if principal.is_none_or(|actor| !actor.has_scope("admin")) {
        return v4_forbidden(method, "Missing required scope: admin", path, request_id);
    }
    let payload = admin_user_lookup_payload(routes, owner, user_id);
    match routes.query(ADMIN_USER_GET, payload).await {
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
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(actor) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !actor.has_scope(ADMIN_SCOPE) {
        return v4_forbidden(method, "Missing required scope: admin", path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["role", "status"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    for (field, allowed) in [
        ("role", USER_ROLES.as_slice()),
        ("status", USER_STATUSES.as_slice()),
    ] {
        if let Some(value) = parsed.get(field) {
            if !value.as_str().is_some_and(|value| allowed.contains(&value)) {
                return v4_bad_request(
                    method,
                    &format!("Invalid {field}: {}", py_value_repr(value)),
                    path,
                    request_id,
                );
            }
        }
    }

    let role = parsed
        .get("role")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let changes_account = role.is_some() || status.is_some();
    if changes_account
        && (actor.tenant_id.is_some()
            || (actor.via_open_mode && routes.store.bound_sqlite_owner().is_some()))
    {
        return v4_forbidden(
            method,
            "Account updates require an administrator in the supported tenant",
            path,
            request_id,
        );
    }
    let lookup = admin_user_lookup_payload(routes, owner, user_id);
    let current_row = match routes.query(ADMIN_USER_GET, lookup).await {
        Ok(Value::Null) => return v4_not_found(method, "user not found", path, request_id),
        Ok(row) => row,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let updated_row = if changes_account {
        let Some(target_owner_user_id) = current_row
            .get("owner_user_id")
            .and_then(Value::as_u64)
            .filter(|owner| *owner > 0 && i64::try_from(*owner).is_ok())
        else {
            let error = RouteStorageError::new(
                "database_integrity",
                "Invalid account target owner",
                false,
                None,
                None,
            );
            return v4_storage_problem(method, &error, path, request_id, false);
        };
        let actor = if actor.via_open_mode {
            AccountPatchActor::PersonalOpen
        } else {
            AccountPatchActor::Credential {
                owner_user_id: owner as u64,
                credential_id: actor.key_id.clone(),
                tenant_id: actor.tenant_id.clone().unwrap_or_default(),
            }
        };
        let request = AccountPatch {
            user_id: user_id.to_owned(),
            target_owner_user_id,
            actor,
            role,
            status,
        };
        let suffix = match random_hex(16) {
            Ok(hex) => hex,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let payload = crate::routes::envelopes::json_object_map(json!(request));
        match routes
            .command(
                ADMIN_USER_PATCH,
                payload,
                Some(format!("{ADMIN_USER_PATCH}:{suffix}")),
            )
            .await
        {
            Ok(Value::Null) => return v4_not_found(method, "user not found", path, request_id),
            Ok(row) => row,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    } else {
        current_row
    };
    match user_payload(&updated_row) {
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
    relay_bool_field(&read_relay_config(routes), "model_relay_enabled", true)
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

async fn handle_mint_user_key(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    user_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let sqlite = routes.store.bound_sqlite_owner().is_some();
    let admin_actor = {
        let Some(actor) = principal else {
            return v4_unauthorized(method, path, request_id);
        };
        let Some(owner) = require_owner_id(principal) else {
            return v4_unauthorized(method, path, request_id);
        };
        if sqlite && (actor.tenant_id.is_some() || actor.via_open_mode) {
            return v4_forbidden(
                method,
                "User key issuance requires an administrator in the supported tenant",
                path,
                request_id,
            );
        }
        if !actor.via_open_mode && actor.tenant_id.is_none() {
            Some((
                owner,
                AccountPatchActor::Credential {
                    owner_user_id: owner as u64,
                    credential_id: actor.key_id.clone(),
                    tenant_id: String::new(),
                },
            ))
        } else {
            None
        }
    };
    let lookup = match (sqlite, admin_actor.as_ref()) {
        (true, Some((owner, _))) => admin_user_lookup_payload(routes, *owner, user_id),
        _ => Map::from_iter([("user_id".into(), Value::String(user_id.into()))]),
    };
    let user_row = match routes.query(ADMIN_USER_GET, lookup).await {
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
    use tofu_contracts::account_patch::{AdminUserKey, AdminUserKeyMint, ADMIN_USER_KEY_MINT};
    let credential = AdminUserKey {
        account_user_id,
        credential_id: key_id.clone(),
        name,
        prefix,
        secret_hash,
        scopes: scope_set.into_iter().collect(),
        rate_limit_rpm: rpm,
        rate_limit_tpd: tpd,
        created_at: now_seconds(),
    };
    let (operation, request) = if let Some((owner, actor)) = admin_actor {
        let mint = AdminUserKeyMint {
            requester_owner_user_id: owner as u64,
            target_owner_user_id: owner_user_id as u64,
            actor,
            credential,
        };
        (ADMIN_USER_KEY_MINT, json!(mint))
    } else {
        let mut request = json!(credential);
        request["owner_user_id"] = json!(owner_user_id);
        request["tenant_id"] = json!("");
        request["expires_at"] = Value::Null;
        request["metadata"] = json!({"origin":"admin_mint","email":user_email});
        ("credential.create", request)
    };
    let payload = crate::routes::envelopes::json_object_map(request);
    let row = match routes
        .command(operation, payload, Some(format!("{operation}:{key_id}")))
        .await
    {
        Ok(Value::Null) => return v4_not_found(method, "user not found", path, request_id),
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

const SESSION_COOKIE_MAX_AGE: i64 = 2_592_000;

fn valid_email(email: &str) -> bool {
    if email.is_empty() || email.len() > 255 || email.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return false;
    }
    let Some((d_left, d_right)) = domain.split_once('.') else {
        return false;
    };
    !d_left.is_empty() && !d_right.is_empty()
}

fn read_relay_config(routes: &NativeRoutes) -> Map<String, Value> {
    let relay_path = routes.config_dir().join("relay.json");
    read_json_file_bounded(&relay_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn relay_bool_field(map: &Map<String, Value>, key: &str, default: bool) -> bool {
    match map.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) => false,
        _ => default,
    }
}

fn append_session_cookie(response: &mut Response<BoxBody>, headers: &HeaderMap, token: &str) {
    let is_secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    let cookie = if is_secure {
        format!(
            "tofu_session={token}; Max-Age={SESSION_COOKIE_MAX_AGE}; Secure; HttpOnly; Path=/; SameSite=Lax"
        )
    } else {
        format!(
            "tofu_session={token}; Max-Age={SESSION_COOKIE_MAX_AGE}; HttpOnly; Path=/; SameSite=Lax"
        )
    };
    if let Ok(val) = http::HeaderValue::from_str(&cookie) {
        response.headers_mut().append(http::header::SET_COOKIE, val);
    }
}

async fn mint_session_key_for_user(
    routes: &NativeRoutes,
    user_row: &Value,
    password_record_digest: Option<String>,
) -> Result<(Value, String), RouteStorageError> {
    let user_obj = user_row.as_object().ok_or_else(|| {
        RouteStorageError::new(
            "database_integrity",
            "user row must be an object",
            false,
            None,
            None,
        )
    })?;
    let user_id = user_obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let email = user_obj
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let role = user_obj
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    let owner_user_id = json_exact_i64(user_obj.get("owner_user_id")).ok_or_else(|| {
        RouteStorageError::new(
            "database_integrity",
            "user missing owner_user_id",
            false,
            None,
            None,
        )
    })?;

    let is_admin = role == "admin";
    let token_kind = if is_admin { "admin" } else { "live" };
    let token_rand = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let key_rand = random_hex(8).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let plaintext = format!("tofu_{token_kind}_{token_rand}");
    let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let model_relay = model_relay_enabled(routes);
    let created_at = now_seconds();
    if let Some(password_record_digest) = password_record_digest {
        use tofu_contracts::password_session::PasswordSessionMint;
        let request = PasswordSessionMint {
            owner_user_id: owner_user_id as u64,
            account_user_id: user_id.to_owned(),
            password_record_digest,
            role: role.to_owned(),
            model_relay,
            credential_id: key_id.clone(),
            prefix,
            secret_hash,
            created_at,
        };
        let payload = crate::routes::envelopes::json_object_map(json!(request));
        let row = routes
            .command(
                "credential.create",
                payload,
                Some(format!("credential.create:{key_id}")),
            )
            .await?;
        return Ok((row, plaintext));
    }

    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(String::new()));
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert(
        "account_user_id".to_owned(),
        Value::String(user_id.to_owned()),
    );
    payload.insert("name".to_owned(), Value::String(format!("session:{email}")));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert(
        "scopes".to_owned(),
        json!(tofu_contracts::password_session::scopes(role, model_relay)),
    );
    payload.insert("rate_limit_rpm".to_owned(), Value::from(60));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(0));
    payload.insert("created_at".to_owned(), Value::from(created_at));
    payload.insert("expires_at".to_owned(), Value::Null);
    payload.insert(
        "metadata".to_owned(),
        json!({"origin": "login", "email": email}),
    );

    let row = routes
        .command(
            "credential.create",
            payload,
            Some(format!("credential.create:{key_id}")),
        )
        .await?;
    Ok((row, plaintext))
}

async fn create_tenant_user_record(
    routes: &NativeRoutes,
    email: &str,
    password: &str,
    display_name: &str,
    role: &str,
    actor: Option<AccountPatchActor>,
) -> Result<Value, Result<String, RouteStorageError>> {
    if !valid_email(email) {
        return Err(Ok(format!(
            "Invalid email: {}",
            py_single_quote_repr(email)
        )));
    }
    if !USER_ROLES.contains(&role) {
        return Err(Ok(format!("Invalid role: {}", py_single_quote_repr(role))));
    }
    let pw = password.to_owned();
    let password_hash = crate::spawn_blocking(move || hash_password_pbkdf2(&pw))
        .await
        .map_err(|e| {
            Err(RouteStorageError::new(
                "database_unavailable",
                e.to_string(),
                true,
                None,
                None,
            ))
        })?
        .map_err(|e| {
            Err(RouteStorageError::new(
                "database_unavailable",
                e,
                true,
                None,
                None,
            ))
        })?;
    let rand_id = random_hex(6).map_err(|e| {
        Err(RouteStorageError::new(
            "database_unavailable",
            e,
            true,
            None,
            None,
        ))
    })?;
    let user_id = format!("usr_{rand_id}");
    let created_at = now_seconds() as i64;
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::String(user_id.clone()));
    payload.insert("email".to_owned(), Value::String(email.to_owned()));
    payload.insert("password_hash".to_owned(), Value::String(password_hash));
    payload.insert(
        "display_name".to_owned(),
        Value::String(display_name.to_owned()),
    );
    payload.insert("role".to_owned(), Value::String(role.to_owned()));
    if let Some(actor) = actor {
        payload.insert("actor".to_owned(), json!(actor));
    } else {
        payload.insert("metadata".to_owned(), Value::Object(Map::new()));
    }
    payload.insert("created_at".to_owned(), Value::from(created_at));

    match routes
        .command(
            "tenant.user.create",
            payload,
            Some(format!("tenant.user.create:{user_id}")),
        )
        .await
    {
        Ok(doc) => Ok(doc),
        Err(err) if err.code == "database_conflict" => {
            Err(Ok("email already registered".to_owned()))
        }
        Err(err) => Err(Err(err)),
    }
}

async fn handle_admin_create_user(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users";
    let actor = if routes.store.bound_sqlite_owner().is_some() {
        let Some(actor) = principal else {
            return v4_unauthorized(method, instance, request_id);
        };
        let Some(owner) = require_owner_id(principal) else {
            return v4_unauthorized(method, instance, request_id);
        };
        if actor.via_open_mode || actor.tenant_id.is_some() {
            return v4_forbidden(
                method,
                "Account creation requires an administrator in the supported tenant",
                instance,
                request_id,
            );
        }
        Some(AccountPatchActor::Credential {
            owner_user_id: owner as u64,
            credential_id: actor.key_id.clone(),
            tenant_id: String::new(),
        })
    } else {
        None
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["display_name", "email", "password", "role"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let email = match require_str(&parsed, "email", Some(255)) {
        Ok(val) => val.to_ascii_lowercase(),
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let password = match optional_str(&parsed, "password", "", Some(255)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let display_name = match optional_str(&parsed, "display_name", "", Some(80)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let role = match optional_str(&parsed, "role", "user", Some(20)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    if !USER_ROLES.contains(&role.as_str()) {
        return v4_bad_request(
            method,
            &format!("Bad role: {}", py_single_quote_repr(&role)),
            instance,
            request_id,
        );
    }
    let row =
        match create_tenant_user_record(routes, &email, &password, &display_name, &role, actor)
            .await
        {
            Ok(r) => r,
            Err(Ok(bad)) => return v4_bad_request(method, &bad, instance, request_id),
            Err(Err(err)) => return v4_storage_problem(method, &err, instance, request_id, false),
        };
    let projected = match user_payload(&row) {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, instance, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({ "user": projected }),
        request_id,
    )
}

fn request_is_cross_site(headers: &HeaderMap) -> bool {
    let host = headers
        .get(http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    browser_request_is_cross_site(headers, host)
}

async fn owner_session_response(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    request_id: &str,
    email: &str,
    display_name: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users/login";
    let (key, token) = match owner_auth::mint_session(routes, display_name).await {
        Ok(pair) => pair,
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
    let mut response = v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "user": {
                "id": "owner",
                "email": email,
                "display_name": display_name,
                "role": "admin",
            },
            "token": token,
            "key": key,
        }),
        request_id,
    );
    append_session_cookie(&mut response, headers, &token);
    response
}

async fn handle_owner_setup(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users/signup";
    if request_is_cross_site(headers) {
        return v4_forbidden(method, "Cross-site request refused", instance, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["display_name", "email", "password"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let email = match require_str(&parsed, "email", Some(255)) {
        Ok(value) => value.trim().to_ascii_lowercase(),
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    if !owner_auth::valid_email(&email) {
        return v4_bad_request(method, "Invalid email address", instance, request_id);
    }
    let password = match require_str(&parsed, "password", Some(255)) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    if let Some(problem) = owner_auth::password_problem(&password) {
        return v4_bad_request(method, problem, instance, request_id);
    }
    let display_name = match optional_str(&parsed, "display_name", "Owner", Some(80)) {
        Ok(value) => value,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let password_hash = match owner_auth::hash(&password).await {
        Ok(value) => value,
        Err(message) => return v4_internal_error(method, &message, instance, request_id),
    };
    match owner_auth::save(routes, &email, &password_hash).await {
        Ok(_) => {}
        Err(message) if message.contains("already configured") => {
            return v4_conflict(
                method,
                "An owner account is already configured. Sign in instead.",
                instance,
                request_id,
            )
        }
        Err(message) => return v4_internal_error(method, &message, instance, request_id),
    }
    let mut response =
        owner_session_response(routes, method, headers, request_id, &email, &display_name).await;
    *response.status_mut() = StatusCode::CREATED;
    response
}

async fn handle_signup(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/users/signup";
    let settings = read_relay_config(routes);
    if !relay_bool_field(&settings, "signup_enabled", false) {
        // Personal first-run setup is the graphical path for an instance that
        // has no tenant account. It closes permanently once `owner_auth.json`
        // exists. A relay with signup enabled keeps the tenant flow below.
        if matches!(owner_auth::state(routes), OwnerAuthState::Missing)
            && owner_auth::setup_available(routes, headers)
        {
            return handle_owner_setup(routes, method, headers, body, request_id).await;
        }
        return v4_forbidden(
            method,
            "Signup is disabled on this relay. Contact the operator for a redemption code or an invitation.",
            instance,
            request_id,
        );
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["display_name", "email", "password"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let email = match require_str(&parsed, "email", Some(255)) {
        Ok(val) => val.to_ascii_lowercase(),
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let password = match require_str(&parsed, "password", Some(255)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    if password.chars().count() < 8 {
        return v4_bad_request(
            method,
            "password must be at least 8 chars",
            instance,
            request_id,
        );
    }
    let display_name = match optional_str(&parsed, "display_name", "", Some(80)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let role = settings
        .get("signup_default_role")
        .and_then(Value::as_str)
        .filter(|r| USER_ROLES.contains(r))
        .unwrap_or("user");

    let row = match create_tenant_user_record(routes, &email, &password, &display_name, role, None)
        .await
    {
        Ok(r) => r,
        Err(Ok(bad)) => return v4_bad_request(method, &bad, instance, request_id),
        Err(Err(err)) => return v4_storage_problem(method, &err, instance, request_id, false),
    };
    let projected = match user_payload(&row) {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, instance, request_id, false),
    };
    let welcome = settings
        .get("signup_welcome_credit_micro")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f as i64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(0);
    if welcome > 0 {
        if let Some(uid) = projected.get("id").and_then(Value::as_str) {
            let idemp_seed = format!("bonus:signup:{uid}:{uid}:{welcome}");
            let digest = sha256_hex(idemp_seed.as_bytes());
            let ledger_id = format!("led_{}", &digest[..16]);
            let cmd_id = format!("billing.wallet.apply:{}", &digest[..24]);
            let mut wallet_payload = Map::new();
            wallet_payload.insert("user_id".to_owned(), Value::String(uid.to_owned()));
            wallet_payload.insert("amount_micro".to_owned(), Value::from(welcome));
            wallet_payload.insert("kind".to_owned(), Value::String("bonus".to_owned()));
            wallet_payload.insert("ref_type".to_owned(), Value::String("signup".to_owned()));
            wallet_payload.insert("ref_id".to_owned(), Value::String(uid.to_owned()));
            wallet_payload.insert(
                "note".to_owned(),
                Value::String("signup welcome credit".to_owned()),
            );
            wallet_payload.insert("allow_negative".to_owned(), Value::Bool(false));
            wallet_payload.insert("ledger_id".to_owned(), Value::String(ledger_id));
            wallet_payload.insert("created_at".to_owned(), Value::from(now_seconds() as i64));
            let _ = routes
                .command("billing.wallet.apply", wallet_payload, Some(cmd_id))
                .await;
        }
    }
    let (key_row, token) = match mint_session_key_for_user(routes, &row, None).await {
        Ok(pair) => pair,
        Err(err) => return v4_storage_problem(method, &err, instance, request_id, false),
    };
    let mut response = v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({
            "user": projected,
            "token": token,
            "key": key_row,
            "welcome_credit_micro": welcome,
        }),
        request_id,
    );
    append_session_cookie(&mut response, headers, &token);
    response
}

async fn handle_login(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let instance = "/api/v4/users/login";
    let parsed = match parse_json_body(body, headers, false, false, Some(&["email", "password"])) {
        Ok(map) => map,
        Err(detail) => return Some(v4_bad_request(method, &detail, instance, request_id)),
    };
    let email = match require_str(&parsed, "email", Some(255)) {
        Ok(val) => val.to_ascii_lowercase(),
        Err(detail) => return Some(v4_bad_request(method, &detail, instance, request_id)),
    };
    let password = match require_str(&parsed, "password", Some(255)) {
        Ok(val) => val,
        Err(detail) => return Some(v4_bad_request(method, &detail, instance, request_id)),
    };
    if request_is_cross_site(headers) {
        return Some(v4_forbidden(
            method,
            "Cross-site request refused",
            instance,
            request_id,
        ));
    }
    if owner_auth::state(routes).configured() {
        match owner_auth::check_login(routes, &email, &password).await {
            OwnerLoginCheck::Ok => {
                return Some(
                    owner_session_response(routes, method, headers, request_id, &email, "Owner")
                        .await,
                )
            }
            OwnerLoginCheck::Mismatch => {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "Invalid email or password",
                    instance,
                    request_id,
                ))
            }
            OwnerLoginCheck::Invalid => {
                return Some(v4_internal_error(
                    method,
                    "The owner password record is unreadable. Restore it from a backup or remove it to run first-run setup again.",
                    instance,
                    request_id,
                ))
            }
            OwnerLoginCheck::NotConfigured | OwnerLoginCheck::NotOwner => {}
        }
    }
    use tofu_contracts::password_session::AUTHENTICATION;
    let sqlite_owner = routes.store.bound_sqlite_owner();
    let mut auth_payload = Map::new();
    auth_payload.insert("email".to_owned(), Value::String(email));
    if let Some(owner) = sqlite_owner {
        auth_payload.insert("user_id".to_owned(), json!(owner));
    }
    let material = match routes.query(AUTHENTICATION, auth_payload).await {
        Ok(Value::Null) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Invalid email or password",
                instance,
                request_id,
            ));
        }
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Some(v4_internal_error(
                method,
                "Invalid user authentication record",
                instance,
                request_id,
            ));
        }
        Err(err) => {
            return Some(v4_storage_problem(
                method, &err, instance, request_id, false,
            ))
        }
    };
    let Some(user_row) = material.get("user").filter(|v| v.is_object()) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid email or password",
            instance,
            request_id,
        ));
    };
    let status = user_row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active");
    let stored_hash = material
        .get("password_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status != "active" || stored_hash.is_empty() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid email or password",
            instance,
            request_id,
        ));
    }
    let password_record_digest = sqlite_owner.map(|_| sha256_hex(stored_hash.as_bytes()));
    let pw_owned = password.clone();
    let hash_owned = stored_hash.to_owned();
    let verified = if let Some(legacy_hash) = hash_owned.strip_prefix("bcrypt$") {
        let hash = legacy_hash.to_owned();
        crate::spawn_blocking(move || bcrypt::verify(&pw_owned, &hash).unwrap_or(false))
            .await
            .unwrap_or(false)
    } else {
        crate::spawn_blocking(move || {
            verify_password_pbkdf2(&pw_owned, &hash_owned).unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    };
    if !verified {
        return Some(v4_problem_with_code(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid email or password",
            instance,
            request_id,
        ));
    }
    if sqlite_owner.is_none() {
        let user_id = user_row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let login_suffix = random_hex(8).unwrap_or_else(|_| "0".to_owned());
        let mut rec_payload = Map::new();
        rec_payload.insert("user_id".to_owned(), Value::String(user_id));
        rec_payload.insert(
            "last_login_at".to_owned(),
            Value::from(now_seconds() as i64),
        );
        if let Err(err) = routes
            .command(
                "tenant.user.record_login",
                rec_payload,
                Some(format!("tenant.user.record_login:{login_suffix}")),
            )
            .await
        {
            return Some(v4_storage_problem(
                method, &err, instance, request_id, false,
            ));
        }
    }
    let projected = match user_payload(user_row) {
        Ok(p) => p,
        Err(err) => {
            return Some(v4_storage_problem(
                method, &err, instance, request_id, false,
            ))
        }
    };
    let (key_row, token) =
        match mint_session_key_for_user(routes, user_row, password_record_digest).await {
            Ok((Value::Null, _)) if sqlite_owner.is_some() => {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "Invalid email or password",
                    instance,
                    request_id,
                ));
            }
            Ok(pair) => pair,
            Err(err) => {
                return Some(v4_storage_problem(
                    method, &err, instance, request_id, false,
                ))
            }
        };
    let mut response = v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "user": projected,
            "token": token,
            "key": key_row,
        }),
        request_id,
    );
    append_session_cookie(&mut response, headers, &token);
    Some(response)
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

    #[tokio::test]
    async fn ui_language_post_at_revision_zero_skips_redundant_preread_and_handles_conflict() {
        use crate::routes::ApiStoragePort;
        use http_body_util::BodyExt as _;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        struct UiLangStore {
            record: Mutex<Option<(i64, Value)>>,
            get_calls: AtomicUsize,
            put_calls: AtomicUsize,
            put_expected_versions: Mutex<Vec<i64>>,
            inject_conflict_lang: Mutex<Option<String>>,
            did_inject: AtomicBool,
        }

        impl ApiStoragePort for UiLangStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.get" {
                    self.get_calls.fetch_add(1, Ordering::SeqCst);
                    if let Some((ver, val)) = self.record.lock().unwrap().clone() {
                        return Ok(json!({ "version": ver, "value": val }));
                    }
                    return Ok(Value::Null);
                }
                Ok(Value::Null)
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.put" {
                    self.put_calls.fetch_add(1, Ordering::SeqCst);
                    let expected = payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(-1);
                    self.put_expected_versions.lock().unwrap().push(expected);
                    let mut rec = self.record.lock().unwrap();
                    if !self.did_inject.swap(true, Ordering::SeqCst) {
                        if let Some(winner) = self.inject_conflict_lang.lock().unwrap().take() {
                            let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                            *rec = Some((1, json!({ "owner": owner, "language": winner })));
                            return Err(RouteStorageError::new(
                                "database_conflict",
                                "concurrent insert",
                                false,
                                None,
                                None,
                            ));
                        }
                    }
                    let cur = rec.as_ref().map(|(v, _)| *v).unwrap_or(0);
                    if cur != expected {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next = cur + 1;
                    *rec = Some((next, payload.get("value").cloned().unwrap_or(Value::Null)));
                    return Ok(json!({ "version": next }));
                }
                Ok(Value::Null)
            }
        }

        let make_principal = |owner: i64| AuthContext {
            key_id: "k".to_owned(),
            name: "n".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: format!("u{owner}"),
            tenant_id: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let principal = make_principal(7);

        // 1. Fresh POST (`revision == 0`): strictly 1 `record.get` before `record.put(expected_version: 0)`.
        let store = Arc::new(UiLangStore {
            record: Mutex::new(None),
            get_calls: AtomicUsize::new(0),
            put_calls: AtomicUsize::new(0),
            put_expected_versions: Mutex::new(Vec::new()),
            inject_conflict_lang: Mutex::new(None),
            did_inject: AtomicBool::new(false),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let resp = handle_write_ui_language(
            &routes,
            &Method::POST,
            &headers,
            br#"{"expectedOwnerId":7,"language":"zh"}"#,
            Some(&principal),
            "req-post-init",
            false,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            body["data"],
            json!({ "language": "zh", "ownerId": 7, "revision": 1 })
        );
        assert_eq!(store.get_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.put_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*store.put_expected_versions.lock().unwrap(), vec![0]);

        // 2. Concurrent `database_conflict` on POST at `revision == 0` reads and returns winner.
        let conflict_store = Arc::new(UiLangStore {
            record: Mutex::new(None),
            get_calls: AtomicUsize::new(0),
            put_calls: AtomicUsize::new(0),
            put_expected_versions: Mutex::new(Vec::new()),
            inject_conflict_lang: Mutex::new(Some("en".to_owned())),
            did_inject: AtomicBool::new(false),
        });
        let conflict_routes = NativeRoutes::with_store(conflict_store.clone());
        let resp_conflict = handle_write_ui_language(
            &conflict_routes,
            &Method::POST,
            &headers,
            br#"{"expectedOwnerId":7,"language":"zh"}"#,
            Some(&principal),
            "req-post-conflict",
            false,
        )
        .await;
        assert_eq!(resp_conflict.status(), StatusCode::OK);
        let body_conflict: Value = serde_json::from_slice(
            &resp_conflict
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(
            body_conflict["data"],
            json!({ "language": "en", "ownerId": 7, "revision": 1 })
        );
        assert_eq!(conflict_store.get_calls.load(Ordering::SeqCst), 2);
        assert_eq!(conflict_store.put_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *conflict_store.put_expected_versions.lock().unwrap(),
            vec![0]
        );

        // 3. PUT (`require_revision == true`) still validates expectedRevision and returns 409 on mismatch.
        let resp_stale = handle_write_ui_language(
            &routes,
            &Method::PUT,
            &headers,
            br#"{"expectedOwnerId":7,"language":"en","expectedRevision":0}"#,
            Some(&principal),
            "req-put-stale",
            true,
        )
        .await;
        assert_eq!(resp_stale.status(), StatusCode::CONFLICT);
    }

    struct NoopRelayStore;

    impl crate::routes::ApiStoragePort for NoopRelayStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[test]
    fn relay_config_reads_reject_symlink_and_oversized_and_preserve_defaults() {
        let env_unset = std::env::var_os("TOFU_RELAY_MODEL").is_none();
        let make_routes = |dir: &std::path::Path| {
            NativeRoutes::with_store(std::sync::Arc::new(NoopRelayStore)).with_data_dir(dir)
        };

        // Missing relay.json preserves empty config and default `true` for model relay.
        let tmp_missing = tempfile::tempdir().unwrap();
        let routes_missing = make_routes(tmp_missing.path());
        assert!(read_relay_config(&routes_missing).is_empty());
        if env_unset {
            assert!(model_relay_enabled(&routes_missing));
        }

        // Normal regular relay.json is read faithfully.
        let tmp_ok = tempfile::tempdir().unwrap();
        let cfg_ok = tmp_ok.path().join("config");
        std::fs::create_dir_all(&cfg_ok).unwrap();
        std::fs::write(
            cfg_ok.join("relay.json"),
            r#"{"signup_enabled":true,"model_relay_enabled":false}"#,
        )
        .unwrap();
        let routes_ok = make_routes(tmp_ok.path());
        assert_eq!(
            read_relay_config(&routes_ok).get("signup_enabled"),
            Some(&Value::Bool(true))
        );
        if env_unset {
            assert!(!model_relay_enabled(&routes_ok));
        }

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) valid JSON is rejected.
        let tmp_big = tempfile::tempdir().unwrap();
        let cfg_big = tmp_big.path().join("config");
        std::fs::create_dir_all(&cfg_big).unwrap();
        let prefix = r#"{"signup_enabled":true,"model_relay_enabled":false,"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(cfg_big.join("relay.json"), format!("{prefix}{pad}{suffix}")).unwrap();
        let routes_big = make_routes(tmp_big.path());
        assert!(
            read_relay_config(&routes_big).is_empty(),
            "read_relay_config must reject oversized relay.json"
        );
        if env_unset {
            assert!(
                model_relay_enabled(&routes_big),
                "model_relay_enabled must ignore oversized relay.json"
            );
        }

        #[cfg(unix)]
        {
            let tmp_link = tempfile::tempdir().unwrap();
            let cfg_link = tmp_link.path().join("config");
            std::fs::create_dir_all(&cfg_link).unwrap();
            let target = tmp_link.path().join("outside-relay.json");
            std::fs::write(
                &target,
                r#"{"signup_enabled":true,"model_relay_enabled":false}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&target, cfg_link.join("relay.json")).unwrap();
            let routes_link = make_routes(tmp_link.path());
            assert!(
                read_relay_config(&routes_link).is_empty(),
                "read_relay_config must reject symlinked relay.json"
            );
            if env_unset {
                assert!(
                    model_relay_enabled(&routes_link),
                    "model_relay_enabled must ignore symlinked relay.json"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn relay_config_reads_reject_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let fifo = cfg.join("relay.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let routes =
            NativeRoutes::with_store(std::sync::Arc::new(NoopRelayStore)).with_data_dir(tmp.path());
        let env_unset = std::env::var_os("TOFU_RELAY_MODEL").is_none();

        let (tx_cfg, rx_cfg) = std::sync::mpsc::channel();
        let routes_cfg = std::sync::Arc::clone(&routes);
        let handle_cfg = std::thread::spawn(move || {
            let _ = tx_cfg.send(read_relay_config(&routes_cfg));
        });
        match rx_cfg.recv_timeout(Duration::from_secs(2)) {
            Ok(map) => {
                let _ = handle_cfg.join();
                assert!(map.is_empty(), "FIFO relay.json must yield empty map");
            }
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = handle_cfg.join();
                panic!("read_relay_config blocked on FIFO");
            }
        }

        if env_unset {
            let (tx_en, rx_en) = std::sync::mpsc::channel();
            let routes_en = std::sync::Arc::clone(&routes);
            let handle_en = std::thread::spawn(move || {
                let _ = tx_en.send(model_relay_enabled(&routes_en));
            });
            match rx_en.recv_timeout(Duration::from_secs(2)) {
                Ok(enabled) => {
                    let _ = handle_en.join();
                    assert!(enabled, "FIFO relay.json must yield default true");
                }
                Err(_) => {
                    let _ = open(
                        &fifo,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = handle_en.join();
                    panic!("model_relay_enabled blocked on FIFO");
                }
            }
        }
    }
}
