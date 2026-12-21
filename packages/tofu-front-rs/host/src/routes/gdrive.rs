//! Owner-scoped native Google Drive OAuth2 (PKCE) & Drive REST API v3 routes.
//!
//! Mirrors `colab.rs` for zero-CLI GUI setup, Fernet-sealed owner-bound refresh
//! tokens, and outbound requests through the shared `ResourceNetwork`.
//!
//! Endpoints:
//! - `GET` / `HEAD` `/api/v4/resources/gdrive`
//! - `DELETE` `/api/v4/resources/gdrive`
//! - `PUT` `/api/v4/resources/gdrive/config`
//! - `POST` `/api/v4/resources/gdrive/oauth/authorize`
//! - `GET` `/api/v4/resources/gdrive/oauth/callback`
//! - `GET` / `HEAD` `/api/v4/resources/gdrive/files`
//! - `POST` `/api/v4/resources/gdrive/files/read`

use super::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use super::fernet::{open_bound_secret, seal_bound_secret};
use super::{
    now_millis, parse_json_body, parse_query_pairs, random_hex, require_owner_id, sha256_hex,
    v4_bad_request, v4_forbidden, v4_json_response_with_headers, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::auth::{AuthContext, ADMIN_SCOPE};
use crate::BoxBody;
use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::{future::Future, pin::Pin};
use tofu_resource_fabric::gdrive::{
    self, Authorization, DriveAccessScope, Grant, GrantTokens, OAuthClient, OAuthClientConfig,
    Pending, Tokens, AUTHORIZATION_NAMESPACE as NAMESPACE, CALLBACK_PATH, SECRET_PURPOSE,
};

const COLLECTION: &str = "/api/v4/resources/gdrive";
const CONFIG_PATH: &str = "/api/v4/resources/gdrive/config";
const AUTHORIZE_PATH: &str = "/api/v4/resources/gdrive/oauth/authorize";
const FILES_PATH: &str = "/api/v4/resources/gdrive/files";
const FILE_READ_PATH: &str = "/api/v4/resources/gdrive/files/read";
const OAUTH_FLOW_TTL_SECONDS: i64 = 600;
const DEFAULT_PREVIEW_BYTES: usize = 65_536;
const MAX_PREVIEW_BYTES: usize = 262_144;

pub enum GdriveBody {
    Empty,
    Form(String),
    Json(Value),
    Raw {
        content_type: String,
        bytes: Vec<u8>,
    },
}

pub struct GdriveRequest {
    pub method: Method,
    pub url: String,
    pub body: GdriveBody,
}

pub struct GdriveReply {
    pub status: StatusCode,
    pub bytes: Vec<u8>,
}

impl GdriveReply {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
}

#[derive(Debug)]
pub struct GdriveNetworkError;

/// Shared outbound network transport for Google OAuth2 and Drive API v3.
pub trait GdriveTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: GdriveRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<GdriveReply, GdriveNetworkError>> + Send + 'a>>;
}

fn storage_error(message: &'static str) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

async fn load(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<(Authorization, i64), RouteStorageError> {
    let mut request = Map::new();
    request.insert("namespace".to_owned(), Value::String(NAMESPACE.to_owned()));
    request.insert("key".to_owned(), Value::String(owner.to_string()));
    request.insert("user_id".to_owned(), Value::from(owner));
    let row = routes.query("record.get", request).await?;
    if row.is_null() {
        return Ok((Authorization::default(), 0));
    }
    let revision = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| storage_error("Invalid Google Drive authorization revision."))?;
    let authorization = serde_json::from_value(row["value"].clone())
        .map_err(|_| storage_error("Invalid Google Drive authorization record."))?;
    Ok((authorization, revision))
}

async fn save(
    routes: &NativeRoutes,
    owner: i64,
    revision: i64,
    record: &Authorization,
) -> Result<(), RouteStorageError> {
    let mut request = Map::new();
    request.insert("namespace".to_owned(), Value::String(NAMESPACE.to_owned()));
    request.insert("key".to_owned(), Value::String(owner.to_string()));
    request.insert("user_id".to_owned(), Value::from(owner));
    request.insert("expected_version".to_owned(), Value::from(revision));
    request.insert(
        "value".to_owned(),
        serde_json::to_value(record)
            .map_err(|_| storage_error("Invalid Google Drive authorization record."))?,
    );
    routes.command("record.put", request, None).await?;
    Ok(())
}

async fn configured_client_with_source(
    routes: &NativeRoutes,
) -> Result<Option<(OAuthClient, &'static str)>, &'static str> {
    let dir = routes.config_dir();
    crate::spawn_blocking(move || {
        for (file, label) in [
            ("gdrive-oauth.json", "gdrive"),
            (
                tofu_resource_fabric::colab::SHARED_GOOGLE_OAUTH_FILE,
                "shared",
            ),
            ("colab-oauth.json", "colab"),
        ] {
            let path = dir.join(file);
            match read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES) {
                Ok(contents) => return OAuthClient::from_json(&contents).map(|c| Some((c, label))),
                Err(BoundedReadError::NotFound) => continue,
                Err(_) => return Err("Google Drive OAuth configuration could not be loaded."),
            }
        }
        Ok(None)
    })
    .await
    .map_err(|_| "Google Drive OAuth configuration could not be loaded.")?
}

async fn configured_client(routes: &NativeRoutes) -> Result<Option<OAuthClient>, &'static str> {
    configured_client_with_source(routes)
        .await
        .map(|opt| opt.map(|(client, _)| client))
}

async fn colab_config_exists(routes: &NativeRoutes) -> bool {
    tokio::fs::symlink_metadata(routes.config_dir().join("colab-oauth.json"))
        .await
        .is_ok_and(|m| m.file_type().is_file())
}

fn seal(routes: &NativeRoutes, owner: i64, key: &str, value: &str) -> Result<String, &'static str> {
    seal_bound_secret(&routes.config_dir(), value, SECRET_PURPOSE, owner, key)
        .map_err(|_| "Google Drive authorization secrets could not be stored.")
}

