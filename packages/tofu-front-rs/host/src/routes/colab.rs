//! Owner-scoped Google Colab authorization and live runtime discovery.

mod inventory;
mod oauth;
use super::fernet::{open_bound_secret, seal_bound_secret};
use super::{
    now_millis, parse_query_pairs, random_hex, require_owner_id, sha256_hex, v4_bad_request,
    v4_forbidden, v4_json_response_with_headers, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::auth::AuthContext;
use crate::BoxBody;
use colab::{ConfigError, CredentialSource, OAuthFailure};
use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use oauth::{config_problem, oauth_problem, problem, Clients};
use serde_json::{json, Map, Value};
use std::{future::Future, pin::Pin};
use tofu_resource_fabric::changes::{
    change_key, ChangeIntent, ChangeRecord, ColabAllocation, ColabOutcome, Settlement,
    NAMESPACE as CHANGES_NAMESPACE,
};
pub use tofu_resource_fabric::colab::has_client;
use tofu_resource_fabric::colab::{
    self, Authorization, Grant, GrantTokens, OAuthClient, OAuthClientConfig, Operation, Pending,
    Runtime, RuntimeRequirement, Tokens, AUTHORIZATION_NAMESPACE as NAMESPACE, CALLBACK_PATH,
    SECRET_PURPOSE,
};

pub use tofu_resource_fabric::colab::{Body as ColabBody, Request as ColabRequest};

const COLLECTION: &str = "/api/v4/resources/colab";
const CONFIG_PATH: &str = "/api/v4/resources/colab/config";
const ALLOCATE_PATH: &str = "/api/v4/resources/colab/allocate";
const RELEASE_PATH: &str = "/api/v4/resources/colab/release";
/// POST {runtime_name} releases a runtime at Google; POST {allocation_id}
/// cancels a background capacity wait. One fixed path, chosen by body.
const ALLOCATIONS_PATH: &str = "/api/v4/resources/colab/allocations";
const AUTHORIZE: &str = "/api/v4/resources/colab/oauth/authorize";
/// Background grab cadence. One creation attempt per owner per tick keeps
/// the sweep far below Google's per-minute create quota while still
/// catching freed A100 slots within a couple of minutes.
const GRAB_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// OAuth state may be returned only while this interaction is current.
const OAUTH_FLOW_TTL_SECONDS: i64 = 600;

pub struct ColabReply {
    pub status: StatusCode,
    pub body: Value,
}

/// The application composition routes this fixed provider protocol through the
/// normal owner-bound network authority. It returns no transport exception text.
pub trait ColabTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        owner: u64,
        request: ColabRequest,
        bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>>;
}

#[derive(Debug)]
pub struct ColabNetworkError;

fn storage_error(message: &'static str) -> RouteStorageError {
    RouteStorageError::new("database_integrity", message, false, None, None)
}

/// Read back one allocation row (record + storage revision), if it exists.
async fn read_allocation(
    routes: &NativeRoutes,
    owner: i64,
    allocation_id: &str,
) -> Result<Option<(ChangeRecord, i64)>, RouteStorageError> {
    if !tofu_resource_fabric::changes::valid_change_id(allocation_id) {
        return Ok(None);
    }
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CHANGES_NAMESPACE.to_owned()),
    );
    request.insert(
        "key".to_owned(),
        Value::String(change_key(owner as u64, allocation_id)),
    );
    request.insert("user_id".to_owned(), Value::from(owner));
    let row = routes.query("record.get", request).await?;
    if row.is_null() {
        return Ok(None);
    }
    let version = row["version"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| storage_error("Invalid Colab allocation revision."))?;
    let record: ChangeRecord = serde_json::from_value(row["value"].clone())
        .map_err(|_| storage_error("Invalid Colab allocation record."))?;
    if record.owner != owner as u64 || record.id != allocation_id {
        return Err(storage_error(
            "Colab allocation record does not match its owner or identity.",
        ));
    }
    Ok(Some((record, version)))
}

/// Persist an allocation transition under its current revision.
async fn write_allocation(
    routes: &NativeRoutes,
    record: &ChangeRecord,
    expected_version: i64,
) -> Result<i64, RouteStorageError> {
    let suffix =
        random_hex(16).map_err(|_| storage_error("Could not generate allocation command id."))?;
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CHANGES_NAMESPACE.to_owned()),
    );
    request.insert(
        "key".to_owned(),
        Value::String(change_key(record.owner, &record.id)),
    );
    request.insert("user_id".to_owned(), Value::from(record.owner));
    request.insert(
        "value".to_owned(),
        serde_json::to_value(record)
            .map_err(|_| storage_error("Invalid Colab allocation record."))?,
    );
    request.insert("expected_version".to_owned(), Value::from(expected_version));
    let receipt = routes
        .command(
            "record.put",
            request,
            Some(format!("colab-allocation-transition:{suffix}")),
        )
        .await?;
    receipt["version"]
        .as_i64()
        .ok_or_else(|| storage_error("Colab allocation transition has no receipt."))
}

/// Delete an allocation record that Google has already forgotten.
async fn delete_allocation(
    routes: &NativeRoutes,
    owner: i64,
    allocation_id: &str,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let suffix =
        random_hex(16).map_err(|_| storage_error("Could not generate allocation command id."))?;
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CHANGES_NAMESPACE.to_owned()),
    );
    request.insert(
        "key".to_owned(),
        Value::String(change_key(owner as u64, allocation_id)),
    );
    request.insert("user_id".to_owned(), Value::from(owner));
    request.insert("expected_version".to_owned(), Value::from(expected_version));
    routes
        .command(
            "record.delete",
            request,
            Some(format!("colab-allocation-release:{suffix}")),
        )
        .await?;
    Ok(())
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
        .ok_or_else(|| storage_error("Invalid Colab authorization revision."))?;
    let authorization = serde_json::from_value(row["value"].clone())
        .map_err(|_| storage_error("Invalid Colab authorization record."))?;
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
            .map_err(|_| storage_error("Invalid Colab authorization record."))?,
    );
    routes.command("record.put", request, None).await?;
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
            .filter(|token| !token.is_empty())
            .or(previous_refresh)
            .ok_or("Google did not return an offline Colab grant.")?,
        expires_at: now_millis()
            .div_euclid(1000)
            .saturating_add(tokens.expires_in),
    })
}

fn seal(
    routes: &NativeRoutes,
    owner: i64,
    purpose: &str,
    key: &str,
    value: &str,
) -> Result<String, &'static str> {
    seal_bound_secret(&routes.config_dir(), value, purpose, owner, key)
        .map_err(|_| "Colab authorization secrets could not be stored.")
}

fn unseal(
    routes: &NativeRoutes,
    owner: i64,
    purpose: &str,
    key: &str,
    value: &str,
) -> Result<String, &'static str> {
    open_bound_secret(&routes.config_dir(), value, purpose, owner, key)
        .map_err(|_| "Colab authorization secrets could not be opened.")
}

trait StoredGrant {
    fn open(&self, routes: &NativeRoutes, owner: i64) -> Result<GrantTokens, &'static str>;
    fn update(
        &mut self,
        routes: &NativeRoutes,
        owner: i64,
        tokens: &GrantTokens,
    ) -> Result<(), &'static str>;
}

impl StoredGrant for Grant {
    fn open(&self, routes: &NativeRoutes, owner: i64) -> Result<GrantTokens, &'static str> {
        let plaintext = unseal(routes, owner, SECRET_PURPOSE, &self.id, &self.sealed_tokens)?;
        serde_json::from_str(&plaintext).map_err(|_| "Invalid stored Colab grant.")
    }

    fn update(
        &mut self,
        routes: &NativeRoutes,
        owner: i64,
        tokens: &GrantTokens,
    ) -> Result<(), &'static str> {
        let plaintext = serde_json::to_string(tokens).map_err(|_| "Invalid Colab grant.")?;
        self.sealed_tokens = seal(routes, owner, SECRET_PURPOSE, &self.id, &plaintext)?;
        Ok(())
    }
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
                HeaderValue::from_str(target).expect("validated public callback path"),
            ),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
}

