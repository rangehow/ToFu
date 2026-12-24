//! Native Rust handlers for API key / bearer credential management and
//! caller identity introspection (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/auth.rs`):
//! - `GET` / `HEAD` `/api/v4/keys/whoami`
//! - `GET` / `HEAD` `/api/v4/keys`
//! - `POST` `/api/v4/keys` (CSPRNG `tofu_live_`/`tofu_admin_` token minting +
//!   SHA-256 hashing over `credential.create`)
//! - `GET` / `HEAD` `/api/v4/keys/{key_id}`
//! - `PATCH` `/api/v4/keys/{key_id}`
//! - `DELETE` `/api/v4/keys/{key_id}`
//!
//! Intentionally kept proxied to Python:
//! - `/api/v4/credentials*` (the separate Fernet-encrypted local machine-secret
//!   vault in `packages/tofu-front-rs/host/src/routes/credentials.rs`, not bearer API keys).

use crate::auth::{AuthContext, ADMIN_SCOPE, ALL_SCOPES, PERSONAL_USER_ID};
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::fernet::{
    vault_delete_entry_async, vault_get_entry_async, vault_normalize_name, vault_set_entry_async,
    VaultError,
};
use crate::routes::{
    now_seconds, optional_bool, optional_int, optional_list_str, optional_str, parse_json_body,
    percent_decode_segment, random_hex, require_owner_id, require_str, sha256_hex, tenant_id_str,
    v4_bad_request, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use tofu_contracts::account_patch::{AccountPatchActor, OPERATOR_KEY_FIELD};

const KEY_CREATE_FIELDS: [&str; 7] = [
    "admin",
    "expires_at",
    "metadata",
    "name",
    "rate_limit_rpm",
    "rate_limit_tpd",
    "scopes",
];

const KEY_UPDATE_FIELDS: [&str; 7] = [
    "disabled",
    "expires_at",
    "metadata",
    "name",
    "rate_limit_rpm",
    "rate_limit_tpd",
    "scopes",
];

/// Mirror `packages/tofu-front-rs/host/src/auth.rs`: `prefix = plaintext[:len('tofu_xxxx_') + 6]`.
const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;

fn match_key_id_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/keys/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    let decoded = percent_decode_segment(rest)?;
    if decoded == "whoami" {
        return None;
    }
    Some(decoded)
}

fn match_vault_name_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/credentials/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    percent_decode_segment(rest)
}

fn match_vault_reveal_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/credentials/")?;
    let raw = rest.strip_suffix("/reveal")?;
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    percent_decode_segment(raw)
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if path == "/api/v4/keys" && method == Method::POST {
        return true;
    }
    if matches!(method, &Method::PATCH | &Method::DELETE) && match_key_id_path(path).is_some() {
        return true;
    }
    if path == "/api/v4/credentials" && *method == Method::POST {
        return true;
    }
    if *method == Method::DELETE && match_vault_name_path(path).is_some() {
        return true;
    }
    if *method == Method::POST && match_vault_reveal_path(path).is_some() {
        return true;
    }
    false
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
    if path == "/api/v4/credentials" {
        return match *method {
            Method::GET | Method::HEAD => {
                handle_list_vault_credentials(routes, method, principal, request_id).await
            }
            Method::POST => Some(
                handle_set_vault_credential(routes, method, headers, body, principal, request_id)
                    .await,
            ),
            _ => None,
        };
    }
    if let Some(name) = match_vault_reveal_path(path) {
        if *method != Method::POST {
            return None;
        }
        return Some(
            handle_reveal_vault_credential(routes, method, path, &name, principal, request_id)
                .await,
        );
    }
    if let Some(name) = match_vault_name_path(path) {
        if *method != Method::DELETE {
            return None;
        }
        return Some(
            handle_delete_vault_credential(routes, method, path, &name, principal, request_id)
                .await,
        );
    }
    if path == "/api/v4/keys/whoami" {
        if !matches!(method, &Method::GET | &Method::HEAD) {
            return None;
        }
        return Some(handle_whoami(method, principal, request_id));
    }
    if path == "/api/v4/keys" {
        return match *method {
            Method::GET | Method::HEAD => {
                Some(handle_list_keys(routes, method, principal, request_id).await)
            }
            Method::POST => {
                Some(handle_create_key(routes, method, headers, body, principal, request_id).await)
            }
            _ => None,
        };
    }
    if let Some(key_id) = match_key_id_path(path) {
        return match *method {
            Method::GET | Method::HEAD => {
                Some(handle_get_key(routes, method, path, &key_id, principal, request_id).await)
            }
            Method::PATCH => Some(
                handle_update_key(
                    routes, method, path, &key_id, headers, body, principal, request_id,
                )
                .await,
            ),
            Method::DELETE => {
                Some(handle_delete_key(routes, method, path, &key_id, principal, request_id).await)
            }
            _ => None,
        };
    }
    None
}

