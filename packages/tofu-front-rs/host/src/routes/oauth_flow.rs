//! Native Rust OAuth browser/shared-CLI flow manager, loopback callback relay,
//! and owner-scoped `model_routing` provisioning for Codex and Claude subscriptions.

use super::database_panel::{
    read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded,
};
use super::execution::OAuthTokenExchangeRequest;
use super::model_routing::model_routing_boundary;
use super::oauth_local_tokens::token_expiry;
use super::storage_port::RouteStore;
use super::{now_millis, now_seconds, oauth_codex_store, random_hex, NativeRoutes};
use crate::auth::{AuthContext, PERSONAL_USER_ID};
use crate::auth_mode::AuthMode;
use crate::push::hub::PushHub;
use http::StatusCode;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};
use tofu_oauth::accounts::{accounts_bind_local_cli, accounts_complete_oauth, ACCOUNT_FIELD};
use tofu_oauth::cloaking::{codex_tier_models, managed_specs_json};
use tofu_oauth::codex_native::{
    codex_read_file_login, codex_shared_validate_reference, validate_native_codex_source,
};
use tofu_oauth::flow_manager::{
    project_oauth_status, render_relay_html, validate_callback_exchange,
};
use tofu_oauth::jwt::{
    account_fingerprint, codex_access_token_account_id, decode_jwt_exp, parse_codex_jwt_claims,
};
use tofu_oauth::providers::{
    build_claude_token_data, build_codex_token_data, claude_apply_refresh_success,
    claude_build_auth_url, codex_apply_refresh_success, codex_build_auth_url,
    codex_refresh_error_code, explain_exchange_failure, invalidate_refresh_token_record,
    is_terminal_codex_refresh_error, parse_callback_input, CLAUDE_CALLBACK_PORT, CLAUDE_CLIENT_ID,
    CODEX_CALLBACK_PORT, CODEX_CLIENT_ID, CODEX_DEVICE_FLOW_TIMEOUT, TOKEN_REFRESH_BUFFER_SECS,
};
use tofu_oauth::token_store::{
    codex_snapshot_expiry, owned_codex_snapshot, read_codex_login_witness, read_owned_codex_record,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Instance-scoped active OAuth PKCE flows (no process globals).
#[derive(Clone, Default)]
pub(crate) struct OAuthFlows {
    inner: Arc<Mutex<FlowStore>>,
}

#[derive(Default)]
struct FlowStore {
    by_id: HashMap<String, ActiveFlow>,
    by_owner_provider: HashMap<(i64, String), String>,
}

struct ActiveFlow {
    flow_id: String,
    owner_user_id: i64,
    provider: String,
    state: String,
    code_verifier: String,
    redirect_uri: String,
    callback_port: u16,
    redirect_mode: String,
    auth_url: String,
    exchange: Value,
    created_at: f64,
    status: String,
    error: Option<String>,
    account_id: Option<String>,
    reauth: bool,
    relay_cancel: Option<oneshot::Sender<()>>,
}

impl ActiveFlow {
    fn as_validation_map(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("flow_id".to_owned(), json!(self.flow_id));
        map.insert("owner_user_id".to_owned(), json!(self.owner_user_id));
        map.insert("state".to_owned(), json!(self.state));
        map.insert("redirect_uri".to_owned(), json!(self.redirect_uri));
        map.insert(
            "pkce".to_owned(),
            json!({"code_verifier": self.code_verifier}),
        );
        map
    }

    fn public_projection(&self) -> Value {
        json!({
            "flow_id": self.flow_id,
            "provider": self.provider,
            "status": self.status,
            "active": matches!(self.status.as_str(), "started" | "waiting_callback" | "exchanging"),
            "auth_url": self.auth_url,
            "redirect_mode": self.redirect_mode,
            "callback_port": self.callback_port,
            "exchange": self.exchange,
            "error": self.error,
            "account_id": self.account_id,
        })
    }
}

impl OAuthFlows {
    pub(crate) fn status_projection(&self, owner: i64, provider: &str) -> Option<Value> {
        let mut store = self.inner.lock().ok()?;
        let flow_id = store
            .by_owner_provider
            .get(&(owner, provider.to_owned()))?
            .clone();
        let now = now_seconds();
        let expired = store
            .by_id
            .get(&flow_id)
            .is_some_and(|flow| now - flow.created_at > CODEX_DEVICE_FLOW_TIMEOUT as f64);
        if expired {
            store.by_id.remove(&flow_id);
            store
                .by_owner_provider
                .remove(&(owner, provider.to_owned()));
            return None;
        }
        let flow = store.by_id.get(&flow_id)?;
        matches!(
            flow.status.as_str(),
            "started" | "waiting_callback" | "exchanging"
        )
        .then(|| flow.public_projection())
    }

    pub(crate) fn get_flow_for_owner(&self, owner: i64, flow_id: &str) -> Option<Value> {
        let store = self.inner.lock().ok()?;
        let flow = store.by_id.get(flow_id)?;
        (flow.owner_user_id == owner).then(|| flow.public_projection())
    }

    pub(crate) fn cancel(&self, owner: i64, provider: &str) {
        if let Ok(mut store) = self.inner.lock() {
            if let Some(id) = store
                .by_owner_provider
                .remove(&(owner, provider.to_owned()))
            {
                if let Some(mut flow) = store.by_id.remove(&id) {
                    if let Some(cancel) = flow.relay_cancel.take() {
                        let _ = cancel.send(());
                    }
                }
            }
        }
    }

    fn insert(&self, flow: ActiveFlow) {
        if let Ok(mut store) = self.inner.lock() {
            let key = (flow.owner_user_id, flow.provider.clone());
            if let Some(prev_id) = store.by_owner_provider.insert(key, flow.flow_id.clone()) {
                if let Some(mut prev) = store.by_id.remove(&prev_id) {
                    if let Some(cancel) = prev.relay_cancel.take() {
                        let _ = cancel.send(());
                    }
                }
            }
            store.by_id.insert(flow.flow_id.clone(), flow);
        }
    }
}

pub(crate) fn shared_codex_reuse_supported(routes: &NativeRoutes, ctx: &AuthContext) -> bool {
    super::oauth::can_use_host_oauth_files(routes, ctx)
        && std::env::var("TOFU_CODEX_SHARED_LOGIN").as_deref() != Ok("0")
}

fn local_codex_env() -> Option<(Option<String>, String, Option<u32>)> {
    let home = std::env::var("HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    let codex_home = std::env::var("CODEX_HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    #[cfg(unix)]
    let uid = Some(rustix::process::getuid().as_raw());
    #[cfg(not(unix))]
    let uid = None;
    Some((codex_home, home, uid))
}

fn shared_codex_enabled(config: &Path) -> bool {
    std::fs::symlink_metadata(config.join("oauth/codex.json.shared-disabled"))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Check if a saved `codex.json` is a shared local reference owned by `owner`.
pub(crate) fn is_owned_shared_codex_record(record: &Value, owner: i64) -> bool {
    let reference = &record["codex_shared_reference"];
    if reference.is_null() {
        return false;
    }
    let checked = codex_shared_validate_reference(reference, Some(owner));
    checked["ok"] == true
        && validate_native_codex_source(Some(record), owner, "", None, true).is_ok()
}

/// Read the active host Codex status (both service-owned `tofu` records and
/// verified `local_codex` shared references).
pub(crate) fn read_host_codex_status_sync(config: &Path, owner: i64) -> Option<Value> {
    let now = now_seconds();
    // 1. Check for a verified local shared reference first.
    if shared_codex_enabled(config) {
        if let Ok(Some(bytes)) = read_codex_login_witness(config) {
            if let Ok(stored) = serde_json::from_slice::<Value>(&bytes) {
                let reference = &stored["codex_shared_reference"];
                if !reference.is_null() {
                    let checked = codex_shared_validate_reference(reference, Some(owner));
                    if checked["ok"] == true
                        && checked["kind"] == "local"
                        && validate_native_codex_source(Some(&stored), owner, "", None, true)
                            .is_ok()
                    {
                        let account = checked["account"].as_str().unwrap_or("");
                        let (codex_home, home_dir, uid) = local_codex_env()?;
                        let snapshot = codex_read_file_login(
                            account,
                            codex_home.as_deref(),
                            &home_dir,
                            None,
                            false,
                            uid,
                            cfg!(windows),
                            now,
                        );
                        let issue = snapshot["shared_login_issue"].as_str().unwrap_or("");
                        let mut status = super::oauth_ext::unauthenticated_provider_status("codex");
                        if issue.is_empty() {
                            let expire = snapshot["expire"].as_f64().unwrap_or(0.0);
                            let mut tok = snapshot.as_object().cloned().unwrap_or_default();
                            tok.insert("credential_source".to_owned(), json!("local_codex"));
                            let provider_fields = Map::from_iter([
                                ("logged_in".to_owned(), Value::Bool(true)),
                                ("expires_at".to_owned(), json!(expire)),
                            ]);
                            if let Value::Object(projection) = project_oauth_status(
                                "codex",
                                None,
                                Some(&tok),
                                &provider_fields,
                                now,
                            ) {
                                if let Some(obj) = status.as_object_mut() {
                                    obj.extend(projection);
                                    obj.insert(
                                        "credential_source".to_owned(),
                                        json!("local_codex"),
                                    );
                                    obj.insert("account_id".to_owned(), json!(account));
                                }
                            }
                            return Some(status);
                        } else if issue == "codex_access_expired" {
                            if let Some(obj) = status.as_object_mut() {
                                obj.insert("authenticated".to_owned(), Value::Bool(false));
                                obj.insert("logged_in".to_owned(), Value::Bool(false));
                                obj.insert("access_token_expired".to_owned(), Value::Bool(true));
                                obj.insert("auth_issue".to_owned(), json!(issue));
                                obj.insert("credential_source".to_owned(), json!("local_codex"));
                                obj.insert(
                                    "email".to_owned(),
                                    stored.get("email").cloned().unwrap_or(Value::Null),
                                );
                                obj.insert(
                                    "error".to_owned(),
                                    json!("Local Codex session expired — run `codex login` or sign in here"),
                                );
                            }
                            return Some(status);
                        } else if issue == "account_changed" {
                            if let Some(obj) = status.as_object_mut() {
                                obj.insert("authenticated".to_owned(), Value::Bool(false));
                                obj.insert("logged_in".to_owned(), Value::Bool(false));
                                obj.insert("auth_issue".to_owned(), json!(issue));
                                obj.insert("credential_source".to_owned(), json!("local_codex"));
                                obj.insert(
                                    "email".to_owned(),
                                    stored.get("email").cloned().unwrap_or(Value::Null),
                                );
                                obj.insert(
                                    "error".to_owned(),
                                    json!("Local Codex CLI switched accounts — click Reuse local Codex login or sign in again"),
                                );
                            }
                            return Some(status);
                        }
                    }
                    return None;
                }
            }
        }
    }

    // 2. Service-owned Codex record (`credential_source: "tofu"`).
    let (mut stored, proof) = read_owned_codex_record(config, owner, "", Some(owner))?;
    let expiry = codex_snapshot_expiry(&stored, &proof)?;
    if expiry <= 0.0 {
        return None;
    }
    let stored_obj = stored.as_object_mut()?;
    stored_obj.insert("expire".to_owned(), json!(expiry));
    let provider_fields = Map::from_iter([
        ("logged_in".to_owned(), Value::Bool(true)),
        ("expires_at".to_owned(), json!(expiry)),
    ]);
    let mut status = super::oauth_ext::unauthenticated_provider_status("codex");
    let Value::Object(projection) =
        project_oauth_status("codex", None, Some(stored_obj), &provider_fields, now)
    else {
        return None;
    };
    status.as_object_mut()?.extend(projection);
    Some(status)
}

/// Returns true if the owner currently has a usable (valid or refreshable) Codex login.
pub(crate) fn host_codex_is_usable_sync(config: &Path, owner: i64) -> bool {
    let Some(status) = read_host_codex_status_sync(config, owner) else {
        return false;
    };
    if status["refresh_invalidated"] == true {
        return false;
    }
    if status["authenticated"] == true {
        return true;
    }
    false
}

/// Inspect the owner's `model_routing` document and return `(provider_ready, model_ids)`
/// for an OAuth subscription provider (`codex` -> `oauth_codex`, `claude` -> `oauth_claude`).
pub(crate) fn routing_provider_readiness(
    document: &Map<String, Value>,
    provider: &str,
) -> (bool, Vec<String>) {
    let provider_id = match provider {
        "codex" => "oauth_codex",
        "claude" => "oauth_claude",
        "kimi" => "oauth_kimi",
        _ => return (false, Vec::new()),
    };
    let access_ids: HashSet<&str> = document
        .get("provider_accesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|a| {
            a.get("provider_id").and_then(Value::as_str) == Some(provider_id)
                && a.get("enabled").and_then(Value::as_bool).unwrap_or(true)
        })
        .filter_map(|a| a.get("provider_access_id").and_then(Value::as_str))
        .collect();
    if access_ids.is_empty() {
        return (false, Vec::new());
    }
    let supplied_offerings: HashSet<&str> = document
        .get("deployments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| d.get("offering_id").and_then(Value::as_str))
        .collect();
    let mut model_ids = Vec::new();
    let mut seen = HashSet::new();
    for offering in document
        .get("offerings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        let Some(aid) = offering.get("provider_access_id").and_then(Value::as_str) else {
            continue;
        };
        if !access_ids.contains(aid) {
            continue;
        }
        if offering.get("enabled").and_then(Value::as_bool) == Some(false)
            || offering.get("stale").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(oid) = offering.get("offering_id").and_then(Value::as_str) else {
            continue;
        };
        if !supplied_offerings.contains(oid) {
            continue;
        }
        let mid = offering
            .get("model")
            .and_then(|m| m.get("model_id"))
            .and_then(Value::as_str)
            .or_else(|| offering.get("pending_model_id").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        if !mid.is_empty() && seen.insert(mid.to_owned()) {
            model_ids.push(mid.to_owned());
        }
    }
    (!model_ids.is_empty(), model_ids)
}

/// Start a browser OAuth PKCE flow and bind its loopback callback relay when available.
pub(crate) async fn start_browser_login(
    routes: &NativeRoutes,
    owner: i64,
    provider: &str,
    requested_mode: Option<&str>,
    account_id: Option<String>,
    reauth: bool,
) -> Result<Value, (StatusCode, Value)> {
    let want_manual = requested_mode == Some("manual");
    let built = match provider {
        "codex" => codex_build_auth_url(),
        "claude" => claude_build_auth_url(!want_manual),
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "provider must be codex or claude"}),
            ))
        }
    }
    .map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok": false, "error": err.message()}),
        )
    })?;

    let flow_id = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_seconds() as u128));
    let state = built["state"].as_str().unwrap_or("").to_owned();
    let code_verifier = built["pkce"]["code_verifier"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let auth_url = built["auth_url"].as_str().unwrap_or("").to_owned();
    let callback_port =
        built["callback_port"]
            .as_u64()
            .map(|p| p as u16)
            .unwrap_or(if provider == "claude" {
                CLAUDE_CALLBACK_PORT
            } else {
                CODEX_CALLBACK_PORT
            });
    let redirect_uri = built["redirect_uri"]
        .as_str()
        .or_else(|| built["exchange"]["redirect_uri"].as_str())
        .unwrap_or("")
        .to_owned();
    let exchange = built["exchange"].clone();

    let (redirect_mode, relay_cancel) = if want_manual {
        ("manual".to_owned(), None)
    } else {
        match spawn_loopback_relay(callback_port, provider.to_owned(), state.clone()).await {
            Some(cancel) => ("relay".to_owned(), Some(cancel)),
            None => ("manual".to_owned(), None),
        }
    };

    // If Claude requested loopback relay but binding port 54545 failed, rebuild
    // with the console callback URL so manual copy/paste always works.
    let (auth_url, state, code_verifier, redirect_uri, exchange) =
        if provider == "claude" && redirect_mode == "manual" && !want_manual {
            if let Ok(manual_built) = claude_build_auth_url(false) {
                (
                    manual_built["auth_url"].as_str().unwrap_or("").to_owned(),
                    manual_built["state"].as_str().unwrap_or("").to_owned(),
                    manual_built["pkce"]["code_verifier"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    manual_built["redirect_uri"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    manual_built["exchange"].clone(),
                )
            } else {
                (auth_url, state, code_verifier, redirect_uri, exchange)
            }
        } else {
            (auth_url, state, code_verifier, redirect_uri, exchange)
        };

    let flow = ActiveFlow {
        flow_id: flow_id.clone(),
        owner_user_id: owner,
        provider: provider.to_owned(),
        state: state.clone(),
        code_verifier,
        redirect_uri: redirect_uri.clone(),
        callback_port,
        redirect_mode: redirect_mode.clone(),
        auth_url: auth_url.clone(),
        exchange: exchange.clone(),
        created_at: now_seconds(),
        status: "waiting_callback".to_owned(),
        error: None,
        account_id,
        reauth,
        relay_cancel,
    };
    routes.oauth_flows.insert(flow);

    Ok(json!({
        "ok": true,
        "status": "started",
        "flow_id": flow_id,
        "provider": provider,
        "state": state,
        "auth_url": auth_url,
        "authorize_url": auth_url,
        "callback_port": callback_port,
        "redirect_mode": redirect_mode,
        "redirect_uri": redirect_uri,
        "exchange": exchange,
    }))
}

async fn spawn_loopback_relay(
    port: u16,
    provider: String,
    expected_state: String,
) -> Option<oneshot::Sender<()>> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.ok()?;
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    crate::spawn_task(async move {
        let lifetime = Duration::from_secs(CODEX_DEVICE_FLOW_TIMEOUT as u64);
        let _ = tokio::time::timeout(lifetime, async {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else { break };
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        if n == 0 { continue; }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let req_path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if req_path.starts_with("/favicon") {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            continue;
                        }
                        let rendered = render_relay_html(&provider, req_path, &expected_state);
                        let html = rendered["html"].as_str().unwrap_or("");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                        if rendered["outcome"] == "ok" {
                            break;
                        }
                    }
                }
            }
        })
        .await;
    });
    Some(cancel_tx)
}