fn unseal(
    routes: &NativeRoutes,
    owner: i64,
    key: &str,
    value: &str,
) -> Result<String, &'static str> {
    open_bound_secret(&routes.config_dir(), value, SECRET_PURPOSE, owner, key)
        .map_err(|_| "Google Drive authorization secrets could not be opened.")
}

fn open_grant(
    routes: &NativeRoutes,
    owner: i64,
    grant: &Grant,
) -> Result<GrantTokens, &'static str> {
    let plaintext = unseal(routes, owner, &grant.id, &grant.sealed_tokens)?;
    serde_json::from_str(&plaintext).map_err(|_| "Invalid stored Google Drive grant.")
}

fn seal_grant_tokens(
    routes: &NativeRoutes,
    owner: i64,
    grant: &mut Grant,
    tokens: &GrantTokens,
) -> Result<(), &'static str> {
    let plaintext = serde_json::to_string(tokens).map_err(|_| "Invalid Google Drive grant.")?;
    grant.sealed_tokens = seal(routes, owner, &grant.id, &plaintext)?;
    Ok(())
}

fn apply_tokens(
    tokens: Tokens,
    previous_refresh: Option<String>,
) -> Result<GrantTokens, &'static str> {
    Ok(GrantTokens {
        access: tokens.access_token,
        refresh: tokens
            .refresh_token
            .filter(|t| !t.is_empty())
            .or(previous_refresh)
            .ok_or("Google did not return an offline Drive grant.")?,
        expires_at: now_millis()
            .div_euclid(1000)
            .saturating_add(tokens.expires_in),
    })
}

fn suggested_redirect_uri(headers: &HeaderMap) -> String {
    let valid_origin = |raw: &str| -> Option<String> {
        let parsed = url::Url::parse(raw.trim()).ok()?;
        let host = parsed.host_str()?;
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if parsed.scheme() == "https" || (loopback && parsed.scheme() == "http") {
            Some(parsed.origin().ascii_serialization())
        } else {
            None
        }
    };
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(valid_origin)
    {
        return format!("{origin}{CALLBACK_PATH}");
    }
    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| matches!(*s, "http" | "https"));
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('@'));
    if let Some(host) = host {
        let host_name = if let Some(rest) = host.strip_prefix('[') {
            match rest.find(']') {
                Some(end) => &host[..=end + 1],
                None => host,
            }
        } else {
            host.split(':').next().unwrap_or(host)
        };
        let loopback = matches!(host_name, "localhost" | "127.0.0.1" | "[::1]");
        let scheme = forwarded_proto.unwrap_or(if loopback { "http" } else { "https" });
        let candidate = format!("{scheme}://{host}");
        if let Some(origin) = valid_origin(&candidate) {
            return format!("{origin}{CALLBACK_PATH}");
        }
    }
    format!("http://localhost:15000{CALLBACK_PATH}")
}

async fn write_oauth_config_file(
    routes: &NativeRoutes,
    config: &OAuthClientConfig,
) -> Result<(), &'static str> {
    let dir = routes.config_dir();
    write_oauth_config_to_dir(dir.clone(), config).await?;
    // Keep the canonical shared Google OAuth client file (and any existing
    // colab-oauth.json) synchronized so editing in Drive updates Colab too.
    let shared_bytes = serde_json::to_vec_pretty(config)
        .map_err(|_| "Could not serialize shared Google OAuth configuration.")?;
    let cfg_clone = config.clone();
    let _ = crate::spawn_blocking(move || {
        let _ = tofu_core_utils::json_store::write_private_bytes_atomic(
            &dir.join(tofu_resource_fabric::colab::SHARED_GOOGLE_OAUTH_FILE),
            &shared_bytes,
        );
        let colab_path = dir.join("colab-oauth.json");
        if let Ok(existing_bytes) =
            read_regular_nofollow_bounded(&colab_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
        {
            if let Ok(mut colab_cfg) = serde_json::from_slice::<
                tofu_resource_fabric::colab::OAuthClientConfig,
            >(&existing_bytes)
            {
                colab_cfg.client_id = cfg_clone.client_id;
                colab_cfg.client_secret = cfg_clone.client_secret;
                if let Ok(updated) = serde_json::to_vec_pretty(&colab_cfg) {
                    let _ = tofu_core_utils::json_store::write_private_bytes_atomic(
                        &colab_path,
                        &updated,
                    );
                }
            }
        }
    })
    .await;
    Ok(())
}

async fn write_oauth_config_to_dir(
    dir: std::path::PathBuf,
    config: &OAuthClientConfig,
) -> Result<(), &'static str> {
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|_| "Could not serialize Google Drive OAuth configuration.")?;
    let target = dir.join("gdrive-oauth.json");
    crate::spawn_blocking(move || {
        tofu_core_utils::json_store::write_private_bytes_atomic(&target, &bytes)
    })
    .await
    .map_err(|_| "Could not save Google Drive OAuth configuration file.")?
    .map_err(|_| "Could not save Google Drive OAuth configuration file.")
}