fn is_managed_vault_name(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    if normalized.starts_with("channel.") {
        return true;
    }
    if let Some(rest) = normalized.strip_prefix("skill.") {
        // Matches `packages/tofu-knowledge-studio/src/skills`
        // (`^[0-9a-f]{24}_[0-9a-f]{32}$`).
        if let Some((prefix, suffix)) = rest.split_once('_') {
            if prefix.len() == 24
                && suffix.len() == 32
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return true;
            }
        }
    }
    false
}

async fn handle_list_vault_credentials(
    routes: &NativeRoutes,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let instance = "/api/v4/credentials";
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, instance, request_id));
    }
    let vault_path = routes.config_dir().join("credentials_vault.json");
    let legacy_secrets_dir = routes
        .data_dir()
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join(".secrets"));
    let result = crate::spawn_blocking(move || -> Option<Vec<Value>> {
        let entries_map: Map<String, Value> = match read_regular_nofollow_to_string_bounded(
            &vault_path,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) {
            Ok(text) => {
                let parsed: Value = serde_json::from_str(&text).ok()?;
                parsed
                    .as_object()
                    .and_then(|o| o.get("entries"))
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default()
            }
            Err(BoundedReadError::NotFound) => Map::new(),
            Err(_) => return None,
        };
        // Legacy `.secrets/` files are not imported implicitly; the vault rows
        // remain the single credential authority.
        let _ = legacy_secrets_dir;
        let mut rows = Vec::new();
        for (name, raw_row) in &entries_map {
            if is_managed_vault_name(name) {
                continue;
            }
            let Some(row) = raw_row.as_object() else {
                continue;
            };
            let hint = row
                .get("hint")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("****");
            let note = row.get("note").and_then(Value::as_str).unwrap_or("");
            let created_at = row.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
            let updated_at = row.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0);
            rows.push(json!({
                "created_at": created_at,
                "hint": hint,
                "name": name,
                "note": note,
                "updated_at": updated_at,
            }));
        }
        Some(rows)
    })
    .await
    .ok()
    .flatten();
    let Some(result) = result else {
        return Some(crate::routes::v4_native_runtime_unavailable(
            method,
            "Credential vault could not be read.",
            "/api/v4/credentials",
            request_id,
        ));
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "credentials": result }),
        request_id,
    ))
}

async fn handle_set_vault_credential(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/credentials";
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, instance, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["name", "note", "value"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let name = match parsed.get("name").and_then(Value::as_str).map(str::trim) {
        Some(n) if !n.is_empty() => n.to_owned(),
        _ => return v4_bad_request(method, "name is required", instance, request_id),
    };
    let value = match parsed.get("value").and_then(Value::as_str).map(str::trim) {
        Some(v) if !v.is_empty() => v.to_owned(),
        _ => return v4_bad_request(method, "value is required", instance, request_id),
    };
    let note: Option<String> = match parsed.get("note") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => Some(other.to_string()),
    };
    if is_managed_vault_name(&name) {
        return v4_forbidden(
            method,
            "Managed provider credentials require owned source configuration",
            instance,
            request_id,
        );
    }
    let config_dir = routes.config_dir();
    match vault_set_entry_async(config_dir, name, value, note).await {
        Ok(meta) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "credential": meta }),
            request_id,
        ),
        Err(VaultError::BadInput(msg)) => v4_bad_request(method, &msg, instance, request_id),
        Err(VaultError::Internal(msg)) => v4_internal_error(method, &msg, instance, request_id),
    }
}