/// Reuse the host's local `~/.codex/auth.json` login without copying borrowed tokens.
pub(crate) async fn reuse_local_codex_login(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    ctx: &AuthContext,
) -> Result<Value, (StatusCode, Value)> {
    if !shared_codex_reuse_supported(routes, ctx) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "status": "error",
                "auth_issue": "codex_shared_unavailable",
                "error": "Shared local Codex login is not enabled on this host.",
            }),
        ));
    }
    let config = routes.config_dir();
    if !shared_codex_enabled(&config) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "status": "error",
                "auth_issue": "codex_shared_unavailable",
                "error": "Shared local Codex login is disabled.",
            }),
        ));
    }
    let Some((codex_home, home_dir, uid)) = local_codex_env() else {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "status": "error",
                "auth_issue": "codex_not_signed_in",
                "error": "Local Codex home directory is unavailable.",
            }),
        ));
    };
    let now = now_seconds();
    let snapshot = crate::spawn_blocking(move || {
        codex_read_file_login(
            "",
            codex_home.as_deref(),
            &home_dir,
            None,
            false,
            uid,
            cfg!(windows),
            now,
        )
    })
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"ok": false, "status": "error", "auth_issue": "codex_credentials_unreadable"}),
        )
    })?;

    let issue = snapshot["shared_login_issue"].as_str().unwrap_or("");
    if !issue.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "status": "error",
                "auth_issue": issue,
                "error": format!("Local Codex login unavailable: {issue}"),
            }),
        ));
    }

    let account_id = snapshot["account_id"].as_str().unwrap_or("").to_owned();
    let email = snapshot["email"].as_str().unwrap_or("").to_owned();
    let plan_type = snapshot["plan_type"].as_str().unwrap_or("").to_owned();
    let expire = snapshot["expire"].as_f64().unwrap_or(0.0);

    let reference_record = json!({
        "type": "codex",
        "owner_user_id": owner,
        "tenant_id": "",
        "account_id": account_id,
        "email": email,
        "plan_type": plan_type,
        "credential_source": "local_codex",
        "codex_shared_reference": {
            "kind": "local",
            "owner_user_id": owner,
            "tenant_id": "",
            "account_id": account_id,
        },
    });
    let write_config = config.clone();
    let write_record = reference_record.clone();
    crate::spawn_blocking(move || {
        let directory = write_config.join("oauth");
        std::fs::create_dir_all(&directory).ok()?;
        let _refresh = oauth_codex_store::lock_file(&directory.join("codex.json.refresh.lock"))?;
        let _record = oauth_codex_store::lock_file(&directory.join("codex.json.lock"))?;
        oauth_codex_store::write_shared_reference(&directory, &write_record, now)
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "ok": false,
                "status": "error",
                "auth_issue": "codex_credentials_unreadable",
                "error": "Could not persist local Codex login reference.",
            }),
        )
    })?;

    // Cancel any in-flight device or browser login now that shared login is bound.
    routes.oauth_device.cancel();
    routes.oauth_flows.cancel(owner, "codex");
    routes.oauth_live_quota.invalidate(owner, "codex");

    // Delete any stale owned `oauth_token:codex` secret so host status reads the shared reference.
    delete_legacy_oauth_secret(routes, owner, tenant_id, "codex").await;

    let (provider_ready, model_ids) = sync_oauth_provider_in_routing(
        routes,
        owner,
        tenant_id,
        "codex",
        &snapshot,
        "local_codex",
        "local_cli",
        None,
        false,
    )
    .await;

    Ok(json!({
        "ok": true,
        "status": "success",
        "authenticated": true,
        "logged_in": true,
        "provider": "codex",
        "credential_source": "local_codex",
        "email": email,
        "account_id": account_id,
        "expire": expire,
        "expires_at": expire,
        "provider_ready": provider_ready,
        "model_count": model_ids.len(),
        "model_ids": model_ids,
        "shared_login_reuse_supported": true,
    }))
}

