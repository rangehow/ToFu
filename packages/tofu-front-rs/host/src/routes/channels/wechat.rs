//! Native 微信 ClawBot (iLink) QR login for the Settings route.
//!
//! `start` asks iLink for a bind QR code and stores it on the owner's account
//! as the pending `login`; `poll` follows `get_qrcode_status` (a long poll)
//! until the owner scans and confirms it in 微信. On confirmation the bot
//! token is written to the owner's reserved vault entry, the scanning user
//! becomes the bound owner and their private chat the command chat. The token
//! never leaves 微信's servers: a `baseurl` or `redirect_host` outside the
//! contract's trusted suffix is refused.
//!
//! The interactive HTTP is an injected [`WeChatNetwork`] port so the route can
//! be tested without the real platform; production uses `request_bytes`, the
//! shared outbound transport, with no separate proxy setting or retry budget.
//!
//! Entry points: [`start_login`], [`cancel_login`]. Dependencies:
//! `channels_v1.schema.json` (`x-wechat`), the credential vault, the channel
//! account records and the shared HTTP client.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use http::header::CONTENT_TYPE;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Notify};

use crate::routes::{
    now_millis, random_hex, v4_json_response, v4_storage_problem, NativeRoutes, RouteStorageError,
    RouteStore,
};
use crate::BoxBody;

use std::time::Duration;

use super::egress::{http_request as egress_http_request, EgressError};
use super::{
    bot_vault_entry_name, channel_error, render_bot_account_view, store_get_with, store_put_with,
};

/// Provider bytes are JSON. The transport bound is a refusal guard for a
/// malformed or hostile response, not a response-size tuning knob.
const MAX_RESPONSE_BYTES: usize = 1 << 20;

pub struct WeChatReply {
    pub status: u16,
    pub body: Vec<u8>,
}

pub type WeChatReplyFuture<'a> =
    Pin<Box<dyn Future<Output = Result<WeChatReply, String>> + Send + 'a>>;

/// The outbound side of the 微信 login handshake. The production
/// implementation is [`HttpWeChatNetwork`]; tests inject a deterministic one.
pub trait WeChatNetwork: Send + Sync {
    fn request<'a>(
        &'a self,
        method: &'a str,
        url: &'a str,
        headers: &'a [(String, String)],
        body: Option<&'a [u8]>,
        timeout_secs: u64,
    ) -> WeChatReplyFuture<'a>;
}

pub(crate) struct HttpWeChatNetwork;

impl WeChatNetwork for HttpWeChatNetwork {
    fn request<'a>(
        &'a self,
        method: &'a str,
        url: &'a str,
        headers: &'a [(String, String)],
        body: Option<&'a [u8]>,
        timeout_secs: u64,
    ) -> WeChatReplyFuture<'a> {
        Box::pin(async move {
            let response = egress_http_request(
                method,
                url,
                headers,
                body,
                Duration::from_secs(timeout_secs.max(1)),
                MAX_RESPONSE_BYTES,
                None,
            )
            .await
            .map_err(|error| match error {
                EgressError::ReadTimeout(_) => "timeout".to_owned(),
                _ => "network".to_owned(),
            })?;
            Ok(WeChatReply {
                status: response.status,
                body: response.body,
            })
        })
    }
}

pub(crate) fn default_network() -> Arc<dyn WeChatNetwork> {
    Arc::new(HttpWeChatNetwork)
}

fn config() -> &'static Value {
    &tofu_channels_router::channels::contracts::channels_contract()["x-wechat"]
}

pub(super) fn configured_base() -> String {
    config()["apiBase"]
        .as_str()
        .unwrap_or("https://ilinkai.weixin.qq.com")
        .trim_end_matches('/')
        .to_owned()
}

fn bot_type() -> i64 {
    config()["botType"].as_i64().unwrap_or(3)
}

pub(super) fn long_poll_secs() -> u64 {
    config()["longPollMs"]
        .as_u64()
        .unwrap_or(35_000)
        .div_ceil(1_000)
}

fn client_version() -> String {
    tofu_channels_router::channels::platforms::wechat_client_version()
}