async fn handle_delete_vault_credential(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    name: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    if is_managed_vault_name(name) {
        return v4_not_found(method, "Unknown credential", path, request_id);
    }
    let config_dir = routes.config_dir();
    match vault_delete_entry_async(config_dir, name.to_owned()).await {
        Ok(true) => v4_json_response(method, StatusCode::OK, &json!({ "name": name }), request_id),
        Ok(false) => v4_not_found(
            method,
            &format!("Unknown credential: {name}"),
            path,
            request_id,
        ),
        Err(VaultError::BadInput(msg)) => v4_bad_request(method, &msg, path, request_id),
        Err(VaultError::Internal(msg)) => v4_internal_error(method, &msg, path, request_id),
    }
}

async fn handle_reveal_vault_credential(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    name: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let normalized = match vault_normalize_name(name) {
        Ok(n) => n,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    if is_managed_vault_name(&normalized) {
        return v4_not_found(method, "Unknown credential", path, request_id);
    }
    // TODO(enterprise): `routes.config_dir()` addresses a single host-wide vault;
    // key reads by `(tenant_id, owner_user_id)` and a swappable secret store when
    // enabling multi-tenant isolation.
    let config_dir = routes.config_dir();
    match vault_get_entry_async(config_dir, normalized.clone()).await {
        Ok(Some(value)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "name": normalized, "value": value }),
            request_id,
        ),
        Ok(None) => v4_not_found(
            method,
            &format!("Unknown credential: {normalized}"),
            path,
            request_id,
        ),
        Err(VaultError::BadInput(msg)) => v4_bad_request(method, &msg, path, request_id),
        Err(VaultError::Internal(msg)) => v4_internal_error(method, &msg, path, request_id),
    }
}

fn handle_whoami(
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal.filter(|context| context.is_authenticated()) else {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"authenticated": false}),
            request_id,
        );
    };
    let scopes: Vec<String> = ctx.scopes.iter().cloned().collect();
    let account_user_id = if ctx.account_user_id.is_empty() {
        Value::Null
    } else {
        Value::String(ctx.account_user_id.clone())
    };
    let data = json!({
        "account_user_id": account_user_id,
        "authenticated": true,
        "key_id": ctx.key_id,
        "name": ctx.name,
        "owner_id": ctx.owner_user_id,
        "rate_limit_rpm": ctx.rate_limit_rpm,
        "rate_limit_tpd": ctx.rate_limit_tpd,
        "scopes": scopes,
    });
    v4_json_response(method, StatusCode::OK, &data, request_id)
}

fn boundary_payload(owner_user_id: i64, tenant_id: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload
}

pub(super) fn operator_key_payload(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    payload: Map<String, Value>,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(owner) = routes.store.bound_sqlite_owner() else {
        return Ok(payload);
    };
    // Keep the pre-existing transport allowlist for SQLite's personal open mode.
    if principal.is_some_and(|actor| actor.via_open_mode) {
        return Ok(payload);
    }
    let actor = principal
        .filter(|actor| {
            actor.tenant_id.is_none()
                && actor.owner_user_id.and_then(|id| u64::try_from(id).ok()) == Some(owner)
                && actor.has_scope(ADMIN_SCOPE)
                && !actor.key_id.is_empty()
        })
        .ok_or_else(|| {
            RouteStorageError::new(
                "database_forbidden",
                "Key management requires an active SQLite administrator credential",
                false,
                None,
                None,
            )
        })?;
    Ok(Map::from_iter([
        ("user_id".into(), json!(owner)),
        (
            "actor".into(),
            json!(AccountPatchActor::Credential {
                owner_user_id: owner,
                credential_id: actor.key_id.clone(),
                tenant_id: String::new(),
            }),
        ),
        (OPERATOR_KEY_FIELD.into(), Value::Object(payload)),
    ]))
}

async fn handle_list_keys(
    routes: &NativeRoutes,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/keys";
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    let tenant_id = tenant_id_str(principal);
    let rows = match routes
        .query(
            "credential.list",
            boundary_payload(owner_user_id, &tenant_id),
        )
        .await
    {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
    v4_json_response(method, StatusCode::OK, &json!({"keys": rows}), request_id)
}

fn parse_expires_at(value: Option<&Value>) -> Result<Value, &'static str> {
    let Some(val) = value else {
        return Ok(Value::Null);
    };
    if val.is_null() {
        return Ok(Value::Null);
    }
    let parsed = match val {
        Value::Number(num) => num.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed.filter(|v| v.is_finite()) {
        Some(ts) => Ok(serde_json::Number::from_f64(ts)
            .map(Value::Number)
            .unwrap_or(Value::Null)),
        None => Err("credential limits and expiry must be numeric"),
    }
}

fn find_unknown_scopes(scopes: &[String]) -> Vec<String> {
    scopes
        .iter()
        .filter(|scope| !ALL_SCOPES.contains(&scope.as_str()))
        .cloned()
        .collect()
}

fn clean_scope_set(scopes: &[String]) -> BTreeSet<String> {
    scopes
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && (*s == ADMIN_SCOPE || ALL_SCOPES.contains(s)))
        .map(str::to_owned)
        .collect()
}