pub(super) fn claims_mutation(method: &Method, path: &str) -> bool {
    (method == Method::POST
        && matches!(
            path,
            AUTHORIZE | ALLOCATE_PATH | RELEASE_PATH | ALLOCATIONS_PATH
        ))
        || (method == Method::PUT && path == CONFIG_PATH)
        || (method == Method::DELETE && path == COLLECTION)
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !(claims_mutation(method, path)
        || (matches!(path, COLLECTION | CONFIG_PATH | CALLBACK_PATH)
            && matches!(*method, Method::GET | Method::HEAD)))
    {
        return None;
    }
    let response = serve(
        routes, method, path, query, headers, body, principal, request_id,
    )
    .await;
    Some(response)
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
    // legacy gdrive-oauth.json) in sync so Colab and Google Drive always share
    // one single OAuth client authority without drift.
    let shared_bytes = serde_json::to_vec_pretty(config)
        .map_err(|_| "Could not serialize shared Google OAuth configuration.")?;
    let cfg_clone = config.clone();
    let _ = crate::spawn_blocking(move || {
        let _ = tofu_core_utils::json_store::write_private_bytes_atomic(
            &dir.join(colab::SHARED_GOOGLE_OAUTH_FILE),
            &shared_bytes,
        );
        let gdrive_path = dir.join("gdrive-oauth.json");
        if let Ok(existing_bytes) = crate::routes::database_panel::read_regular_nofollow_bounded(
            &gdrive_path,
            crate::MAX_NATIVE_JSON_BODY_BYTES,
        ) {
            if let Ok(mut gdrive_cfg) = serde_json::from_slice::<
                tofu_resource_fabric::gdrive::OAuthClientConfig,
            >(&existing_bytes)
            {
                gdrive_cfg.client_id = cfg_clone.client_id;
                gdrive_cfg.client_secret = cfg_clone.client_secret;
                if let Ok(updated) = serde_json::to_vec_pretty(&gdrive_cfg) {
                    let _ = tofu_core_utils::json_store::write_private_bytes_atomic(
                        &gdrive_path,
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
        .map_err(|_| "Could not serialize Colab OAuth configuration.")?;
    let target = dir.join("colab-oauth.json");
    crate::spawn_blocking(move || {
        tofu_core_utils::json_store::write_private_bytes_atomic(&target, &bytes)
    })
    .await
    .map_err(|_| "Could not save Colab OAuth configuration file.")?
    .map_err(|_| "Could not save Colab OAuth configuration file.")
}

/// Every Colab allocation row for one owner (record + storage revision).
/// Allocation rows live under `change_key(owner, id)` in the changes
/// namespace, so a prefix listing enumerates them without a second index.
async fn list_allocations(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<Vec<(ChangeRecord, i64)>, RouteStorageError> {
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CHANGES_NAMESPACE.to_owned()),
    );
    request.insert("user_id".to_owned(), Value::from(owner));
    request.insert("prefix".to_owned(), Value::String(format!("{owner}:")));
    request.insert("after_key".to_owned(), Value::String(String::new()));
    request.insert("limit".to_owned(), Value::from(200));
    let rows = routes.query("record.list", request).await?;
    let Some(arr) = rows.as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for row in arr {
        let Ok(record) = serde_json::from_value::<ChangeRecord>(row["value"].clone()) else {
            continue;
        };
        if record.owner != owner as u64 {
            continue;
        }
        let Some(version) = row["version"].as_i64().filter(|v| *v > 0) else {
            continue;
        };
        out.push((record, version));
    }
    Ok(out)
}

async fn list_ready_allocations(routes: &NativeRoutes, owner: i64, grant_id: &str) -> Vec<Value> {
    let Ok(rows) = list_allocations(routes, owner).await else {
        return Vec::new();
    };
    let mut seen_runtimes = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (record, _) in rows {
        if let Settlement::Colab {
            allocation:
                ColabAllocation::Ready {
                    grant_id: ref gid,
                    ref runtime,
                    outcome,
                    ..
                },
        } = record.settlement
        {
            if gid == grant_id && seen_runtimes.insert(runtime.name.clone()) {
                out.push(json!({
                    "id": record.id,
                    "runtime": runtime,
                    "outcome": outcome,
                }));
            }
        }
    }
    out
}

/// Reconcile local `Ready` allocation receipts against Google's authoritative
/// live `runtimes` list. Prunes stale receipts whose runtime Google already
/// reclaimed and drops duplicate local receipts referencing the same runtime.
async fn reconcile_ready_allocations(
    routes: &NativeRoutes,
    owner: i64,
    grant_id: &str,
    live_runtimes: &[Runtime],
) -> Vec<Value> {
    let Ok(rows) = list_allocations(routes, owner).await else {
        return Vec::new();
    };
    let live_names: std::collections::HashSet<&str> =
        live_runtimes.iter().map(|rt| rt.name.as_str()).collect();
    let mut seen_live = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut pruned = false;
    for (record, version) in rows {
        if let Settlement::Colab {
            allocation:
                ColabAllocation::Ready {
                    grant_id: ref gid,
                    ref runtime,
                    outcome,
                    ..
                },
        } = record.settlement
        {
            if gid != grant_id {
                continue;
            }
            if !live_names.contains(runtime.name.as_str())
                || !seen_live.insert(runtime.name.clone())
            {
                if delete_allocation(routes, owner, &record.id, version)
                    .await
                    .is_ok()
                {
                    pruned = true;
                }
                continue;
            }
            out.push(json!({
                "id": record.id,
                "runtime": runtime,
                "outcome": outcome,
            }));
        }
    }
    if pruned {
        routes.notify_devices_changed(owner);
    }
    out
}

/// Hydrate or update Colab's authorization record when Google returns the
/// Colab scope during a unified Google Drive + Colab OAuth sign-in.
pub(crate) async fn sync_shared_google_grant(
    routes: &NativeRoutes,
    owner: i64,
    client_id: &str,
    project_id: Option<String>,
    access_token: &str,
    refresh_token: &str,
    expires_at: i64,
    granted_scopes: &[String],
    account_email: Option<String>,
) {
    let grant_id = match random_hex(16) {
        Ok(hex) => format!("gc_{hex}"),
        Err(_) => return,
    };
    let tokens = GrantTokens {
        access: access_token.to_owned(),
        refresh: refresh_token.to_owned(),
        expires_at,
    };
    let mut grant = Grant {
        id: grant_id,
        client_id: client_id.to_owned(),
        sealed_tokens: String::new(),
        source: CredentialSource::CustomByo,
        project_id,
        granted_scopes: granted_scopes.to_vec(),
        account_email,
    };
    if grant.update(routes, owner, &tokens).is_err() {
        return;
    }
    for _ in 0..3 {
        let Ok((mut current, rev)) = load(routes, owner).await else {
            return;
        };
        current.pending = None;
        current.grant = Some(grant);
        match save(routes, owner, rev, &current).await {
            Ok(()) => {
                routes.notify_devices_changed(owner);
                return;
            }
            Err(err) if err.code == "database_conflict" => {
                grant = current.grant.take().expect("grant preserved on retry");
            }
            Err(_) => return,
        }
    }
}

pub(crate) async fn is_connected_local(routes: &NativeRoutes, owner: i64) -> bool {
    let clients = Clients::read(routes, &format!("http://localhost:15000{CALLBACK_PATH}")).await;
    load(routes, owner)
        .await
        .ok()
        .is_some_and(|(auth, _)| clients.active(&auth).is_some())
}

pub(crate) async fn try_handle_delegated_callback(
    routes: &NativeRoutes,
    owner: i64,
    query: Option<&str>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    oauth::try_handle_delegated_callback(routes, owner, query, request_id).await
}

/// Redacted unified Google OAuth credential summary for the Resource Hub
/// Shared Credentials view. Never exposes secrets or tokens.
pub(crate) async fn shared_oauth_summary(
    routes: &NativeRoutes,
    owner: i64,
    colab_summary: Option<&ColabHubSummary>,
    gdrive_summary: Option<&crate::routes::gdrive::GdriveHubSummary>,
) -> Option<tofu_resource_fabric::hub::ResourceCredentialSummary> {
    let clients = Clients::read(routes, &format!("http://localhost:15000{CALLBACK_PATH}")).await;
    let client = clients.byo.as_ref().or(clients.builtin.as_ref())?;
    let (colab_auth, _) = load(routes, owner).await.unwrap_or_default();
    let colab_connected = colab_summary
        .map(|s| s.connected)
        .unwrap_or_else(|| clients.active(&colab_auth).is_some());
    let gdrive_connected = gdrive_summary.map(|s| s.connected).unwrap_or(false);
    let email = gdrive_summary
        .and_then(|s| s.account_email.clone())
        .or_else(|| {
            colab_auth
                .grant
                .as_ref()
                .and_then(|g| g.account_email.clone())
        });
    let mut linked_ids = vec!["colab:managed".to_owned(), "gdrive:managed".to_owned()];
    let mut linked_names = Vec::new();
    let mut scopes = Vec::new();
    if colab_connected {
        linked_names.push("Google Colab".to_owned());
        scopes.push("colab".to_owned());
    }
    if gdrive_connected {
        linked_names.push("Google Drive".to_owned());
        scopes.push("drive".to_owned());
    }
    if linked_names.is_empty() {
        linked_names.push("Google Colab".to_owned());
        linked_names.push("Google Drive".to_owned());
    } else {
        linked_ids.retain(|id| {
            (id == "colab:managed" && colab_connected)
                || (id == "gdrive:managed" && gdrive_connected)
        });
    }
    let hint = match email {
        Some(addr) => format!("{addr} · {}", client.client_id_preview()),
        None => client.client_id_preview(),
    };
    Some(tofu_resource_fabric::hub::ResourceCredentialSummary {
        id: "google:oauth".to_owned(),
        name: "Google OAuth (Colab & Drive)".to_owned(),
        provider_family: "google".to_owned(),
        kind: "google_oauth".to_owned(),
        account_hint: Some(hint),
        notes: client
            .project_id
            .as_ref()
            .map(|p| format!("GCP Project: {p}")),
        managed: false,
        linked_resource_ids: linked_ids,
        linked_resource_names: linked_names,
        scopes,
        version: None,
        created_at_ms: 0,
        updated_at_ms: 0,
    })
}

/// Waiting allocations for the inventory card and the hub summary.
async fn list_waiting_allocations(routes: &NativeRoutes, owner: i64, grant_id: &str) -> Vec<Value> {
    let Ok(rows) = list_allocations(routes, owner).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (record, _) in rows {
        if let Settlement::Colab {
            allocation:
                ColabAllocation::Waiting {
                    grant_id: ref gid,
                    ref spec,
                    ..
                },
        } = record.settlement
        {
            if gid == grant_id {
                out.push(json!({"id": record.id, "spec": spec}));
            }
        }
    }
    out
}

fn direct_request_id() -> Result<String, &'static str> {
    let mut bytes = random_hex(16)
        .map_err(|_| "Could not allocate a Colab request identifier.")?
        .into_bytes();
    bytes[12] = b'4';
    bytes[16] = match bytes[16] {
        b'0' | b'4' | b'8' | b'c' => b'8',
        b'1' | b'5' | b'9' | b'd' => b'9',
        b'2' | b'6' | b'a' | b'e' => b'a',
        _ => b'b',
    };
    let hex = String::from_utf8(bytes).map_err(|_| "Invalid Colab request identifier.")?;
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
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
    let Some(principal) = principal.filter(|p| p.has_scope("admin")) else {
        return v4_forbidden(
            method,
            "Colab account access requires an administrator.",
            path,
            request_id,
        );
    };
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
    let fail =
        |status, code, detail| v4_problem_with_code(method, status, code, detail, path, request_id);
    let storage = |error| v4_storage_problem(method, &error, path, request_id, false);
    if method == Method::HEAD {
        return ok(json!({}));
    }
    let suggested = suggested_redirect_uri(headers);
    if method == Method::PUT && path == CONFIG_PATH {
        let cfg = match serde_json::from_slice(body)
            .map_err(|_| ConfigError::Syntax)
            .and_then(|parsed| OAuthClientConfig::from_input_value(&parsed, Some(&suggested)))
        {
            Ok(cfg) => cfg,
            Err(e) => {
                return problem(
                    method,
                    path,
                    request_id,
                    StatusCode::BAD_REQUEST,
                    config_problem(&e, &suggested),
                )
            }
        };
        if let Err(detail) = write_oauth_config_file(routes, &cfg).await {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_configuration_save_failed",
                detail,
            );
        }
        let client = cfg.client().expect("validated BYO credentials");
        routes.notify_devices_changed(owner);
        return ok(json!({
            "configured": true,
            "redirect_uri": cfg.redirect_uri,
            "client_id_preview":client.client_id_preview(), "project_id":cfg.project_id, "client_type":cfg.client_type,
        }));
    }
    let (mut authorization, revision) = match load(routes, owner).await {
        Ok(record) => record,
        Err(error) => return storage(error),
    };
    if method == Method::DELETE {
        if authorization.pending.is_some() || authorization.grant.is_some() {
            if let Err(error) = save(routes, owner, revision, &Authorization::default()).await {
                return storage(error);
            }
            routes.notify_devices_changed(owner);
        }
        return ok(json!({"connected": false}));
    }
    let clients = Clients::read(routes, &suggested).await;
    if path == CALLBACK_PATH {
        return oauth::callback(
            routes,
            owner,
            &clients,
            authorization,
            revision,
            query,
            request_id,
        )
        .await;
    }
    let mut status = clients.status(&authorization, &suggested);
    let gdrive_connected = crate::routes::gdrive::is_connected_local(routes, owner).await;
    status["gdrive_connected"] = json!(gdrive_connected);
    if path == CONFIG_PATH {
        if let Some(grant) = authorization
            .grant
            .as_ref()
            .filter(|_| clients.active(&authorization).is_some())
        {
            let (allocations, waiting) = tokio::join!(
                list_ready_allocations(routes, owner, &grant.id),
                list_waiting_allocations(routes, owner, &grant.id)
            );
            status["active_allocations"] = json!(allocations);
            status["waiting_allocations"] = json!(waiting);
        }
        return ok(status);
    }
    #[derive(serde::Deserialize, Default)]
    struct Start {
        mode: Option<CredentialSource>,
        #[serde(default)]
        popup: bool,
        #[serde(default)]
        include_drive: bool,
        #[serde(default)]
        drive_access_scope: Option<String>,
    }
    let start = if path == AUTHORIZE && !body.iter().all(u8::is_ascii_whitespace) {
        match serde_json::from_slice::<Start>(body) {
            Ok(v) => v,
            Err(_) => {
                return problem(
                    method,
                    path,
                    request_id,
                    StatusCode::BAD_REQUEST,
                    config_problem(&ConfigError::Structure, &suggested),
                )
            }
        }
    } else {
        Start::default()
    };
    let selected = match start.mode {
        Some(source) => clients.get(source),
        None => clients.current(&authorization),
    };
    let Some(client) = selected else {
        if let Some(e) = &clients.invalid_byo {
            return problem(
                method,
                path,
                request_id,
                StatusCode::CONFLICT,
                config_problem(e, &suggested),
            );
        }
        if path == COLLECTION {
            return ok(status);
        }
        return problem(
            method,
            path,
            request_id,
            StatusCode::CONFLICT,
            oauth_problem(OAuthFailure::ConfigurationChanged, &suggested),
        );
    };
    if path == COLLECTION && clients.active(&authorization).is_none() {
        return ok(status);
    }
    let Some(transport) = &routes.colab_transport else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "colab_transport_unavailable",
            "Colab network access is unavailable.",
        );
    };
    if method == Method::POST && path == RELEASE_PATH {
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    "Invalid JSON body for Colab runtime release.",
                    path,
                    request_id,
                )
            }
        };
        let runtime_name = parsed["runtime_name"].as_str().unwrap_or_default();
        if colab::runtime_id(runtime_name).is_none() {
            return v4_bad_request(
                method,
                "Specify a Colab runtime name to release.",
                path,
                request_id,
            );
        }
        let conn = match access(routes, owner, None).await {
            Ok(conn) => conn,
            Err(error) => return error.response(method, path, request_id),
        };
        return match release_runtime(routes, owner, &conn, runtime_name).await {
            Ok(released) => ok(json!({"released": released})),
            Err(error) => error.response(method, path, request_id),
        };
    }
    if method == Method::POST && path == ALLOCATIONS_PATH {
        let parsed: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    "Invalid JSON body for Colab allocation cancel.",
                    path,
                    request_id,
                )
            }
        };
        let allocation_id = parsed["allocation_id"].as_str().unwrap_or_default();
        if !tofu_resource_fabric::changes::valid_change_id(allocation_id) {
            return v4_bad_request(
                method,
                "Specify a Colab allocation to cancel.",
                path,
                request_id,
            );
        }
        return match cancel_waiting(routes, owner, allocation_id).await {
            Ok(cancelled) => ok(json!({"cancelled": cancelled})),
            Err(error) => error.response(method, path, request_id),
        };
    }
    if method == Method::POST && path == ALLOCATE_PATH {
        let requirements = if body.iter().all(|b| b.is_ascii_whitespace()) {
            RuntimeRequirement::default()
        } else {
            let parsed: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(_) => {
                    return v4_bad_request(
                        method,
                        "Invalid JSON body for Colab allocation.",
                        path,
                        request_id,
                    )
                }
            };
            let req_val = parsed
                .get("requirements")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match serde_json::from_value::<RuntimeRequirement>(req_val) {
                Ok(req) => match req.validate() {
                    Ok(()) => req,
                    Err(detail) => return v4_bad_request(method, detail, path, request_id),
                },
                Err(_) => {
                    return v4_bad_request(
                        method,
                        "Invalid Colab hardware requirements.",
                        path,
                        request_id,
                    )
                }
            }
        };
        let conn = match renew(
            routes,
            owner,
            client,
            transport.as_ref(),
            authorization,
            revision,
            None,
        )
        .await
        {
            Ok(conn) => conn,
            Err(error) => return error.response(method, path, request_id),
        };
        let approver = if principal.name.is_empty() {
            format!("owner:{owner}")
        } else {
            principal.name.clone()
        };
        let runtimes = match conn.runtimes().await {
            Ok(r) => r,
            Err(error) => return error.response(method, path, request_id),
        };
        let allocation = if let Some(runtime) = requirements.reusable(&runtimes) {
            ColabAllocation::Ready {
                grant_id: conn.grant_id.clone(),
                runtime: runtime.clone(),
                outcome: ColabOutcome::Reused,
                approver: Some(approver.clone()),
            }
        } else {
            let specs = match conn.specs().await {
                Ok(s) => s,
                Err(error) => return error.response(method, path, request_id),
            };
            // Prefer GPU when user clicks 1-click allocate without restricting variant.
            let chosen_spec =
                if requirements.variant.is_none() && requirements.accelerator.is_none() {
                    let gpu_pref = RuntimeRequirement {
                        variant: Some("VARIANT_GPU".to_owned()),
                        accelerator: None,
                        shape: requirements.shape.clone(),
                    };
                    gpu_pref
                        .eligible(&specs)
                        .or_else(|| requirements.eligible(&specs))
                        .cloned()
                } else {
                    requirements.eligible(&specs).cloned()
                };
            let Some(spec) = chosen_spec else {
                return fail(
                    StatusCode::CONFLICT,
                    "colab_no_eligible_spec",
                    "This Google account has no matching Colab runtime or eligible hardware specification.",
                );
            };
            let provider_req_id = match direct_request_id() {
                Ok(id) => id,
                Err(detail) => {
                    return fail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "colab_allocation_unavailable",
                        detail,
                    )
                }
            };
            let runtime_id = colab::allocation_runtime_id(&conn.grant_id, &spec);
            let runtime_name = format!("runtimes/{runtime_id}");
            let existing = match conn
                .send(colab::get_runtime(&runtime_name).expect("valid deterministic runtime name"))
                .await
            {
                Ok(reply) => reply,
                Err(error) => return error.response(method, path, request_id),
            };
            if existing.status.is_success() {
                let Ok(runtime): Result<Runtime, _> = colab::parse_runtime(existing.body) else {
                    return fail(
                        StatusCode::BAD_GATEWAY,
                        "colab_creation_unconfirmed",
                        "Google returned an invalid Colab runtime.",
                    );
                };
                ColabAllocation::Ready {
                    grant_id: conn.grant_id.clone(),
                    runtime,
                    outcome: ColabOutcome::Reused,
                    approver: Some(approver.clone()),
                }
            } else {
                let created = match conn
                    .send(colab::create_runtime(&runtime_id, &provider_req_id, &spec))
                    .await
                {
                    Ok(reply) => reply,
                    Err(error) => return error.response(method, path, request_id),
                };
                if !created.status.is_success() {
                    return fail(
                        StatusCode::BAD_GATEWAY,
                        "colab_creation_unconfirmed",
                        "Google could not start the Colab runtime.",
                    );
                }
                match colab::parse_operation(created.body.clone()) {
                    Ok(Operation::Succeeded(runtime)) => ColabAllocation::Ready {
                        grant_id: conn.grant_id.clone(),
                        runtime,
                        outcome: ColabOutcome::Created,
                        approver: Some(approver.clone()),
                    },
                    Ok(Operation::Pending(op_name)) => ColabAllocation::Creating {
                        grant_id: conn.grant_id.clone(),
                        spec: spec.clone(),
                        approver: approver.clone(),
                        request_id: provider_req_id,
                        runtime_id,
                        operation: Some(op_name),
                    },
                    Ok(Operation::Failed(provider_code))
                        if colab::capacity_wait(provider_code, None) =>
                    {
                        // No A100 right now: queue in the background instead
                        // of failing the click. The grabber retries with a
                        // fresh request id against the same runtime name.
                        ColabAllocation::Waiting {
                            grant_id: conn.grant_id.clone(),
                            spec: spec.clone(),
                            approver: approver.clone(),
                            request_id: colab::next_request_id(&provider_req_id),
                            runtime_id,
                            operation: None,
                        }
                    }
                    Ok(Operation::Failed(provider_code)) => ColabAllocation::Failed {
                        approver: approver.clone(),
                        spec: spec.clone(),
                        provider_code,
                        reason: None,
                    },
                    Err(_) => {
                        return fail(
                            StatusCode::BAD_GATEWAY,
                            "colab_creation_unconfirmed",
                            "Google returned an unexpected Colab creation operation.",
                        )
                    }
                }
            }
        };
        let Ok(hex) = random_hex(16) else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_allocation_unavailable",
                "Could not generate Colab allocation identifier.",
            );
        };
        let allocation_id = format!("rch-{hex}");
        let record = ChangeRecord {
            owner: owner as u64,
            id: allocation_id.clone(),
            base_revision: 0,
            conversation_id: None,
            intent: ChangeIntent::PrepareColab { requirements },
            workspace_move_review: None,
            paired_workspace_review: None,
            workspace_execution_review: None,
            named_service_request: None,
            settlement: Settlement::Colab {
                allocation: allocation.clone(),
            },
        };
        let Ok(record_value) = serde_json::to_value(record) else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_allocation_unavailable",
                "Could not serialize Colab allocation record.",
            );
        };
        let mut put_req = Map::new();
        put_req.insert(
            "namespace".to_owned(),
            Value::String(CHANGES_NAMESPACE.to_owned()),
        );
        put_req.insert(
            "key".to_owned(),
            Value::String(change_key(owner as u64, &allocation_id)),
        );
        put_req.insert("user_id".to_owned(), Value::from(owner));
        put_req.insert("expected_version".to_owned(), Value::from(0));
        put_req.insert("value".to_owned(), record_value);
        if let Err(error) = routes
            .command(
                "record.put",
                put_req,
                Some(format!("colab-direct-allocate:{hex}")),
            )
            .await
        {
            return storage(error);
        }
        routes.notify_devices_changed(owner);
        return match allocation {
            ColabAllocation::Ready {
                runtime, outcome, ..
            } => ok(json!({
                "allocation_id": allocation_id,
                "state": "ready",
                "outcome": outcome,
                "runtime": runtime,
            })),
            ColabAllocation::Creating {
                spec, operation, ..
            } => ok(json!({
                "allocation_id": allocation_id,
                "state": "creating",
                "spec": spec,
                "operation": operation,
            })),
            ColabAllocation::Failed {
                spec,
                provider_code,
                reason,
                ..
            } => ok(json!({
                "allocation_id": allocation_id,
                "state": "failed",
                "spec": spec,
                "provider_code": provider_code,
                "reason": reason,
            })),
            ColabAllocation::Waiting { spec, .. } => ok(json!({
                "allocation_id": allocation_id,
                "state": "waiting",
                "spec": spec,
            })),
            ColabAllocation::Offered { spec, .. } => ok(json!({
                "allocation_id": allocation_id,
                "state": "offered",
                "spec": spec,
            })),
        };
    }
    if path == AUTHORIZE {
        let generated =
            random_hex(32).and_then(|state| random_hex(32).map(|verifier| (state, verifier)));
        let Ok((state, verifier)) = generated else {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_authorization_unavailable",
                "Colab authorization could not start.",
            );
        };
        let state_digest = sha256_hex(state.as_bytes());
        let sealed = match seal(routes, owner, SECRET_PURPOSE, &state_digest, &verifier) {
            Ok(sealed) => sealed,
            Err(detail) => {
                return fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "colab_authorization_unavailable",
                    detail,
                )
            }
        };
        let drive_scope = start
            .drive_access_scope
            .as_deref()
            .and_then(tofu_resource_fabric::gdrive::DriveAccessScope::parse)
            .unwrap_or_default();
        let include_drive = start.include_drive && client.source == CredentialSource::CustomByo;
        authorization.pending = Some(Pending {
            state_digest: state_digest.clone(),
            source: client.source,
            project_id: client.project_id.clone(),
            redirect_uri: Some(client.redirect_uri().into()),
            popup: start.popup,
            failure: None,
            verifier: Some(sealed),
            client_id: client.client_id.clone(),
            expires_at: now_millis().div_euclid(1000) + OAUTH_FLOW_TTL_SECONDS,
            include_drive,
            drive_access_scope: include_drive.then_some(drive_scope),
        });
        if let Err(error) = save(routes, owner, revision, &authorization).await {
            return storage(error);
        }
        let auth_url = if include_drive {
            client.authorization_url_with_extra_scopes(
                &state,
                &verifier,
                &[
                    drive_scope.required_drive_scope(),
                    tofu_resource_fabric::gdrive::SCOPE_USERINFO_EMAIL,
                ],
                true,
            )
        } else if client.source == CredentialSource::CustomByo {
            // Preserve previously granted Google scopes (such as Drive) on reconnect.
            client.authorization_url_with_extra_scopes(&state, &verifier, &[], true)
        } else {
            client.authorization_url(&state, &verifier)
        };
        return ok(json!({"flow_id":state_digest,"authorization_url": auth_url.as_str()}));
    }
    let (mut access, refreshed_now) = match renew_with_options(
        routes,
        owner,
        client,
        transport.as_ref(),
        authorization,
        revision,
        None,
        false,
    )
    .await
    {
        Ok(pair) => pair,
        Err(AccessError::Reconnect) => {
            status["connected"] = json!(false);
            status["reconnect"] = json!(true);
            return ok(status);
        }
        Err(error) => return error.response(method, path, request_id),
    };
    let mut inv_result = access.inventory().await;
    // If Google rejected a cached access token with 401 before its nominal expiry,
    // attempt one forced refresh before asking the user to reconnect.
    if matches!(inv_result, Err(AccessError::Reconnect)) && !refreshed_now {
        if let Ok((fresh_auth, fresh_rev)) = load(routes, owner).await {
            if let Ok((refreshed_access, _)) = renew_with_options(
                routes,
                owner,
                client,
                transport.as_ref(),
                fresh_auth,
                fresh_rev,
                None,
                true,
            )
            .await
            {
                access = refreshed_access;
                inv_result = access.inventory().await;
            }
        }
    }
    match inv_result {
        Ok(live) => {
            let (allocations, waiting) = tokio::join!(
                async {
                    if live.runtimes_authoritative {
                        reconcile_ready_allocations(routes, owner, &access.grant_id, &live.runtimes)
                            .await
                    } else {
                        list_ready_allocations(routes, owner, &access.grant_id).await
                    }
                },
                list_waiting_allocations(routes, owner, &access.grant_id)
            );
            status["runtimes"] = json!(live.runtimes);
            status["runtime_specs"] = json!(live.specs);
            status["active_allocations"] = json!(allocations);
            status["waiting_allocations"] = json!(waiting);
            if let Some(warning) = live.warning {
                status["inventory_warning"] = json!(warning);
            }
            ok(status)
        }
        Err(AccessError::Reconnect) => {
            status["connected"] = json!(false);
            status["reconnect"] = json!(true);
            ok(status)
        }
        Err(error) => error.response(method, path, request_id),
    }
}