/// The dotted protocol version for `base_info.channel_version`; distinct from
/// the integer `iLink-App-ClientVersion` header encoding.
pub(super) fn channel_version() -> String {
    config()["channelVersion"]
        .as_str()
        .unwrap_or("0.0.0")
        .to_owned()
}

fn random_uin_with<E>(fill: impl FnOnce(&mut [u8; 4]) -> Result<(), E>) -> Result<String, String> {
    let mut bytes = [0u8; 4];
    fill(&mut bytes).map_err(|_| "CSPRNG read failed".to_owned())?;
    Ok(BASE64.encode(u32::from_be_bytes(bytes).to_string().as_bytes()))
}

fn random_uin() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    static RNG: OnceLock<SystemRandom> = OnceLock::new();
    random_uin_with(|buf| RNG.get_or_init(SystemRandom::new).fill(buf))
}

fn app_headers() -> Vec<(String, String)> {
    vec![
        (
            "iLink-App-Id".to_owned(),
            config()["appId"].as_str().unwrap_or("bot").to_owned(),
        ),
        ("iLink-App-ClientVersion".to_owned(), client_version()),
    ]
}

fn base_bot_headers(token: &str, uin: String) -> Vec<(String, String)> {
    let mut headers = app_headers();
    headers.push(("AuthorizationType".to_owned(), "ilink_bot_token".to_owned()));
    headers.push(("X-WECHAT-UIN".to_owned(), uin));
    if !token.is_empty() {
        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
    }
    headers
}

fn try_post_headers_from_uin(
    token: &str,
    uin: Result<String, String>,
) -> Result<Vec<(String, String)>, String> {
    let mut headers = base_bot_headers(token, uin?);
    headers.push((
        CONTENT_TYPE.as_str().to_owned(),
        "application/json".to_owned(),
    ));
    Ok(headers)
}

/// Build iLink POST headers, failing closed when the OS CSPRNG cannot produce
/// `X-WECHAT-UIN`.
pub(super) fn try_post_headers(token: &str) -> Result<Vec<(String, String)>, String> {
    try_post_headers_from_uin(token, random_uin())
}

fn query_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn status_url(base: &str, qrcode: &str) -> String {
    format!(
        "{}/ilink/bot/get_qrcode_status?qrcode={}",
        base.trim_end_matches('/'),
        query_encode(qrcode)
    )
}

fn qr_url(base: &str) -> String {
    format!(
        "{}/ilink/bot/get_bot_qrcode?bot_type={}",
        base.trim_end_matches('/'),
        bot_type()
    )
}

struct PendingLogin {
    qrcode: String,
    content: String,
}