async fn handle_create_key(
    routes: &NativeRoutes,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let instance = "/api/v4/keys";
    let parsed = match parse_json_body(body, headers, false, false, Some(&KEY_CREATE_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let name = match require_str(&parsed, "name", Some(80)) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let scopes = match optional_list_str(&parsed, "scopes") {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let rpm = match optional_int(&parsed, "rate_limit_rpm", Some(0), Some(0), Some(100_000)) {
        Ok(val) => val.unwrap_or(0),
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let tpd = match optional_int(
        &parsed,
        "rate_limit_tpd",
        Some(0),
        Some(0),
        Some(10_000_000_000),
    ) {
        Ok(val) => val.unwrap_or(0),
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let admin = match optional_bool(&parsed, "admin", false) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, &detail, instance, request_id),
    };
    let metadata = match parsed.get("metadata") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return v4_bad_request(method, "metadata must be an object", instance, request_id);
        }
    };
    if !scopes.is_empty() {
        let unknown = find_unknown_scopes(&scopes);
        if !unknown.is_empty() {
            return v4_bad_request(
                method,
                &format!("Unknown scopes: {}", unknown.join(", ")),
                instance,
                request_id,
            );
        }
    }
    if scopes.is_empty() && !admin {
        return v4_bad_request(
            method,
            "At least one scope is required (or admin=true)",
            instance,
            request_id,
        );
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, instance, request_id);
    };
    let tenant_id = tenant_id_str(principal);
    let account_user_id = principal
        .map(|ctx| ctx.account_user_id.trim().to_owned())
        .unwrap_or_default();

    let expires_at = match parse_expires_at(parsed.get("expires_at")) {
        Ok(val) => val,
        Err(detail) => return v4_bad_request(method, detail, instance, request_id),
    };
    let mut scope_set = clean_scope_set(&scopes);
    if admin {
        scope_set.insert(ADMIN_SCOPE.to_owned());
    }
    if scope_set.is_empty() {
        return v4_bad_request(method, "at least one scope required", instance, request_id);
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
            return v4_storage_problem(method, &err, instance, request_id, false);
        }
    };
    let key_rand = match random_hex(8) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, instance, request_id, false);
        }
    };
    let plaintext = format!("tofu_{token_kind}_{token_rand}");
    let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
    let key_id = format!("k_{key_rand}");
    let secret_hash = sha256_hex(plaintext.as_bytes());
    let sorted_scopes: Vec<Value> = scope_set.into_iter().map(Value::String).collect();

    let mut payload = boundary_payload(owner_user_id, &tenant_id);
    payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
    payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
    payload.insert("name".to_owned(), Value::String(name));
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
    payload.insert("scopes".to_owned(), Value::Array(sorted_scopes));
    payload.insert("rate_limit_rpm".to_owned(), Value::from(rpm));
    payload.insert("rate_limit_tpd".to_owned(), Value::from(tpd));
    payload.insert("created_at".to_owned(), Value::from(now_seconds()));
    payload.insert("expires_at".to_owned(), expires_at);
    payload.insert("metadata".to_owned(), Value::Object(metadata));

    let payload = match operator_key_payload(routes, principal, payload) {
        Ok(payload) => payload,
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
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
            return v4_storage_problem(method, &err, instance, request_id, false);
        }
        Err(error) => return v4_storage_problem(method, &error, instance, request_id, false),
    };
    v4_json_response(
        method,
        StatusCode::CREATED,
        &json!({"key": row, "token": plaintext}),
        request_id,
    )
}