#[derive(Debug)]
pub(super) enum AccessError {
    Storage(RouteStorageError),
    NotConnected,
    Reconnect,
    StaleReview,
    Disabled(String),
    OAuth(OAuthFailure, String),
    Provider(StatusCode, &'static str, &'static str),
}

impl AccessError {
    pub(super) fn response(
        self,
        method: &Method,
        path: &str,
        request_id: &str,
    ) -> Response<BoxBody> {
        let (status, code, detail) = match self {
            Self::Disabled(url) => {
                let issue = json!({
                    "code": "COLAB_API_DISABLED",
                    "detail": "Enable the Colab API in the OAuth client project, then retry.",
                    "action_url": url,
                });
                return problem(method, path, request_id, StatusCode::CONFLICT, issue);
            }
            Self::OAuth(error, uri) => {
                let issue = oauth_problem(error, &uri);
                return problem(method, path, request_id, StatusCode::CONFLICT, issue);
            }
            Self::Storage(error) => {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
            Self::NotConnected | Self::Reconnect => (
                StatusCode::CONFLICT,
                "colab_connect_required",
                "Connect your Google account in Resources to use Colab.",
            ),
            Self::StaleReview => (
                StatusCode::CONFLICT,
                "colab_grant_changed",
                "The Google connection changed after review. Start a new review with the current account.",
            ),
            Self::Provider(status, code, detail) => (status, code, detail),
        };
        v4_problem_with_code(method, status, code, detail, path, request_id)
    }
}

pub(super) struct Access<'a> {
    transport: &'a dyn ColabTransport,
    owner: u64,
    token: String,
    source: CredentialSource,
    project_id: Option<String>,
    pub(super) grant_id: String,
}