async fn request_qr(network: &dyn WeChatNetwork, base: &str) -> Result<PendingLogin, String> {
    let body = serde_json::to_vec(&json!({"local_token_list": []}))
        .map_err(|_| "could not encode the login request".to_owned())?;
    let headers = try_post_headers("").map_err(|_| {
        "Could not prepare the 微信 login request; retry fetching the QR code".to_owned()
    })?;
    let reply = network
        .request(
            "POST",
            &qr_url(base),
            &headers,
            Some(&body),
            long_poll_secs(),
        )
        .await
        .map_err(|kind| {
            if kind == "timeout" {
                "The connection to 微信 timed out; retry fetching the QR code".to_owned()
            } else {
                "Could not connect to 微信; retry fetching the QR code".to_owned()
            }
        })?;
    let parsed: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    if reply.status != 200 {
        return Err(format!(
            "微信 did not issue a login code (HTTP {})",
            reply.status
        ));
    }
    let qrcode = parsed
        .get("qrcode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if qrcode.is_empty() {
        return Err(format!(
            "微信 did not issue a login code (HTTP {})",
            reply.status
        ));
    }
    Ok(PendingLogin {
        qrcode,
        content: parsed
            .get("qrcode_img_content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

/// Instance-scoped active WeChat QR login pollers keyed by `(tenant_id, owner_id)`.
/// Owned by [`NativeRoutes`] so every pending long-poll cancels cleanly on Drop
/// with zero process globals or raw pointer aliasing.
#[derive(Default)]
pub(crate) struct WeChatLoginPolls {
    inner: Arc<Mutex<HashMap<(String, i64), PollHandle>>>,
}

struct PollHandle {
    qrcode: String,
    cancel: oneshot::Sender<()>,
}

struct PollCleanupGuard {
    polls: std::sync::Weak<Mutex<HashMap<(String, i64), PollHandle>>>,
    tenant_id: String,
    owner_id: i64,
    qrcode: String,
}

impl Drop for PollCleanupGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.polls.upgrade() {
            let mut guard = inner.lock().unwrap_or_else(|poison| poison.into_inner());
            let key = (self.tenant_id.clone(), self.owner_id);
            if guard
                .get(&key)
                .is_some_and(|handle| handle.qrcode == self.qrcode)
            {
                guard.remove(&key);
            }
        }
    }
}

impl Drop for WeChatLoginPolls {
    fn drop(&mut self) {
        let drained: Vec<PollHandle> = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .drain()
            .map(|(_, handle)| handle)
            .collect();
        for handle in drained {
            let _ = handle.cancel.send(());
        }
    }
}

impl WeChatLoginPolls {
    fn insert(&self, tenant_id: String, owner_id: i64, handle: PollHandle) -> Option<PollHandle> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert((tenant_id, owner_id), handle)
    }

    fn remove_for_owner(&self, owner_id: i64) -> Vec<PollHandle> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let keys: Vec<(String, i64)> = guard
            .keys()
            .filter(|(_, uid)| *uid == owner_id)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| guard.remove(&key))
            .collect()
    }

    fn weak_handle(&self) -> std::sync::Weak<Mutex<HashMap<(String, i64), PollHandle>>> {
        Arc::downgrade(&self.inner)
    }
}

/// Cancel this server/owner's pending QR poll, if any. Used by `login:false`.
pub(super) fn cancel_login(routes: &NativeRoutes, owner_id: i64) {
    for handle in routes.wechat_login_polls().remove_for_owner(owner_id) {
        let _ = handle.cancel.send(());
    }
}

fn current_tenant_key(routes: &NativeRoutes) -> String {
    routes
        .store
        .bound_tenant_id()
        .map(|id| id.to_string())
        .unwrap_or_default()
}

