//! Native Rust handlers for OAuth status, device-login, Antigravity, reset-offer,
//! and subscription account commands (mirrors `packages/tofu-front-rs/host/src/routes` +
//! `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/oauth/status`
//! - `GET` / `HEAD` `/api/v4/oauth/device-login`
//! - `POST` `/api/v4/oauth/device-login`
//! - `POST` `/api/v4/oauth/reset-offer/consume`
//! - `POST` `/api/v4/oauth/antigravity`
//! - `POST` `/api/v4/oauth/antigravity/verify`
//! - `POST` `/api/v4/oauth/antigravity/logout`
//! - `POST` `/api/v4/oauth/antigravity/login`
//! - `POST` `/api/v4/oauth/antigravity/install`
//! - `POST` `/api/v4/oauth/accounts/commands`

use super::oauth_reachability::{self, OAuthEndpoint};
use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::oauth_local_tokens::{
    has_any_local_token, read_local_tokens, token_expiry, token_subject,
};
use crate::routes::providers_ext::{
    commit_candidate_document, delete_secret_refs, load_authority_document,
};
use crate::routes::{
    is_strict_int, json_bytes_response, now_seconds, parse_json_body, query_param, random_hex,
    require_owner_id, tenant_id_str, v4_bad_request, v4_conflict, v4_forbidden, v4_json_response,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

mod account_key_storage;
mod account_metadata;
mod credit_registration;
mod credit_rotation;
mod kimi_plan_key;

const OAUTH_PROVIDERS: [&str; 3] = ["claude", "codex", "kimi"];
const SUBSCRIPTION_PROVIDERS: [&str; 5] = ["claude", "codex", "kimi", "kimi_code", "antigravity"];
const ANTIGRAVITY_PROMPT_MAX_CHARS: usize = 16_384;
pub(super) const OAUTH_TOKEN_SECRET_PREFIX: &str = "oauth_token:";
const RESET_OFFER_NAMESPACE: &str = "oauth.reset_offer.v1";

pub(super) fn oauth_token_secret_reference(provider: &str) -> String {
    format!("{OAUTH_TOKEN_SECRET_PREFIX}{provider}")
}

fn oauth_token_secret_provider(row: &Map<String, Value>) -> Option<&str> {
    row.get("secret_reference")
        .and_then(Value::as_str)
        .and_then(|reference| reference.strip_prefix(OAUTH_TOKEN_SECRET_PREFIX))
        .filter(|provider| OAUTH_PROVIDERS.contains(provider))
        .or_else(|| {
            row.get("provider")
                .and_then(Value::as_str)
                .filter(|provider| OAUTH_PROVIDERS.contains(provider))
        })
}

mod tier;

enum OAuthExtRoute {
    Status,
    Test,
    DeviceLoginGet,
    DeviceLoginPost,
    ResetOfferConsume,
    AntigravityPrompt,
    AntigravityVerify,
    AntigravityLogout,
    AntigravityLogin,
    AntigravityInstall,
    OpencodeInstall,
    AccountsCommands,
}

fn match_route(method: &Method, path: &str) -> Option<OAuthExtRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/oauth/status") => Some(OAuthExtRoute::Status),
        (&Method::GET | &Method::HEAD, "/api/v4/oauth/test") => Some(OAuthExtRoute::Test),
        (&Method::GET | &Method::HEAD, "/api/v4/oauth/device-login") => {
            Some(OAuthExtRoute::DeviceLoginGet)
        }
        (&Method::POST, "/api/v4/oauth/device-login") => Some(OAuthExtRoute::DeviceLoginPost),
        (&Method::POST, "/api/v4/oauth/reset-offer/consume") => {
            Some(OAuthExtRoute::ResetOfferConsume)
        }
        (&Method::POST, "/api/v4/oauth/antigravity") => Some(OAuthExtRoute::AntigravityPrompt),
        (&Method::POST, "/api/v4/oauth/antigravity/verify") => {
            Some(OAuthExtRoute::AntigravityVerify)
        }
        (&Method::POST, "/api/v4/oauth/antigravity/logout") => {
            Some(OAuthExtRoute::AntigravityLogout)
        }
        (&Method::POST, "/api/v4/oauth/antigravity/login") => Some(OAuthExtRoute::AntigravityLogin),
        (&Method::POST, "/api/v4/oauth/antigravity/install") => {
            Some(OAuthExtRoute::AntigravityInstall)
        }
        (&Method::POST, "/api/v4/oauth/opencode/install") => Some(OAuthExtRoute::OpencodeInstall),
        (&Method::POST, "/api/v4/oauth/accounts/commands") => Some(OAuthExtRoute::AccountsCommands),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD) && match_route(method, path).is_some()
}

pub(super) fn is_human_ui_provenance(
    principal: &AuthContext,
    headers: &HeaderMap,
    query: Option<&str>,
    owner: i64,
) -> bool {
    !headers.contains_key(http::header::AUTHORIZATION)
        && super::config_surface::build_human_ui_provenance(headers, query, None, principal, owner)
            .is_ok()
}

#[cfg(unix)]
fn antigravity_host_subject() -> Option<String> {
    let system = rustix::system::uname();
    let node = system.nodename().to_string_lossy();
    let node = if node.is_empty() {
        "host"
    } else {
        node.as_ref()
    };
    Some(format!(
        "antigravity-cli:{node}:{}",
        rustix::process::getuid().as_raw()
    ))
}

#[cfg(not(unix))]
fn antigravity_host_subject() -> Option<String> {
    None
}

async fn update_antigravity_binding(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    operation: super::oauth::AntigravityCliOperation,
) -> Result<Value, super::RouteStorageError> {
    use super::model_routing::{
        empty_model_routing_document, model_routing_boundary, validate_stored_document,
    };
    use tofu_oauth::accounts::{accounts_bind_local_cli, accounts_clear_local_cli, ACCOUNT_FIELD};

    let Some(subject) = antigravity_host_subject()
        .filter(|_| super::oauth::supports_antigravity(routes, principal))
    else {
        return Ok(json!({"state":"unsupported"}));
    };
    let mut boundary = model_routing_boundary(owner, "");
    let stored = routes.query("model_routing.get", boundary.clone()).await?;
    use super::oauth::AntigravityCliOperation;

    let clear_missing_cli = matches!(operation, AntigravityCliOperation::Probe);
    let probe_like = matches!(
        operation,
        AntigravityCliOperation::Probe | AntigravityCliOperation::Logout
    );
    let mut result = super::oauth::run_antigravity_cli(routes, operation).await;
    if probe_like {
        // This mutation just paid for a fresh probe; the settings-status
        // cache must not keep serving the pre-mutation answer.
        routes
            .ext_cli_probes
            .store_antigravity(result.clone())
            .await;
    }
    let ready = match result["state"].as_str() {
        Some("ready") => true,
        Some("login_required") => false,
        Some("missing_cli") if clear_missing_cli => false,
        _ => return Ok(result),
    };

    let storage_error = || {
        super::RouteStorageError::new(
            "database_integrity",
            "Invalid Antigravity model routing authority",
            false,
            None,
            None,
        )
    };
    let (revision, mut document) = if stored.is_null() {
        (0, empty_model_routing_document(0))
    } else {
        let (revision, document) = validate_stored_document(&stored).ok_or_else(storage_error)?;
        (revision, Value::Object(document.clone()))
    };
    let accounts = match document.get(ACCOUNT_FIELD) {
        Some(accounts) => accounts.as_array().ok_or_else(storage_error)?.as_slice(),
        None => &[],
    };
    let verified_at = super::now_seconds() as u64;
    let updated = if ready {
        accounts_bind_local_cli(accounts, "antigravity", &subject, verified_at as f64)
            .map_err(|_| storage_error())?
    } else {
        accounts_clear_local_cli(accounts, "antigravity")
    };
    if ready || updated["changed"] == true {
        let next_revision = revision.checked_add(1).ok_or_else(storage_error)?;
        document["revision"] = json!(next_revision);
        document[ACCOUNT_FIELD] = updated["rows"].clone();
        boundary.insert("expected_revision".into(), json!(revision));
        boundary.insert("updated_at".into(), json!(verified_at));
        boundary.insert("document".into(), document);
        let command_id = super::random_hex(16).map_err(|_| storage_error())?;
        routes
            .command(
                "model_routing.commit",
                boundary,
                Some(format!("oauth.antigravity.binding:{command_id}")),
            )
            .await?;
        routes.notify_model_routing_changed(owner);
    }

    if ready {
        if let Some(models) = result.get("models").and_then(Value::as_array) {
            if !models.is_empty() {
                super::oauth::sync_local_cli_catalog_into_authority(
                    routes,
                    owner,
                    "acp",
                    "antigravity",
                    "Antigravity (CLI)",
                    "antigravity",
                    models,
                )
                .await;
            }
        }
        result["account"] = json!({"account_id":updated["account_id"],"verified_at":verified_at});
        result["quota"] =
            json!({"source":"provider_api","status":"unavailable","reason":"cli_usage_only"});
    } else {
        let _ =
            tokio::fs::remove_file(super::oauth::antigravity_cache_path(&routes.data_dir())).await;
    }
    Ok(result)
}