impl Access<'_> {
    pub(super) async fn send(&self, request: ColabRequest) -> Result<ColabReply, AccessError> {
        let reply = self
            .transport
            .send(self.owner, request, Some(&self.token))
            .await
            .map_err(|_| {
                AccessError::Provider(
                    StatusCode::BAD_GATEWAY,
                    "colab_provider_unavailable",
                    "Google could not be reached for this Colab operation.",
                )
            })?;
        if reply.status == StatusCode::UNAUTHORIZED {
            return Err(AccessError::Reconnect);
        }
        Ok(reply)
    }

    async fn get(&self, request: ColabRequest) -> Result<Value, AccessError> {
        let reply = self.send(request).await?;
        if colab::api_disabled(&reply.body) {
            let project = match self.source {
                CredentialSource::BuiltIn => None,
                CredentialSource::CustomByo => self.project_id.as_deref(),
            };
            return Err(AccessError::Disabled(colab::api_link(project)));
        }
        if reply.status == StatusCode::FORBIDDEN {
            return Err(AccessError::Provider(
                StatusCode::FORBIDDEN,
                "colab_access_forbidden",
                "Check whether this Google account has Colab access.",
            ));
        }
        if !reply.status.is_success() || !reply.body["error"].is_null() {
            return Err(AccessError::Provider(
                StatusCode::BAD_GATEWAY,
                "colab_discovery_unavailable",
                "Check Colab network access and retry.",
            ));
        }
        Ok(reply.body)
    }

    pub(super) async fn runtimes(&self) -> Result<Vec<colab::Runtime>, AccessError> {
        colab::parse_runtimes(self.get(colab::list_runtimes()).await?).map_err(invalid_inventory)
    }

    pub(super) async fn specs(&self) -> Result<Vec<colab::AvailableSpec>, AccessError> {
        colab::parse_specs(self.get(colab::list_specs()).await?).map_err(invalid_inventory)
    }
}