/// Start a new QR login: ask iLink for a code, store it as the pending login,
/// then follow its status in the background. A failed request leaves the
/// previous login untouched so Settings can keep showing it.
pub(super) async fn start_login(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner_id: i64,
) -> Response<BoxBody> {
    let base = configured_base();
    let network = routes.wechat_network();
    let pending = match request_qr(network.as_ref(), &base).await {
        Ok(pending) => pending,
        Err(detail) => {
            return channel_error(method, "wechat_unavailable", &detail, path, request_id)
        }
    };

    let account_key = format!("u{owner_id}/account/wechat");
    let moment = now_millis();
    let mut saved = None;
    for _ in 0..4 {
        let (current, version) = match store_get_with(&routes.store, &account_key).await {
            Ok(pair) => pair,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        let mut next = current.unwrap_or_default();
        next.insert("enabled".to_owned(), Value::Bool(true));
        next.insert(
            "login".to_owned(),
            json!({
                "state": "waiting",
                "qrcode": pending.qrcode,
                "content": pending.content,
                "detail": "",
                "startedAtMs": moment,
            }),
        );
        next.insert(
            "status".to_owned(),
            json!({
                "state": "authorizing",
                "detail": "",
                "updatedAtMs": moment,
                "connectedAtMs": Value::Null,
            }),
        );
        if next.get("frontierAtMs").map(Value::is_null).unwrap_or(true) {
            next.insert("frontierAtMs".to_owned(), json!(moment));
        }
        match store_put_with(&routes.store, &account_key, next.clone(), version).await {
            Ok(_) => {
                saved = Some(next);
                break;
            }
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }
    let Some(saved) = saved else {
        let error = RouteStorageError::new(
            "database_conflict",
            "The channel account changed during this update",
            false,
            None,
            None,
        );
        return v4_storage_problem(method, &error, path, request_id, false);
    };

    let (cancel, cancel_receiver) = oneshot::channel();
    let tenant_key = current_tenant_key(routes);
    let polls_ref = routes.wechat_login_polls();
    let polls_weak = polls_ref.weak_handle();
    let previous = polls_ref.insert(
        tenant_key.clone(),
        owner_id,
        PollHandle {
            qrcode: pending.qrcode.clone(),
            cancel,
        },
    );
    if let Some(previous) = previous {
        let _ = previous.cancel.send(());
    }
    let wake = routes.wechat_bridge_wake();
    crate::spawn_task(poll_until_settled(
        network,
        routes.store.clone(),
        routes.config_dir(),
        tenant_key,
        owner_id,
        account_key,
        pending.qrcode,
        cancel_receiver,
        wake,
        polls_weak,
    ));

    routes.wechat_bridge_wake().notify_one();

    let view = render_bot_account_view(routes, owner_id, "wechat", &saved).await;
    v4_json_response(method, StatusCode::OK, &view, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn poll_until_settled(
    network: Arc<dyn WeChatNetwork>,
    store: RouteStore,
    config_dir: PathBuf,
    tenant_key: String,
    owner_id: i64,
    account_key: String,
    qrcode: String,
    mut cancel: oneshot::Receiver<()>,
    wake: std::sync::Arc<Notify>,
    polls: std::sync::Weak<Mutex<HashMap<(String, i64), PollHandle>>>,
) {
    let _cleanup = PollCleanupGuard {
        polls,
        tenant_id: tenant_key,
        owner_id,
        qrcode: qrcode.clone(),
    };
    let configured = configured_base();
    let mut host = configured.clone();
    loop {
        let url = status_url(&host, &qrcode);
        let headers = app_headers();
        let reply = tokio::select! {
            biased;
            _ = &mut cancel => break,
            reply = network.request("GET", &url, &headers, None, long_poll_secs()) => reply,
        };
        if cancel.try_recv().is_ok() {
            break;
        }
        let reply = match reply {
            Ok(reply) => reply,
            Err(kind) => {
                let detail = if kind == "timeout" {
                    // An empty long poll is a normal wait, not a failure.
                    continue;
                } else {
                    "The 微信 login status request failed; retry fetching the QR code"
                };
                set_session_error(&store, &account_key, &qrcode, detail).await;
                break;
            }
        };
        if reply.status != 200 {
            fail_login(
                &store,
                &account_key,
                &qrcode,
                "failed",
                &format!(
                    "微信 login status answered HTTP {}; refresh the QR code",
                    reply.status
                ),
            )
            .await;
            break;
        }
        let body: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        let status = body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if status == "wait" {
            continue;
        }
        if status == "scaned" {
            let _ = update_pending(&store, &account_key, &qrcode, |account| {
                set_login(account, "scanned", "", true);
            })
            .await;
            continue;
        }
        if status == "scaned_but_redirect" {
            let redirect = body
                .get("redirect_host")
                .and_then(Value::as_str)
                .unwrap_or("");
            match tofu_channels_router::channels::platforms::wechat_trusted_base(
                redirect,
                &configured,
            ) {
                Some(redirect) => host = redirect,
                None => {
                    fail_login(
                        &store,
                        &account_key,
                        &qrcode,
                        "failed",
                        "微信 redirected the login to an unexpected host; it was refused",
                    )
                    .await;
                    break;
                }
            }
            continue;
        }
        if status == "confirmed" {
            confirm_login(
                &store,
                &config_dir,
                owner_id,
                &account_key,
                &qrcode,
                &body,
                &configured,
                &wake,
            )
            .await;
            break;
        }
        if status == "expired" {
            fail_login(
                &store,
                &account_key,
                &qrcode,
                "expired",
                "The login code expired; start the 微信 login again",
            )
            .await;
            break;
        }
        if status.contains("need_verifycode") {
            fail_login(
                &store,
                &account_key,
                &qrcode,
                "failed",
                "微信 asked for a verification code, which Tofu cannot enter; start the login again",
            )
            .await;
            break;
        }
        if status == "verify_code_blocked" {
            fail_login(
                &store,
                &account_key,
                &qrcode,
                "failed",
                "Too many verification attempts; start the 微信 login again later",
            )
            .await;
            break;
        }
        if status == "binded_redirect" {
            fail_login(
                &store,
                &account_key,
                &qrcode,
                "failed",
                "This ClawBot is already connected to another service; disconnect it in 微信 first",
            )
            .await;
            break;
        }
        fail_login(
            &store,
            &account_key,
            &qrcode,
            "failed",
            &format!(
                "微信 login ended ({}); start it again",
                if status.is_empty() {
                    "no status"
                } else {
                    status.as_str()
                }
            ),
        )
        .await;
        break;
    }
}

fn is_pending(account: &Map<String, Value>, qrcode: &str) -> bool {
    let enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let login = account.get("login").and_then(Value::as_object);
    let state = login
        .and_then(|login| login.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");
    enabled
        && matches!(state, "waiting" | "scanned")
        && login
            .and_then(|login| login.get("qrcode"))
            .and_then(Value::as_str)
            == Some(qrcode)
}

async fn update_pending<F>(
    store: &RouteStore,
    account_key: &str,
    qrcode: &str,
    mut change: F,
) -> Result<bool, RouteStorageError>
where
    F: FnMut(&mut Map<String, Value>),
{
    for _ in 0..4 {
        let (current, version) = store_get_with(store, account_key).await?;
        let Some(mut account) = current else {
            return Ok(false);
        };
        if !is_pending(&account, qrcode) {
            return Ok(false);
        }
        change(&mut account);
        match store_put_with(store, account_key, account, version).await {
            Ok(_) => return Ok(true),
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return Err(error),
        }
    }
    Err(RouteStorageError::new(
        "database_conflict",
        "The channel account changed during this update",
        false,
        None,
        None,
    ))
}

fn set_login(account: &mut Map<String, Value>, state: &str, detail: &str, clear_content: bool) {
    let mut login = account
        .get("login")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    login.insert("state".to_owned(), json!(state));
    login.insert("detail".to_owned(), json!(detail));
    if clear_content {
        login.insert("content".to_owned(), json!(""));
    }
    account.insert("login".to_owned(), Value::Object(login));
}

fn set_status(
    account: &mut Map<String, Value>,
    state: &str,
    detail: &str,
    connected_at_ms: Option<i64>,
    moment: i64,
) {
    let mut status = account
        .get("status")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    status.insert("state".to_owned(), json!(state));
    status.insert("detail".to_owned(), json!(detail));
    status.insert("updatedAtMs".to_owned(), json!(moment));
    match connected_at_ms {
        Some(moment) => {
            status.insert("connectedAtMs".to_owned(), json!(moment));
        }
        None => {
            status
                .entry("connectedAtMs".to_owned())
                .or_insert(Value::Null);
        }
    }
    account.insert("status".to_owned(), Value::Object(status));
}

async fn fail_login(
    store: &RouteStore,
    account_key: &str,
    qrcode: &str,
    state: &str,
    detail: &str,
) {
    let _ = update_pending(store, account_key, qrcode, |account| {
        set_login(account, state, detail, true);
        set_status(account, "needs_login", detail, None, now_millis());
    })
    .await;
}

async fn set_session_error(store: &RouteStore, account_key: &str, qrcode: &str, detail: &str) {
    let _ = update_pending(store, account_key, qrcode, |account| {
        set_status(account, "error", detail, None, now_millis());
    })
    .await;
}

async fn confirm_login(
    store: &RouteStore,
    config_dir: &Path,
    owner_id: i64,
    account_key: &str,
    qrcode: &str,
    body: &Value,
    configured: &str,
    wake: &Notify,
) {
    let token = body
        .get("bot_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let user = body
        .get("ilink_user_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let bot_id = body
        .get("ilink_bot_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let named_base = body
        .get("baseurl")
        .and_then(Value::as_str)
        .filter(|base| !base.is_empty())
        .unwrap_or(configured);
    let Some(base) =
        tofu_channels_router::channels::platforms::wechat_trusted_base(named_base, configured)
    else {
        fail_login(
            store,
            account_key,
            qrcode,
            "failed",
            "微信 named an unexpected API host for this bot; the login was refused",
        )
        .await;
        return;
    };
    if token.is_empty() || user.is_empty() {
        fail_login(
            store,
            account_key,
            qrcode,
            "failed",
            "微信 confirmed the login without a bot token or user; start it again",
        )
        .await;
        return;
    }
    let thread = match tofu_channels_router::channels::model::bot_encode(&user) {
        Ok(encoded) => format!("wechat:uid:{encoded}"),
        Err(_) => {
            fail_login(
                store,
                account_key,
                qrcode,
                "failed",
                "微信 returned an unusable user id; start the login again",
            )
            .await;
            return;
        }
    };
    let entry = match random_hex(10) {
        Ok(suffix) => format!("{}.{suffix}", bot_vault_entry_name(owner_id, "wechat")),
        Err(_) => {
            set_session_error(
                store,
                account_key,
                qrcode,
                "Could not allocate the 微信 token entry; start the login again",
            )
            .await;
            return;
        }
    };
    let note = format!("微信 ClawBot token (Tofu owner {owner_id})");
    let cfg = config_dir.to_path_buf();
    let vault_entry = entry.clone();
    let vault_token = token.clone();
    let saved = crate::spawn_blocking(move || {
        crate::routes::fernet::vault_set_entry(&cfg, &vault_entry, &vault_token, Some(&note))
    })
    .await;
    if !matches!(saved, Ok(Ok(_))) {
        fail_login(
            store,
            account_key,
            qrcode,
            "failed",
            "Could not store the 微信 bot token; start the login again",
        )
        .await;
        return;
    }

    let moment = now_millis();
    let mut previous_managed: Option<String> = None;
    let accepted = update_pending(store, account_key, qrcode, |account| {
        previous_managed = account
            .get("credential")
            .and_then(Value::as_object)
            .filter(|credential| credential.get("managed").and_then(Value::as_bool) == Some(true))
            .and_then(|credential| credential.get("name"))
            .and_then(Value::as_str)
            .filter(|name| *name != entry.as_str())
            .map(str::to_owned);
        account.insert(
            "credential".to_owned(),
            json!({"name": entry, "managed": true}),
        );
        account.insert(
            "appId".to_owned(),
            if bot_id.is_empty() {
                Value::Null
            } else {
                json!(bot_id)
            },
        );
        account.insert(
            "apiBaseUrl".to_owned(),
            if base == configured {
                Value::Null
            } else {
                json!(base)
            },
        );
        account.insert("identity".to_owned(), json!({"uid": user, "name": ""}));
        account.insert("commandChat".to_owned(), json!(thread));
        account.insert("login".to_owned(), Value::Null);
        account.insert("cursor".to_owned(), json!(""));
        account.insert("enabled".to_owned(), Value::Bool(true));
        set_status(account, "connected", "", Some(moment), moment);
    })
    .await
    .unwrap_or(false);

    if !accepted {
        let cfg = config_dir.to_path_buf();
        let orphan = entry.clone();
        let _ = crate::spawn_blocking(move || {
            let _ = crate::routes::fernet::vault_delete_entry(&cfg, &orphan);
        })
        .await;
        return;
    }
    if let Some(previous) = previous_managed {
        let cfg = config_dir.to_path_buf();
        let _ = crate::spawn_blocking(move || {
            let _ = crate::routes::fernet::vault_delete_entry(&cfg, &previous);
        })
        .await;
    }
    wake.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_url_percent_encodes_the_qr_key() {
        assert_eq!(
            status_url("https://ilinkai.weixin.qq.com/", "a b&c"),
            "https://ilinkai.weixin.qq.com/ilink/bot/get_qrcode_status?qrcode=a%20b%26c"
        );
    }

    #[test]
    fn pending_requires_the_same_code_and_an_enabled_account() {
        let account = json!({
            "enabled": true,
            "login": {"state": "waiting", "qrcode": "q1", "content": "x"}
        });
        let account = account.as_object().unwrap().clone();
        assert!(is_pending(&account, "q1"));
        assert!(!is_pending(&account, "q2"));
        let mut disabled = account;
        disabled.insert("enabled".to_owned(), Value::Bool(false));
        assert!(!is_pending(&disabled, "q1"));
    }

    #[test]
    fn login_update_clears_the_code_and_keeps_the_state() {
        let mut account = json!({"login": {"state": "waiting", "qrcode": "q1", "content": "x"}})
            .as_object()
            .unwrap()
            .clone();
        set_login(&mut account, "scanned", "", true);
        assert_eq!(account["login"]["state"], "scanned");
        assert_eq!(account["login"]["qrcode"], "q1");
        assert_eq!(account["login"]["content"], "");
    }

    #[test]
    fn status_update_preserves_previous_connection_time() {
        let mut account = json!({"status": {"state": "authorizing", "connectedAtMs": 7}})
            .as_object()
            .unwrap()
            .clone();
        set_status(&mut account, "needs_login", "expired", None, 9);
        assert_eq!(account["status"]["state"], "needs_login");
        assert_eq!(account["status"]["connectedAtMs"], 7);
        assert_eq!(account["status"]["updatedAtMs"], 9);
    }

    #[test]
    fn random_uin_propagates_csprng_error_instead_of_zero() {
        let err = random_uin_with(|_| Err(())).unwrap_err();
        assert_eq!(err, "CSPRNG read failed");

        let encoded = random_uin_with(|buf| -> Result<(), ()> {
            *buf = [0x01, 0x02, 0x03, 0x04];
            Ok(())
        })
        .unwrap();
        assert_eq!(encoded, BASE64.encode(b"16909060"));

        let live = random_uin().unwrap();
        let decoded = String::from_utf8(BASE64.decode(live).unwrap()).unwrap();
        assert!(decoded.parse::<u32>().is_ok(), "unexpected UIN: {decoded}");
    }

    #[test]
    fn try_post_headers_fails_closed_on_csprng_error() {
        let err =
            try_post_headers_from_uin("tok", Err("CSPRNG read failed".to_owned())).unwrap_err();
        assert_eq!(err, "CSPRNG read failed");
        let headers = try_post_headers("tok").unwrap();
        assert!(headers.iter().any(|(k, _)| k == "X-WECHAT-UIN"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer tok"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == CONTENT_TYPE.as_str() && v == "application/json"));
    }

    #[test]
    fn wechat_login_polls_isolate_tenants_and_cancel_on_drop() {
        let polls = WeChatLoginPolls::default();
        let (tx_a, mut rx_a) = oneshot::channel();
        let (tx_b, mut rx_b) = oneshot::channel();
        assert!(polls
            .insert(
                "tenant-a".to_owned(),
                1,
                PollHandle {
                    qrcode: "qr-a".to_owned(),
                    cancel: tx_a,
                },
            )
            .is_none());
        // Same owner_id in a different tenant must not clobber tenant-a.
        assert!(polls
            .insert(
                "tenant-b".to_owned(),
                1,
                PollHandle {
                    qrcode: "qr-b".to_owned(),
                    cancel: tx_b,
                },
            )
            .is_none());
        assert!(rx_a.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());

        // Cleanup guard removes only the matching qrcode entry.
        {
            let _guard = PollCleanupGuard {
                polls: polls.weak_handle(),
                tenant_id: "tenant-a".to_owned(),
                owner_id: 1,
                qrcode: "qr-wrong".to_owned(),
            };
        }
        assert_eq!(polls.inner.lock().unwrap().len(), 2);
        {
            let _guard = PollCleanupGuard {
                polls: polls.weak_handle(),
                tenant_id: "tenant-a".to_owned(),
                owner_id: 1,
                qrcode: "qr-a".to_owned(),
            };
        }
        assert_eq!(polls.inner.lock().unwrap().len(), 1);

        // Dropping WeChatLoginPolls signals cancellation to remaining waiters.
        drop(polls);
        assert!(rx_b.try_recv().is_ok());
    }
}