fn is_hex_32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_account_id(s: &str) -> bool {
    s.strip_prefix("oa_").is_some_and(is_hex_32)
}

async fn list_stored_oauth_tokens(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
) -> Result<Vec<Map<String, Value>>, super::RouteStorageError> {
    let tenant_id = tenant_id_str(Some(ctx));
    let payload = super::model_routing::model_routing_boundary(owner, &tenant_id);
    let value = routes.query("model_routing.secret.list", payload).await?;
    let items = match value {
        Value::Array(arr) => arr,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("secrets"))
            .or_else(|| obj.get("tokens"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    Ok(items
        .into_iter()
        .filter_map(|v| v.as_object().cloned())
        .filter(|row| oauth_token_secret_provider(row).is_some())
        .collect())
}

async fn has_any_oauth_token(routes: &NativeRoutes, owner: i64, ctx: &AuthContext) -> Option<bool> {
    if super::oauth::can_use_host_oauth_files(routes, ctx) && has_any_local_token(routes) {
        return Some(true);
    }
    match list_stored_oauth_tokens(routes, owner, ctx).await {
        Ok(rows) => Some(!rows.is_empty()),
        Err(_) if super::oauth::can_use_host_oauth_files(routes, ctx) => {
            // Fallback to checking legacy token file in data_dir/oauth_tokens.json.
            let p = routes.data_dir().join("oauth_tokens.json");
            let has_token = crate::spawn_blocking(move || {
                read_regular_nofollow_to_string_bounded(&p, crate::MAX_NATIVE_JSON_BODY_BYTES)
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v.as_object().map(|m| !m.is_empty()))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            Some(has_token)
        }
        Err(_) => Some(false),
    }
}

pub(super) fn unauthenticated_provider_status(provider: &str) -> Value {
    let provider_id = match provider {
        "claude" => "oauth_claude",
        "codex" => "oauth_codex",
        "kimi" => "oauth_kimi",
        _ => provider,
    };
    let mut obj = Map::new();
    obj.insert("provider".to_owned(), Value::String(provider.to_owned()));
    obj.insert(
        "provider_id".to_owned(),
        Value::String(provider_id.to_owned()),
    );
    obj.insert("authenticated".to_owned(), Value::Bool(false));
    obj.insert("logged_in".to_owned(), Value::Bool(false));
    obj.insert("provider_ready".to_owned(), Value::Bool(false));
    obj.insert("status".to_owned(), Value::String("idle".to_owned()));
    obj.insert("access_token_expired".to_owned(), Value::Bool(false));
    obj.insert("refresh_invalidated".to_owned(), Value::Bool(false));
    obj.insert("auth_issue".to_owned(), Value::Null);
    obj.insert("auth_url".to_owned(), Value::Null);
    obj.insert("credential_source".to_owned(), Value::Null);
    obj.insert("email".to_owned(), Value::Null);
    obj.insert("error".to_owned(), Value::Null);
    obj.insert("exchange".to_owned(), Value::Null);
    obj.insert("expire".to_owned(), Value::Null);
    obj.insert("expires_at".to_owned(), Value::Null);
    obj.insert("account".to_owned(), Value::Null);
    obj.insert("device".to_owned(), Value::Null);
    obj.insert(
        "redirect_mode".to_owned(),
        Value::String("relay".to_owned()),
    );
    obj.insert(
        "shared_login_reuse_supported".to_owned(),
        Value::Bool(false),
    );
    obj.insert("model_count".to_owned(), json!(0));
    obj.insert("model_ids".to_owned(), json!([]));
    obj.insert("catalog_error".to_owned(), Value::Null);
    obj.insert("catalog_etag".to_owned(), Value::Null);
    obj.insert("catalog_model_count".to_owned(), json!(0));
    obj.insert("catalog_visible_model_count".to_owned(), json!(0));
    obj.insert("catalog_source".to_owned(), Value::Null);
    obj.insert("catalog_stale".to_owned(), Value::Bool(false));
    obj.insert("catalog_updated_at".to_owned(), Value::Null);
    if provider == "codex" {
        obj.insert("reset_offer".to_owned(), Value::Null);
    }
    if matches!(provider, "claude" | "codex") {
        obj.insert(
            "egress".to_owned(),
            json!({
                "mode": "direct",
                "state": "direct",
                "reachable": null,
                "blocked": false,
                "reason": "",
            }),
        );
    }
    Value::Object(obj)
}

pub(super) async fn owned_host_codex_status(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
) -> Option<Value> {
    if !super::oauth::can_use_host_oauth_files(routes, ctx) {
        return None;
    }
    let config = routes.config_dir();
    crate::spawn_blocking(move || super::oauth_flow::read_host_codex_status_sync(&config, owner))
        .await
        .ok()
        .flatten()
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
    let route = match_route(method, path)?;
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let auth_ctx = principal?;

    match route {
        OAuthExtRoute::Test => {
            if !auth_ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Insufficient scope: 'admin' required",
                    path,
                    request_id,
                ));
            }
            let network = routes.oauth_reachability.as_deref();
            let owner = u64::try_from(owner).expect("repository owner is positive");
            let (ct, ca, xt, xa) = tokio::join!(
                oauth_reachability::probe(network, owner, OAuthEndpoint::ClaudeToken),
                oauth_reachability::probe(network, owner, OAuthEndpoint::ClaudeAuth),
                oauth_reachability::probe(network, owner, OAuthEndpoint::CodexToken),
                oauth_reachability::probe(network, owner, OAuthEndpoint::CodexAuth),
            );
            let mut results = Map::new();
            results.insert("claude_token".to_owned(), ct);
            results.insert("claude_auth".to_owned(), ca);
            results.insert("codex_token".to_owned(), xt);
            results.insert("codex_auth".to_owned(), xa);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "results": Value::Object(results) }),
                request_id,
            ))
        }
        OAuthExtRoute::Status => {
            let provider = query_param(query, "provider").unwrap_or_default();
            if !provider.is_empty() && !OAUTH_PROVIDERS.contains(&provider.as_str()) {
                return Some(v4_bad_request(method, "Invalid provider", path, request_id));
            }
            let force_refresh = query_param(query, "refresh").as_deref() == Some("1");
            let stored_rows: Vec<Map<String, Value>> =
                list_stored_oauth_tokens(routes, owner, auth_ctx)
                    .await
                    .unwrap_or_default();
            let routing_doc: Option<Map<String, Value>> = {
                let boundary =
                    super::model_routing::model_routing_boundary(owner, &tenant_id_str(principal));
                routes
                    .query("model_routing.get", boundary)
                    .await
                    .ok()
                    .and_then(|row| row.get("document").and_then(Value::as_object).cloned())
            };
            let allow_host_files = super::oauth::can_use_host_oauth_files(routes, auth_ctx);
            let codex_reuse_supported =
                super::oauth_flow::shared_codex_reuse_supported(routes, auth_ctx);
            let want_codex = provider.is_empty() || provider == "codex";
            let local_codex = if want_codex && allow_host_files {
                owned_host_codex_status(routes, owner, auth_ctx).await
            } else {
                None
            };
            let codex_device_flow = if want_codex
                && allow_host_files
                && is_human_ui_provenance(auth_ctx, headers, query, owner)
            {
                routes.oauth_device.projection()
            } else {
                None
            };
            let codex_catalog = if want_codex {
                let cfg = routes.config_dir();
                crate::spawn_blocking(move || {
                    super::oauth_flow::read_codex_catalog_status_sync(&cfg, allow_host_files)
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            let local_tokens = if provider != "codex" && allow_host_files {
                read_local_tokens(routes)
            } else {
                Map::new()
            };
            if force_refresh && routes.plan_quota_network.is_some() {
                let targets: Vec<&str> = if provider.is_empty() {
                    vec!["codex", "claude"]
                } else if matches!(provider.as_str(), "codex" | "claude") {
                    vec![provider.as_str()]
                } else {
                    Vec::new()
                };
                for target in targets {
                    let _ = super::oauth_live_quota::refresh_live_oauth_quota(
                        routes,
                        owner,
                        auth_ctx,
                        target,
                        routing_doc.as_ref(),
                    )
                    .await;
                }
            }
            let consumed_reset_at: Option<f64> = if provider.is_empty() || provider == "codex" {
                let mut get_payload = Map::new();
                get_payload.insert(
                    "namespace".to_owned(),
                    Value::String(RESET_OFFER_NAMESPACE.to_owned()),
                );
                get_payload.insert("key".to_owned(), Value::String(format!("{owner}:codex")));
                get_payload.insert("user_id".to_owned(), Value::from(owner));
                routes
                    .query("record.get", get_payload)
                    .await
                    .ok()
                    .and_then(|row| row.get("value").cloned())
                    .and_then(|val| {
                        (val.get("consumed").and_then(Value::as_bool) == Some(true))
                            .then(|| val.get("consumed_at").and_then(Value::as_f64))
                            .flatten()
                    })
            } else {
                None
            };
            let now = now_seconds();
            let enrich = |p: &str, mut st: Value| -> Value {
                if let Some(obj) = st.as_object_mut() {
                    if p == "codex" {
                        obj.insert(
                            "shared_login_reuse_supported".to_owned(),
                            Value::Bool(codex_reuse_supported),
                        );
                        if let Some(catalog) = codex_catalog.as_ref() {
                            obj.insert(
                                "catalog_model_count".to_owned(),
                                json!(catalog.model_count),
                            );
                            obj.insert(
                                "catalog_visible_model_count".to_owned(),
                                json!(catalog.visible_model_count),
                            );
                            obj.insert(
                                "catalog_source".to_owned(),
                                Value::String(catalog.source.to_owned()),
                            );
                            obj.insert("catalog_updated_at".to_owned(), catalog.updated_at.clone());
                            obj.insert("catalog_etag".to_owned(), catalog.etag.clone());
                        }
                        if let Some(flow) = codex_device_flow.as_ref() {
                            for key in ["status", "device", "error"] {
                                obj.insert(key.to_owned(), flow[key].clone());
                            }
                        }
                    }
                    if let Some(doc) = routing_doc.as_ref() {
                        let (ready, model_ids) =
                            super::oauth_flow::routing_provider_readiness(doc, p);
                        obj.insert("provider_ready".to_owned(), Value::Bool(ready));
                        obj.insert("model_count".to_owned(), json!(model_ids.len()));
                        obj.insert("model_ids".to_owned(), json!(model_ids));
                    }
                    if obj.get("authenticated") != Some(&Value::Bool(true))
                        && obj.get("device").is_none_or(Value::is_null)
                    {
                        if let Some(flow) = routes.oauth_flows.status_projection(owner, p) {
                            for key in ["status", "auth_url", "redirect_mode", "exchange", "error"]
                            {
                                obj.insert(key.to_owned(), flow[key].clone());
                            }
                        }
                    }
                    if obj.get("authenticated") == Some(&Value::Bool(true))
                        && matches!(p, "codex" | "claude")
                    {
                        let acct_key = obj.get("account_id").and_then(Value::as_str).unwrap_or("");
                        if let Some(entry) = routes.oauth_live_quota.get(owner, p, acct_key) {
                            obj.insert(
                                "quota".to_owned(),
                                super::oauth_live_quota::project_cached_status_quota(&entry, now),
                            );
                            if p == "codex" {
                                if let Some(mut offer) = entry.reset_offer.clone() {
                                    if let Some(consumed_ts) = consumed_reset_at {
                                        if consumed_ts >= entry.captured_at {
                                            if let Some(offer_obj) = offer.as_object_mut() {
                                                offer_obj.insert(
                                                    "state".to_owned(),
                                                    Value::String("consumed".to_owned()),
                                                );
                                            }
                                        }
                                    }
                                    obj.insert("reset_offer".to_owned(), offer);
                                }
                            }
                        }
                    }
                }
                st
            };
            let status_for = |p: &str| -> Value {
                if p == "codex" {
                    if let Some(st) = local_codex.clone() {
                        return enrich(p, st);
                    }
                }
                if let Some(row) = stored_rows
                    .iter()
                    .find(|r| oauth_token_secret_provider(r) == Some(p))
                {
                    let mut st = unauthenticated_provider_status(p);
                    if let Some(obj) = st.as_object_mut() {
                        obj.insert("authenticated".to_owned(), Value::Bool(true));
                        obj.insert("logged_in".to_owned(), Value::Bool(true));
                        if let Some(em) = row.get("email").and_then(Value::as_str) {
                            obj.insert("email".to_owned(), Value::String(em.to_owned()));
                        }
                        if let Some(exp) = row.get("expires_at") {
                            obj.insert("expires_at".to_owned(), exp.clone());
                        }
                    }
                    return enrich(p, st);
                }
                // A local CLI login is a real login even when no managed
                // `subscription_accounts` row exists: the token file is the
                // authority tofu-oauth's directory reads.
                if let Some(token) = local_tokens.get(p).and_then(Value::as_object) {
                    let mut st = unauthenticated_provider_status(p);
                    if let Some(obj) = st.as_object_mut() {
                        obj.insert("authenticated".to_owned(), Value::Bool(true));
                        obj.insert("logged_in".to_owned(), Value::Bool(true));
                        let subject = token_subject(token);
                        if !subject.is_empty() {
                            obj.insert("email".to_owned(), Value::String(subject));
                        }
                        let expiry = token_expiry(token);
                        if expiry > 0.0 {
                            obj.insert("expires_at".to_owned(), json!(expiry));
                            obj.insert(
                                "access_token_expired".to_owned(),
                                Value::Bool(expiry <= now_seconds()),
                            );
                        }
                    }
                    return enrich(p, st);
                }
                enrich(p, unauthenticated_provider_status(p))
            };
            let data = if !provider.is_empty() {
                status_for(&provider)
            } else {
                let mut all = Map::new();
                for p in OAUTH_PROVIDERS {
                    all.insert(p.to_owned(), status_for(p));
                }
                Value::Object(all)
            };
            // On cold cache, warm live OAuth quota in the background without blocking status.
            if !force_refresh && routes.plan_quota_network.is_some() {
                for p in ["codex", "claude"] {
                    let entry = if provider.is_empty() {
                        data.get(p)
                    } else if provider == p {
                        Some(&data)
                    } else {
                        None
                    };
                    if let Some(st) = entry {
                        if st.get("authenticated") == Some(&Value::Bool(true))
                            && st.get("quota").is_none_or(Value::is_null)
                        {
                            super::oauth_live_quota::spawn_background_refresh_if_needed(
                                routes,
                                owner,
                                auth_ctx,
                                p,
                                routing_doc.as_ref(),
                            )
                            .await;
                        }
                    }
                }
            }
            Some(v4_json_response(method, StatusCode::OK, &data, request_id))
        }
        OAuthExtRoute::DeviceLoginGet => {
            let mut provider_vals = Vec::new();
            if let Some(q) = query.filter(|s| !s.is_empty()) {
                for pair in q.split('&') {
                    let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                    if k != "provider" {
                        return Some(v4_bad_request(
                            method,
                            "Unexpected or duplicate OAuth query parameter",
                            path,
                            request_id,
                        ));
                    }
                    provider_vals.push(v);
                }
            }
            if provider_vals.len() > 1 {
                return Some(v4_bad_request(
                    method,
                    "Unexpected or duplicate OAuth query parameter",
                    path,
                    request_id,
                ));
            }
            let provider = provider_vals.first().copied().unwrap_or("");
            if !matches!(provider, "codex" | "kimi") {
                return Some(v4_bad_request(
                    method,
                    "Device login is only available for provider=codex or kimi",
                    path,
                    request_id,
                ));
            }
            let flow = (provider == "codex"
                && super::oauth::can_use_host_oauth_files(routes, auth_ctx)
                && is_human_ui_provenance(auth_ctx, headers, query, owner))
            .then(|| routes.oauth_device.projection())
            .flatten();
            if let Some(flow) = flow {
                return Some(super::v4_json_response_with_headers(
                    method,
                    StatusCode::OK,
                    &flow,
                    request_id,
                    Some("no-store"),
                    &[],
                ));
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "provider": provider,
                    "status": "idle",
                    "active": false,
                }),
                request_id,
            ))
        }
        OAuthExtRoute::DeviceLoginPost => {
            if query.is_some_and(|q| !q.is_empty()) {
                return Some(v4_bad_request(
                    method,
                    "Send OAuth POST parameters in the JSON body",
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, true, true, Some(&["provider"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let provider = parsed
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !matches!(provider, "codex" | "kimi") {
                return Some(v4_bad_request(
                    method,
                    "Device login is only available for provider=codex or kimi",
                    path,
                    request_id,
                ));
            }
            if provider == "kimi" {
                return Some(super::v4_problem_with_code(
                    method,
                    StatusCode::NOT_IMPLEMENTED,
                    "device_login_unavailable",
                    "Add a Kimi Code API key under Kimi Code in Settings → Subscriptions.",
                    path,
                    request_id,
                ));
            }
            if !super::oauth::can_use_host_oauth_files(routes, auth_ctx)
                || !is_human_ui_provenance(auth_ctx, headers, query, owner)
            {
                return Some(v4_forbidden(
                    method,
                    "Start Codex device login from your own Settings page.",
                    path,
                    request_id,
                ));
            }
            Some(match super::oauth_device::start(routes, owner).await {
                Ok(started) => super::v4_json_response_with_headers(
                    method, StatusCode::OK, &started, request_id, Some("no-store"), &[],
                ),
                Err(error) => json_bytes_response(method, error.status, serde_json::to_vec(&json!({
                    "error":error.message,"reason":error.reason,
                    "status_code":if error.status == StatusCode::SERVICE_UNAVAILABLE { 0 } else { error.status.as_u16() },
                })).unwrap_or_default(), Some("no-store"), &[]),
            })
        }
        OAuthExtRoute::ResetOfferConsume => {
            if let Err(msg) = parse_json_body(body, headers, false, false, None) {
                return Some(v4_bad_request(method, &msg, path, request_id));
            }
            if has_any_oauth_token(routes, owner, auth_ctx).await == Some(false) {
                let bytes = serde_json::to_vec(&json!({
                    "ok": false,
                    "error": "not_authenticated",
                }))
                .unwrap_or_else(|_| b"{}".to_vec());
                return Some(json_bytes_response(
                    method,
                    StatusCode::UNAUTHORIZED,
                    bytes,
                    Some("no-store"),
                    &[],
                ));
            }
            let record_key = format!("{owner}:codex");
            let mut get_payload = Map::new();
            get_payload.insert(
                "namespace".to_owned(),
                Value::String(RESET_OFFER_NAMESPACE.to_owned()),
            );
            get_payload.insert("key".to_owned(), Value::String(record_key.clone()));
            get_payload.insert("user_id".to_owned(), Value::from(owner));
            let expected_version = match routes.query("record.get", get_payload).await {
                Ok(row) => row.get("version").and_then(Value::as_u64).unwrap_or(0),
                Err(err) => {
                    return Some(v4_storage_problem(method, &err, path, request_id, false));
                }
            };
            let consumed_at = now_seconds();
            let suffix = random_hex(12).unwrap_or_else(|_| "0".to_owned());
            let mut put_payload = Map::new();
            put_payload.insert(
                "namespace".to_owned(),
                Value::String(RESET_OFFER_NAMESPACE.to_owned()),
            );
            put_payload.insert("key".to_owned(), Value::String(record_key));
            put_payload.insert("user_id".to_owned(), Value::from(owner));
            put_payload.insert("expected_version".to_owned(), Value::from(expected_version));
            put_payload.insert(
                "value".to_owned(),
                json!({
                    "consumed": true,
                    "consumed_at": consumed_at,
                }),
            );
            if let Err(err) = routes
                .command(
                    "record.put",
                    put_payload,
                    Some(format!("oauth.reset_offer.consume:{owner}:{suffix}")),
                )
                .await
            {
                return Some(v4_storage_problem(method, &err, path, request_id, false));
            }
            routes.oauth_live_quota.invalidate(owner, "codex");
            routes.notify_codex_reset_offer_updated(
                owner,
                &json!({
                    "state": "consumed",
                    "consumed": true,
                    "consumed_at": consumed_at,
                }),
            );
            let bytes = serde_json::to_vec(&json!({
                "ok": true,
                "consumed": true,
                "consumed_at": consumed_at,
            }))
            .unwrap_or_else(|_| b"{}".to_vec());
            Some(json_bytes_response(
                method,
                StatusCode::OK,
                bytes,
                Some("no-store"),
                &[],
            ))
        }
        OAuthExtRoute::AntigravityPrompt => {
            if !auth_ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: admin",
                    path,
                    request_id,
                ));
            }
            if !is_human_ui_provenance(auth_ctx, headers, query, owner) {
                return Some(v4_forbidden(
                    method,
                    "Send Antigravity prompts from the signed-in Tofu browser.",
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, true, false, Some(&["prompt"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let prompt = parsed.get("prompt").and_then(Value::as_str).unwrap_or("");
            if prompt.trim().is_empty() || prompt.chars().count() > ANTIGRAVITY_PROMPT_MAX_CHARS {
                return Some(v4_bad_request(
                    method,
                    "prompt is required",
                    path,
                    request_id,
                ));
            }
            let result = if super::oauth::supports_antigravity(routes, auth_ctx) {
                super::oauth::run_antigravity_cli(
                    routes,
                    super::oauth::AntigravityCliOperation::Prompt(prompt.to_owned()),
                )
                .await
            } else {
                json!({"state":"unsupported"})
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &result,
                request_id,
            ))
        }
        OAuthExtRoute::AntigravityVerify
        | OAuthExtRoute::AntigravityLogout
        | OAuthExtRoute::AntigravityLogin
        | OAuthExtRoute::AntigravityInstall
        | OAuthExtRoute::OpencodeInstall => {
            if !auth_ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: admin",
                    path,
                    request_id,
                ));
            }
            let deny_msg = match route {
                OAuthExtRoute::AntigravityVerify => {
                    "Verify Antigravity from the signed-in Tofu browser."
                }
                OAuthExtRoute::AntigravityLogout => {
                    "Sign out of Antigravity from the signed-in Tofu browser."
                }
                OAuthExtRoute::AntigravityLogin => {
                    "Start Antigravity sign-in from the signed-in Tofu browser."
                }
                OAuthExtRoute::AntigravityInstall => {
                    "Install the Antigravity CLI from the signed-in Tofu browser."
                }
                OAuthExtRoute::OpencodeInstall => {
                    "Install the OpenCode CLI from the signed-in Tofu browser."
                }
                _ => "Run this CLI operation from the signed-in Tofu browser.",
            };
            if !is_human_ui_provenance(auth_ctx, headers, query, owner) {
                return Some(v4_forbidden(method, deny_msg, path, request_id));
            }
            if !matches!(route, OAuthExtRoute::AntigravityLogin) && !body.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "This operation takes no request body.",
                    path,
                    request_id,
                ));
            }
            let operation = match route {
                OAuthExtRoute::AntigravityVerify => super::oauth::AntigravityCliOperation::Probe,
                OAuthExtRoute::AntigravityLogout => super::oauth::AntigravityCliOperation::Logout,
                OAuthExtRoute::AntigravityLogin => {
                    let result = if super::oauth::supports_antigravity(routes, auth_ctx) {
                        super::oauth::run_antigravity_cli(
                            routes,
                            super::oauth::AntigravityCliOperation::Login,
                        )
                        .await
                    } else {
                        json!({"state":"unsupported"})
                    };
                    routes.ext_cli_probes.invalidate_antigravity().await;
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &result,
                        request_id,
                    ));
                }
                OAuthExtRoute::AntigravityInstall => {
                    let result = if !super::oauth::supports_antigravity(routes, auth_ctx) {
                        json!({"provider":"antigravity","status":"unsupported"})
                    } else if let Some(install) = routes.antigravity_installer.as_ref() {
                        install(u64::try_from(owner).expect("personal owner is positive")).await
                    } else {
                        json!({"provider":"antigravity","status":"failed","reason":"install_failed"})
                    };
                    routes.ext_cli_probes.invalidate_antigravity().await;
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &result,
                        request_id,
                    ));
                }
                OAuthExtRoute::OpencodeInstall => {
                    let result = if !super::oauth::supports_antigravity(routes, auth_ctx) {
                        json!({"provider":"opencode","status":"unsupported"})
                    } else if let Some(install) = routes.opencode_installer.as_ref() {
                        install(u64::try_from(owner).expect("personal owner is positive")).await
                    } else {
                        json!({"provider":"opencode","status":"failed","reason":"install_failed"})
                    };
                    routes.ext_cli_probes.invalidate_opencode().await;
                    return Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &result,
                        request_id,
                    ));
                }
                _ => return None,
            };
            Some(
                match update_antigravity_binding(routes, auth_ctx, owner, operation).await {
                    Ok(result) => v4_json_response(method, StatusCode::OK, &result, request_id),
                    Err(error) => v4_storage_problem(method, &error, path, request_id, false),
                },
            )
        }
        OAuthExtRoute::AccountsCommands => {
            if !auth_ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope: admin",
                    path,
                    request_id,
                ));
            }
            if query.is_some_and(|q| !q.is_empty()) {
                return Some(v4_bad_request(
                    method,
                    "Invalid subscription account command",
                    path,
                    request_id,
                ));
            }
            let parsed = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let action = parsed.get("action").and_then(Value::as_str).unwrap_or("");
            let (required, optional): (&[&str], &[&str]) = match action {
                "add" => (
                    &["method", "expected_revision"],
                    &["api_key", "alias", "base_url"],
                ),
                "reauth" => (
                    &["method", "account_id", "expected_revision"],
                    &["api_key", "alias", "base_url"],
                ),
                "rename" => (&["account_id", "alias", "expected_revision"], &[]),
                "default" | "remove" | "admit_supply" => {
                    (&["account_id", "expected_revision"], &[])
                }
                "select_tier" => (&["tier", "expected_revision"], &[]),
                "clear_tier" => (&["expected_revision"], &[]),
                "complete" => (&["flow_id", "code", "state"], &[]),
                "poll" => (&["flow_id"], &[]),
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "Invalid subscription account command",
                        path,
                        request_id,
                    ));
                }
            };
            let mut allowed: HashSet<&str> = HashSet::from(["action", "provider"]);
            allowed.extend(required.iter().copied());
            allowed.extend(optional.iter().copied());
            if !required.iter().all(|k| parsed.contains_key(*k))
                || !parsed.keys().all(|k| allowed.contains(k.as_str()))
            {
                return Some(v4_bad_request(
                    method,
                    "Invalid subscription account command",
                    path,
                    request_id,
                ));
            }
            let provider = parsed.get("provider").and_then(Value::as_str).unwrap_or("");
            let tier_command = matches!(action, "select_tier" | "clear_tier");
            if !SUBSCRIPTION_PROVIDERS.contains(&provider)
                && super::oauth_accounts::find_spec(provider).is_none()
            {
                return Some(v4_bad_request(
                    method,
                    "Unknown subscription",
                    path,
                    request_id,
                ));
            }
            if matches!(action, "complete" | "poll") {
                if !OAUTH_PROVIDERS.contains(&provider) {
                    return Some(v4_bad_request(
                        method,
                        "Only OAuth subscriptions use authorization flows",
                        path,
                        request_id,
                    ));
                }
                let fid = parsed.get("flow_id").and_then(Value::as_str).unwrap_or("");
                if !is_hex_32(fid) {
                    return Some(v4_bad_request(
                        method,
                        "Invalid subscription identifier",
                        path,
                        request_id,
                    ));
                }
                if action == "poll" {
                    if let Some(flow) = routes.oauth_flows.get_flow_for_owner(owner, fid) {
                        return Some(v4_json_response(method, StatusCode::OK, &flow, request_id));
                    }
                    if provider == "codex" {
                        if let Some(dev) = routes.oauth_device.projection() {
                            return Some(v4_json_response(
                                method,
                                StatusCode::OK,
                                &dev,
                                request_id,
                            ));
                        }
                    }
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::NOT_FOUND,
                        "oauth_flow_not_found",
                        "Subscription account or flow unavailable",
                        path,
                        request_id,
                    ));
                }
                let raw_code = parsed
                    .get("code")
                    .or_else(|| parsed.get("callback_input"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let raw_state = parsed.get("state").and_then(Value::as_str).unwrap_or("");
                let manual = parsed
                    .get("manual")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let tenant = tenant_id_str(principal);
                return Some(
                    match super::oauth_flow::complete_callback(
                        routes,
                        owner,
                        &tenant,
                        auth_ctx,
                        provider,
                        raw_code,
                        raw_state,
                        manual,
                        Some(fid),
                    )
                    .await
                    {
                        Ok(val) => v4_json_response(method, StatusCode::OK, &val, request_id),
                        Err((status, val)) => v4_problem_with_code(
                            method,
                            status,
                            "oauth_exchange_failed",
                            val["error"].as_str().unwrap_or("OAuth callback failed"),
                            path,
                            request_id,
                        ),
                    },
                );
            }
            if parsed
                .get("expected_revision")
                .and_then(is_strict_int)
                .is_none_or(|v| v < 0)
            {
                return Some(v4_bad_request(
                    method,
                    "Expected a nonnegative JSON integer",
                    path,
                    request_id,
                ));
            }
            if required.contains(&"account_id") {
                let aid = parsed
                    .get("account_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !is_valid_account_id(aid) {
                    return Some(v4_bad_request(
                        method,
                        "Invalid subscription identifier",
                        path,
                        request_id,
                    ));
                }
            }
            if action == "admit_supply" && provider != "codex" {
                return Some(v4_bad_request(
                    method,
                    "Initial supply admission is Codex-only",
                    path,
                    request_id,
                ));
            }
            if matches!(action, "rename" | "default" | "remove") {
                if let Some(response) = account_metadata::handle(
                    routes, method, path, request_id, owner, auth_ctx, &parsed,
                )
                .await
                {
                    return Some(response);
                }
            }
            if matches!(action, "add" | "reauth")
                && provider == "kimi"
                && parsed["method"] == "api_key"
            {
                return Some(
                    kimi_plan_key::manage(
                        routes, method, path, request_id, owner, auth_ctx, &parsed,
                    )
                    .await,
                );
            }
            if matches!(action, "add" | "reauth")
                && provider == "codex"
                && parsed["method"] == "api_credit"
            {
                return Some(
                    credit_rotation::handle(
                        routes, method, path, request_id, owner, auth_ctx, &parsed,
                    )
                    .await,
                );
            }
            let Some(expected) = parsed.get("expected_revision").and_then(is_strict_int) else {
                return Some(v4_bad_request(
                    method,
                    "Expected a nonnegative JSON integer",
                    path,
                    request_id,
                ));
            };
            if tier_command {
                return Some(
                    tier::commit(
                        routes,
                        method,
                        path,
                        request_id,
                        tier::Selection {
                            owner,
                            tenant: &super::tenant_id_str(principal),
                            provider,
                            expected,
                            tier: parsed.get("tier").and_then(Value::as_str),
                            clear: action == "clear_tier",
                        },
                    )
                    .await,
                );
            }
            let (current_revision, current_document) = match load_authority_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id_str(principal),
            )
            .await
            {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            if current_revision != expected {
                return Some(v4_conflict(
                    method,
                    "model-routing revision changed",
                    path,
                    request_id,
                ));
            }
            let mut candidate = current_document.clone();
            let account_mutation = true;
            let mut retired_cleanup: Vec<String> = Vec::new();
            let mut staged_to_rollback: Option<String> = None;
            let mut added_account_id: Option<String> = None;
            match action {
                "rename" | "default" | "remove" => {
                    let all_rows: Vec<Value> = candidate
                        .get("subscription_accounts")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let account_id = parsed
                        .get("account_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let row = all_rows
                        .iter()
                        .filter_map(Value::as_object)
                        .find(|row| {
                            row.get("account_id").and_then(Value::as_str) == Some(account_id)
                                && row.get("provider").and_then(Value::as_str) == Some(provider)
                        })
                        .cloned();
                    let credit_pid =
                        tofu_oauth::subscriptions::companion_credit_provider_id(provider);
                    let find_cred_by_id = |doc: &Value, cid: &str| -> Option<Map<String, Value>> {
                        doc.get("credentials")
                            .and_then(Value::as_array)?
                            .iter()
                            .find(|c| c.get("credential_id").and_then(Value::as_str) == Some(cid))
                            .and_then(Value::as_object)
                            .cloned()
                    };
                    let (branch, credential) = if let Some(ref row_obj) = row {
                        let method_str = row_obj
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("oauth");
                        let branch = match method_str {
                            "api_key" => "plan",
                            "api_credit" => "credit",
                            _ => "oauth",
                        };
                        let cred = row_obj
                            .get("credential_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .and_then(|cid| find_cred_by_id(&candidate, cid))
                            .or_else(|| {
                                let target = if branch == "credit" {
                                    credit_pid.as_str()
                                } else {
                                    provider
                                };
                                tofu_oauth::accounts::credential_for_account(
                                    &candidate, target, account_id,
                                )
                                .and_then(|v| v.as_object().cloned())
                            });
                        (branch, cred)
                    } else if let Some(plan_cred) = tofu_oauth::accounts::credential_for_account(
                        &candidate, provider, account_id,
                    )
                    .and_then(|v| v.as_object().cloned())
                    {
                        ("plan", Some(plan_cred))
                    } else if !credit_pid.is_empty()
                        && tofu_oauth::accounts::credential_for_account(
                            &candidate,
                            &credit_pid,
                            account_id,
                        )
                        .is_some()
                    {
                        let credit_cred = tofu_oauth::accounts::credential_for_account(
                            &candidate,
                            &credit_pid,
                            account_id,
                        )
                        .and_then(|v| v.as_object().cloned());
                        ("credit", credit_cred)
                    } else {
                        return Some(v4_bad_request(
                            method,
                            "Subscription account unavailable",
                            path,
                            request_id,
                        ));
                    };
                    let alias = parsed.get("alias");
                    let legacy_subject = row
                        .as_ref()
                        .and_then(|row| row.get("subject_fingerprint"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            tofu_oauth::accounts::subject_fingerprint(provider, account_id)
                        });
                    let result = match tofu_oauth::accounts::accounts_apply_update(
                        &candidate,
                        &all_rows,
                        provider,
                        provider,
                        account_id,
                        action,
                        alias,
                        branch,
                        credential.as_ref(),
                        Some(&legacy_subject),
                    ) {
                        Ok(result) => result,
                        Err(error) => {
                            return Some(v4_bad_request(method, error.message(), path, request_id))
                        }
                    };
                    if let Some(Value::Object(document)) = result.get("document") {
                        candidate = Value::Object(document.clone());
                    }
                    if let Some(rows) = result.get("rows") {
                        if let Some(object) = candidate.as_object_mut() {
                            object.insert("subscription_accounts".to_owned(), rows.clone());
                        }
                    }
                    if let Some(remove_provider) =
                        result.get("remove_provider_id").and_then(Value::as_str)
                    {
                        tofu_model_routing::providers::remove_provider_resources_in_place(
                            &mut candidate,
                            remove_provider,
                        );
                    }
                    retired_cleanup = result
                        .get("cleanup_references")
                        .and_then(Value::as_array)
                        .map(|references| {
                            references
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                }
                "add" | "reauth" => {
                    let method_str = parsed.get("method").and_then(Value::as_str).unwrap_or("");
                    if matches!(method_str, "oauth" | "browser" | "device")
                        || (method_str.is_empty() && matches!(provider, "codex" | "claude"))
                    {
                        if !matches!(provider, "codex" | "claude") {
                            return Some(v4_bad_request(
                                method,
                                "OAuth browser login is only supported for Codex and Claude",
                                path,
                                request_id,
                            ));
                        }
                        let mode = parsed.get("mode").and_then(Value::as_str).or_else(|| {
                            matches!(method_str, "browser" | "device").then_some(method_str)
                        });
                        if provider == "codex" && mode == Some("device") {
                            if !super::oauth::can_use_host_oauth_files(routes, auth_ctx)
                                || !is_human_ui_provenance(auth_ctx, headers, query, owner)
                            {
                                return Some(v4_forbidden(
                                    method,
                                    "Start Codex device login from your own Settings page.",
                                    path,
                                    request_id,
                                ));
                            }
                            return Some(match super::oauth_device::start(routes, owner).await {
                                Ok(started) => {
                                    v4_json_response(method, StatusCode::OK, &started, request_id)
                                }
                                Err(error) => v4_problem_with_code(
                                    method,
                                    error.status,
                                    error.reason,
                                    error.message,
                                    path,
                                    request_id,
                                ),
                            });
                        }
                        let aid = parsed
                            .get("account_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        return Some(
                            match super::oauth_flow::start_browser_login(
                                routes,
                                owner,
                                provider,
                                mode,
                                aid,
                                action == "reauth",
                            )
                            .await
                            {
                                Ok(started) => {
                                    v4_json_response(method, StatusCode::OK, &started, request_id)
                                }
                                Err((status, val)) => v4_problem_with_code(
                                    method,
                                    status,
                                    "oauth_flow_failed",
                                    val["error"]
                                        .as_str()
                                        .unwrap_or("Could not start OAuth login"),
                                    path,
                                    request_id,
                                ),
                            },
                        );
                    }
                    if !matches!(method_str, "api_key" | "api_credit") {
                        return Some(v4_bad_request(
                            method,
                            "Unsupported subscription credential method",
                            path,
                            request_id,
                        ));
                    }
                    let Some(secret) = parsed
                        .get("api_key")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        return Some(v4_bad_request(
                            method,
                            "api_key is required",
                            path,
                            request_id,
                        ));
                    };
                    let is_credit = method_str == "api_credit";
                    let effective_base_url = if is_credit {
                        match tofu_oauth::subscriptions::resolve_companion_base_url(
                            provider,
                            parsed.get("base_url").and_then(Value::as_str),
                        ) {
                            Ok(url) => Some(url),
                            Err(err) => {
                                return Some(v4_bad_request(
                                    method,
                                    err.message(),
                                    path,
                                    request_id,
                                ))
                            }
                        }
                    } else {
                        None
                    };
                    let target_pid = if is_credit {
                        tofu_oauth::subscriptions::companion_credit_provider_id(provider)
                    } else {
                        provider.to_owned()
                    };
                    let subject = if is_credit {
                        tofu_oauth::accounts::credit_subject_fingerprint(
                            provider,
                            secret,
                            effective_base_url.as_deref().unwrap_or(""),
                        )
                    } else {
                        tofu_oauth::accounts::subject_fingerprint(provider, secret)
                    };
                    let all_rows: Vec<Value> = candidate
                        .get("subscription_accounts")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let peers: Vec<Value> = all_rows
                        .iter()
                        .filter(|r| {
                            r.get("provider").and_then(Value::as_str) == Some(provider)
                                && (r.get("method").and_then(Value::as_str) == Some("api_credit"))
                                    == is_credit
                        })
                        .cloned()
                        .collect();
                    let exclude_aid = (action == "reauth")
                        .then(|| parsed.get("account_id").and_then(Value::as_str))
                        .flatten();
                    if let Err(err) = tofu_oauth::accounts::accounts_check_duplicate_subject(
                        &peers,
                        &subject,
                        exclude_aid,
                        &[],
                        is_credit,
                    ) {
                        return Some(v4_conflict(method, err.message(), path, request_id));
                    }
                    if action == "add"
                        && tofu_oauth::accounts::plan_access(&candidate, &target_pid).is_none()
                    {
                        match ensure_plan_or_credit_provider_bundle(
                            &candidate,
                            provider,
                            &target_pid,
                            is_credit,
                            effective_base_url.as_deref(),
                        ) {
                            Ok(updated_doc) => candidate = updated_doc,
                            Err(msg) => {
                                return Some(v4_bad_request(method, &msg, path, request_id));
                            }
                        }
                    }
                    let staged = match crate::routes::providers::stage_model_routing_secret(
                        routes,
                        owner,
                        &tenant_id_str(principal),
                        secret,
                        method,
                        path,
                        request_id,
                    )
                    .await
                    {
                        Ok(staged) => staged,
                        Err(response) => return Some(response),
                    };
                    staged_to_rollback = Some(staged.reference.clone());

                    if action == "reauth" {
                        let account_id = parsed
                            .get("account_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let credential_id = all_rows
                            .iter()
                            .find(|r| {
                                r.get("account_id").and_then(Value::as_str) == Some(account_id)
                                    && r.get("provider").and_then(Value::as_str) == Some(provider)
                            })
                            .and_then(|r| r.get("credential_id").and_then(Value::as_str))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or_else(|| {
                                tofu_oauth::accounts::credential_for_account(
                                    &candidate,
                                    &target_pid,
                                    account_id,
                                )
                                .and_then(|c| c["credential_id"].as_str().map(str::to_owned))
                            });
                        let Some(credential_id) = credential_id else {
                            delete_secret_refs(
                                routes,
                                owner,
                                &tenant_id_str(principal),
                                &[staged.reference],
                            )
                            .await;
                            return Some(v4_bad_request(
                                method,
                                "Subscription account unavailable",
                                path,
                                request_id,
                            ));
                        };
                        let result = match tofu_oauth::accounts::accounts_apply_plan_rekey(
                            &candidate,
                            &all_rows,
                            provider,
                            provider,
                            account_id,
                            &credential_id,
                            &subject,
                            parsed.get("alias"),
                            parsed.contains_key("alias"),
                            &staged.reference,
                            &staged.key_hint,
                            is_credit,
                            effective_base_url.as_deref(),
                        ) {
                            Ok(result) => result,
                            Err(error) => {
                                delete_secret_refs(
                                    routes,
                                    owner,
                                    &tenant_id_str(principal),
                                    &[staged.reference],
                                )
                                .await;
                                return Some(v4_bad_request(
                                    method,
                                    error.message(),
                                    path,
                                    request_id,
                                ));
                            }
                        };
                        candidate = result.get("document").cloned().unwrap_or(candidate);
                        if let Some(rows) = result.get("rows") {
                            if let Some(object) = candidate.as_object_mut() {
                                object.insert("subscription_accounts".to_owned(), rows.clone());
                            }
                        }
                        if let Some(old_ref) = result
                            .get("old_reference")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            retired_cleanup.push(old_ref.to_owned());
                        }
                    } else {
                        let credential_id = format!(
                            "cred_{}",
                            random_hex(16).unwrap_or_else(|_| "account".to_owned())
                        );
                        let result = match tofu_oauth::accounts::accounts_apply_plan_add(
                            &candidate,
                            &peers,
                            provider,
                            provider,
                            &subject,
                            parsed.get("alias"),
                            &credential_id,
                            &staged.reference,
                            &staged.key_hint,
                            is_credit,
                        ) {
                            Ok(result) => result,
                            Err(error) => {
                                delete_secret_refs(
                                    routes,
                                    owner,
                                    &tenant_id_str(principal),
                                    &[staged.reference],
                                )
                                .await;
                                return Some(v4_bad_request(
                                    method,
                                    error.message(),
                                    path,
                                    request_id,
                                ));
                            }
                        };
                        candidate = result.get("document").cloned().unwrap_or(candidate);
                        added_account_id = result
                            .get("account_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(added) = result
                            .get("rows")
                            .and_then(Value::as_array)
                            .and_then(|rows| rows.last())
                        {
                            let mut merged_rows = all_rows;
                            merged_rows.push(added.clone());
                            if let Some(object) = candidate.as_object_mut() {
                                object.insert(
                                    "subscription_accounts".to_owned(),
                                    Value::Array(merged_rows),
                                );
                            }
                        }
                    }
                }
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "OAuth authorization flows are not available in this build",
                        path,
                        request_id,
                    ))
                }
            }
            let (revision, _committed) = match commit_candidate_document(
                routes,
                method,
                path,
                request_id,
                owner,
                &tenant_id_str(principal),
                expected,
                &current_document,
                candidate,
                account_mutation,
                false,
            )
            .await
            {
                Ok(value) => value,
                Err(response) => {
                    if let Some(staged_ref) = staged_to_rollback {
                        delete_secret_refs(routes, owner, &tenant_id_str(principal), &[staged_ref])
                            .await;
                    }
                    return Some(response);
                }
            };
            delete_secret_refs(routes, owner, &tenant_id_str(principal), &retired_cleanup).await;
            routes.notify_model_routing_changed(owner);
            let mut resp = json!({"revision": revision});
            if let Some(aid) = added_account_id {
                resp["account_id"] = json!(aid);
            }
            Some(v4_json_response(method, StatusCode::OK, &resp, request_id))
        }
    }
}