fn redirect(method: &Method, request_id: &str, target: &str) -> Response<BoxBody> {
    v4_json_response_with_headers(
        method,
        StatusCode::SEE_OTHER,
        &json!({}),
        request_id,
        Some("no-store"),
        &[
            (
                header::LOCATION,
                HeaderValue::from_str(target).expect("validated callback redirect path"),
            ),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
}

enum GdriveTokenError {
    Reconnect(&'static str),
    Transient(&'static str),
}

impl GdriveTokenError {
    fn detail(self) -> &'static str {
        match self {
            Self::Reconnect(msg) | Self::Transient(msg) => msg,
        }
    }
}

async fn ensure_fresh_access_token(
    routes: &NativeRoutes,
    transport: &dyn GdriveTransport,
    client: &OAuthClient,
    owner: i64,
    authorization: &mut Authorization,
    revision: i64,
) -> Result<String, &'static str> {
    ensure_fresh_access_token_detailed(
        routes,
        transport,
        client,
        owner,
        authorization,
        revision,
        false,
    )
    .await
    .map(|(tok, _)| tok)
    .map_err(GdriveTokenError::detail)
}

async fn ensure_fresh_access_token_detailed(
    routes: &NativeRoutes,
    transport: &dyn GdriveTransport,
    client: &OAuthClient,
    owner: i64,
    authorization: &mut Authorization,
    revision: i64,
    force_refresh: bool,
) -> Result<(String, bool), GdriveTokenError> {
    let Some(grant) = authorization.grant.as_mut() else {
        return Err(GdriveTokenError::Reconnect(
            "Google Drive is not connected.",
        ));
    };
    if grant.client_id != client.client_id {
        return Err(GdriveTokenError::Reconnect(
            "Google Drive OAuth client changed; reconnect your Google account.",
        ));
    }
    let mut tokens = open_grant(routes, owner, grant).map_err(GdriveTokenError::Reconnect)?;
    let now_s = now_millis().div_euclid(1000);
    if !force_refresh
        && tokens.expires_at
            > now_s.saturating_add(tofu_resource_fabric::colab::OAUTH_EXPIRY_SKEW_SECONDS)
    {
        return Ok((tokens.access, false));
    }
    let reply = transport
        .send(
            owner as u64,
            GdriveRequest {
                method: Method::POST,
                url: OAuthClient::token_endpoint().to_owned(),
                body: GdriveBody::Form(client.refresh_form(&tokens.refresh)),
            },
            None,
        )
        .await
        .map_err(|_| {
            GdriveTokenError::Transient(
                "Could not reach Google OAuth token endpoint to refresh Drive access.",
            )
        })?;
    if !reply.status.is_success() {
        let body = reply.json();
        if reply.status == StatusCode::BAD_REQUEST && body["error"] == "invalid_grant" {
            return Err(GdriveTokenError::Reconnect(
                "Google Drive authorization expired; reconnect in Resources.",
            ));
        }
        return Err(GdriveTokenError::Transient(
            "Google temporarily rejected the Drive token refresh; retry shortly.",
        ));
    }
    let incoming = Tokens::from_google(reply.json(), grant.access_scope, false)
        .map_err(GdriveTokenError::Reconnect)?;
    tokens = apply_tokens(incoming, Some(tokens.refresh)).map_err(GdriveTokenError::Reconnect)?;
    seal_grant_tokens(routes, owner, grant, &tokens).map_err(GdriveTokenError::Transient)?;
    let _ = save(routes, owner, revision, authorization).await;
    Ok((tokens.access, true))
}

/// Hydrate or update Google Drive's grant when Google returns Drive scopes
/// during a unified Google Colab + Drive OAuth sign-in. Returns the Drive
/// account email when available so Colab can display it too.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sync_shared_google_grant(
    routes: &NativeRoutes,
    owner: i64,
    client_id: &str,
    access_scope: DriveAccessScope,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    granted_scopes: &[String],
) -> Option<String> {
    let about = if let Some(transport) = routes.gdrive_transport() {
        match transport
            .send(
                owner as u64,
                GdriveRequest {
                    method: Method::GET,
                    url: gdrive::about_url().to_string(),
                    body: GdriveBody::Empty,
                },
                Some(access_token),
            )
            .await
        {
            Ok(r) if r.status.is_success() => Some(gdrive::parse_about(&r.json())),
            _ => None,
        }
    } else {
        None
    };
    let grant_id = random_hex(12).ok().map(|id| format!("gd_{id}"))?;
    let tokens = GrantTokens {
        access: access_token.to_owned(),
        refresh: refresh_token.to_owned(),
        expires_at,
    };
    let email = about.as_ref().and_then(|a| a.email.clone());
    let mut grant = Grant {
        id: grant_id,
        client_id: client_id.to_owned(),
        access_scope,
        account_email: email.clone(),
        display_name: about.as_ref().and_then(|a| a.display_name.clone()),
        storage_usage_bytes: about.as_ref().and_then(|a| a.usage_bytes),
        storage_limit_bytes: about.as_ref().and_then(|a| a.limit_bytes),
        sealed_tokens: String::new(),
        granted_scopes: granted_scopes.to_vec(),
    };
    if seal_grant_tokens(routes, owner, &mut grant, &tokens).is_err() {
        return email;
    }
    for _ in 0..3 {
        let Ok((mut current, rev)) = load(routes, owner).await else {
            return email;
        };
        current.pending = None;
        current.grant = Some(grant);
        match save(routes, owner, rev, &current).await {
            Ok(()) => {
                routes.notify_devices_changed(owner);
                return email;
            }
            Err(err) if err.code == "database_conflict" => {
                grant = current.grant.take().expect("grant preserved on retry");
            }
            Err(_) => return email,
        }
    }
    email
}

pub(crate) async fn is_connected_local(routes: &NativeRoutes, owner: i64) -> bool {
    let Ok(Some(client)) = configured_client(routes).await else {
        return false;
    };
    load(routes, owner)
        .await
        .ok()
        .and_then(|(auth, _)| auth.grant)
        .is_some_and(|grant| grant.client_id == client.client_id)
}

/// Handle a Google OAuth callback delegated from `/api/v4/resources/colab/oauth/callback`
/// when Google Drive reused an existing Colab callback URI.
pub(crate) async fn try_handle_delegated_callback(
    routes: &NativeRoutes,
    owner: i64,
    query: Option<&str>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let params: std::collections::BTreeMap<String, String> =
        parse_query_pairs(query).into_iter().collect();
    let state = params.get("state").filter(|s| s.len() == 64)?;
    let digest = sha256_hex(state.as_bytes());
    let (mut authorization, revision) = load(routes, owner).await.ok()?;
    if authorization
        .pending
        .as_ref()
        .is_none_or(|p| p.state_digest != digest)
    {
        return None;
    }
    let client = configured_client(routes).await.ok().flatten()?;
    Some(
        handle_gdrive_callback_core(
            routes,
            &Method::GET,
            owner,
            &client,
            &mut authorization,
            revision,
            query,
            request_id,
        )
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_gdrive_callback_core(
    routes: &NativeRoutes,
    method: &Method,
    owner: i64,
    client: &OAuthClient,
    authorization: &mut Authorization,
    revision: i64,
    query: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let failure_target = format!("{}/authorization-failed", client.resources_path());
    let params: std::collections::BTreeMap<String, String> =
        parse_query_pairs(query).into_iter().collect();
    if params.get("error").is_some_and(|e| !e.is_empty()) {
        authorization.pending = None;
        let _ = save(routes, owner, revision, authorization).await;
        return redirect(method, request_id, &failure_target);
    }
    let Some(state) = params.get("state").filter(|s| s.len() == 64) else {
        return redirect(method, request_id, &failure_target);
    };
    let digest = sha256_hex(state.as_bytes());
    if authorization
        .pending
        .as_ref()
        .is_none_or(|p| p.state_digest != digest)
    {
        return redirect(method, request_id, &failure_target);
    }
    let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
        return redirect(method, request_id, &failure_target);
    };
    let Some(pending) = authorization.pending.take() else {
        return redirect(method, request_id, &failure_target);
    };
    let now_s = now_millis().div_euclid(1000);
    if pending.expires_at < now_s
        || pending.client_id != client.client_id
        || pending.state_digest != digest
    {
        let _ = save(routes, owner, revision, authorization).await;
        return redirect(method, request_id, &failure_target);
    }
    let Some(sealed_verifier) = pending.verifier.as_deref() else {
        let _ = save(routes, owner, revision, authorization).await;
        return redirect(method, request_id, &failure_target);
    };
    let Ok(verifier) = unseal(routes, owner, "pending", sealed_verifier) else {
        let _ = save(routes, owner, revision, authorization).await;
        return redirect(method, request_id, &failure_target);
    };
    let Some(transport) = routes.gdrive_transport() else {
        let _ = save(routes, owner, revision, authorization).await;
        return redirect(method, request_id, &failure_target);
    };
    let token_reply = match transport
        .send(
            owner as u64,
            GdriveRequest {
                method: Method::POST,
                url: OAuthClient::token_endpoint().to_owned(),
                body: GdriveBody::Form(client.exchange_form(code, &verifier)),
            },
            None,
        )
        .await
    {
        Ok(r) if r.status.is_success() => r,
        _ => {
            let _ = save(routes, owner, revision, authorization).await;
            return redirect(method, request_id, &failure_target);
        }
    };
    let incoming = match Tokens::from_google(token_reply.json(), pending.access_scope, true) {
        Ok(t) => t,
        Err(_) => {
            let _ = save(routes, owner, revision, authorization).await;
            return redirect(method, request_id, &failure_target);
        }
    };
    let granted_scopes = incoming.granted_scopes();
    let has_colab_scope = incoming.has_scope(tofu_resource_fabric::colab::SCOPE);
    let grant_tokens = match apply_tokens(incoming, None) {
        Ok(t) => t,
        Err(_) => {
            let _ = save(routes, owner, revision, authorization).await;
            return redirect(method, request_id, &failure_target);
        }
    };
    // Best-effort fetch of Drive user email & storage quota.
    let about = match transport
        .send(
            owner as u64,
            GdriveRequest {
                method: Method::GET,
                url: gdrive::about_url().to_string(),
                body: GdriveBody::Empty,
            },
            Some(&grant_tokens.access),
        )
        .await
    {
        Ok(r) if r.status.is_success() => Some(gdrive::parse_about(&r.json())),
        _ => None,
    };
    let account_email = about.as_ref().and_then(|a| a.email.clone());
    let grant_id = match random_hex(12) {
        Ok(id) => format!("gd_{id}"),
        Err(_) => return redirect(method, request_id, &failure_target),
    };
    let mut grant = Grant {
        id: grant_id,
        client_id: client.client_id.clone(),
        access_scope: pending.access_scope,
        account_email: account_email.clone(),
        display_name: about.as_ref().and_then(|a| a.display_name.clone()),
        storage_usage_bytes: about.as_ref().and_then(|a| a.usage_bytes),
        storage_limit_bytes: about.as_ref().and_then(|a| a.limit_bytes),
        sealed_tokens: String::new(),
        granted_scopes: granted_scopes.clone(),
    };
    if seal_grant_tokens(routes, owner, &mut grant, &grant_tokens).is_err() {
        return redirect(method, request_id, &failure_target);
    }
    authorization.grant = Some(grant);
    if save(routes, owner, revision, authorization).await.is_err() {
        return redirect(method, request_id, &failure_target);
    }
    // If Google also granted Colab scope (unified Google login or incremental
    // scopes), hydrate Colab's authorization immediately so Colab works too.
    if has_colab_scope {
        crate::routes::colab::sync_shared_google_grant(
            routes,
            owner,
            &client.client_id,
            client.project_id.clone(),
            &grant_tokens.access,
            &grant_tokens.refresh,
            grant_tokens.expires_at,
            &granted_scopes,
            account_email,
        )
        .await;
    }
    routes.notify_devices_changed(owner);
    redirect(method, request_id, &client.resources_path())
}

pub(crate) struct GdriveHubSummary {
    pub configured: bool,
    pub connected: bool,
    pub pending: bool,
    pub access_scope: DriveAccessScope,
    pub account_email: Option<String>,
    pub storage_usage_bytes: Option<u64>,
    pub storage_limit_bytes: Option<u64>,
}

pub(crate) async fn hub_summary(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<GdriveHubSummary, RouteStorageError> {
    let configured = configured_client(routes).await.ok().flatten().is_some();
    let (auth, _) = load(routes, owner).await?;
    let grant = auth.grant.as_ref();
    let now_s = now_millis().div_euclid(1000);
    let pending = auth.pending.as_ref().is_some_and(|p| p.expires_at > now_s);
    Ok(GdriveHubSummary {
        configured,
        connected: configured && grant.is_some(),
        pending,
        access_scope: grant.map(|g| g.access_scope).unwrap_or_default(),
        account_email: grant.and_then(|g| g.account_email.clone()),
        storage_usage_bytes: grant.and_then(|g| g.storage_usage_bytes),
        storage_limit_bytes: grant.and_then(|g| g.storage_limit_bytes),
    })
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == CONFIG_PATH)
        || (*method == Method::POST && matches!(path, AUTHORIZE_PATH | FILE_READ_PATH))
        || (*method == Method::DELETE && path == COLLECTION)
}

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
    let is_read = matches!(*method, Method::GET | Method::HEAD)
        && matches!(path, COLLECTION | CALLBACK_PATH | FILES_PATH);
    if !is_read && !claims_mutation(method, path) {
        return None;
    }
    Some(
        serve(
            routes, method, path, query, headers, body, principal, request_id,
        )
        .await,
    )
}

async fn serve(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.is_some_and(|p| p.has_scope(ADMIN_SCOPE)) {
        return v4_forbidden(
            method,
            "Google Drive management requires administrator scope.",
            path,
            request_id,
        );
    }
    let ok = |value: Value| {
        v4_json_response_with_headers(
            method,
            StatusCode::OK,
            &value,
            request_id,
            Some("no-store"),
            &[],
        )
    };
    let fail = |status, code, detail: &str| {
        v4_problem_with_code(method, status, code, detail, path, request_id)
    };
    let storage = |error| v4_storage_problem(method, &error, path, request_id, false);
    if *method == Method::HEAD {
        return ok(json!({}));
    }

    let suggested = suggested_redirect_uri(headers);
    let colab_available = colab_config_exists(routes).await;

    if *method == Method::PUT && path == CONFIG_PATH {
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    "Invalid JSON body for Google Drive OAuth configuration.",
                    path,
                    request_id,
                )
            }
        };
        let reuse_colab = parsed
            .get("reuse_colab")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cfg = if reuse_colab {
            let colab_path = routes.config_dir().join("colab-oauth.json");
            let colab_bytes = match crate::spawn_blocking(move || {
                read_regular_nofollow_bounded(&colab_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
            })
            .await
            {
                Ok(Ok(b)) => b,
                Ok(Err(_)) | Err(_) => {
                    return v4_bad_request(
                        method,
                        "No existing Google Colab OAuth configuration found to reuse.",
                        path,
                        request_id,
                    )
                }
            };
            let override_uri = parsed
                .get("redirect_uri")
                .and_then(Value::as_str)
                .or(Some(&suggested));
            match OAuthClientConfig::from_colab_json(&colab_bytes, override_uri) {
                Ok(cfg) => cfg,
                Err(detail) => return v4_bad_request(method, detail, path, request_id),
            }
        } else {
            match OAuthClientConfig::from_input_value(&parsed, Some(&suggested)) {
                Ok(cfg) => cfg,
                Err(detail) => return v4_bad_request(method, detail, path, request_id),
            }
        };
        if let Err(detail) = write_oauth_config_file(routes, &cfg).await {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gdrive_configuration_save_failed",
                detail,
            );
        }
        let client = OAuthClient::from_json(&serde_json::to_vec(&cfg).unwrap_or_default()).ok();
        routes.notify_devices_changed(owner);
        return ok(json!({
            "configured": true,
            "redirect_uri": cfg.redirect_uri,
            "client_id_preview": client.map(|c| c.client_id_preview()).unwrap_or_default(),
        }));
    }

    let (mut authorization, revision) = match load(routes, owner).await {
        Ok(record) => record,
        Err(error) => return storage(error),
    };

    if *method == Method::DELETE && path == COLLECTION {
        if authorization.pending.is_some() || authorization.grant.is_some() {
            if let Err(error) = save(routes, owner, revision, &Authorization::default()).await {
                return storage(error);
            }
            routes.notify_devices_changed(owner);
        }
        return ok(json!({ "connected": false }));
    }

    let (client, client_source) = match configured_client_with_source(routes).await {
        Ok(Some(pair)) => pair,
        Ok(None) if path == COLLECTION => {
            return ok(json!({
                "configured": false,
                "connected": false,
                "shared_google_client": false,
                "colab_config_available": colab_available,
                "colab_connected": false,
                "suggested_redirect_uri": suggested,
            }))
        }
        Err(detail) if path != CALLBACK_PATH => {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "gdrive_configuration_invalid",
                detail,
            )
        }
        _ => {
            return fail(
                StatusCode::PRECONDITION_FAILED,
                "gdrive_not_configured",
                "Configure Google Drive OAuth credentials first.",
            )
        }
    };

    if *method == Method::POST && path == AUTHORIZE_PATH {
        let parsed = if body.is_empty() {
            serde_json::Map::new()
        } else {
            match parse_json_body(
                body,
                headers,
                true,
                true,
                Some(&["access_scope", "include_colab"]),
            ) {
                Ok(m) => m,
                Err(detail) => return v4_bad_request(method, &detail, path, request_id),
            }
        };
        let scope = parsed
            .get("access_scope")
            .and_then(Value::as_str)
            .and_then(DriveAccessScope::parse)
            .unwrap_or(DriveAccessScope::ReadWrite);
        let include_colab = parsed
            .get("include_colab")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let state = match random_hex(32) {
            Ok(s) => s,
            Err(detail) => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "oauth_state_failed",
                    &detail,
                )
            }
        };
        let verifier = match random_hex(32) {
            Ok(v) => v,
            Err(detail) => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "oauth_verifier_failed",
                    &detail,
                )
            }
        };
        let expires_at = now_millis()
            .div_euclid(1000)
            .saturating_add(OAUTH_FLOW_TTL_SECONDS);
        let sealed_verifier = match seal(routes, owner, "pending", &verifier) {
            Ok(s) => s,
            Err(detail) => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "oauth_seal_failed",
                    detail,
                )
            }
        };
        authorization.pending = Some(Pending {
            state_digest: sha256_hex(state.as_bytes()),
            verifier: Some(sealed_verifier),
            client_id: client.client_id.clone(),
            access_scope: scope,
            expires_at,
            include_colab,
            redirect_uri: Some(client.redirect_uri().to_owned()),
        });
        if let Err(error) = save(routes, owner, revision, &authorization).await {
            return storage(error);
        }
        let mut extra_scopes: Vec<&str> = Vec::new();
        if include_colab {
            extra_scopes.push(tofu_resource_fabric::colab::SCOPE);
            if client.project_id.is_some() {
                extra_scopes.push(tofu_resource_fabric::colab::SERVICE_MANAGEMENT_SCOPE);
            }
        }
        let url =
            client.authorization_url_with_extra_scopes(&state, &verifier, scope, &extra_scopes);
        return ok(json!({ "authorization_url": url.as_str() }));
    }

    if *method == Method::GET && path == CALLBACK_PATH {
        let params: std::collections::BTreeMap<String, String> =
            parse_query_pairs(query).into_iter().collect();
        if let Some(state) = params.get("state").filter(|s| s.len() == 64) {
            let digest = sha256_hex(state.as_bytes());
            if authorization
                .pending
                .as_ref()
                .is_none_or(|p| p.state_digest != digest)
            {
                if let Some(delegated) = crate::routes::colab::try_handle_delegated_callback(
                    routes, owner, query, request_id,
                )
                .await
                {
                    return delegated;
                }
            }
        }
        return handle_gdrive_callback_core(
            routes,
            method,
            owner,
            &client,
            &mut authorization,
            revision,
            query,
            request_id,
        )
        .await;
    }

    if path == COLLECTION && *method == Method::GET {
        let colab_connected = crate::routes::colab::is_connected_local(routes, owner).await;
        let shared_google_client = client_source != "gdrive" || colab_available;
        let Some(grant) = authorization.grant.as_ref() else {
            return ok(json!({
                "configured": true,
                "connected": false,
                "shared_google_client": shared_google_client,
                "client_source": client_source,
                "colab_config_available": colab_available,
                "colab_connected": colab_connected,
                "redirect_uri": client.redirect_uri(),
                "suggested_redirect_uri": suggested,
                "client_id_preview": client.client_id_preview(),
            }));
        };
        let mut reconnect = grant.client_id != client.client_id;
        let mut live_warning: Option<&'static str> = None;
        let mut account_email = grant.account_email.clone();
        let mut display_name = grant.display_name.clone();
        let mut usage = grant.storage_usage_bytes;
        let mut limit = grant.storage_limit_bytes;
        let scope = grant.access_scope;
        let granted_scopes = grant.granted_scopes.clone();

        if !reconnect {
            if let Some(transport) = routes.gdrive_transport() {
                match ensure_fresh_access_token_detailed(
                    routes,
                    transport.as_ref(),
                    &client,
                    owner,
                    &mut authorization,
                    revision,
                    false,
                )
                .await
                {
                    Ok((mut access, refreshed_now)) => {
                        let mut about_reply = transport
                            .send(
                                owner as u64,
                                GdriveRequest {
                                    method: Method::GET,
                                    url: gdrive::about_url().to_string(),
                                    body: GdriveBody::Empty,
                                },
                                Some(&access),
                            )
                            .await;
                        if matches!(&about_reply, Ok(r) if r.status == StatusCode::UNAUTHORIZED)
                            && !refreshed_now
                        {
                            if let Ok((fresh_tok, _)) = ensure_fresh_access_token_detailed(
                                routes,
                                transport.as_ref(),
                                &client,
                                owner,
                                &mut authorization,
                                revision,
                                true,
                            )
                            .await
                            {
                                access = fresh_tok;
                                about_reply = transport
                                    .send(
                                        owner as u64,
                                        GdriveRequest {
                                            method: Method::GET,
                                            url: gdrive::about_url().to_string(),
                                            body: GdriveBody::Empty,
                                        },
                                        Some(&access),
                                    )
                                    .await;
                            }
                        }
                        match about_reply {
                            Ok(reply) if reply.status.is_success() => {
                                let about = gdrive::parse_about(&reply.json());
                                account_email = about.email.or(account_email);
                                display_name = about.display_name.or(display_name);
                                usage = about.usage_bytes.or(usage);
                                limit = about.limit_bytes.or(limit);
                                if let Some(g) = authorization.grant.as_mut() {
                                    if g.account_email != account_email
                                        || g.storage_usage_bytes != usage
                                        || g.storage_limit_bytes != limit
                                    {
                                        g.account_email = account_email.clone();
                                        g.display_name = display_name.clone();
                                        g.storage_usage_bytes = usage;
                                        g.storage_limit_bytes = limit;
                                        let _ = save(routes, owner, revision, &authorization).await;
                                    }
                                }
                            }
                            Ok(reply) if reply.status == StatusCode::UNAUTHORIZED => {
                                reconnect = true;
                            }
                            Ok(_) | Err(_) => {
                                live_warning = Some(
                                    "Could not reach Google Drive right now; showing last verified status.",
                                );
                            }
                        }
                    }
                    Err(GdriveTokenError::Reconnect(_)) => reconnect = true,
                    Err(GdriveTokenError::Transient(msg)) => live_warning = Some(msg),
                }
            }
        }

        return ok(json!({
            "configured": true,
            "connected": !reconnect,
            "reconnect": reconnect,
            "shared_google_client": shared_google_client,
            "client_source": client_source,
            "colab_config_available": colab_available,
            "colab_connected": colab_connected,
            "redirect_uri": client.redirect_uri(),
            "suggested_redirect_uri": suggested,
            "client_id_preview": client.client_id_preview(),
            "access_scope": scope.as_str(),
            "granted_scopes": granted_scopes,
            "account_email": account_email,
            "display_name": display_name,
            "storage_usage_bytes": usage,
            "storage_limit_bytes": limit,
            "live_warning": live_warning,
        }));
    }

    if path == FILES_PATH && *method == Method::GET {
        let Some(transport) = routes.gdrive_transport() else {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "gdrive_transport_unavailable",
                "Google Drive network transport is unavailable on this host.",
            );
        };
        let access = match ensure_fresh_access_token(
            routes,
            transport.as_ref(),
            &client,
            owner,
            &mut authorization,
            revision,
        )
        .await
        {
            Ok(token) => token,
            Err(detail) => {
                return fail(
                    StatusCode::PRECONDITION_FAILED,
                    "gdrive_not_connected",
                    detail,
                )
            }
        };
        let params: std::collections::BTreeMap<String, String> =
            parse_query_pairs(query).into_iter().collect();
        let folder_id = params
            .get("folder_id")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty());
        let search_q = params
            .get("q")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty());
        let effective_parent = if search_q.is_some() && folder_id.is_none() {
            None
        } else {
            Some(folder_id.unwrap_or("root"))
        };
        let page_size = params
            .get("page_size")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(50)
            .clamp(1, 200);
        let url = gdrive::list_files_url(effective_parent, search_q, None, page_size);
        let reply = match transport
            .send(
                owner as u64,
                GdriveRequest {
                    method: Method::GET,
                    url: url.to_string(),
                    body: GdriveBody::Empty,
                },
                Some(&access),
            )
            .await
        {
            Ok(r) if r.status.is_success() => r,
            Ok(r) => {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    "gdrive_list_failed",
                    &format!("Google Drive API returned HTTP {}.", r.status.as_u16()),
                )
            }
            Err(_) => {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    "gdrive_network_error",
                    "Could not reach Google Drive API.",
                )
            }
        };
        let files = gdrive::parse_file_list(&reply.json());
        return ok(json!({
            "folder_id": effective_parent.unwrap_or("root"),
            "query": search_q.unwrap_or(""),
            "files": files,
        }));
    }

    if path == FILE_READ_PATH && *method == Method::POST {
        let parsed =
            match parse_json_body(body, headers, false, false, Some(&["file_id", "max_bytes"])) {
                Ok(m) => m,
                Err(detail) => return v4_bad_request(method, &detail, path, request_id),
            };
        let Some(file_id) = parsed
            .get("file_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| gdrive::valid_drive_id(id))
        else {
            return v4_bad_request(
                method,
                "A valid Google Drive file_id is required.",
                path,
                request_id,
            );
        };
        let max_bytes = parsed
            .get("max_bytes")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_PREVIEW_BYTES)
            .clamp(1, MAX_PREVIEW_BYTES);
        let Some(transport) = routes.gdrive_transport() else {
            return fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "gdrive_transport_unavailable",
                "Google Drive network transport is unavailable on this host.",
            );
        };
        let access = match ensure_fresh_access_token(
            routes,
            transport.as_ref(),
            &client,
            owner,
            &mut authorization,
            revision,
        )
        .await
        {
            Ok(token) => token,
            Err(detail) => {
                return fail(
                    StatusCode::PRECONDITION_FAILED,
                    "gdrive_not_connected",
                    detail,
                )
            }
        };
        let Some(meta_url) = gdrive::file_metadata_url(file_id) else {
            return v4_bad_request(method, "Invalid file_id.", path, request_id);
        };
        let meta_reply = match transport
            .send(
                owner as u64,
                GdriveRequest {
                    method: Method::GET,
                    url: meta_url.to_string(),
                    body: GdriveBody::Empty,
                },
                Some(&access),
            )
            .await
        {
            Ok(r) if r.status.is_success() => r,
            _ => {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    "gdrive_metadata_failed",
                    "Could not read file metadata from Google Drive.",
                )
            }
        };
        let Some(entry) = gdrive::parse_entry(&meta_reply.json()) else {
            return fail(
                StatusCode::BAD_GATEWAY,
                "gdrive_metadata_invalid",
                "Google Drive returned invalid file metadata.",
            );
        };
        if entry.is_folder {
            return v4_bad_request(
                method,
                "Target ID is a folder; use /files?folder_id= to list it.",
                path,
                request_id,
            );
        }
        let (download_url, exported_mime) =
            if let Some((exp_mime, _)) = gdrive::workspace_export_format(&entry.mime_type) {
                (gdrive::file_export_url(file_id, exp_mime), Some(exp_mime))
            } else {
                (gdrive::file_download_url(file_id), None)
            };
        let Some(dl_url) = download_url else {
            return v4_bad_request(
                method,
                "Unsupported Google Drive file type.",
                path,
                request_id,
            );
        };
        let dl_reply = match transport
            .send(
                owner as u64,
                GdriveRequest {
                    method: Method::GET,
                    url: dl_url.to_string(),
                    body: GdriveBody::Empty,
                },
                Some(&access),
            )
            .await
        {
            Ok(r) if r.status.is_success() => r,
            Ok(r) => {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    "gdrive_download_failed",
                    &format!("Google Drive download returned HTTP {}.", r.status.as_u16()),
                )
            }
            Err(_) => {
                return fail(
                    StatusCode::BAD_GATEWAY,
                    "gdrive_network_error",
                    "Could not download file content from Google Drive.",
                )
            }
        };
        let total_bytes = dl_reply.bytes.len();
        let truncated = total_bytes > max_bytes;
        let slice = &dl_reply.bytes[..total_bytes.min(max_bytes)];
        let binary = slice.iter().take(8192).any(|&b| b == 0);
        if binary {
            return ok(json!({
                "file": entry,
                "exported_mime": exported_mime,
                "binary": true,
                "size_bytes": total_bytes,
            }));
        }
        let text = String::from_utf8_lossy(slice).into_owned();
        return ok(json!({
            "file": entry,
            "exported_mime": exported_mime,
            "binary": false,
            "size_bytes": total_bytes,
            "truncated": truncated,
            "content": text,
        }));
    }

    v4_bad_request(
        method,
        "Unsupported Google Drive operation.",
        path,
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn write_oauth_config_is_owner_only_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("cfg");
        let cfg = OAuthClientConfig {
            client_id: "cid".to_owned(),
            client_secret: "csec".to_owned(),
            redirect_uri: "http://localhost:15000/cb".to_owned(),
        };
        write_oauth_config_to_dir(cfg_dir.clone(), &cfg)
            .await
            .unwrap();
        let target = cfg_dir.join("gdrive-oauth.json");
        assert_eq!(
            std::fs::metadata(&cfg_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let victim = tmp.path().join("victim.json");
        std::fs::write(&victim, b"keep").unwrap();
        let link_dir = tmp.path().join("link-cfg");
        std::fs::create_dir_all(&link_dir).unwrap();
        symlink(&victim, link_dir.join("gdrive-oauth.json")).unwrap();
        assert!(write_oauth_config_to_dir(link_dir, &cfg).await.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn suggested_redirect_uri_handles_bracketed_ipv6_and_default_port_15000() {
        assert_eq!(
            suggested_redirect_uri(&HeaderMap::new()),
            format!("http://localhost:15000{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("[::1]:15000"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]:15000{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("[::1]"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("[2001:db8::1]:8443"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("https://[2001:db8::1]:8443{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(
            header::HeaderName::from_static("x-forwarded-host"),
            HeaderValue::from_static("[::1]:15000"),
        );
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]:15000{CALLBACK_PATH}")
        );
    }

    #[tokio::test]
    async fn bounded_nofollow_gdrive_and_reuse_colab_reject_symlink_fifo_and_oversized() {
        struct EmptyStore;
        impl crate::routes::ApiStoragePort for EmptyStore {
            fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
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
        let gdrive_path = cfg.join("gdrive-oauth.json");
        let colab_path = cfg.join("colab-oauth.json");

        assert!(configured_client(&routes).await.unwrap().is_none());
        let resp = serve(
            &routes,
            &Method::PUT,
            CONFIG_PATH,
            None,
            &HeaderMap::new(),
            br#"{"reuse_colab":true}"#,
            Some(&admin),
            "r1",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let valid_gdrive = serde_json::to_vec(&json!({
            "client_id": "cid.apps.googleusercontent.com",
            "client_secret": "csec",
            "redirect_uri": format!("http://localhost:15000{CALLBACK_PATH}"),
        }))
        .unwrap();
        std::fs::write(&gdrive_path, &valid_gdrive).unwrap();
        assert!(configured_client(&routes).await.unwrap().is_some());

        let valid_colab = serde_json::to_vec(&json!({
            "client_id": "cid.apps.googleusercontent.com",
            "client_secret": "csec",
            "redirect_uri": format!("http://localhost:15000{}", tofu_resource_fabric::colab::CALLBACK_PATH),
        }))
        .unwrap();
        std::fs::write(&colab_path, &valid_colab).unwrap();
        assert!(colab_config_exists(&routes).await);
        let resp = serve(
            &routes,
            &Method::PUT,
            CONFIG_PATH,
            None,
            &HeaderMap::new(),
            br#"{"reuse_colab":true}"#,
            Some(&admin),
            "r2",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let mut oversized_gdrive = valid_gdrive.clone();
        oversized_gdrive.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&gdrive_path, &oversized_gdrive).unwrap();
        assert!(
            configured_client(&routes).await.is_err(),
            "oversized gdrive-oauth.json must be rejected"
        );
        std::fs::remove_file(&gdrive_path).unwrap();

        let mut oversized_colab = valid_colab.clone();
        oversized_colab.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&colab_path, &oversized_colab).unwrap();
        let resp = serve(
            &routes,
            &Method::PUT,
            CONFIG_PATH,
            None,
            &HeaderMap::new(),
            br#"{"reuse_colab":true}"#,
            Some(&admin),
            "r3",
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "oversized colab-oauth.json reuse must be rejected"
        );
        std::fs::remove_file(&colab_path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside_gdrive = tmp.path().join("outside-gdrive.json");
            std::fs::write(&outside_gdrive, &valid_gdrive).unwrap();
            std::os::unix::fs::symlink(&outside_gdrive, &gdrive_path).unwrap();
            assert!(
                configured_client(&routes).await.is_err(),
                "symlink gdrive-oauth.json must be rejected"
            );
            std::fs::remove_file(&gdrive_path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&gdrive_path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = std::sync::Arc::clone(&routes);
            let task = tokio::spawn(async move { configured_client(&routes_bg).await.is_err() });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(is_err)) => assert!(is_err, "FIFO gdrive-oauth.json must be rejected"),
                Ok(Err(e)) => panic!("gdrive FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &gdrive_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("gdrive configured_client blocked on FIFO");
                }
            }

            let outside_colab = tmp.path().join("outside-colab.json");
            std::fs::write(&outside_colab, &valid_colab).unwrap();
            std::os::unix::fs::symlink(&outside_colab, &colab_path).unwrap();
            assert!(
                !colab_config_exists(&routes).await,
                "symlink colab-oauth.json must not report as available"
            );
            let resp = serve(
                &routes,
                &Method::PUT,
                CONFIG_PATH,
                None,
                &HeaderMap::new(),
                br#"{"reuse_colab":true}"#,
                Some(&admin),
                "r4",
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "symlink colab-oauth.json reuse must be rejected"
            );
            std::fs::remove_file(&colab_path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&colab_path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = std::sync::Arc::clone(&routes);
            let admin_bg = admin.clone();
            let task = tokio::spawn(async move {
                serve(
                    &routes_bg,
                    &Method::PUT,
                    CONFIG_PATH,
                    None,
                    &HeaderMap::new(),
                    br#"{"reuse_colab":true}"#,
                    Some(&admin_bg),
                    "r5",
                )
                .await
                .status()
            });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(status)) => {
                    assert_eq!(
                        status,
                        StatusCode::BAD_REQUEST,
                        "FIFO reuse must be rejected"
                    );
                }
                Ok(Err(e)) => panic!("gdrive reuse FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &colab_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("gdrive reuse_colab blocked on FIFO");
                }
            }
        }
    }
}