fn invalid_inventory(detail: &'static str) -> AccessError {
    AccessError::Provider(StatusCode::BAD_GATEWAY, "colab_discovery_invalid", detail)
}

pub(super) async fn access<'a>(
    routes: &'a NativeRoutes,
    owner: i64,
    expected_grant: Option<&str>,
) -> Result<Access<'a>, AccessError> {
    let (authorization, revision) = load(routes, owner).await.map_err(AccessError::Storage)?;
    let clients = Clients::read(routes, &format!("http://localhost:15000{CALLBACK_PATH}")).await;
    let client = clients
        .current(&authorization)
        .ok_or(AccessError::NotConnected)?;
    let transport = routes
        .colab_transport
        .as_deref()
        .ok_or(AccessError::Provider(
            StatusCode::SERVICE_UNAVAILABLE,
            "colab_transport_unavailable",
            "Colab network access is unavailable.",
        ))?;
    renew(
        routes,
        owner,
        client,
        transport,
        authorization,
        revision,
        expected_grant,
    )
    .await
}

async fn renew<'a>(
    routes: &NativeRoutes,
    owner: i64,
    client: &OAuthClient,
    transport: &'a dyn ColabTransport,
    authorization: Authorization,
    revision: i64,
    expected_grant: Option<&str>,
) -> Result<Access<'a>, AccessError> {
    renew_with_options(
        routes,
        owner,
        client,
        transport,
        authorization,
        revision,
        expected_grant,
        false,
    )
    .await
    .map(|(access, _)| access)
}