fn ensure_plan_or_credit_provider_bundle(
    document: &Value,
    provider: &str,
    target_pid: &str,
    is_credit: bool,
    effective_base_url: Option<&str>,
) -> Result<Value, String> {
    if is_credit {
        let preset = tofu_oauth::subscriptions::companion_api_preset(provider);
        let base_url = effective_base_url
            .filter(|s| !s.is_empty())
            .or_else(|| preset.get("default_base_url").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        if base_url.is_empty() {
            return Err("Companion API credit base URL is required".to_owned());
        }
        let protocol = preset
            .get("protocol")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("openai_chat");
        let label = preset
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(target_pid);
        let brand = super::oauth_accounts::find_spec(provider)
            .and_then(|s| s.get("brand").and_then(Value::as_str))
            .unwrap_or("generic");
        let template_key = preset
            .get("template_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut bundle = if let Some(mut compiled) = (!template_key.is_empty())
            .then(|| super::providers_ext::find_provider_template(template_key))
            .flatten()
            .and_then(|tpl| {
                super::providers_ext::compile_provider_template_bundle(&tpl, document).ok()
            }) {
            if let Some(p) = compiled.get_mut("provider").and_then(Value::as_object_mut) {
                p.insert("provider_id".to_owned(), json!(target_pid));
                p.insert("name".to_owned(), json!(label));
                p.insert("brand".to_owned(), json!(brand));
            }
            if let Some(pa) = compiled
                .get_mut("provider_access")
                .and_then(Value::as_object_mut)
            {
                pa.insert("provider_id".to_owned(), json!(target_pid));
            }
            if let Some(conns) = compiled
                .get_mut("connections")
                .and_then(Value::as_array_mut)
            {
                for conn in conns.iter_mut().filter_map(Value::as_object_mut) {
                    conn.insert("base_url".to_owned(), json!(base_url));
                    conn.insert("protocol".to_owned(), json!(protocol));
                }
            }
            compiled
        } else {
            let access_id = format!(
                "pa_{}",
                random_hex(8).unwrap_or_else(|_| "credit".to_owned())
            );
            let conn_id = format!(
                "conn_{}",
                random_hex(8).unwrap_or_else(|_| "credit".to_owned())
            );
            json!({
                "provider": {
                    "provider_id": target_pid,
                    "name": label,
                    "brand": brand,
                    "scope": "owner",
                },
                "provider_access": {
                    "provider_access_id": access_id,
                    "provider_id": target_pid,
                    "enabled": true,
                    "quota_policy": {},
                },
                "connections": [{
                    "connection_id": conn_id,
                    "provider_access_id": access_id,
                    "base_url": base_url,
                    "protocol": protocol,
                    "enabled": true,
                    "priority": 0,
                    "extra_headers": {},
                }],
                "credentials": [],
                "offerings": [],
                "deployments": [],
            })
        };
        if let Some(obj) = bundle.as_object_mut() {
            obj.remove("creators");
            obj.remove("models");
        }
        return Ok(
            tofu_oauth::accounts::apply_bundle_to_document(document, &bundle, true)["document"]
                .clone(),
        );
    }

    let Some(tpl) = super::providers_ext::find_provider_template(provider) else {
        return Err(format!("Unknown plan subscription template '{provider}'"));
    };
    let bundle = match super::providers_ext::compile_provider_template_bundle(&tpl, document) {
        Ok(compiled) => compiled,
        Err(_) => {
            let access_id = format!("pa_{}", random_hex(8).unwrap_or_else(|_| "plan".to_owned()));
            let conn_id = format!(
                "conn_{}",
                random_hex(8).unwrap_or_else(|_| "plan".to_owned())
            );
            let base_url = tpl.get("base_url").and_then(Value::as_str).unwrap_or("");
            let protocol = tpl
                .get("protocol")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("openai");
            json!({
                "provider": {
                    "provider_id": target_pid,
                    "name": tpl.get("name").cloned().unwrap_or_else(|| json!(target_pid)),
                    "brand": tpl.get("brand").cloned().unwrap_or_else(|| json!("generic")),
                    "scope": "owner",
                },
                "provider_access": {
                    "provider_access_id": access_id,
                    "provider_id": target_pid,
                    "enabled": true,
                    "quota_policy": {},
                },
                "connections": [{
                    "connection_id": conn_id,
                    "provider_access_id": access_id,
                    "base_url": base_url,
                    "protocol": protocol,
                    "enabled": true,
                    "priority": 0,
                    "extra_headers": {},
                }],
                "credentials": [],
                "offerings": [],
                "deployments": [],
            })
        }
    };
    Ok(
        tofu_oauth::accounts::apply_bundle_to_document(document, &bundle, false)["document"]
            .clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_mode::{AuthMode, AuthModeState};
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct StubStore {
        secrets: Vec<Value>,
    }
    impl ApiStoragePort for StubStore {
        fn query(
            &self,
            operation: &str,
            _: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "model_routing.secret.list" => Ok(Value::Array(self.secrets.clone())),
                _ => Ok(Value::Null),
            }
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn oauth_status_reports_codex_catalog_metadata_and_preserves_stored_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(StubStore {
            secrets: vec![json!({
                "secret_reference": "oauth_token:codex",
                "email": "stored@example.invalid",
            })],
        });
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(tmp.path())
            .with_auth_mode_provider(Arc::new(|| AuthModeState {
                mode: AuthMode::Private,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));
        let oauth_dir = routes.config_dir().join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        std::fs::write(
            oauth_dir.join("codex_models_cache.json"),
            serde_json::to_vec(&json!({
                "fetched_at": "2026-12-17T02:00:00Z",
                "etag": "\"etag-codex-1\"",
                "models": [
                    {"slug": "gpt-6.2-sol", "visibility": "list", "supported_in_api": true},
                    {"slug": "codex-internal", "visibility": "hide", "supported_in_api": true}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let admin = AuthContext {
            key_id: "k".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/oauth/status",
            Some("provider=codex"),
            &HeaderMap::new(),
            b"",
            Some(&admin),
            "req-codex-status",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let data = &body["data"];
        assert_eq!(data["authenticated"], true);
        assert_eq!(data["email"], "stored@example.invalid");
        assert_eq!(data["catalog_model_count"], 2);
        assert_eq!(data["catalog_visible_model_count"], 1);
        assert_eq!(data["catalog_source"], "remote_cache");
        assert_eq!(data["catalog_updated_at"], "2026-12-17T02:00:00Z");
        assert_eq!(data["catalog_etag"], "\"etag-codex-1\"");
    }

    #[tokio::test]
    async fn oauth_status_and_device_login_get_set_no_store_and_omit_etag() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(StubStore {
            secrets: vec![json!({
                "secret_reference": "oauth_token:codex",
                "email": "stored@example.invalid",
            })],
        });
        let routes = NativeRoutes::with_store(store)
            .with_data_dir(tmp.path())
            .with_auth_mode_provider(Arc::new(|| AuthModeState {
                mode: AuthMode::Private,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));
        let admin = AuthContext {
            key_id: "k".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let cases = [
            ("/api/v4/oauth/status", None, "GET /api/v4/oauth/status"),
            (
                "/api/v4/oauth/status",
                Some("provider=codex"),
                "GET /api/v4/oauth/status?provider=codex",
            ),
            (
                "/api/v4/oauth/device-login",
                Some("provider=codex"),
                "GET /api/v4/oauth/device-login?provider=codex (idle)",
            ),
        ];
        for (path, query, label) in cases {
            let resp = handle(
                &routes,
                &Method::GET,
                path,
                query,
                &HeaderMap::new(),
                b"",
                Some(&admin),
                "req-oauth-cache",
            )
            .await
            .unwrap();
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
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_has_any_oauth_token_rejects_symlink_fifo_oversized_and_corrupt() {
        struct FailingStore;
        impl ApiStoragePort for FailingStore {
            fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
                Err(RouteStorageError::new(
                    "database_unavailable",
                    "down",
                    true,
                    None,
                    None,
                ))
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Err(RouteStorageError::new(
                    "database_unavailable",
                    "down",
                    true,
                    None,
                    None,
                ))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(FailingStore))
            .with_data_dir(tmp.path())
            .with_auth_mode_provider(Arc::new(|| AuthModeState {
                mode: AuthMode::Private,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            }));
        let admin = AuthContext {
            key_id: "k".into(),
            name: "owner".into(),
            scopes: BTreeSet::from(["admin".into()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let legacy = tmp.path().join("oauth_tokens.json");

        assert_eq!(has_any_oauth_token(&routes, 1, &admin).await, Some(false));

        std::fs::write(&legacy, "{}").unwrap();
        assert_eq!(has_any_oauth_token(&routes, 1, &admin).await, Some(false));

        let valid = r#"{"codex":{"access_token":"tok"}}"#;
        std::fs::write(&legacy, valid).unwrap();
        assert_eq!(has_any_oauth_token(&routes, 1, &admin).await, Some(true));

        // Corrupt JSON must fail closed (Some(false)), not fail open.
        std::fs::write(&legacy, "{corrupt").unwrap();
        assert_eq!(
            has_any_oauth_token(&routes, 1, &admin).await,
            Some(false),
            "corrupt legacy oauth_tokens.json must fail closed"
        );

        let mut oversized = valid.as_bytes().to_vec();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&legacy, &oversized).unwrap();
        assert_eq!(
            has_any_oauth_token(&routes, 1, &admin).await,
            Some(false),
            "oversized legacy oauth_tokens.json must fail closed"
        );
        std::fs::remove_file(&legacy).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-oauth-tokens.json");
            std::fs::write(&outside, valid).unwrap();
            std::os::unix::fs::symlink(&outside, &legacy).unwrap();
            assert_eq!(
                has_any_oauth_token(&routes, 1, &admin).await,
                Some(false),
                "symlink legacy oauth_tokens.json must fail closed"
            );
            std::fs::remove_file(&legacy).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&legacy)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = Arc::clone(&routes);
            let admin_bg = admin.clone();
            let task =
                tokio::spawn(async move { has_any_oauth_token(&routes_bg, 1, &admin_bg).await });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(res)) => assert_eq!(res, Some(false), "FIFO legacy file must fail closed"),
                Ok(Err(e)) => panic!("has_any_oauth_token FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &legacy,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("has_any_oauth_token blocked on FIFO");
                }
            }
        }
    }
}