async fn handle_get_key(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    key_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant_id = tenant_id_str(principal);
    let mut payload = boundary_payload(owner_user_id, &tenant_id);
    payload.insert("credential_id".to_owned(), Value::String(key_id.to_owned()));
    match routes.query("credential.get", payload).await {
        Ok(Value::Null) => v4_not_found(method, "Key not found", path, request_id),
        Ok(row) => v4_json_response(method, StatusCode::OK, &json!({"key": row}), request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn handle_update_key(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    key_id: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&KEY_UPDATE_FIELDS)) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };

    let mut fields = Map::new();
    if parsed.contains_key("name") {
        let name = match optional_str(&parsed, "name", "", Some(80)) {
            Ok(val) => val,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        fields.insert("name".to_owned(), Value::String(name));
    }
    if parsed.contains_key("scopes") {
        let scopes = match optional_list_str(&parsed, "scopes") {
            Ok(val) => val,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        let unknown = find_unknown_scopes(&scopes);
        if !unknown.is_empty() {
            return v4_bad_request(
                method,
                &format!("Unknown scopes: {}", unknown.join(", ")),
                path,
                request_id,
            );
        }
        fields.insert(
            "scopes".to_owned(),
            Value::Array(scopes.into_iter().map(Value::String).collect()),
        );
    }
    if parsed.contains_key("rate_limit_rpm") {
        let rpm = match optional_int(&parsed, "rate_limit_rpm", Some(0), Some(0), Some(100_000)) {
            Ok(val) => val.unwrap_or(0),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        fields.insert("rate_limit_rpm".to_owned(), Value::from(rpm));
    }
    if parsed.contains_key("rate_limit_tpd") {
        let tpd = match optional_int(
            &parsed,
            "rate_limit_tpd",
            Some(0),
            Some(0),
            Some(10_000_000_000),
        ) {
            Ok(val) => val.unwrap_or(0),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        fields.insert("rate_limit_tpd".to_owned(), Value::from(tpd));
    }
    if parsed.contains_key("expires_at") {
        let expires = match parse_expires_at(parsed.get("expires_at")) {
            Ok(val) => val,
            Err(detail) => return v4_bad_request(method, detail, path, request_id),
        };
        fields.insert("expires_at".to_owned(), expires);
    }
    if parsed.contains_key("disabled") {
        let disabled = match optional_bool(&parsed, "disabled", false) {
            Ok(val) => val,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        fields.insert("disabled".to_owned(), Value::Bool(disabled));
    }
    if parsed.contains_key("metadata") {
        let md = match parsed.get("metadata") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return v4_bad_request(method, "metadata must be an object", path, request_id);
            }
        };
        fields.insert("metadata".to_owned(), Value::Object(md));
    }
    if fields.is_empty() {
        return v4_bad_request(method, "No updatable fields provided", path, request_id);
    }

    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant_id = tenant_id_str(principal);

    let mut get_payload = boundary_payload(owner_user_id, &tenant_id);
    get_payload.insert("credential_id".to_owned(), Value::String(key_id.to_owned()));
    let existing = match routes.query("credential.get", get_payload.clone()).await {
        Ok(Value::Null) => return v4_not_found(method, "Key not found", path, request_id),
        Ok(row) => row,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let had_admin = existing
        .get("scopes")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|item| item.as_str() == Some(ADMIN_SCOPE)));

    let mut updates = Map::new();
    for (key, value) in fields {
        let normalized = match key.as_str() {
            "name" => {
                let s = value.as_str().unwrap_or("").trim();
                if s.is_empty() {
                    return v4_bad_request(method, "name required", path, request_id);
                }
                let clipped: String = s.chars().take(80).collect();
                Value::String(clipped)
            }
            "scopes" => {
                let list: Vec<String> = value
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut set = clean_scope_set(&list);
                if had_admin {
                    set.insert(ADMIN_SCOPE.to_owned());
                } else {
                    set.remove(ADMIN_SCOPE);
                }
                if set.is_empty() {
                    return v4_bad_request(method, "at least one scope required", path, request_id);
                }
                Value::Array(set.into_iter().map(Value::String).collect())
            }
            _ => value,
        };
        if existing.get(&key) != Some(&normalized) {
            updates.insert(key, normalized);
        }
    }

    if !updates.is_empty() {
        let suffix = match random_hex(8) {
            Ok(hex) => hex,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut cmd_payload = boundary_payload(owner_user_id, &tenant_id);
        cmd_payload.insert("credential_id".to_owned(), Value::String(key_id.to_owned()));
        cmd_payload.insert("updates".to_owned(), Value::Object(updates));
        let cmd_payload = match operator_key_payload(routes, principal, cmd_payload) {
            Ok(payload) => payload,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        match routes
            .command(
                "credential.update",
                cmd_payload,
                Some(format!("credential.update:{key_id}:{suffix}")),
            )
            .await
        {
            Ok(Value::Null) => return v4_not_found(method, "Key not found", path, request_id),
            Ok(_) => {}
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }

    match routes.query("credential.get", get_payload).await {
        Ok(row) => v4_json_response(method, StatusCode::OK, &json!({"key": row}), request_id),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

async fn handle_delete_key(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    key_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let tenant_id = tenant_id_str(principal);
    let suffix = match random_hex(8) {
        Ok(hex) => hex,
        Err(msg) => {
            let err = RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
            return v4_storage_problem(method, &err, path, request_id, false);
        }
    };
    let mut cmd_payload = boundary_payload(owner_user_id, &tenant_id);
    cmd_payload.insert("credential_id".to_owned(), Value::String(key_id.to_owned()));
    cmd_payload.insert("revoked_at".to_owned(), Value::from(now_seconds()));
    let result = match routes
        .command(
            "credential.revoke",
            cmd_payload,
            Some(format!(
                "credential.revoke:{owner_user_id}:{key_id}:{suffix}"
            )),
        )
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if !result
        .get("revoked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return v4_not_found(method, "Key not found", path, request_id);
    }
    if result
        .get("metadata")
        .and_then(|m| m.get("origin"))
        .and_then(Value::as_str)
        == Some("bootstrap_personal_key")
    {
        let token_file = routes.config_dir().join(".first_run_token");
        let _ = tokio::fs::remove_file(token_file).await;
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"revoked": key_id}),
        request_id,
    )
}

impl NativeRoutes {
    /// First-boot personal admin credential and its one-time recovery copy.
    ///
    /// The storage authority owns the create-if-empty decision, so two
    /// concurrent server boots cannot mint two first keys. A `None` answer
    /// means the owner boundary already has a live credential; the existing
    /// recovery file is left untouched.
    pub async fn bootstrap_personal_admin_key(&self) -> Result<Option<String>, String> {
        let token = format!("tofu_admin_{}", random_hex(16)?);
        let credential_id = format!("k_{}", random_hex(8)?);
        let prefix = token[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), json!(PERSONAL_USER_ID));
        payload.insert("tenant_id".to_owned(), json!(""));
        payload.insert("credential_id".to_owned(), json!(credential_id));
        payload.insert("name".to_owned(), json!("personal"));
        payload.insert("prefix".to_owned(), json!(prefix));
        payload.insert(
            "secret_hash".to_owned(),
            json!(sha256_hex(token.as_bytes())),
        );
        payload.insert("scopes".to_owned(), json!([ADMIN_SCOPE]));
        payload.insert("rate_limit_rpm".to_owned(), json!(0));
        payload.insert("rate_limit_tpd".to_owned(), json!(0));
        payload.insert("created_at".to_owned(), json!(now_seconds()));
        payload.insert(
            "metadata".to_owned(),
            json!({"origin": "bootstrap_personal_key"}),
        );
        let command_id = format!("credential.create_if_owner_empty:{credential_id}");
        match self
            .command(
                "credential.create_if_owner_empty",
                payload,
                Some(command_id),
            )
            .await
        {
            Ok(Value::Null) => Ok(None),
            Ok(_) => {
                write_first_run_token(&self.config_dir(), &token)?;
                Ok(Some(token))
            }
            Err(error) => Err(format!("{}: {}", error.code, error.message)),
        }
    }

    /// The still-valid one-time recovery token, for a loopback login page only.
    pub(crate) fn local_first_run_token(&self) -> Option<String> {
        let path = self.config_dir().join(".first_run_token");
        let text =
            read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
                .ok()?;
        let token = text.trim();
        if token.is_empty()
            || token.len() > MAX_FIRST_RUN_TOKEN_BYTES
            || token.chars().any(char::is_whitespace)
        {
            return None;
        }
        Some(token.to_owned())
    }
}

const MAX_FIRST_RUN_TOKEN_BYTES: usize = 512;

fn write_first_run_token(config_dir: &Path, token: &str) -> Result<(), String> {
    std::fs::create_dir_all(config_dir)
        .map_err(|error| format!("cannot create {}: {error}", config_dir.display()))?;
    let path = config_dir.join(".first_run_token");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    file.write_all(token.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("cannot secure {}: {error}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_id_matcher_excludes_whoami() {
        assert_eq!(match_key_id_path("/api/v4/keys/whoami"), None);
        assert_eq!(
            match_key_id_path("/api/v4/keys/k_0123456789abcdef"),
            Some("k_0123456789abcdef".to_owned())
        );
        assert_eq!(match_key_id_path("/api/v4/keys/k_1/extra"), None);
    }

    #[test]
    fn token_prefix_length_matches_python_formula() {
        let live = format!("tofu_live_{}", "0".repeat(32));
        let admin = format!("tofu_admin_{}", "a".repeat(32));
        assert_eq!(&live[..TOKEN_PREFIX_DISPLAY_LEN], "tofu_live_000000");
        assert_eq!(&admin[..TOKEN_PREFIX_DISPLAY_LEN], "tofu_admin_aaaaa");
    }

    #[test]
    fn first_run_token_is_private_and_round_trips() {
        let root =
            std::env::temp_dir().join(format!("tofu-first-run-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let token = "tofu_admin_0123456789abcdef0123456789abcdef";
        write_first_run_token(&root, token).unwrap();
        let path = root.join(".first_run_token");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{token}\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn reveal_vault_credential_sets_cache_control_no_store() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let routes =
            NativeRoutes::with_store(std::sync::Arc::new(EmptyStore)).with_data_dir(tmp.path());
        assert!(vault_set_entry_async(
            routes.config_dir(),
            "demo_secret".to_owned(),
            "top-secret-value".to_owned(),
            None,
        )
        .await
        .is_ok());
        let admin = crate::auth::local_admin_context();
        let resp = handle_reveal_vault_credential(
            &routes,
            &Method::POST,
            "/api/v4/credentials/demo_secret/reveal",
            "demo_secret",
            Some(&admin),
            "req-reveal",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    #[tokio::test]
    async fn sensitive_get_routes_set_no_store_and_omit_etag() {
        struct KeyStore;
        impl crate::routes::ApiStoragePort for KeyStore {
            fn query(
                &self,
                op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match op {
                    "credential.list" => Ok(json!([{"id": "k_1", "name": "demo"}])),
                    "credential.get" => Ok(json!({"id": "k_1", "name": "demo"})),
                    _ => Ok(Value::Null),
                }
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let assert_no_store = |resp: &Response<BoxBody>, label: &str| {
            assert_eq!(resp.status(), StatusCode::OK, "{label}");
            let cc = resp
                .headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok());
            assert!(
                cc.is_some_and(|v| v.contains("no-store")),
                "{label}: expected Cache-Control containing no-store, got {cc:?}"
            );
            assert!(
                resp.headers().get(http::header::ETAG).is_none(),
                "{label}: expected no ETag header, got {:?}",
                resp.headers().get(http::header::ETAG)
            );
        };

        let tmp = tempfile::tempdir().unwrap();
        let routes =
            NativeRoutes::with_store(std::sync::Arc::new(KeyStore)).with_data_dir(tmp.path());
        let admin = crate::auth::local_admin_context();
        let mut cond_headers = HeaderMap::new();
        cond_headers.insert(
            http::header::IF_NONE_MATCH,
            http::HeaderValue::from_static("*"),
        );

        let cases = [
            (
                "/api/v4/credentials",
                Some(&admin),
                "GET /api/v4/credentials",
            ),
            ("/api/v4/keys", Some(&admin), "GET /api/v4/keys"),
            ("/api/v4/keys/k_1", Some(&admin), "GET /api/v4/keys/{id}"),
            (
                "/api/v4/keys/whoami",
                Some(&admin),
                "GET /api/v4/keys/whoami (auth)",
            ),
            (
                "/api/v4/keys/whoami",
                None,
                "GET /api/v4/keys/whoami (anon)",
            ),
        ];
        for (path, principal, label) in cases {
            let resp = handle(
                &routes,
                &Method::GET,
                path,
                &HeaderMap::new(),
                b"",
                principal,
                "req-cache",
            )
            .await
            .unwrap();
            assert_no_store(&resp, label);

            let cond_resp = handle(
                &routes,
                &Method::GET,
                path,
                &cond_headers,
                b"",
                principal,
                "req-cache-cond",
            )
            .await
            .unwrap();
            assert_no_store(&cond_resp, &format!("{label} with If-None-Match"));
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_vault_list_and_first_run_token_reject_symlink_fifo_and_oversized() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _cid: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let routes =
            NativeRoutes::with_store(std::sync::Arc::new(EmptyStore)).with_data_dir(tmp.path());
        let admin = crate::auth::local_admin_context();
        let cfg = routes.config_dir();
        std::fs::create_dir_all(&cfg).unwrap();

        // Missing vault -> 200 OK; missing first-run token -> None.
        let resp = handle_list_vault_credentials(&routes, &Method::GET, Some(&admin), "r1")
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(routes.local_first_run_token(), None);

        // Normal vault -> 200 OK; 512-byte token + trailing newline trims cleanly.
        let vault_path = cfg.join("credentials_vault.json");
        let valid_vault = r#"{"version":1,"entries":{"alpha":{"hint":"a***z","note":""}}}"#;
        std::fs::write(&vault_path, valid_vault).unwrap();
        let resp = handle_list_vault_credentials(&routes, &Method::GET, Some(&admin), "r2")
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let token_path = cfg.join(".first_run_token");
        let exact_token = "t".repeat(MAX_FIRST_RUN_TOKEN_BYTES);
        std::fs::write(&token_path, format!("{exact_token}\n")).unwrap();
        assert_eq!(routes.local_first_run_token(), Some(exact_token));
        std::fs::write(&token_path, "t".repeat(MAX_FIRST_RUN_TOKEN_BYTES + 1)).unwrap();
        assert_eq!(routes.local_first_run_token(), None);

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) vault and padded token are rejected.
        let mut oversized_vault = valid_vault.as_bytes().to_vec();
        oversized_vault.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&vault_path, &oversized_vault).unwrap();
        let resp = handle_list_vault_credentials(&routes, &Method::GET, Some(&admin), "r3")
            .await
            .unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::OK,
            "oversized vault must fail closed"
        );
        std::fs::remove_file(&vault_path).unwrap();

        let padded_tok = format!(
            "tofu_admin_ok{}",
            " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - "tofu_admin_ok".len())
        );
        std::fs::write(&token_path, padded_tok).unwrap();
        assert_eq!(
            routes.local_first_run_token(),
            None,
            "oversized padded first-run token must be rejected"
        );
        std::fs::remove_file(&token_path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside_vault = tmp.path().join("outside-vault.json");
            std::fs::write(&outside_vault, valid_vault).unwrap();
            std::os::unix::fs::symlink(&outside_vault, &vault_path).unwrap();
            let resp = handle_list_vault_credentials(&routes, &Method::GET, Some(&admin), "r4")
                .await
                .unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::OK,
                "symlink vault must fail closed"
            );
            std::fs::remove_file(&vault_path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&vault_path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = std::sync::Arc::clone(&routes);
            let admin_bg = admin.clone();
            let task = tokio::spawn(async move {
                handle_list_vault_credentials(&routes_bg, &Method::GET, Some(&admin_bg), "r5")
                    .await
                    .unwrap()
                    .status()
                    != StatusCode::OK
            });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(rejected)) => assert!(rejected, "FIFO vault must fail closed"),
                Ok(Err(e)) => panic!("vault FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &vault_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("handle_list_vault_credentials blocked on FIFO");
                }
            }

            let outside_tok = tmp.path().join("outside-token");
            std::fs::write(&outside_tok, "tofu_admin_secret\n").unwrap();
            std::os::unix::fs::symlink(&outside_tok, &token_path).unwrap();
            assert_eq!(
                routes.local_first_run_token(),
                None,
                "symlink first-run token must be rejected"
            );
            std::fs::remove_file(&token_path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&token_path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = std::sync::Arc::clone(&routes);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(routes_bg.local_first_run_token().is_none());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_none) => assert!(is_none, "FIFO first-run token must be rejected"),
                Err(_) => {
                    let _ = open(
                        &token_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("local_first_run_token blocked on FIFO");
                }
            }
        }
    }
}