#[allow(clippy::too_many_arguments)]
async fn renew_with_options<'a>(
    routes: &NativeRoutes,
    owner: i64,
    client: &OAuthClient,
    transport: &'a dyn ColabTransport,
    mut authorization: Authorization,
    revision: i64,
    expected_grant: Option<&str>,
    force_refresh: bool,
) -> Result<(Access<'a>, bool), AccessError> {
    let grant = authorization
        .grant
        .as_mut()
        .filter(|grant| client.matches(grant));
    if expected_grant
        .is_some_and(|expected| grant.as_ref().is_none_or(|grant| grant.id != expected))
    {
        return Err(AccessError::StaleReview);
    }
    let grant = grant.ok_or(AccessError::NotConnected)?;
    let grant_id = grant.id.clone();
    let mut tokens = grant.open(routes, owner).map_err(|detail| {
        AccessError::Provider(
            StatusCode::INTERNAL_SERVER_ERROR,
            "colab_grant_invalid",
            detail,
        )
    })?;
    let mut refreshed_now = false;
    let now_with_skew = now_millis()
        .div_euclid(1000)
        .saturating_add(colab::OAUTH_EXPIRY_SKEW_SECONDS);
    if force_refresh || tokens.expires_at <= now_with_skew {
        let unavailable = || {
            AccessError::Provider(
                StatusCode::BAD_GATEWAY,
                "colab_refresh_unavailable",
                "Google could not refresh the Colab grant.",
            )
        };
        let reply = transport
            .send(owner as u64, client.refresh(&tokens.refresh), None)
            .await
            .map_err(|_| unavailable())?;
        if reply.status == StatusCode::BAD_REQUEST && reply.body["error"] == "invalid_grant" {
            return Err(AccessError::Reconnect);
        }
        if !reply.status.is_success() {
            if let Some(code) = reply.body["error"].as_str() {
                return Err(AccessError::OAuth(
                    oauth::google_error(code),
                    client.redirect_uri().into(),
                ));
            }
            return Err(unavailable());
        }
        tokens = Tokens::from_google(reply.body, false)
            .and_then(|incoming| apply_tokens(incoming, Some(tokens.refresh)))
            .map_err(|detail| {
                AccessError::Provider(StatusCode::BAD_GATEWAY, "colab_grant_invalid", detail)
            })?;
        grant.update(routes, owner, &tokens).map_err(|detail| {
            AccessError::Provider(
                StatusCode::INTERNAL_SERVER_ERROR,
                "colab_grant_invalid",
                detail,
            )
        })?;
        if let Err(error) = save(routes, owner, revision, &authorization).await {
            // A benign concurrent refresh (e.g. background grabber or double click)
            // already rotated the stored revision; keep using the freshly minted token.
            if error.code != "database_conflict" {
                return Err(AccessError::Storage(error));
            }
        }
        refreshed_now = true;
    }
    Ok((
        Access {
            transport,
            owner: owner as u64,
            token: tokens.access,
            source: client.source,
            project_id: client.project_id.clone(),
            grant_id,
        },
        refreshed_now,
    ))
}

/// Non-blocking owner Colab state summary used by the Unified Resource Hub.
/// Reads local configuration and stored grant metadata without invoking external
/// OAuth/Colab network endpoints.
#[derive(Debug, Clone)]
pub(crate) struct ColabHubSummary {
    pub configured: bool,
    pub connected: bool,
    pub pending: bool,
    pub transport_available: bool,
    pub ready_allocations: usize,
    pub waiting_allocations: usize,
}