/// Complete an OAuth authorization callback by exchanging the code for tokens
/// and persisting both the host token record and owner `model_routing` supply.
pub(crate) async fn complete_callback(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    ctx: &AuthContext,
    provider_hint: &str,
    raw_code: &str,
    raw_state: &str,
    manual: bool,
    flow_id_hint: Option<&str>,
) -> Result<Value, (StatusCode, Value)> {
    let parsed_input = parse_callback_input(raw_code);
    if let Some(err) = parsed_input["error"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        let desc = parsed_input["error_description"].as_str().unwrap_or(err);
        return Err((
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "status": "error", "error": format!("{err}: {desc}")}),
        ));
    }
    let code = parsed_input["code"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    let state = if !raw_state.trim().is_empty() {
        raw_state.trim().to_owned()
    } else {
        parsed_input["state"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_owned()
    };

    // Locate the matching active flow by flow_id, state, or (owner, provider).
    let (flow_id, provider, flow_map, account_id, reauth) = {
        let mut store = routes.oauth_flows.inner.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"ok": false, "error": "OAuth flow lock poisoned"}),
            )
        })?;
        let located_id = flow_id_hint
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                if !state.is_empty() {
                    store
                        .by_id
                        .values()
                        .find(|f| f.owner_user_id == owner && f.state == state)
                        .map(|f| f.flow_id.clone())
                } else {
                    None
                }
            })
            .or_else(|| {
                if !provider_hint.is_empty() {
                    store
                        .by_owner_provider
                        .get(&(owner, provider_hint.to_owned()))
                        .cloned()
                } else {
                    None
                }
            });
        let Some(fid) = located_id else {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({
                    "ok": false,
                    "status": "error",
                    "error": "No active OAuth flow found. Please start a new login first.",
                }),
            ));
        };
        let Some(flow) = store.by_id.get_mut(&fid) else {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({
                    "ok": false,
                    "status": "error",
                    "error": "No active OAuth flow found. Please start a new login first.",
                }),
            ));
        };
        if flow.owner_user_id != owner {
            return Err((
                StatusCode::FORBIDDEN,
                json!({"ok": false, "status": "error", "error": "OAuth state owner mismatch"}),
            ));
        }
        let map = flow.as_validation_map();
        let validation = validate_callback_exchange(Some(&map), &code, &state, owner, manual);
        if validation["ok"] != true {
            let err_msg = validation["error"]
                .as_str()
                .unwrap_or("Invalid OAuth callback")
                .to_owned();
            if validation["mark_error"] == true {
                flow.status = "error".to_owned();
                flow.error = Some(err_msg.clone());
            }
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "status": "error", "error": err_msg}),
            ));
        }
        flow.status = "exchanging".to_owned();
        if let Some(cancel) = flow.relay_cancel.take() {
            let _ = cancel.send(());
        }
        (
            fid,
            flow.provider.clone(),
            map,
            flow.account_id.clone(),
            flow.reauth,
        )
    };

    let code_verifier = flow_map["pkce"]["code_verifier"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let redirect_uri = flow_map["redirect_uri"].as_str().unwrap_or("").to_owned();
    let resolved_state = if state.is_empty() {
        flow_map["state"].as_str().unwrap_or("").to_owned()
    } else {
        state
    };

    let Some(execution) = routes.task_execution().cloned() else {
        routes.oauth_flows.cancel(owner, &provider);
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "ok": false,
                "status": "error",
                "status_code": 0,
                "error": "Outbound subscription exchange transport is unavailable.",
            }),
        ));
    };

    let request = match provider.as_str() {
        "codex" => {
            let form = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("grant_type", "authorization_code")
                .append_pair("code", &code)
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("client_id", CODEX_CLIENT_ID)
                .append_pair("code_verifier", &code_verifier)
                .finish()
                .into_bytes();
            OAuthTokenExchangeRequest::CodexForm { form }
        }
        "claude" => {
            let body = serde_json::to_vec(&json!({
                "grant_type": "authorization_code",
                "code": code,
                "state": resolved_state,
                "client_id": CLAUDE_CLIENT_ID,
                "redirect_uri": redirect_uri,
                "code_verifier": code_verifier,
            }))
            .unwrap_or_default();
            OAuthTokenExchangeRequest::ClaudeJson { body }
        }
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "Unsupported OAuth provider"}),
            ))
        }
    };

    let exchange_result = execution.oauth_token_exchange(owner, request).await;
    let (http_status, data) = match exchange_result {
        Ok(pair) => pair,
        Err(status) => {
            if let Ok(mut store) = routes.oauth_flows.inner.lock() {
                if let Some(f) = store.by_id.get_mut(&flow_id) {
                    f.status = "error".to_owned();
                    f.error = Some(format!("Token exchange network error ({status})"));
                }
            }
            return Err((
                StatusCode::BAD_GATEWAY,
                json!({
                    "ok": false,
                    "status": "error",
                    "status_code": 0,
                    "error": explain_exchange_failure(0, "", &provider),
                }),
            ));
        }
    };

    if !http_status.is_success() {
        let code_i64 = i64::from(http_status.as_u16());
        let msg = explain_exchange_failure(code_i64, &data.to_string(), &provider);
        if let Ok(mut store) = routes.oauth_flows.inner.lock() {
            if let Some(f) = store.by_id.get_mut(&flow_id) {
                f.status = "error".to_owned();
                f.error = Some(msg.clone());
            }
        }
        let resp_status = if http_status == StatusCode::FORBIDDEN {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_GATEWAY
        };
        return Err((
            resp_status,
            json!({
                "ok": false,
                "status": "error",
                "status_code": http_status.as_u16(),
                "error": msg,
            }),
        ));
    }

    let persisted = persist_exchanged_token(
        routes,
        owner,
        tenant_id,
        ctx,
        &provider,
        &data,
        false,
        i64::from(http_status.as_u16()),
        account_id.as_deref(),
        reauth,
    )
    .await?;

    if let Ok(mut store) = routes.oauth_flows.inner.lock() {
        if let Some(f) = store.by_id.get_mut(&flow_id) {
            f.status = "success".to_owned();
            f.error = None;
        }
    }
    Ok(persisted)
}

/// Normalize, persist, and provision a token response from either server-side
/// code exchange or browser-side token relay (`/api/oauth/store-token`).
pub(crate) async fn persist_exchanged_token(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    ctx: &AuthContext,
    provider: &str,
    raw_token_payload: &Value,
    from_browser: bool,
    status_code: i64,
    account_id_override: Option<&str>,
    reauth: bool,
) -> Result<Value, (StatusCode, Value)> {
    let now = now_seconds();
    let mut record = match provider {
        "codex" => build_codex_token_data(raw_token_payload, now, from_browser, status_code),
        "claude" => build_claude_token_data(raw_token_payload, now, from_browser, status_code),
        _ => {
            let access = raw_token_payload
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if access.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "error": "access_token is required"}),
                ));
            }
            Ok(json!({
                "type": provider,
                "provider": provider,
                "access_token": access,
                "refresh_token": raw_token_payload.get("refresh_token").and_then(Value::as_str).unwrap_or(""),
                "expire": now + 3600.0,
            }))
        }
    }
    .map_err(|err| {
        (
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "status": "error", "error": err.message()}),
        )
    })?;

    record["owner_user_id"] = json!(owner);
    record["credential_source"] = json!("tofu");

    // 1. Persist to personal host token file when allowed (e.g. `data/config/oauth/codex.json`).
    if super::oauth::can_use_host_oauth_files(routes, ctx) {
        let config = routes.config_dir();
        let prov = provider.to_owned();
        let rec = record.clone();
        let _ = crate::spawn_blocking(move || {
            let directory = config.join("oauth");
            std::fs::create_dir_all(&directory).ok()?;
            let _refresh =
                oauth_codex_store::lock_file(&directory.join(format!("{prov}.json.refresh.lock")))?;
            let _record =
                oauth_codex_store::lock_file(&directory.join(format!("{prov}.json.lock")))?;
            oauth_codex_store::write_provider_record(&directory, &prov, &rec, now)
        })
        .await;
    }

    // 2. Persist legacy `oauth_token:<provider>` secret in `model_routing.secret.put`.
    let legacy_ref = super::oauth_ext::oauth_token_secret_reference(provider);
    if let Err(msg) = seal_and_put_secret(routes, owner, tenant_id, &legacy_ref, &record).await {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": msg}),
        ));
    }

    // 3. Provision/update the `oauth_<provider>` supply & credential in `model_routing`.
    let (provider_ready, model_ids) = sync_oauth_provider_in_routing(
        routes,
        owner,
        tenant_id,
        provider,
        &record,
        "tofu",
        "browser",
        account_id_override,
        reauth,
    )
    .await;

    let email = record["email"].as_str().unwrap_or("");
    let expire = record["expire"].as_f64().unwrap_or(0.0);
    Ok(json!({
        "ok": true,
        "stored": true,
        "status": "success",
        "authenticated": true,
        "logged_in": true,
        "provider": provider,
        "credential_source": "tofu",
        "email": if email.is_empty() { Value::Null } else { json!(email) },
        "account_id": record.get("account_id").cloned().unwrap_or(Value::Null),
        "expire": expire,
        "expires_at": expire,
        "provider_ready": provider_ready,
        "model_count": model_ids.len(),
        "model_ids": model_ids,
    }))
}

async fn seal_and_put_secret_with_store(
    store: &RouteStore,
    config_dir: &Path,
    owner: i64,
    tenant_id: &str,
    secret_ref: &str,
    secret_doc: &Value,
) -> Result<(), String> {
    let payload_text = secret_doc.to_string();
    let hint_src = secret_doc
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| secret_doc.get("account_id").and_then(Value::as_str))
        .unwrap_or("oauth");
    let key_hint = super::fernet::secret_hint(hint_src);
    let config_dir_owned = config_dir.to_path_buf();
    let seal_ref = secret_ref.to_owned();
    let ciphertext = crate::spawn_blocking(move || {
        super::fernet::seal_bound_secret(
            &config_dir_owned,
            &payload_text,
            super::providers::MODEL_ROUTING_SECRET_PURPOSE,
            owner,
            &seal_ref,
        )
    })
    .await
    .map_err(|_| "Could not encrypt OAuth token".to_owned())?
    .map_err(|_| "Could not encrypt OAuth token".to_owned())?;

    let mut put = model_routing_boundary(owner, tenant_id);
    put.insert("secret_reference".to_owned(), json!(secret_ref));
    put.insert("ciphertext".to_owned(), json!(ciphertext));
    put.insert("key_hint".to_owned(), json!(key_hint));
    put.insert("updated_at".to_owned(), json!(now_seconds()));
    let suffix = random_hex(12).unwrap_or_else(|_| "0".to_owned());
    store
        .command(
            "model_routing.secret.put",
            put,
            Some(format!("oauth.token.put:{owner}:{secret_ref}:{suffix}")),
        )
        .await
        .map_err(|err| err.message)?;
    super::fernet::mark_model_routing_secrets_changed_async(config_dir, owner).await;
    Ok(())
}

pub(super) fn oauth_record_is_borrowed(record: &Map<String, Value>) -> bool {
    record
        .get("codex_shared_reference")
        .is_some_and(|v| !v.is_null())
        || matches!(
            record.get("credential_source").and_then(Value::as_str),
            Some("local_codex" | "desktop_codex")
        )
}

fn oauth_access_token_str(record: &Map<String, Value>) -> &str {
    record
        .get("access_token")
        .or_else(|| record.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn oauth_refresh_token_str(record: &Map<String, Value>) -> &str {
    record
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn flag_is_set(record: &Map<String, Value>, key: &str) -> bool {
    record
        .get(key)
        .is_some_and(|v| !v.is_null() && v.as_f64() != Some(0.0) && v.as_bool() != Some(false))
}

pub(super) fn oauth_record_expiry(record: &Map<String, Value>, provider: &str) -> f64 {
    let stored = token_expiry(record);
    if provider == "codex" {
        let access = oauth_access_token_str(record);
        if !access.is_empty() {
            if let Some(jwt) = decode_jwt_exp(access).filter(|f| f.is_finite() && *f > 0.0) {
                return if stored > 0.0 { stored.min(jwt) } else { jwt };
            }
        }
    }
    stored
}

pub(super) fn oauth_record_is_expired(
    record: &Map<String, Value>,
    provider: &str,
    now: f64,
) -> bool {
    if flag_is_set(record, "access_invalidated_at") {
        return true;
    }
    if oauth_access_token_str(record).is_empty() {
        return true;
    }
    let expiry = oauth_record_expiry(record, provider);
    expiry > 0.0 && now >= expiry
}

pub(super) fn oauth_record_needs_refresh(
    record: &Map<String, Value>,
    provider: &str,
    now: f64,
) -> bool {
    if flag_is_set(record, "access_invalidated_at") {
        return true;
    }
    if oauth_access_token_str(record).is_empty() {
        return true;
    }
    let expiry = oauth_record_expiry(record, provider);
    expiry > 0.0 && now >= expiry - TOKEN_REFRESH_BUFFER_SECS
}

type FrontRefreshScope = (i64, String, String, String);
type FrontRefreshLocks = HashMap<FrontRefreshScope, Arc<tokio::sync::Mutex<()>>>;

struct FrontRefreshGate {
    scope: FrontRefreshScope,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl FrontRefreshGate {
    fn locks() -> &'static Mutex<FrontRefreshLocks> {
        static ACTIVE: LazyLock<Mutex<FrontRefreshLocks>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &ACTIVE
    }

    fn for_scope(owner: i64, tenant: &str, provider: &str, secret_ref: Option<&str>) -> Self {
        let scope = (
            owner,
            tenant.to_owned(),
            provider.to_owned(),
            secret_ref.unwrap_or("__host__").to_owned(),
        );
        let mut active = Self::locks().lock().unwrap_or_else(PoisonError::into_inner);
        let lock = Arc::clone(active.entry(scope.clone()).or_default());
        Self { scope, lock }
    }
}

impl Drop for FrontRefreshGate {
    fn drop(&mut self) {
        let mut active = Self::locks().lock().unwrap_or_else(PoisonError::into_inner);
        if Arc::strong_count(&self.lock) == 2 {
            active.remove(&self.scope);
        }
    }
}

fn read_host_provider_map_sync(
    config: &Path,
    owner: i64,
    tenant: &str,
    provider: &str,
) -> Option<Map<String, Value>> {
    if provider == "codex" {
        let personal = (owner == PERSONAL_USER_ID && tenant.is_empty()).then_some(owner);
        let (stored, _) = read_owned_codex_record(config, owner, tenant, personal)?;
        return stored.as_object().cloned();
    }
    if !matches!(provider, "claude" | "kimi") {
        return None;
    }
    let path = config.join("oauth").join(format!("{provider}.json"));
    let text =
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let obj = val.as_object()?.clone();
    if oauth_record_is_borrowed(&obj) {
        return None;
    }
    if let Some(rec_owner) = obj.get("owner_user_id").and_then(Value::as_i64) {
        if rec_owner != owner {
            return None;
        }
    }
    Some(obj)
}

fn host_file_matches_account(existing: &Map<String, Value>, candidate_account_id: &str) -> bool {
    if oauth_record_is_borrowed(existing) {
        return false;
    }
    let existing_acct = existing
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    existing_acct.is_empty()
        || candidate_account_id.trim().is_empty()
        || existing_acct == candidate_account_id.trim()
}

/// Shared front-host OAuth refresh boundary for service-owned `codex` and `claude`
/// credentials. Reuses `TaskExecutionPort::oauth_token_exchange`, `tofu_oauth`
/// refresh/CAS helpers, `seal_and_put_secret`, and `oauth_codex_store` advisory
/// locks (`*.refresh.lock` before `*.lock`). Borrowed `local_codex` /
/// `desktop_codex` records (including `~/.codex/auth.json`) are never mutated.
/// Redacted OAuth/credential refresh-failure log line.
///
/// Carries only the provider id and a bounded error class. Refresh tokens,
/// access tokens, client secrets and raw upstream bodies are never logged.
pub(super) fn refresh_failure_log_line(provider: &str, error_class: &str) -> String {
    // Only identifier-shaped values reach the log: a provider id is
    // `[a-z0-9_-]`, an error class is a lowercase OAuth code (`invalid_grant`,
    // `http_400`). Anything else — a raw body, a bearer token, a secret — is
    // collapsed to `other` instead of being partially echoed.
    fn identifier(raw: &str, max: usize, allow_dash: bool) -> String {
        let trimmed = raw.trim();
        let shape_ok = !trimmed.is_empty()
            && trimmed.len() <= max
            && trimmed
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_lowercase());
        let chars_ok = trimmed.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || (allow_dash && b == b'-')
        });
        if shape_ok && chars_ok {
            trimmed.to_owned()
        } else {
            "other".to_owned()
        }
    }
    let provider = identifier(provider, 48, true);
    let class = identifier(error_class, 32, false);
    format!("[oauth] credential refresh failed provider={provider} error_class={class}")
}