pub(super) async fn hub_summary(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<ColabHubSummary, RouteStorageError> {
    let clients = Clients::read(routes, &format!("http://localhost:15000{CALLBACK_PATH}")).await;
    let (auth, _) = load(routes, owner).await?;
    let configured = clients.current(&auth).is_some();
    let connected = clients.active(&auth).is_some();
    let (ready_allocations, waiting_allocations) = match auth.grant.as_ref().filter(|_| connected) {
        Some(grant) => {
            let (ready, waiting) = tokio::join!(
                list_ready_allocations(routes, owner, &grant.id),
                list_waiting_allocations(routes, owner, &grant.id)
            );
            (ready.len(), waiting.len())
        }
        None => (0, 0),
    };
    let now_s = now_millis().div_euclid(1000);
    let pending = auth
        .pending
        .as_ref()
        .is_some_and(|p| p.failure.is_none() && p.expires_at > now_s);
    Ok(ColabHubSummary {
        configured,
        connected,
        pending,
        transport_available: routes.colab_transport.is_some(),
        ready_allocations,
        waiting_allocations,
    })
}

/// One creation attempt for an approved allocation that is still in flight
/// (`Creating` from the direct/approve flow, or `Waiting` from the
/// background grabber). Returns the next allocation state, or `None` when
/// Google has not judged this attempt yet and the caller should stop here.
///
/// Capacity refusals (`FAILED_PRECONDITION` and friends) always settle as
/// `Waiting`, never `Failed`: the owner approved the hardware and a slot
/// may free at any moment. Terminal provider errors settle as `Failed`.
/// The deterministic runtime name is the idempotency guard (an
/// `ALREADY_EXISTS` operation is resolved by re-reading that runtime), so a
/// retry after a completed-but-failed operation carries a fresh request id
/// via `next_request_id` — reusing the dead one would just replay the
/// refusal inside Google.
async fn advance_creating(
    connection: &Access<'_>,
    current: &ColabAllocation,
) -> Result<Option<ColabAllocation>, AccessError> {
    let unexpected = || {
        AccessError::Provider(
            StatusCode::BAD_GATEWAY,
            "colab_creation_unconfirmed",
            "Google has not confirmed the Colab runtime. Check the approved request again to reconcile its result.",
        )
    };
    let (grant_id, spec, approver, request_id, runtime_id, operation) = match current {
        ColabAllocation::Creating {
            grant_id,
            spec,
            approver,
            request_id,
            runtime_id,
            operation,
        } => (grant_id, spec, approver, request_id, runtime_id, operation),
        ColabAllocation::Waiting {
            grant_id,
            spec,
            approver,
            request_id,
            runtime_id,
            operation,
        } => (grant_id, spec, approver, request_id, runtime_id, operation),
        _ => return Ok(None),
    };
    let name = format!("runtimes/{runtime_id}");
    let waiting = |request_id: String, operation: Option<String>| ColabAllocation::Waiting {
        grant_id: grant_id.clone(),
        spec: spec.clone(),
        approver: approver.clone(),
        request_id,
        runtime_id: runtime_id.clone(),
        operation,
    };

    // The runtime itself is the receipt: a previous attempt may have been
    // assigned by Google while its response never reached Tofu.
    let existing = connection
        .send(colab::get_runtime(&name).ok_or_else(unexpected)?)
        .await?;
    if existing.status.is_success() {
        let runtime = colab::parse_runtime(existing.body).map_err(|_| unexpected())?;
        if runtime.name != name || &runtime.runtime_spec != spec {
            return Err(unexpected());
        }
        return Ok(Some(ColabAllocation::Ready {
            grant_id: grant_id.clone(),
            runtime,
            outcome: ColabOutcome::Created,
            approver: Some(approver.clone()),
        }));
    }
    if existing.status != StatusCode::NOT_FOUND {
        return Err(unexpected());
    }

    let provider_request = match operation {
        Some(op) => colab::get_operation(op).ok_or_else(unexpected)?,
        None => colab::create_runtime(runtime_id, request_id, spec),
    };
    let reply = connection.send(provider_request).await?;
    if !reply.status.is_success() {
        if colab::capacity_wait(0, Some(reply.status.as_u16())) {
            return Ok(Some(waiting(colab::next_request_id(request_id), None)));
        }
        return Err(unexpected());
    }
    match colab::parse_operation(reply.body.clone()).map_err(|_| unexpected())? {
        Operation::Succeeded(runtime) => {
            if runtime.name != name || &runtime.runtime_spec != spec {
                return Err(unexpected());
            }
            Ok(Some(ColabAllocation::Ready {
                grant_id: grant_id.clone(),
                runtime,
                outcome: ColabOutcome::Created,
                approver: Some(approver.clone()),
            }))
        }
        Operation::Failed(6) => Ok(None), // ALREADY_EXISTS: next attempt re-reads the runtime.
        Operation::Failed(code) if colab::capacity_wait(code, None) => {
            Ok(Some(waiting(colab::next_request_id(request_id), None)))
        }
        Operation::Failed(code) => Ok(Some(ColabAllocation::Failed {
            approver: approver.clone(),
            spec: spec.clone(),
            provider_code: code,
            reason: None,
        })),
        Operation::Pending(op) if operation.as_ref() == Some(&op) => Ok(None),
        Operation::Pending(_) if operation.is_some() => Err(unexpected()),
        Operation::Pending(op) => Ok(Some(ColabAllocation::Creating {
            grant_id: grant_id.clone(),
            spec: spec.clone(),
            approver: approver.clone(),
            request_id: request_id.clone(),
            runtime_id: runtime_id.clone(),
            operation: Some(op),
        })),
    }
}

/// Advance every `Waiting` allocation of one owner by exactly one creation
/// attempt, then `Creating` allocations left behind by a restart, and
/// expire coverage for waits whose Google grant no longer matches the
/// connected account. Returns how many allocations this tick touched.
pub(crate) async fn grab_waiting_once(routes: &NativeRoutes, owner: i64) -> usize {
    let rows = match list_allocations(routes, owner).await {
        Ok(rows) => rows,
        Err(_) => return 0,
    };
    let mut touched = 0usize;
    for (record, version) in rows {
        let allocation = match &record.settlement {
            Settlement::Colab {
                allocation: a @ (ColabAllocation::Waiting { .. } | ColabAllocation::Creating { .. }),
            } => a.clone(),
            _ => continue,
        };
        let (grant_id, want) = match &allocation {
            ColabAllocation::Waiting { grant_id, spec, .. }
            | ColabAllocation::Creating { grant_id, spec, .. } => (
                grant_id.clone(),
                RuntimeRequirement {
                    variant: Some(spec.variant.clone()),
                    accelerator: Some(spec.accelerator.clone()),
                    shape: Some(spec.shape.clone()),
                },
            ),
            _ => continue,
        };
        let connection = match access(routes, owner, Some(&grant_id)).await {
            Ok(connection) => connection,
            Err(AccessError::StaleReview) => {
                // The connected Google account changed after approval:
                // Google would refuse this grant, so waiting is pointless.
                let mut record = record.clone();
                record.settlement = Settlement::Colab {
                    allocation: match &allocation {
                        ColabAllocation::Waiting { approver, spec, .. }
                        | ColabAllocation::Creating { approver, spec, .. } => {
                            ColabAllocation::Failed {
                                approver: approver.clone(),
                                spec: spec.clone(),
                                provider_code: 0,
                                reason: Some("grant_changed".to_owned()),
                            }
                        }
                        _ => continue,
                    },
                };
                if write_allocation(routes, &record, version).await.is_ok() {
                    touched += 1;
                }
                continue;
            }
            Err(_) => continue,
        };
        // A matching runtime the owner already holds wins immediately,
        // without spending a creation attempt.
        let next = match connection.runtimes().await {
            Ok(runtimes) => match want.reusable(&runtimes) {
                Some(runtime) => Some(ColabAllocation::Ready {
                    grant_id: grant_id.clone(),
                    runtime: runtime.clone(),
                    outcome: ColabOutcome::Reused,
                    approver: match &allocation {
                        ColabAllocation::Waiting { approver, .. }
                        | ColabAllocation::Creating { approver, .. } => Some(approver.clone()),
                        _ => None,
                    },
                }),
                None => match advance_creating(&connection, &allocation).await {
                    Ok(next) => next,
                    Err(_) => continue,
                },
            },
            Err(_) => continue,
        };
        let Some(next) = next else { continue };
        if next == allocation {
            continue;
        }
        let mut record = record.clone();
        record.settlement = Settlement::Colab { allocation: next };
        if write_allocation(routes, &record, version).await.is_ok() {
            touched += 1;
            routes.notify_devices_changed(owner);
        }
    }
    touched
}

/// Spawn the background grabber: every `GRAB_INTERVAL`, advance each
/// waiting allocation by one attempt. Ticks run sequentially, so one
/// process never overlaps its own attempts; overlapping ticks would only
/// burn Google's per-minute create quota. Returns a handle the caller
/// drops at shutdown (dropping the handle detaches it; the loop itself
/// ends with the process).
pub fn spawn_colab_grabber<F, Fut>(
    routes: std::sync::Arc<NativeRoutes>,
    enumerate_owners: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Vec<i64>> + Send,
{
    crate::spawn_task(async move {
        let mut ticker = tokio::time::interval(GRAB_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            for owner in enumerate_owners().await {
                let _ = grab_waiting_once(&routes, owner).await;
            }
        }
    })
}

/// Release one runtime at Google, then drop the local allocation records
/// that pointed at it. Google is the authority: if the delete is refused
/// the records stay, so the card never claims a runtime was freed when it
/// was not. Deleting an already-missing runtime (`allowMissing`) still
/// cleans the local record.
async fn release_runtime(
    routes: &NativeRoutes,
    owner: i64,
    connection: &Access<'_>,
    runtime_name: &str,
) -> Result<String, AccessError> {
    let request = colab::delete_runtime(runtime_name).ok_or(AccessError::Provider(
        StatusCode::BAD_REQUEST,
        "colab_runtime_release_invalid",
        "That is not a Colab runtime name.",
    ))?;
    let reply = connection.send(request).await?;
    if !reply.status.is_success() && reply.status != StatusCode::NOT_FOUND {
        return Err(AccessError::Provider(
            StatusCode::BAD_GATEWAY,
            "colab_release_unconfirmed",
            "Google could not release this Colab runtime. It may still be assigned to your account.",
        ));
    }
    // Google forgot it (or it was already gone): local records pointing at
    // it are stale receipts, not live capacity. Drop only those.
    if let Ok(rows) = list_allocations(routes, owner).await {
        for (record, version) in rows {
            let drop_it = matches!(
                &record.settlement,
                Settlement::Colab {
                    allocation: ColabAllocation::Ready { runtime, .. },
                } if runtime.name == runtime_name
            );
            if drop_it {
                let _ = delete_allocation(routes, owner, &record.id, version).await;
            }
        }
    }
    routes.notify_devices_changed(owner);
    Ok(runtime_name.to_owned())
}

/// Cancel one background capacity wait. The allocation settles as a local
/// `Failed` with reason `cancelled` so the card shows an honest terminal
/// state instead of vanishing.
async fn cancel_waiting(
    routes: &NativeRoutes,
    owner: i64,
    allocation_id: &str,
) -> Result<String, AccessError> {
    let Some((record, version)) = read_allocation(routes, owner, allocation_id)
        .await
        .map_err(AccessError::Storage)?
    else {
        return Err(AccessError::Provider(
            StatusCode::NOT_FOUND,
            "colab_wait_not_found",
            "No such Colab allocation wait.",
        ));
    };
    let Settlement::Colab {
        allocation: ColabAllocation::Waiting { approver, spec, .. },
    } = &record.settlement
    else {
        return Err(AccessError::Provider(
            StatusCode::CONFLICT,
            "colab_wait_not_active",
            "This Colab allocation is not waiting for capacity.",
        ));
    };
    let mut record = record.clone();
    record.settlement = Settlement::Colab {
        allocation: ColabAllocation::Failed {
            approver: approver.clone(),
            spec: spec.clone(),
            provider_code: 0,
            reason: Some("cancelled".to_owned()),
        },
    };
    write_allocation(routes, &record, version)
        .await
        .map_err(AccessError::Storage)?;
    routes.notify_devices_changed(owner);
    Ok(allocation_id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn test_spec() -> colab::RuntimeSpec {
        colab::RuntimeSpec {
            variant: "VARIANT_GPU".to_owned(),
            accelerator: "A100".to_owned(),
            shape: "SHAPE_STANDARD".to_owned(),
        }
    }

    /// Scriptable fake Google: records every path+method, answers from the
    /// `script` closure keyed by (method, path).
    #[derive(Default)]
    struct FakeGoogle {
        calls: StdMutex<Vec<String>>,
        script: StdMutex<Vec<(String, String, StatusCode, Value)>>,
    }

    impl FakeGoogle {
        fn on(&self, method: &str, path: &str, status: StatusCode, body: Value) {
            self.script
                .lock()
                .unwrap()
                .push((method.to_owned(), path.to_owned(), status, body));
        }
        fn count(&self, needle: &str) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.contains(needle))
                .count()
        }
    }

    impl ColabTransport for FakeGoogle {
        fn send<'a>(
            &'a self,
            _owner: u64,
            request: ColabRequest,
            _bearer: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<ColabReply, ColabNetworkError>> + Send + 'a>>
        {
            Box::pin(async move {
                let method = match &request.body {
                    ColabBody::Delete => "DELETE",
                    ColabBody::Json(_) | ColabBody::Form(_) => "POST",
                    ColabBody::Empty => "GET",
                };
                let path = request.url.path().to_owned();
                self.calls.lock().unwrap().push(format!("{method} {path}"));
                let hit = self
                    .script
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(m, p, _, _)| m == method && p == &path)
                    .cloned();
                let (status, body) = match hit {
                    Some((_, _, status, body)) => (status, body),
                    None => (StatusCode::NOT_FOUND, json!({"error": {"code": 404}})),
                };
                Ok(ColabReply { status, body })
            })
        }
    }

    fn access_for<'a>(google: &'a FakeGoogle) -> Access<'a> {
        Access {
            transport: google,
            owner: 7,
            token: "owner-token".to_owned(),
            source: CredentialSource::BuiltIn,
            project_id: None,
            grant_id: "grant-1".to_owned(),
        }
    }

    fn waiting_allocation() -> ColabAllocation {
        ColabAllocation::Waiting {
            grant_id: "grant-1".to_owned(),
            spec: test_spec(),
            approver: "owner:7".to_owned(),
            request_id: "11111111-2222-4333-8444-555555555555".to_owned(),
            runtime_id: "tofu-a100".to_owned(),
            operation: None,
        }
    }

    #[tokio::test]
    async fn capacity_refusal_queues_waiting_never_failed() {
        let google = FakeGoogle::default();
        // GET runtime: 404 (default). POST create: operation FAILED_PRECONDITION.
        google.on(
            "POST",
            "/v1beta/runtimes",
            StatusCode::OK,
            json!({"name":"operations/op-1","done":true,"error":{"code":9,"message":"no capacity","status":"FAILED_PRECONDITION"}}),
        );
        let next = advance_creating(&access_for(&google), &waiting_allocation())
            .await
            .unwrap()
            .expect("capacity refusal must produce a next state");
        match next {
            ColabAllocation::Waiting { request_id, .. } => {
                assert_ne!(request_id, "11111111-2222-4333-8444-555555555555");
            }
            other => panic!("expected Waiting, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn terminal_provider_error_fails_the_allocation() {
        let google = FakeGoogle::default();
        google.on(
            "POST",
            "/v1beta/runtimes",
            StatusCode::OK,
            json!({"done":true,"error":{"code":3,"status":"INVALID_ARGUMENT"}}),
        );
        let next = advance_creating(&access_for(&google), &waiting_allocation())
            .await
            .unwrap()
            .expect("terminal error must settle");
        assert!(matches!(
            next,
            ColabAllocation::Failed {
                provider_code: 3,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn already_exists_operation_resolves_by_rereading_the_runtime() {
        let google = FakeGoogle::default();
        google.on(
            "GET",
            "/v1beta/runtimes/tofu-a100",
            StatusCode::OK,
            json!({"name":"runtimes/tofu-a100","runtimeSpec":{"variant":"VARIANT_GPU","accelerator":"A100","shape":"SHAPE_STANDARD"},"version":"v9"}),
        );
        let next = advance_creating(&access_for(&google), &waiting_allocation())
            .await
            .unwrap()
            .expect("existing runtime must settle ready");
        assert!(matches!(next, ColabAllocation::Ready { .. }));
        assert_eq!(google.count("POST /v1beta/runtimes"), 0);
    }

    #[tokio::test]
    async fn pending_operation_polls_without_new_creation() {
        let google = FakeGoogle::default();
        google.on(
            "POST",
            "/v1beta/runtimes",
            StatusCode::OK,
            json!({"name":"operations/op-77"}),
        );
        let next = advance_creating(&access_for(&google), &waiting_allocation())
            .await
            .unwrap()
            .expect("pending must settle creating");
        assert!(matches!(next, ColabAllocation::Creating { .. }));
    }

    #[tokio::test]
    async fn delete_runtime_wire_is_delete_with_allow_missing() {
        let req = colab::delete_runtime("runtimes/tofu-a100").expect("valid name");
        assert!(matches!(req.body, ColabBody::Delete));
        assert_eq!(req.url.path(), "/v1beta/runtimes/tofu-a100");
        assert_eq!(req.url.query(), Some("allowMissing=true"));
        assert!(colab::delete_runtime("bogus").is_none());
        assert!(colab::delete_runtime("runtimes/").is_none());
    }

    #[test]
    fn request_id_rotation_keeps_uuid_shape() {
        let first = "11111111-2222-4333-8444-555555555555";
        let second = colab::next_request_id(first);
        assert_ne!(second, first);
        assert_eq!(second.len(), first.len());
        assert!(second.starts_with("11111111-2222-4333-8444-"));
    }

    #[tokio::test]
    async fn malformed_oauth_problems_return_an_internal_error() {
        use http_body_util::BodyExt;
        for issue in [
            Value::Null,
            json!({"code":"bad"}),
            json!({"code":1,"detail":"bad"}),
            json!({"code":"broken","extra":"private"}),
            json!({"code":"broken","detail":["private"]}),
        ] {
            let response = problem(&Method::GET, COLLECTION, "req", StatusCode::CONFLICT, issue);
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["code"], "internal_error");
            assert_eq!(body["requestId"], "req");
            assert!(!body.to_string().contains("private"));
        }
        let issue = oauth_problem(OAuthFailure::Redirect, "loopback");
        let response = problem(
            &Method::GET,
            COLLECTION,
            "req",
            StatusCode::BAD_REQUEST,
            issue,
        );
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "REDIRECT_URI_MISMATCH");
        assert_eq!(body["expected_redirect_uri"], "loopback");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_oauth_config_is_owner_only_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join("cfg");
        let cfg = OAuthClientConfig {
            client_type: Default::default(),
            project_id: None,
            client_id: "cid".to_owned(),
            client_secret: "csec".to_owned(),
            redirect_uri: "http://localhost:8000/cb".to_owned(),
        };
        write_oauth_config_to_dir(cfg_dir.clone(), &cfg)
            .await
            .unwrap();
        let target = cfg_dir.join("colab-oauth.json");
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
        symlink(&victim, link_dir.join("colab-oauth.json")).unwrap();
        assert!(write_oauth_config_to_dir(link_dir, &cfg).await.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }

    #[test]
    fn suggested_redirect_uri_handles_ipv6_loopback_and_default_port_15000() {
        assert_eq!(
            suggested_redirect_uri(&HeaderMap::new()),
            format!("http://localhost:15000{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, http::HeaderValue::from_static("[::1]:15000"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]:15000{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, http::HeaderValue::from_static("[::1]"));
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(
            header::HOST,
            http::HeaderValue::from_static("[2001:db8::1]:8443"),
        );
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("https://[2001:db8::1]:8443{CALLBACK_PATH}")
        );

        let mut h = HeaderMap::new();
        h.insert(
            http::header::HeaderName::from_static("x-forwarded-host"),
            http::HeaderValue::from_static("[::1]:15000"),
        );
        assert_eq!(
            suggested_redirect_uri(&h),
            format!("http://[::1]:15000{CALLBACK_PATH}")
        );
    }

    #[tokio::test]
    async fn bounded_nofollow_configured_client_rejects_symlink_fifo_and_oversized() {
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
        let cfg = routes.config_dir();
        std::fs::create_dir_all(&cfg).unwrap();
        let path = cfg.join("colab-oauth.json");
        let suggested = format!("http://localhost:15000{CALLBACK_PATH}");

        let missing = Clients::read(&routes, &suggested).await;
        assert!(missing.byo.is_none());
        assert_eq!(missing.invalid_byo, None);

        let valid = serde_json::to_vec(&json!({
            "client_id": "cid.apps.googleusercontent.com",
            "client_secret": "csec",
            "redirect_uri": suggested.clone(),
        }))
        .unwrap();
        std::fs::write(&path, &valid).unwrap();
        let loaded = Clients::read(&routes, &suggested).await;
        assert!(loaded.byo.is_some());
        assert_eq!(loaded.invalid_byo, None);

        let mut oversized = valid.clone();
        oversized.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&path, &oversized).unwrap();
        let over = Clients::read(&routes, &suggested).await;
        assert!(
            over.byo.is_none(),
            "oversized colab-oauth.json must be rejected"
        );
        assert_eq!(over.invalid_byo, Some(ConfigError::Structure));
        std::fs::remove_file(&path).unwrap();

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};
            use std::time::Duration;

            let outside = tmp.path().join("outside-colab.json");
            std::fs::write(&outside, &valid).unwrap();
            std::os::unix::fs::symlink(&outside, &path).unwrap();
            let sym = Clients::read(&routes, &suggested).await;
            assert!(
                sym.byo.is_none(),
                "symlink colab-oauth.json must be rejected"
            );
            assert_eq!(sym.invalid_byo, Some(ConfigError::Structure));
            std::fs::remove_file(&path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            let routes_bg = std::sync::Arc::clone(&routes);
            let suggested_bg = suggested.clone();
            let task = tokio::spawn(async move {
                let c = Clients::read(&routes_bg, &suggested_bg).await;
                (c.byo.is_none(), c.invalid_byo)
            });
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok((is_none, invalid))) => {
                    assert!(is_none, "FIFO colab-oauth.json must be rejected");
                    assert_eq!(invalid, Some(ConfigError::Structure));
                }
                Ok(Err(e)) => panic!("colab FIFO task panicked: {e}"),
                Err(_) => {
                    let _ = open(
                        &path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    panic!("Clients::read blocked on FIFO");
                }
            }
        }
    }
}