pub(super) fn log_refresh_failure(provider: &str, error_class: &str) {
    eprintln!("{}", refresh_failure_log_line(provider, error_class));
}

pub(super) async fn refresh_service_oauth_token(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    provider: &str,
    secret_ref: Option<&str>,
    sync_host_file: bool,
    initial: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    if !matches!(provider, "codex" | "claude") {
        return None;
    }
    if oauth_record_is_borrowed(initial) || flag_is_set(initial, "refresh_invalidated_at") {
        return None;
    }
    if oauth_refresh_token_str(initial).is_empty() {
        return None;
    }
    let execution = routes.task_execution()?.clone();
    let gate = FrontRefreshGate::for_scope(owner, tenant, provider, secret_ref);
    let _in_proc = gate.lock.lock().await;

    let config_dir = routes.config_dir();
    let host_refresh_lock = if sync_host_file {
        let cfg = config_dir.clone();
        let prov = provider.to_owned();
        crate::spawn_blocking(move || {
            let dir = cfg.join("oauth");
            if !dir.join(format!("{prov}.json")).is_file() {
                return None;
            }
            oauth_codex_store::lock_file(&dir.join(format!("{prov}.json.refresh.lock")))
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    let now = now_seconds();
    // Re-read authoritative state after acquiring locks so followers reuse a
    // concurrent refresh without issuing duplicate token-endpoint calls.
    let current = if let Some(reference) = secret_ref {
        match super::oauth_live_quota::read_stored_oauth_secret_json(
            routes, owner, tenant, reference,
        )
        .await
        {
            Some(latest) => latest,
            None => initial.clone(),
        }
    } else if sync_host_file {
        let cfg = config_dir.clone();
        let t = tenant.to_owned();
        let p = provider.to_owned();
        crate::spawn_blocking(move || read_host_provider_map_sync(&cfg, owner, &t, &p))
            .await
            .ok()
            .flatten()?
    } else {
        initial.clone()
    };

    if oauth_record_is_borrowed(&current) {
        drop(host_refresh_lock);
        return None;
    }
    if !oauth_record_needs_refresh(&current, provider, now) {
        drop(host_refresh_lock);
        return Some(current);
    }
    if flag_is_set(&current, "refresh_invalidated_at") {
        drop(host_refresh_lock);
        return None;
    }
    let failed_rt = oauth_refresh_token_str(&current).to_owned();
    if failed_rt.is_empty() {
        drop(host_refresh_lock);
        return None;
    }

    let request = match provider {
        "codex" => {
            let client_id = current
                .get("client_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(CODEX_CLIENT_ID);
            let form = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("grant_type", "refresh_token")
                .append_pair("refresh_token", &failed_rt)
                .append_pair("client_id", client_id)
                .finish()
                .into_bytes();
            OAuthTokenExchangeRequest::CodexForm { form }
        }
        "claude" => {
            let client_id = current
                .get("client_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(CLAUDE_CLIENT_ID);
            let mut body_obj = json!({
                "grant_type": "refresh_token",
                "refresh_token": failed_rt,
                "client_id": client_id,
            });
            if let Some(cs) = current
                .get("client_secret")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                body_obj["client_secret"] = json!(cs);
            }
            OAuthTokenExchangeRequest::ClaudeJson {
                body: serde_json::to_vec(&body_obj).unwrap_or_default(),
            }
        }
        _ => {
            drop(host_refresh_lock);
            return None;
        }
    };

    let (status, payload) = match execution.oauth_token_exchange(owner, request).await {
        Ok(reply) => reply,
        Err(_) => {
            log_refresh_failure(provider, "transport_error");
            drop(host_refresh_lock);
            return None;
        }
    };
    let done_now = now_seconds();

    if status == StatusCode::OK {
        let mut applied = match provider {
            "codex" => {
                let claims =
                    parse_codex_jwt_claims(payload["id_token"].as_str().unwrap_or(""), false);
                codex_apply_refresh_success(
                    payload.as_object()?,
                    Some(&current),
                    &failed_rt,
                    &claims.email,
                    &claims.account_id,
                    &claims.plan_type,
                    done_now,
                )
            }
            "claude" => claude_apply_refresh_success(
                payload.as_object()?,
                Some(&current),
                &failed_rt,
                done_now,
            ),
            _ => return None,
        };
        if applied.get("ok").and_then(Value::as_bool) != Some(true) {
            log_refresh_failure(provider, "refresh_payload_rejected");
            drop(host_refresh_lock);
            return None;
        }
        let mut updated_val = applied["stored"].take();
        if let Some(obj) = updated_val.as_object_mut() {
            obj.remove("access_invalidated_at");
            obj.remove("refresh_invalidated_at");
            obj.remove("refresh_invalidated_reason");
            if provider == "codex"
                && obj
                    .get("account_id")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.trim().is_empty())
            {
                let derived = codex_access_token_account_id(oauth_access_token_str(obj));
                if !derived.is_empty() {
                    obj.insert("account_id".to_owned(), Value::String(derived));
                }
            }
            if oauth_record_expiry(obj, provider) <= 0.0 && provider == "codex" {
                if let Some(jwt_exp) = decode_jwt_exp(oauth_access_token_str(obj)) {
                    obj.insert("expire".to_owned(), json!(jwt_exp));
                }
            }
        }
        let updated_map = updated_val.as_object()?.clone();
        if let Some(reference) = secret_ref {
            let _ = seal_and_put_secret(routes, owner, tenant, reference, &updated_val).await;
        }
        if sync_host_file {
            let cfg = config_dir.clone();
            let prov = provider.to_owned();
            let t = tenant.to_owned();
            let write_val = updated_val.clone();
            let acct_id = updated_map
                .get("account_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let _ = crate::spawn_blocking(move || {
                let directory = cfg.join("oauth");
                if !directory.join(format!("{prov}.json")).is_file() {
                    return None;
                }
                let _record_lock =
                    oauth_codex_store::lock_file(&directory.join(format!("{prov}.json.lock")))?;
                let existing = read_host_provider_map_sync(&cfg, owner, &t, &prov)?;
                if !host_file_matches_account(&existing, &acct_id) {
                    return None;
                }
                if prov == "codex" {
                    let personal = (owner == PERSONAL_USER_ID && t.is_empty()).then_some(owner);
                    let mut candidate = existing.clone();
                    for key in [
                        "access_token",
                        "refresh_token",
                        "id_token",
                        "expire",
                        "expires_in",
                        "last_refresh",
                        "email",
                        "account_id",
                        "plan_type",
                    ] {
                        if let Some(val) = write_val.get(key) {
                            if matches!(key, "refresh_token" | "id_token")
                                && val.as_str().is_none_or(|s| s.trim().is_empty())
                            {
                                continue;
                            }
                            candidate.insert(key.to_owned(), val.clone());
                        }
                    }
                    candidate.remove("access_invalidated_at");
                    candidate.remove("refresh_invalidated_at");
                    candidate.remove("refresh_invalidated_reason");
                    let merged_val = Value::Object(candidate);
                    let _ = owned_codex_snapshot(&merged_val, owner, &t, personal)?;
                    return oauth_codex_store::write_provider_record(
                        &directory,
                        &prov,
                        &merged_val,
                        done_now,
                    );
                }
                let mut merged = existing;
                for key in [
                    "access_token",
                    "refresh_token",
                    "id_token",
                    "expire",
                    "expires_in",
                    "last_refresh",
                    "email",
                    "account_id",
                    "plan_type",
                ] {
                    if let Some(val) = write_val.get(key) {
                        if matches!(key, "refresh_token" | "id_token")
                            && val.as_str().is_none_or(|s| s.trim().is_empty())
                        {
                            continue;
                        }
                        merged.insert(key.to_owned(), val.clone());
                    }
                }
                merged.remove("access_invalidated_at");
                merged.remove("refresh_invalidated_at");
                merged.remove("refresh_invalidated_reason");
                oauth_codex_store::write_provider_record(
                    &directory,
                    &prov,
                    &Value::Object(merged),
                    done_now,
                )
            })
            .await;
        }
        drop(host_refresh_lock);
        return Some(updated_map);
    }

    let err_code = codex_refresh_error_code(Some(&payload));
    let error_class = if err_code.is_empty() {
        format!("http_{}", status.as_u16())
    } else {
        err_code.clone()
    };
    log_refresh_failure(provider, &error_class);
    let is_terminal = status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
        || is_terminal_codex_refresh_error(&err_code)
        || matches!(err_code.as_str(), "unauthorized_client" | "access_denied");
    if is_terminal {
        let reason = if err_code.is_empty() {
            format!("http_{}", status.as_u16())
        } else {
            err_code
        };
        // CAS re-read: preserve and return a concurrently rotated refresh_token
        // instead of wiping it.
        if let Some(reference) = secret_ref {
            if let Some(latest) = super::oauth_live_quota::read_stored_oauth_secret_json(
                routes, owner, tenant, reference,
            )
            .await
            {
                let latest_rt = oauth_refresh_token_str(&latest);
                if !latest_rt.is_empty() && latest_rt != failed_rt {
                    drop(host_refresh_lock);
                    return (!oauth_record_is_expired(&latest, provider, done_now))
                        .then_some(latest);
                }
            }
        }
        if sync_host_file {
            let cfg = config_dir.clone();
            let prov = provider.to_owned();
            let t = tenant.to_owned();
            let failed_rt_owned = failed_rt.clone();
            let reason_owned = reason.clone();
            let acct_id = current
                .get("account_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let rotated_host = crate::spawn_blocking(move || -> Option<Map<String, Value>> {
                let directory = cfg.join("oauth");
                if !directory.join(format!("{prov}.json")).is_file() {
                    return None;
                }
                let _record_lock =
                    oauth_codex_store::lock_file(&directory.join(format!("{prov}.json.lock")))?;
                let existing = read_host_provider_map_sync(&cfg, owner, &t, &prov)?;
                if !host_file_matches_account(&existing, &acct_id) {
                    return None;
                }
                let existing_rt = oauth_refresh_token_str(&existing);
                if !existing_rt.is_empty() && existing_rt != failed_rt_owned {
                    return Some(existing);
                }
                let expected_rt = existing
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .filter(|raw| raw.trim() == failed_rt_owned)?;
                let cas = invalidate_refresh_token_record(
                    Some(&existing),
                    expected_rt,
                    &reason_owned,
                    done_now,
                );
                if cas.get("changed").and_then(Value::as_bool) == Some(true) {
                    if let Some(mut inv) = cas.get("stored").cloned() {
                        if let Some(obj) = inv.as_object_mut() {
                            obj.insert("expire".to_owned(), json!(0.0));
                        }
                        let _ = oauth_codex_store::write_provider_record(
                            &directory, &prov, &inv, done_now,
                        );
                    }
                }
                None
            })
            .await
            .ok()
            .flatten();
            if let Some(rotated) = rotated_host {
                drop(host_refresh_lock);
                return (!oauth_record_is_expired(&rotated, provider, done_now)).then_some(rotated);
            }
        }
        if let Some(reference) = secret_ref {
            if let Some(latest) = super::oauth_live_quota::read_stored_oauth_secret_json(
                routes, owner, tenant, reference,
            )
            .await
            {
                if let Some(expected_rt) = latest
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .filter(|raw| raw.trim() == failed_rt)
                {
                    let cas = invalidate_refresh_token_record(
                        Some(&latest),
                        expected_rt,
                        &reason,
                        done_now,
                    );
                    if cas.get("changed").and_then(Value::as_bool) == Some(true) {
                        if let Some(mut inv) = cas.get("stored").cloned() {
                            if let Some(obj) = inv.as_object_mut() {
                                obj.insert("expire".to_owned(), json!(0.0));
                            }
                            let _ =
                                seal_and_put_secret(routes, owner, tenant, reference, &inv).await;
                        }
                    }
                }
            }
        }
    }
    drop(host_refresh_lock);
    None
}

pub(super) async fn seal_and_put_secret(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    secret_ref: &str,
    secret_doc: &Value,
) -> Result<(), String> {
    seal_and_put_secret_with_store(
        &routes.store,
        &routes.config_dir(),
        owner,
        tenant_id,
        secret_ref,
        secret_doc,
    )
    .await
}

pub(crate) async fn delete_legacy_oauth_secret(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    provider: &str,
) {
    let secret_ref = super::oauth_ext::oauth_token_secret_reference(provider);
    let mut del = model_routing_boundary(owner, tenant_id);
    del.insert("secret_reference".to_owned(), json!(secret_ref));
    let suffix = random_hex(12).unwrap_or_else(|_| "0".to_owned());
    let _ = routes
        .command(
            "model_routing.secret.delete",
            del,
            Some(format!("oauth.token.delete:{owner}:{provider}:{suffix}")),
        )
        .await;
    super::fernet::mark_model_routing_secrets_changed_async(&routes.config_dir(), owner).await;
}

/// Ensure `oauth_<provider>` has an enabled provider, connection, credential with
/// a sealed OAuth envelope (or `local_codex` marker), offerings/deployments, and
/// `subscription_accounts` row in the owner's `model_routing` document.
pub(crate) async fn sync_oauth_provider_in_routing(
    routes: &NativeRoutes,
    owner: i64,
    tenant_id: &str,
    provider: &str,
    token_data: &Value,
    credential_source: &str,
    account_method: &str,
    account_id_override: Option<&str>,
    reauth: bool,
) -> (bool, Vec<String>) {
    let allow_host_files = owner == PERSONAL_USER_ID
        && tenant_id.is_empty()
        && matches!(
            routes.auth_mode_state().mode,
            AuthMode::Open | AuthMode::Private
        );
    sync_oauth_provider_inner(
        &routes.store,
        &routes.config_dir(),
        routes.push_hub.as_deref(),
        owner,
        tenant_id,
        provider,
        token_data,
        credential_source,
        account_method,
        account_id_override,
        reauth,
        allow_host_files,
    )
    .await
}

pub(crate) async fn sync_oauth_provider_with_store(
    store: &RouteStore,
    config_dir: &Path,
    push_hub: Option<&PushHub>,
    owner: i64,
    tenant_id: &str,
    provider: &str,
    token_data: &Value,
    credential_source: &str,
    account_method: &str,
    account_id_override: Option<&str>,
    reauth: bool,
) -> (bool, Vec<String>) {
    let allow_host_files = owner == PERSONAL_USER_ID
        && tenant_id.is_empty()
        && matches!(AuthMode::current(), AuthMode::Open | AuthMode::Private);
    sync_oauth_provider_inner(
        store,
        config_dir,
        push_hub,
        owner,
        tenant_id,
        provider,
        token_data,
        credential_source,
        account_method,
        account_id_override,
        reauth,
        allow_host_files,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn sync_oauth_provider_inner(
    store: &RouteStore,
    config_dir: &Path,
    push_hub: Option<&PushHub>,
    owner: i64,
    tenant_id: &str,
    provider: &str,
    token_data: &Value,
    credential_source: &str,
    account_method: &str,
    account_id_override: Option<&str>,
    reauth: bool,
    allow_host_files: bool,
) -> (bool, Vec<String>) {
    if !matches!(provider, "codex" | "claude") {
        return (false, Vec::new());
    }
    let provider_id = if provider == "codex" {
        "oauth_codex"
    } else {
        "oauth_claude"
    };
    let boundary = model_routing_boundary(owner, tenant_id);
    let Ok(stored) = store.query("model_routing.get", boundary.clone()).await else {
        return (false, Vec::new());
    };
    let Some((revision, mut doc)) = super::model_routing::stored_or_empty_document(&stored) else {
        return (false, Vec::new());
    };

    let Some(doc_obj) = doc.as_object_mut() else {
        return (false, Vec::new());
    };
    for key in [
        "creators",
        "models",
        "providers",
        "provider_accesses",
        "connections",
        "credentials",
        "offerings",
        "deployments",
    ] {
        if !doc_obj.get(key).is_some_and(Value::is_array) {
            doc_obj.insert(key.to_owned(), json!([]));
        }
    }

    let specs = managed_specs_json();
    let spec = &specs[provider];
    let provider_name = spec["name"].as_str().unwrap_or(provider_id);
    let base_url = spec["base_url"].as_str().unwrap_or("");
    let protocol = if provider == "codex" {
        "openai_responses"
    } else {
        "anthropic"
    };
    let thinking_format = spec["thinking_format"].as_str().unwrap_or("");
    let creator_id = if provider == "codex" {
        "openai"
    } else {
        "anthropic"
    };
    let creator_name = if provider == "codex" {
        "OpenAI"
    } else {
        "Anthropic"
    };

    // 1. Ensure creator exists.
    if let Some(creators) = doc_obj.get_mut("creators").and_then(Value::as_array_mut) {
        if !creators
            .iter()
            .any(|c| c.get("creator_id").and_then(Value::as_str) == Some(creator_id))
        {
            creators.push(json!({"creator_id": creator_id, "name": creator_name}));
        }
    }

    // 2. Ensure provider exists.
    if let Some(providers) = doc_obj.get_mut("providers").and_then(Value::as_array_mut) {
        if !providers
            .iter()
            .any(|p| p.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        {
            providers.push(json!({
                "provider_id": provider_id,
                "name": provider_name,
                "scope": "owner",
                "brand": creator_id,
            }));
        }
    }

    // 3. Ensure provider_access exists and is enabled.
    let access_id = {
        let accesses = doc_obj
            .get_mut("provider_accesses")
            .and_then(Value::as_array_mut)
            .expect("provider_accesses array");
        if let Some(existing) = accesses
            .iter_mut()
            .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider_id))
        {
            existing["enabled"] = json!(true);
            existing["provider_access_id"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        } else {
            let aid = format!("access_{provider_id}");
            accesses.push(json!({
                "provider_access_id": aid,
                "provider_id": provider_id,
                "enabled": true,
                "display_name": provider_name,
                "quota_policy": {},
            }));
            aid
        }
    };

    // 4. Ensure connection exists, is enabled, and Codex carries `responses_profile: "codex"`.
    let connection_id = {
        let conns = doc_obj
            .get_mut("connections")
            .and_then(Value::as_array_mut)
            .expect("connections array");
        if let Some(existing) = conns
            .iter_mut()
            .find(|c| c.get("provider_access_id").and_then(Value::as_str) == Some(&access_id))
        {
            existing["enabled"] = json!(true);
            if provider == "codex" {
                existing["responses_profile"] = json!("codex");
                if existing.get("inference_profile").is_none()
                    || !existing["inference_profile"].is_object()
                {
                    existing["inference_profile"] = json!({
                        "reasoning": {"wire_format": "reasoning_effort"},
                        "responses": {"feature_profile": "codex"},
                        "source": "configured",
                    });
                } else if let Some(ip) = existing
                    .get_mut("inference_profile")
                    .and_then(Value::as_object_mut)
                {
                    ip.insert("responses".to_owned(), json!({"feature_profile": "codex"}));
                }
            }
            existing["connection_id"].as_str().unwrap_or("").to_owned()
        } else {
            let cid = format!("conn_{provider_id}");
            let mut conn = json!({
                "connection_id": cid,
                "provider_access_id": access_id,
                "base_url": base_url,
                "protocol": protocol,
                "enabled": true,
                "priority": 100,
                "extra_headers": {},
                "thinking_format": thinking_format,
            });
            if provider == "codex" {
                conn["responses_profile"] = json!("codex");
                conn["inference_profile"] = json!({
                    "reasoning": {"wire_format": "reasoning_effort"},
                    "responses": {"feature_profile": "codex"},
                    "source": "configured",
                });
            }
            conns.push(conn);
            cid
        }
    };

    // 5. Ensure offerings/deployments exist when this provider has none yet.
    // Un-stale any existing offerings on this OAuth access whose model is
    // confirmed present in the live Codex catalog (without touching owner
    // `enabled: false` toggles).
    if provider == "codex" {
        let plan = token_data["plan_type"].as_str().unwrap_or("pro");
        let live_ids: HashSet<String> =
            load_codex_provision_models(config_dir, plan, allow_host_files)
                .into_iter()
                .map(|m| m.model_id.to_ascii_lowercase())
                .collect();
        if !live_ids.is_empty() {
            if let Some(offerings) = doc_obj.get_mut("offerings").and_then(Value::as_array_mut) {
                for off in offerings.iter_mut().filter_map(Value::as_object_mut) {
                    if off.get("provider_access_id").and_then(Value::as_str) != Some(&access_id)
                        || off.get("stale").and_then(Value::as_bool) != Some(true)
                    {
                        continue;
                    }
                    let mid = off
                        .get("model")
                        .and_then(|m| m.get("model_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !mid.is_empty() && live_ids.contains(&mid) {
                        off.insert("stale".to_owned(), Value::Bool(false));
                    }
                }
            }
        }
    }

    let existing_offerings_count = doc_obj["offerings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|o| {
                    o.get("provider_access_id").and_then(Value::as_str) == Some(&access_id)
                        && o.get("enabled").and_then(Value::as_bool) != Some(false)
                        && o.get("stale").and_then(Value::as_bool) != Some(true)
                })
                .count()
        })
        .unwrap_or(0);
    if existing_offerings_count == 0 {
        let model_list: Vec<ProvisionedModelSpec> = if provider == "codex" {
            let plan = token_data["plan_type"].as_str().unwrap_or("pro");
            load_codex_provision_models(config_dir, plan, allow_host_files)
        } else {
            spec["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    let id = m.get("model_id")?.as_str()?.to_owned();
                    let display_name = m
                        .get("display_name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&id)
                        .to_owned();
                    let caps = m
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_else(|| vec!["text".to_owned()]);
                    let context_window = m
                        .get("context_window")
                        .and_then(Value::as_u64)
                        .filter(|&w| w > 0)
                        .unwrap_or(200_000);
                    Some(ProvisionedModelSpec {
                        model_id: id,
                        display_name,
                        capabilities: caps,
                        context_window,
                        max_output_tokens: m.get("max_output_tokens").and_then(Value::as_u64),
                        inference_profile: None,
                        metadata_provenance: None,
                    })
                })
                .collect()
        };
        for (idx, item) in model_list.into_iter().enumerate() {
            let mid = item.model_id;
            let caps = item.capabilities;
            let ctx_window = item.context_window;
            if let Some(models) = doc_obj.get_mut("models").and_then(Value::as_array_mut) {
                if !models.iter().any(|m| {
                    m.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                        && m.get("model_id").and_then(Value::as_str) == Some(mid.as_str())
                }) {
                    let mut model_row = json!({
                        "creator_id": creator_id,
                        "model_id": mid,
                        "display_name": item.display_name,
                        "capabilities": caps,
                        "context_window": ctx_window,
                        "quality_rank": 1.0,
                        "registration_state": "ready",
                    });
                    if let Some(max_out) = item.max_output_tokens {
                        model_row["max_output_tokens"] = json!(max_out);
                    }
                    if let Some(prov) = item.metadata_provenance {
                        model_row["metadata_provenance"] = json!(prov);
                    }
                    if let Some(ref profile) = item.inference_profile {
                        model_row["inference_profile"] = profile.clone();
                    }
                    models.push(model_row);
                }
            }
            let offering_id = format!("off_{provider_id}_{idx}");
            let deployment_id = format!("dep_{provider_id}_{idx}");
            let mut offering = json!({
                "offering_id": offering_id,
                "provider_access_id": access_id,
                "identity_state": "confirmed",
                "model": {"creator_id": creator_id, "model_id": mid},
                "enabled": true,
                "stale": false,
                "capabilities": caps,
                "context_window": ctx_window,
                "priority": 100,
            });
            if let Some(max_out) = item.max_output_tokens {
                offering["max_output_tokens"] = json!(max_out);
            }
            if let Some(prov) = item.metadata_provenance {
                offering["metadata_provenance"] = json!(prov);
            }
            if let Some(ref profile) = item.inference_profile {
                offering["inference_profile"] = profile.clone();
            }
            if let Some(offerings) = doc_obj.get_mut("offerings").and_then(Value::as_array_mut) {
                offerings.push(offering);
            }
            if let Some(deployments) = doc_obj.get_mut("deployments").and_then(Value::as_array_mut)
            {
                deployments.push(json!({
                    "deployment_id": deployment_id,
                    "offering_id": offering_id,
                    "connection_id": connection_id,
                    "wire_model_id": mid,
                    "identity_confidence": "high",
                    "probe_status": "unprobed",
                    "priority": 100,
                }));
            }
        }
    }

    // 6. Gather all model grants on this provider access so the OAuth credential authorizes them.
    let mut model_grants: Vec<Value> = Vec::new();
    let mut seen_grants: HashSet<(String, String)> = HashSet::new();
    for off in doc_obj["offerings"].as_array().into_iter().flatten() {
        if off.get("provider_access_id").and_then(Value::as_str) != Some(&access_id) {
            continue;
        }
        if let (Some(cid), Some(mid)) = (
            off.get("model")
                .and_then(|m| m.get("creator_id"))
                .and_then(Value::as_str),
            off.get("model")
                .and_then(|m| m.get("model_id"))
                .and_then(Value::as_str),
        ) {
            if seen_grants.insert((cid.to_owned(), mid.to_owned())) {
                model_grants.push(json!({"creator_id": cid, "model_id": mid}));
            }
        }
    }

    // 7. Ensure credential exists and seal the OAuth token envelope into its `secret_reference`.
    let revoked_by_cred: HashSet<(String, String, String)> = doc_obj
        .get("revocation_history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|r| r.get("model_revoked").and_then(Value::as_bool) == Some(true))
        .filter_map(|r| {
            Some((
                r.get("credential_id")?.as_str()?.to_owned(),
                r.get("creator_id")?.as_str()?.to_owned(),
                r.get("model_id")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let secret_ref = {
        let creds = doc_obj
            .get_mut("credentials")
            .and_then(Value::as_array_mut)
            .expect("credentials array");
        if let Some(existing) = creds.iter_mut().find(|c| {
            c.get("provider_access_id").and_then(Value::as_str) == Some(&access_id)
                && c.get("kind").and_then(Value::as_str) == Some("oauth")
        }) {
            existing["enabled"] = json!(true);
            let existing_cred_id = existing
                .get("credential_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let existing_ref = existing
                .get("secret_reference")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "mrs_{}",
                        random_hex(12).unwrap_or_else(|_| format!("{provider_id}01"))
                    )
                });
            existing["secret_reference"] = json!(existing_ref);
            if let Some(auth) = existing
                .get_mut("authorization")
                .and_then(Value::as_object_mut)
            {
                let cids = auth
                    .entry("connection_ids")
                    .or_insert_with(|| json!([]))
                    .as_array_mut();
                if let Some(cids) = cids {
                    if !cids.iter().any(|v| v.as_str() == Some(&connection_id)) {
                        cids.push(json!(connection_id));
                    }
                }
                let models_arr = auth
                    .entry("models")
                    .or_insert_with(|| json!([]))
                    .as_array_mut();
                if let Some(models_arr) = models_arr {
                    if models_arr.is_empty() && !model_grants.is_empty() {
                        *models_arr = model_grants.clone();
                    } else {
                        for grant in &model_grants {
                            let Some(cid) = grant.get("creator_id").and_then(Value::as_str) else {
                                continue;
                            };
                            let Some(mid) = grant.get("model_id").and_then(Value::as_str) else {
                                continue;
                            };
                            if revoked_by_cred.contains(&(
                                existing_cred_id.clone(),
                                cid.to_owned(),
                                mid.to_owned(),
                            )) {
                                continue;
                            }
                            let already = models_arr.iter().any(|g| {
                                g.get("creator_id").and_then(Value::as_str) == Some(cid)
                                    && g.get("model_id").and_then(Value::as_str) == Some(mid)
                            });
                            if !already {
                                models_arr.push(grant.clone());
                            }
                        }
                    }
                }
            }
            existing_ref
        } else {
            let new_ref = format!(
                "mrs_{}",
                random_hex(12).unwrap_or_else(|_| format!("{provider_id}01"))
            );
            let cred_id = format!(
                "cred_{}",
                random_hex(12).unwrap_or_else(|_| format!("{provider_id}01"))
            );
            creds.push(json!({
                "credential_id": cred_id,
                "provider_access_id": access_id,
                "kind": "oauth",
                "secret_reference": new_ref,
                "key_hint": "oauth",
                "enabled": true,
                "authorization": {
                    "connection_ids": [connection_id],
                    "models": model_grants,
                },
                "quota_policy": {},
            }));
            new_ref
        }
    };

    let envelope = if credential_source == "local_codex" {
        // Never duplicate borrowed tokens into storage; engine resolves live from `~/.codex/auth.json`.
        json!({
            "format": "tofu.credential-secret/v1",
            "oauth": provider,
            "type": provider,
            "credential_source": "local_codex",
            "account_id": token_data.get("account_id").cloned().unwrap_or(json!("")),
            "email": token_data.get("email").cloned().unwrap_or(json!("")),
        })
    } else {
        json!({
            "format": "tofu.credential-secret/v1",
            "oauth": provider,
            "type": provider,
            "credential_source": credential_source,
            "access_token": token_data.get("access_token").cloned().unwrap_or(json!("")),
            "refresh_token": token_data.get("refresh_token").cloned().unwrap_or(json!("")),
            "account_id": token_data.get("account_id").cloned().unwrap_or(json!("")),
            "email": token_data.get("email").cloned().unwrap_or(json!("")),
            "expire": token_data.get("expire").cloned().unwrap_or(json!(0.0)),
        })
    };
    let _ =
        seal_and_put_secret_with_store(store, config_dir, owner, tenant_id, &secret_ref, &envelope)
            .await;

    // 8. Record/update `subscription_accounts` row when a verified subject is available.
    //    `tofu-db` enforces strict invariants on `subscription_accounts`:
    //    - `method == "local_cli"` must have empty `secret_reference` and `credential_id`.
    //    - `method` in `{"browser", "device"}` must carry an `oauth_*` `secret_reference`
    //      that already exists in `model_routing.secret`.
    let subject = token_data
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            token_data
                .get("email")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    if !subject.is_empty() {
        let existing_rows: Vec<Value> = doc_obj
            .get(ACCOUNT_FIELD)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if credential_source == "local_codex" || account_method == "local_cli" {
            let verified_at = token_data
                .get("expire")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or_else(now_seconds);
            if let Ok(bound) =
                accounts_bind_local_cli(&existing_rows, provider, subject, verified_at)
            {
                if let Some(updated_rows) = bound.get("rows").and_then(Value::as_array).cloned() {
                    doc_obj.insert(ACCOUNT_FIELD.to_owned(), Value::Array(updated_rows));
                }
            }
        } else {
            let normalized_method = match account_method {
                "device" => "device",
                _ => "browser",
            };
            let fp = account_fingerprint(subject);
            let existing_for_subject = existing_rows.iter().find(|r| {
                r.get("provider").and_then(Value::as_str) == Some(provider)
                    && r.get("subject_fingerprint").and_then(Value::as_str) == Some(fp.as_str())
            });
            let (effective_reauth, aid) = if let Some(aid) = account_id_override {
                (reauth, aid.to_owned())
            } else if let Some(row) = existing_for_subject {
                (true, row["account_id"].as_str().unwrap_or("").to_owned())
            } else {
                (
                    false,
                    format!(
                        "oa_{}",
                        random_hex(16)
                            .unwrap_or_else(|_| "00000000000000000000000000000001".to_owned())
                    ),
                )
            };
            let account_secret_ref = derive_oauth_account_secret_ref(existing_for_subject, &aid);
            let account_secret_ok = seal_and_put_secret_with_store(
                store,
                config_dir,
                owner,
                tenant_id,
                &account_secret_ref,
                &envelope,
            )
            .await
            .is_ok();
            if account_secret_ok {
                let expires_at = token_data.get("expire").cloned().unwrap_or(Value::Null);
                if let Ok(mut updated_rows) = accounts_complete_oauth(
                    &existing_rows,
                    provider,
                    &aid,
                    effective_reauth,
                    normalized_method,
                    subject,
                    &expires_at,
                    &account_secret_ref,
                ) {
                    if let Some(row) = updated_rows.iter_mut().find(|r| {
                        r.get("provider").and_then(Value::as_str) == Some(provider)
                            && r.get("account_id").and_then(Value::as_str) == Some(aid.as_str())
                    }) {
                        row["method"] = json!(normalized_method);
                    }
                    // Ensure at least one default account exists for this provider.
                    let has_default = updated_rows.iter().any(|r| {
                        r.get("provider").and_then(Value::as_str) == Some(provider)
                            && r.get("is_default") == Some(&Value::Bool(true))
                    });
                    if !has_default {
                        if let Some(row) = updated_rows.iter_mut().find(|r| {
                            r.get("provider").and_then(Value::as_str) == Some(provider)
                                && r.get("account_id").and_then(Value::as_str) == Some(aid.as_str())
                        }) {
                            row["is_default"] = json!(true);
                        }
                    }
                    doc_obj.insert(ACCOUNT_FIELD.to_owned(), Value::Array(updated_rows));
                }
            }
        }
    }

    let (ready, model_ids) = routing_provider_readiness(doc_obj, provider);
    let next_revision = revision + 1;
    doc_obj.insert("revision".to_owned(), json!(next_revision));

    let mut commit = boundary;
    commit.insert("expected_revision".to_owned(), json!(revision));
    commit.insert("updated_at".to_owned(), json!(now_seconds()));
    commit.insert("document".to_owned(), doc);
    let suffix = random_hex(12).unwrap_or_else(|_| "0".to_owned());
    match store
        .command(
            "model_routing.commit",
            commit,
            Some(format!("oauth.provision.{provider}:{owner}:{suffix}")),
        )
        .await
    {
        Ok(_) => {
            if let Some(hub) = push_hub {
                let rev = now_millis();
                let text = format!(
                    "{{\"type\":\"model_routing.changed\",\"userId\":{owner},\"rev\":{rev},\"channel\":\"notify\",\"taskId\":\"__model_routing__\"}}"
                );
                hub.deliver(
                    "notify",
                    "__model_routing__",
                    &owner.to_string(),
                    None,
                    Arc::from(text),
                );
            }
        }
        Err(err) => {
            eprintln!(
                "tofu-front-host oauth_flow: model_routing.commit failed for {provider} (owner={owner}): {}: {}",
                err.code, err.message
            );
        }
    }

    (ready, model_ids)
}

#[derive(Debug, Clone)]
struct ProvisionedModelSpec {
    model_id: String,
    display_name: String,
    capabilities: Vec<String>,
    context_window: u64,
    max_output_tokens: Option<u64>,
    inference_profile: Option<Value>,
    metadata_provenance: Option<&'static str>,
}

fn is_valid_oauth_account_secret_ref(s: &str) -> bool {
    s.len() == 38
        && s.starts_with("oauth_")
        && s[6..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Produce a `subscription_accounts[].secret_reference` matching
/// `tofu-model-routing`'s `^oauth_[0-9a-f]{32}$` contract, reusing the
/// existing reference on reauth or deriving from `oa_<32hex>`.
fn derive_oauth_account_secret_ref(existing_row: Option<&Value>, account_id: &str) -> String {
    if let Some(existing) = existing_row
        .and_then(|r| r.get("secret_reference"))
        .and_then(Value::as_str)
        .filter(|s| is_valid_oauth_account_secret_ref(s))
    {
        return existing.to_owned();
    }
    if let Some(hex_part) = account_id.strip_prefix("oa_") {
        if hex_part.len() == 32
            && hex_part
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return format!("oauth_{hex_part}");
        }
    }
    format!(
        "oauth_{}",
        random_hex(16).unwrap_or_else(|_| "00000000000000000000000000000001".to_owned())
    )
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CodexCatalogStatus {
    pub(super) model_count: usize,
    pub(super) visible_model_count: usize,
    pub(super) source: &'static str,
    pub(super) updated_at: Value,
    pub(super) etag: Value,
}

fn host_codex_models_cache_path() -> Option<PathBuf> {
    std::env::var("CODEX_HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".codex"))
        })
        .map(|dir| dir.join("models_cache.json"))
}

/// Candidate Codex model cache files ordered newest-first (with the app-owned
/// `codex_models_cache.json` preferred on identical timestamps).
fn codex_cache_candidates(
    config_dir: &Path,
    allow_host_files: bool,
) -> Vec<(PathBuf, &'static str)> {
    let host_cache = allow_host_files
        .then(host_codex_models_cache_path)
        .flatten();
    codex_cache_candidates_with_host(config_dir, host_cache)
}

fn codex_cache_candidates_with_host(
    config_dir: &Path,
    host_cache: Option<PathBuf>,
) -> Vec<(PathBuf, &'static str)> {
    let mut entries: Vec<(u128, u8, PathBuf, &'static str)> = Vec::new();
    let app_cache = config_dir.join("oauth").join("codex_models_cache.json");
    if let Ok(meta) = std::fs::symlink_metadata(&app_cache) {
        if meta.file_type().is_file() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            entries.push((mtime, 0, app_cache.clone(), "remote_cache"));
        }
    }
    if let Some(host_cache) = host_cache {
        if host_cache != app_cache {
            if let Ok(meta) = std::fs::symlink_metadata(&host_cache) {
                if meta.file_type().is_file() {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    entries.push((mtime, 1, host_cache, "local_cli_cache"));
                }
            }
        }
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    entries
        .into_iter()
        .map(|(_, _, path, source)| (path, source))
        .collect()
}

fn format_unix_secs_iso_z(secs: i64) -> Value {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|dt| Value::String(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string()))
        .unwrap_or(Value::Null)
}

/// Inspect the newest populated Codex model cache (`config_dir/oauth/codex_models_cache.json`
/// or, when `allow_host_files` is true, `$CODEX_HOME/models_cache.json` / `~/.codex/models_cache.json`).
pub(super) fn read_codex_catalog_status_sync(
    config_dir: &Path,
    allow_host_files: bool,
) -> Option<CodexCatalogStatus> {
    read_codex_catalog_status_from_candidates(codex_cache_candidates(config_dir, allow_host_files))
}

fn read_codex_catalog_status_from_candidates(
    candidates: Vec<(PathBuf, &'static str)>,
) -> Option<CodexCatalogStatus> {
    for (cache_path, source) in candidates {
        let Ok(bytes) =
            read_regular_nofollow_bounded(&cache_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
        else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(cache_obj) = parsed.as_object() else {
            continue;
        };
        let Some(raw_models) = cache_obj.get("models").and_then(Value::as_array) else {
            continue;
        };
        if raw_models.is_empty() {
            continue;
        }
        let visible_model_count = raw_models
            .iter()
            .filter(|entry| {
                entry.as_object().is_some_and(|obj| {
                    obj.get("supported_in_api").and_then(Value::as_bool) != Some(false)
                        && obj
                            .get("visibility")
                            .and_then(Value::as_str)
                            .is_none_or(|v| v == "list")
                })
            })
            .count();
        let updated_at = cache_obj
            .get("fetched_at")
            .or_else(|| cache_obj.get("updated_at"))
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .cloned()
            .or_else(|| {
                cache_obj
                    .get("fetched_at_unix")
                    .and_then(|v| {
                        v.as_f64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                    })
                    .filter(|ts| ts.is_finite() && *ts > 0.0)
                    .map(|ts| format_unix_secs_iso_z(ts as i64))
            })
            .or_else(|| {
                std::fs::symlink_metadata(&cache_path)
                    .ok()
                    .filter(|m| m.file_type().is_file())
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| format_unix_secs_iso_z(d.as_secs() as i64))
            })
            .unwrap_or(Value::Null);
        let etag = cache_obj
            .get("etag")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null);
        return Some(CodexCatalogStatus {
            model_count: raw_models.len(),
            visible_model_count,
            source,
            updated_at,
            etag,
        });
    }
    None
}

/// Load real Codex model metadata (`context_window`, `display_name`,
/// `supported_reasoning_levels`, `default_reasoning_level`, `input_modalities`)
/// from `config_dir/oauth/codex_models_cache.json` and (when `allow_host_files`
/// is true) host `$CODEX_HOME/models_cache.json` / `~/.codex/models_cache.json`
/// (newest first), falling back cleanly to `codex_tier_models(plan)`.
fn load_codex_provision_models(
    config_dir: &Path,
    plan: &str,
    allow_host_files: bool,
) -> Vec<ProvisionedModelSpec> {
    load_codex_provision_models_from_candidates(
        codex_cache_candidates(config_dir, allow_host_files),
        plan,
    )
}

fn load_codex_provision_models_from_candidates(
    candidates: Vec<(PathBuf, &'static str)>,
    plan: &str,
) -> Vec<ProvisionedModelSpec> {
    for (cache_path, _) in candidates {
        if let Ok(bytes) =
            read_regular_nofollow_bounded(&cache_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
        {
            if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(raw_models) = parsed.get("models").and_then(Value::as_array) {
                    let mut rows: Vec<(i64, ProvisionedModelSpec)> = Vec::new();
                    for entry in raw_models {
                        let Some(slug) = entry
                            .get("slug")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        if entry.get("supported_in_api").and_then(Value::as_bool) == Some(false) {
                            continue;
                        }
                        if tofu_model_routing::provider_capabilities::is_codex_chatgpt_account_unsupported_model(
                            slug,
                        ) {
                            continue;
                        }
                        if entry.get("visibility").and_then(Value::as_str) == Some("hide") {
                            continue;
                        }
                        let display_name = entry
                            .get("display_name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(slug)
                            .to_owned();
                        let context_window = entry
                            .get("context_window")
                            .and_then(Value::as_u64)
                            .filter(|&w| w > 0)
                            .unwrap_or(272_000);
                        let efforts: Vec<String> = entry
                            .get("supported_reasoning_levels")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|lvl| {
                                        lvl.get("effort")
                                            .and_then(Value::as_str)
                                            .or_else(|| lvl.as_str())
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_owned)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let default_effort = entry
                            .get("default_reasoning_level")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or_else(|| efforts.first().cloned());
                        let mut capabilities = vec!["text".to_owned()];
                        if let Some(mods) = entry.get("input_modalities").and_then(Value::as_array)
                        {
                            for m in mods.iter().filter_map(Value::as_str) {
                                match m.to_ascii_lowercase().as_str() {
                                    "image" if !capabilities.iter().any(|c| c == "vision") => {
                                        capabilities.push("vision".to_owned());
                                    }
                                    "audio" if !capabilities.iter().any(|c| c == "audio_chat") => {
                                        capabilities.push("audio_chat".to_owned());
                                    }
                                    "video" if !capabilities.iter().any(|c| c == "video") => {
                                        capabilities.push("video".to_owned());
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if !efforts.is_empty() {
                            capabilities.push("thinking".to_owned());
                        }
                        let max_output_tokens = entry
                            .get("max_output_tokens")
                            .and_then(Value::as_u64)
                            .filter(|&w| w > 0);
                        let inference_profile = if !efforts.is_empty() {
                            let can_disable = efforts.iter().any(|e| e == "none");
                            let mut reasoning = json!({
                                "support": "supported",
                                "wire_format": "reasoning_effort",
                                "can_disable": can_disable,
                                "supported_efforts": efforts,
                            });
                            if let Some(def) = default_effort {
                                reasoning["default_effort"] = json!(def);
                            }
                            if can_disable {
                                reasoning["disabled_effort"] = json!("none");
                            }
                            Some(json!({
                                "reasoning": reasoning,
                                "responses": {"feature_profile": "codex"},
                                "source": "configured",
                            }))
                        } else {
                            Some(json!({
                                "responses": {"feature_profile": "codex"},
                                "source": "configured",
                            }))
                        };
                        let prio = entry.get("priority").and_then(Value::as_i64).unwrap_or(100);
                        rows.push((
                            prio,
                            ProvisionedModelSpec {
                                model_id: slug.to_owned(),
                                display_name,
                                capabilities,
                                context_window,
                                max_output_tokens,
                                inference_profile,
                                metadata_provenance: Some("upstream_reported"),
                            },
                        ));
                    }
                    if !rows.is_empty() {
                        rows.sort_by_key(|(prio, _)| *prio);
                        return rows.into_iter().map(|(_, spec)| spec).collect();
                    }
                }
            }
        }
    }
    codex_tier_models(plan)
        .into_iter()
        .map(|m| ProvisionedModelSpec {
            model_id: m.to_owned(),
            display_name: m.to_owned(),
            capabilities: vec![
                "text".to_owned(),
                "vision".to_owned(),
                "thinking".to_owned(),
            ],
            context_window: 272_000,
            max_output_tokens: None,
            inference_profile: Some(json!({
                "responses": {"feature_profile": "codex"},
                "source": "configured",
            })),
            metadata_provenance: Some("upstream_reported"),
        })
        .collect()
}

#[cfg(test)]
mod oauth_flow_unit_tests {
    use super::*;

    #[test]
    fn refresh_failure_log_line_is_redacted_to_provider_and_error_class() {
        assert_eq!(
            refresh_failure_log_line("codex", "invalid_grant"),
            "[oauth] credential refresh failed provider=codex error_class=invalid_grant"
        );
        // A raw token or upstream body smuggled into the class field collapses to
        // its identifier characters and can never reach the log verbatim.
        let leaked = refresh_failure_log_line(
            "claude",
            "Bearer sk-ant-SECRET123 refused for refresh_token=rt-SECRET456",
        );
        assert_eq!(
            leaked,
            "[oauth] credential refresh failed provider=claude error_class=other"
        );
        assert_eq!(
            refresh_failure_log_line("codex", "   "),
            "[oauth] credential refresh failed provider=codex error_class=other"
        );
        assert_eq!(
            refresh_failure_log_line("codex", "http_400"),
            "[oauth] credential refresh failed provider=codex error_class=http_400"
        );
        assert_eq!(
            refresh_failure_log_line("colab", "sk-ant-SECRET123"),
            "[oauth] credential refresh failed provider=colab error_class=other"
        );
    }

    #[test]
    fn derive_oauth_account_secret_ref_matches_routing_contract() {
        let aid = "oa_0123456789abcdef0123456789abcdef";
        let secret_ref = derive_oauth_account_secret_ref(None, aid);
        assert_eq!(secret_ref, "oauth_0123456789abcdef0123456789abcdef");
        assert!(is_valid_oauth_account_secret_ref(&secret_ref));

        let existing = json!({
            "secret_reference": "oauth_fedcba9876543210fedcba9876543210"
        });
        assert_eq!(
            derive_oauth_account_secret_ref(Some(&existing), aid),
            "oauth_fedcba9876543210fedcba9876543210"
        );
    }

    #[test]
    fn load_codex_provision_models_reads_real_cache_context_and_efforts() {
        let tmp = std::env::temp_dir().join(format!(
            "tofu-codex-models-test-{}",
            random_hex(8).unwrap_or_else(|_| "1".into())
        ));
        let oauth_dir = tmp.join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        std::fs::write(
            oauth_dir.join("codex_models_cache.json"),
            serde_json::to_vec(&json!({
                "models": [
                    {
                        "slug": "gpt-6-luna",
                        "display_name": "GPT-6-Luna",
                        "visibility": "list",
                        "priority": 1,
                        "supported_in_api": true,
                        "default_reasoning_level": "low",
                        "supported_reasoning_levels": [
                            {"effort": "low"},
                            {"effort": "medium"},
                            {"effort": "high"},
                            {"effort": "xhigh"},
                            {"effort": "max"},
                            {"effort": "ultra"}
                        ],
                        "input_modalities": ["text", "image"],
                        "context_window": 500000
                    },
                    {
                        "slug": "gpt-6.3-astra",
                        "display_name": "GPT-6.3-Astra",
                        "visibility": "list",
                        "priority": 2,
                        "supported_in_api": true,
                        "context_window": 1050000
                    },
                    {
                        "slug": "codex-auto-review",
                        "display_name": "codex-auto-review",
                        "visibility": "hide",
                        "priority": 99,
                        "supported_in_api": true,
                        "context_window": 272000
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let models = load_codex_provision_models(&tmp, "pro", false);
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "gpt-6-luna");
        assert_eq!(models[1].model_id, "gpt-6.3-astra");
        assert_eq!(models[0].display_name, "GPT-6-Luna");
        assert_eq!(models[0].context_window, 500_000);
        assert_eq!(
            models[0].capabilities,
            vec![
                "text".to_owned(),
                "vision".to_owned(),
                "thinking".to_owned()
            ]
        );
        let prof = models[0].inference_profile.as_ref().unwrap();
        assert_eq!(prof["reasoning"]["default_effort"], "low");
        assert_eq!(
            prof["reasoning"]["supported_efforts"],
            json!(["low", "medium", "high", "xhigh", "max", "ultra"])
        );
        assert_eq!(prof["responses"]["feature_profile"], "codex");
    }

    #[test]
    fn codex_provision_and_catalog_status_prefer_newest_cache_and_respect_host_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        let oauth_dir = cfg.join("oauth");
        let host_dir = tmp.path().join("codex-home");
        std::fs::create_dir_all(&oauth_dir).unwrap();
        std::fs::create_dir_all(&host_dir).unwrap();

        let app_cache = oauth_dir.join("codex_models_cache.json");
        let host_cache = host_dir.join("models_cache.json");
        let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = UNIX_EPOCH + Duration::from_secs(1_800_000_000);

        let write_with_mtime = |path: &Path, doc: Value, mtime| {
            let file = std::fs::File::create(path).unwrap();
            serde_json::to_writer(&file, &doc).unwrap();
            file.set_modified(mtime).unwrap();
        };

        write_with_mtime(
            &app_cache,
            json!({
                "fetched_at": "2026-12-01T00:00:00Z",
                "etag": "\"app-v1\"",
                "models": [
                    {"slug": "gpt-app-old", "visibility": "list", "supported_in_api": true},
                    {"slug": "gpt-app-hidden", "visibility": "hide", "supported_in_api": true}
                ]
            }),
            older,
        );
        write_with_mtime(
            &host_cache,
            json!({
                "fetched_at": "2026-12-10T00:00:00Z",
                "etag": "\"host-v2\"",
                "models": [
                    {"slug": "gpt-host-new-1", "visibility": "list", "supported_in_api": true},
                    {"slug": "gpt-host-new-2", "visibility": "list", "supported_in_api": true},
                    {"slug": "gpt-host-noapi", "visibility": "list", "supported_in_api": false}
                ]
            }),
            newer,
        );

        let with_host = codex_cache_candidates_with_host(&cfg, Some(host_cache.clone()));
        let status_host = read_codex_catalog_status_from_candidates(with_host.clone()).unwrap();
        assert_eq!(status_host.source, "local_cli_cache");
        assert_eq!(status_host.model_count, 3);
        assert_eq!(status_host.visible_model_count, 2);
        assert_eq!(status_host.updated_at, json!("2026-12-10T00:00:00Z"));
        assert_eq!(status_host.etag, json!("\"host-v2\""));
        let models_host = load_codex_provision_models_from_candidates(with_host, "pro");
        assert_eq!(models_host[0].model_id, "gpt-host-new-1");

        // Disabling host files keeps the app-owned cache even when older.
        let without_host = codex_cache_candidates_with_host(&cfg, None);
        let status_app = read_codex_catalog_status_from_candidates(without_host.clone()).unwrap();
        assert_eq!(status_app.source, "remote_cache");
        assert_eq!(status_app.model_count, 2);
        assert_eq!(status_app.visible_model_count, 1);
        assert_eq!(status_app.etag, json!("\"app-v1\""));
        let models_app = load_codex_provision_models_from_candidates(without_host, "pro");
        assert_eq!(models_app[0].model_id, "gpt-app-old");

        // When host cache is missing and app cache is only present on host, host supplies it.
        std::fs::remove_file(&app_cache).unwrap();
        let host_only = codex_cache_candidates_with_host(&cfg, Some(host_cache));
        assert_eq!(
            load_codex_provision_models_from_candidates(host_only, "pro")[0].model_id,
            "gpt-host-new-1"
        );
    }

    #[test]
    fn bounded_nofollow_host_provider_and_codex_caches_reject_symlink_fifo_and_oversized() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        let oauth_dir = cfg.join("oauth");
        std::fs::create_dir_all(&oauth_dir).unwrap();

        // read_host_provider_map_sync (claude)
        let claude_path = oauth_dir.join("claude.json");
        assert!(read_host_provider_map_sync(&cfg, 1, "", "claude").is_none());
        let valid_tok = r#"{"access_token":"tok","owner_user_id":1}"#;
        std::fs::write(&claude_path, valid_tok).unwrap();
        assert!(read_host_provider_map_sync(&cfg, 1, "", "claude").is_some());
        assert!(read_host_provider_map_sync(&cfg, 2, "", "claude").is_none());

        let mut oversized_tok = valid_tok.as_bytes().to_vec();
        oversized_tok.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&claude_path, &oversized_tok).unwrap();
        assert!(
            read_host_provider_map_sync(&cfg, 1, "", "claude").is_none(),
            "oversized claude.json must be rejected"
        );
        std::fs::remove_file(&claude_path).unwrap();

        // Codex catalog status and provision models caches
        let missing = tmp.path().join("missing-cache.json");
        assert!(
            read_codex_catalog_status_from_candidates(vec![(missing.clone(), "remote_cache")])
                .is_none()
        );
        let fallback_models =
            load_codex_provision_models_from_candidates(vec![(missing, "remote_cache")], "pro");

        let valid_cache = r#"{"fetched_at":"2026-12-17T00:00:00Z","models":[{"slug":"gpt-custom-sentinel","visibility":"list","supported_in_api":true}]}"#;
        let cache_path = tmp.path().join("valid-cache.json");
        std::fs::write(&cache_path, valid_cache).unwrap();
        assert!(read_codex_catalog_status_from_candidates(vec![(
            cache_path.clone(),
            "remote_cache"
        )])
        .is_some());
        let loaded = load_codex_provision_models_from_candidates(
            vec![(cache_path.clone(), "remote_cache")],
            "pro",
        );
        assert_eq!(loaded[0].model_id, "gpt-custom-sentinel");

        let oversized_cache = tmp.path().join("oversized-cache.json");
        let mut oversized_bytes = valid_cache.as_bytes().to_vec();
        oversized_bytes.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
        std::fs::write(&oversized_cache, &oversized_bytes).unwrap();
        assert!(
            read_codex_catalog_status_from_candidates(vec![(
                oversized_cache.clone(),
                "remote_cache"
            )])
            .is_none(),
            "oversized codex catalog cache must be rejected"
        );
        let over_models = load_codex_provision_models_from_candidates(
            vec![(oversized_cache, "remote_cache")],
            "pro",
        );
        assert_ne!(
            over_models.first().map(|m| m.model_id.as_str()),
            Some("gpt-custom-sentinel"),
            "oversized codex provision cache must be rejected"
        );
        assert_eq!(over_models.len(), fallback_models.len());

        #[cfg(unix)]
        {
            use rustix::fs::{open, Mode, OFlags};

            let outside_tok = tmp.path().join("outside-claude.json");
            std::fs::write(&outside_tok, valid_tok).unwrap();
            std::os::unix::fs::symlink(&outside_tok, &claude_path).unwrap();
            assert!(
                read_host_provider_map_sync(&cfg, 1, "", "claude").is_none(),
                "symlink claude.json must be rejected"
            );
            std::fs::remove_file(&claude_path).unwrap();

            let status = std::process::Command::new("mkfifo")
                .arg(&claude_path)
                .status()
                .unwrap();
            assert!(status.success());
            let cfg_bg = cfg.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(read_host_provider_map_sync(&cfg_bg, 1, "", "claude").is_none());
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(is_none) => assert!(is_none, "FIFO claude.json must be rejected"),
                Err(_) => {
                    let _ = open(
                        &claude_path,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("read_host_provider_map_sync blocked on FIFO");
                }
            }

            let link_cache = oauth_dir.join("codex_models_cache.json");
            std::os::unix::fs::symlink(&cache_path, &link_cache).unwrap();
            assert!(
                codex_cache_candidates_with_host(&cfg, None).is_empty(),
                "symlink codex cache must be skipped by candidate discovery"
            );
            assert!(
                read_codex_catalog_status_from_candidates(vec![(
                    link_cache.clone(),
                    "remote_cache"
                )])
                .is_none(),
                "symlink codex cache must be rejected on catalog status read"
            );
            let link_models = load_codex_provision_models_from_candidates(
                vec![(link_cache, "remote_cache")],
                "pro",
            );
            assert_ne!(
                link_models.first().map(|m| m.model_id.as_str()),
                Some("gpt-custom-sentinel"),
                "symlink codex cache must be rejected on provision read"
            );

            let fifo_cache = tmp.path().join("fifo-cache.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_cache)
                .status()
                .unwrap();
            assert!(status.success());
            let fifo_bg = fifo_cache.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let s = read_codex_catalog_status_from_candidates(vec![(
                    fifo_bg.clone(),
                    "remote_cache",
                )])
                .is_none();
                let m = load_codex_provision_models_from_candidates(
                    vec![(fifo_bg, "remote_cache")],
                    "pro",
                )
                .first()
                .map(|x| x.model_id.clone());
                let _ = tx.send((s, m));
            });
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok((is_none, first_id)) => {
                    assert!(is_none, "FIFO codex catalog cache must be rejected");
                    assert_ne!(first_id.as_deref(), Some("gpt-custom-sentinel"));
                }
                Err(_) => {
                    let _ = open(
                        &fifo_cache,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("codex cache reader blocked on FIFO");
                }
            }
        }
    }
}
