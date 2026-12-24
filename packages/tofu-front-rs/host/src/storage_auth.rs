//! Storage-backed bearer validation and the front-door auth gate.
//!
//! The credential authority remains `credential.validate`; this module does
//! not invent a transport or a second token store. Validation is synchronous in
//! `tofu-storage-client`, so the async gate runs it through `spawn_blocking`.
//! The audit touch is `credential.touch`, best-effort only: a failed touch never
//! rejects an already validated credential.

use crate::auth::{
    local_admin_context, normalise_scopes, open_mode_admin_context, process_agent_context,
    AuthContext, ADMIN_SCOPE, MOBILE_APK_SCOPE, PERSONAL_USER_ID,
};
use crate::auth_mode::{
    address_is_loopback, browser_request_is_cross_site, is_safe_method, open_mode_allows_remote,
    AuthMode,
};
use crate::authz::{self, AuthDecision};
use crate::credential::{select_credential, Source};
use hmac::{Hmac, Mac};
use http::HeaderMap;
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_api_contracts::generated_api_v1::Operation;
use tofu_storage_client::StorageV2Client;
use tokio::sync::{watch, Semaphore};

const TOKEN_PREFIXES: [&str; 2] = ["tofu_live_", "tofu_admin_"];
const PUSH_SESSION_COOKIE: &str = "tofu_push_session";
const SESSION_COOKIE: &str = "tofu_session";
const DEFAULT_PUSH_PROOF_SECRET: &str = "tofu-native-push-proof";

type HmacSha256 = Hmac<Sha256>;

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for raw in headers.get_all(http::header::COOKIE) {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        for pair in text.split(';') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim().to_owned());
            }
        }
    }
    None
}

/// Verify the HMAC-SHA256 `tofu.origin-proof.<hex>` subprotocol minted by
/// `routes/pages.rs::compute_push_session` against the HttpOnly `tofu_push_session`
/// and optional `tofu_session` cookies. Allows reverse-proxied / port-forwarded /
/// LAN-IP same-site browsers whose `Origin` differs from rewritten `Host`.
pub(crate) fn has_valid_push_origin_proof(headers: &HeaderMap) -> bool {
    let Some(proof_hex) = crate::push::socket::extract_push_origin_proof(headers) else {
        return false;
    };
    let Ok(provided_bytes) = hex::decode(proof_hex) else {
        return false;
    };
    if provided_bytes.len() != 32 {
        return false;
    }
    let Some(nonce) = cookie_value(headers, PUSH_SESSION_COOKIE).filter(|s| {
        s.len() >= 16
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }) else {
        return false;
    };
    let session_tok = cookie_value(headers, SESSION_COOKIE).unwrap_or_default();
    let secret = std::env::var("TOFU_PUSH_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PUSH_PROOF_SECRET.to_owned());
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(b"push-origin-proof:");
    mac.update(session_tok.as_bytes());
    mac.update(b":");
    mac.update(nonce.as_bytes());
    mac.verify_slice(&provided_bytes).is_ok()
}

/// Compare two secrets without an early exit on the first differing byte.
use tofu_bytes_util::constant_time_eq;
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
const TOUCH_CACHE_MAX: usize = 2048;
const MAX_CONCURRENT_TOUCHES: usize = 16;

/// Deferred best-effort audit touch produced during credential validation.
pub type DeferredTouch = Box<dyn FnOnce() + Send + 'static>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthError {
    Storage(String),
    InvalidRow,
    Connection(String),
}

impl std::error::Error for AuthError {}

impl std::fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(code) => write!(formatter, "storage unavailable: {code}"),
            Self::InvalidRow => write!(formatter, "credential row is invalid"),
            Self::Connection(detail) => {
                write!(formatter, "storage connection is invalid: {detail}")
            }
        }
    }
}

pub type AsyncDeferredTouch = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub type AsyncValidateFuture<'a> = Pin<
    Box<
        dyn Future<Output = Result<(Option<AuthContext>, Option<AsyncDeferredTouch>), AuthError>>
            + Send
            + 'a,
    >,
>;

/// Credential validation port. The production implementation is
/// [`StorageAuth`]; tests provide a deterministic fake.
pub trait CredentialValidator: Send + Sync {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError>;

    /// Non-blocking cache fast-path checked inline on the async worker thread
    /// before dispatching to `spawn_blocking`. Returns `Some(context)` only for
    /// a valid, unexpired cached credential.
    fn try_cached(&self, _token: &str) -> Option<AuthContext> {
        None
    }

    /// Validate a credential and optionally return a deferred best-effort
    /// audit touch so async callers can dispatch `credential.touch` off the
    /// request and WebSocket handshake critical path.
    fn validate_with_deferred_touch(
        &self,
        token: &str,
    ) -> Result<(Option<AuthContext>, Option<DeferredTouch>), AuthError> {
        self.validate(token).map(|context| (context, None))
    }

    /// Optional native async validation path (implemented by [`StorageAuth`]
    /// over the multiplexed `storage.v2` transport so callers avoid
    /// `spawn_blocking` on cold auth misses and background audit touches).
    fn validate_async<'a>(&'a self, _token: &'a str) -> Option<AsyncValidateFuture<'a>> {
        None
    }

    /// Explicitly invalidate any validator-local state associated with a raw
    /// credential token (e.g., immediately after revocation or logout).
    fn invalidate_token(&self, _token: &str) {}

    /// Explicitly invalidate any validator-local state associated with a
    /// credential id (`key_id`).
    fn invalidate_key_id(&self, _key_id: &str) {}

    /// Explicitly invalidate any validator-local state associated with an owner.
    fn invalidate_owner(&self, _owner_user_id: i64) {}

    /// Explicitly invalidate all validator-local state.
    fn invalidate_all(&self) {}
}

/// The two storage operations the auth owner needs. The production
/// implementation is [`StorageClientStore`]; tests provide a deterministic
/// store to prove prefix/hash/fail-closed/touch-failure behavior without a live
/// authority.
pub trait CredentialStore: Send + Sync {
    fn validate(&self, secret_hash: &str, now: f64) -> Result<Option<Value>, AuthError>;
    fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError>;

    fn validate_async<'a>(
        &'a self,
        _secret_hash: String,
        _now: f64,
    ) -> Option<Pin<Box<dyn Future<Output = Result<Option<Value>, AuthError>> + Send + 'a>>> {
        None
    }

    fn touch_async(
        &self,
        _payload: Map<String, Value>,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), AuthError>> + Send + 'static>>> {
        None
    }
}

struct StorageClientStore {
    client: Arc<StorageV2Client>,
}

impl CredentialStore for StorageClientStore {
    fn validate(&self, secret_hash: &str, now: f64) -> Result<Option<Value>, AuthError> {
        let payload = Map::from_iter([
            (
                "secret_hash".to_string(),
                Value::String(secret_hash.to_string()),
            ),
            ("now".to_string(), Value::from(now)),
        ]);
        self.client
            .query("credential.validate", Some(&payload), None, None)
            .map(|row| if row.is_null() { None } else { Some(row) })
            .map_err(|error| AuthError::Storage(error.code.clone()))
    }

    fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError> {
        self.client
            .command(
                "credential.touch",
                Some(payload),
                None,
                Some(self.client.request_timeout()),
            )
            .map(|_| ())
            .map_err(|error| AuthError::Storage(error.code.clone()))
    }

    fn validate_async<'a>(
        &'a self,
        secret_hash: String,
        now: f64,
    ) -> Option<Pin<Box<dyn Future<Output = Result<Option<Value>, AuthError>> + Send + 'a>>> {
        if !self.client.has_async_mux() {
            return None;
        }
        Some(Box::pin(async move {
            let payload = Map::from_iter([
                ("secret_hash".to_string(), Value::String(secret_hash)),
                ("now".to_string(), Value::from(now)),
            ]);
            self.client
                .query_async("credential.validate", Some(&payload), None, None)
                .await
                .map(|row| if row.is_null() { None } else { Some(row) })
                .map_err(|error| AuthError::Storage(error.code.clone()))
        }))
    }

    fn touch_async(
        &self,
        payload: Map<String, Value>,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), AuthError>> + Send + 'static>>> {
        if !self.client.has_async_mux() {
            return None;
        }
        let client = Arc::clone(&self.client);
        Some(Box::pin(async move {
            client
                .command_async(
                    "credential.touch",
                    Some(&payload),
                    None,
                    Some(client.request_timeout()),
                )
                .await
                .map(|_| ())
                .map_err(|error| AuthError::Storage(error.code.clone()))
        }))
    }
}

/// The storage authority connection used by the front door.
///
/// `owner_id` is the authority identity the host connects as (default
/// `TOFUDB_OWNER_ID`, personal id `1`). It is not the request principal.
pub struct StorageAuth {
    store: Arc<dyn CredentialStore>,
    owner_id: u64,
    /// Best-effort audit-touch throttle keyed by credential id (`key_id`).
    /// Only throttles `credential.touch` write amplification; never caches
    /// credential validity.
    touches: Mutex<BTreeMap<String, Instant>>,
    /// In-flight validations by secret hash: concurrent requests carrying
    /// the same credential (the browser page-load burst) coalesce onto one
    /// storage RPC instead of one RPC per request. Followers receive the
    /// leader's outcome; the deferred touch is executed by the leader only.
    ///
    /// Positive validations are intentionally NEVER cached across sequential
    /// requests with a TTL: desktop bridge tokens, password sessions, and API
    /// keys are revocable both in-process and out-of-process, so every new
    /// non-coalesced request validates against the storage authority directly
    /// over the multiplexed async transport and observes revocation immediately.
    inflight: Arc<Mutex<BTreeMap<String, Arc<InflightValidation>>>>,
    invalidation_generation: AtomicU64,
}

struct InflightValidation {
    result: Mutex<Option<Result<(Option<AuthContext>, Option<Map<String, Value>>), AuthError>>>,
    ready: Condvar,
}

impl InflightValidation {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn publish(
        &self,
        outcome: &Result<(Option<AuthContext>, Option<Map<String, Value>>), AuthError>,
    ) {
        let stored = outcome.clone();
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(stored);
        self.ready.notify_all();
    }
}

/// Removes the leader's in-flight entry on every exit path — including a
/// panic in the store — and wakes followers with a classified failure
/// instead of leaving them parked forever.
struct InflightGuard {
    flight: Arc<InflightValidation>,
    map: Arc<Mutex<BTreeMap<String, Arc<InflightValidation>>>>,
    key: String,
    armed: bool,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        {
            let mut slot = self.flight.result.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(Err(AuthError::Storage(
                    "validator_inflight_abandoned".to_string(),
                )));
            }
        }
        self.flight.ready.notify_all();
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
        {
            map.remove(&self.key);
        }
    }
}

/// Open one loopback-only `StorageV2Client` from a `TOFU_STORAGE_CONNECTION_FILE`.
///
/// Shared between `StorageAuth` (`credential.validate`/`credential.touch`) and
/// `ConversationSse` (read-only `turn.sync.changes`/`event.list`/`conversation_watch`)
/// so the front door holds one session pool per host.
pub fn open_storage_client(path: &Path, owner_id: u64) -> Result<Arc<StorageV2Client>, AuthError> {
    open_storage_client_for_admission(path, owner_id, None)
}

/// Open the selected authority with an optional scope pinned by the manager.
pub fn open_storage_client_for_admission(
    path: &Path,
    owner_id: u64,
    admitted_scope: Option<&str>,
) -> Result<Arc<StorageV2Client>, AuthError> {
    if path.as_os_str().is_empty() {
        return Err(AuthError::Connection("empty path".to_string()));
    }
    if owner_id == 0 {
        return Err(AuthError::Connection(
            "TOFUDB_OWNER_ID must be positive".to_string(),
        ));
    }
    let config =
        tofu_storage_client::read_admitted_connection_file(path, Some(owner_id), admitted_scope)
            .map_err(AuthError::Connection)?;
    let client = Arc::new(
        StorageV2Client::new(config).map_err(|error| AuthError::Storage(error.code.clone()))?,
    );
    client.install_credential_redaction(&crate::auth_mode::config_dir());
    Ok(client)
}

impl StorageAuth {
    pub fn from_client(client: Arc<StorageV2Client>, owner_id: u64) -> Self {
        Self {
            store: Arc::new(StorageClientStore { client }),
            owner_id,
            touches: Mutex::new(BTreeMap::new()),
            inflight: Arc::new(Mutex::new(BTreeMap::new())),
            invalidation_generation: AtomicU64::new(0),
        }
    }

    pub fn from_connection_file(path: &Path, owner_id: u64) -> Result<Self, AuthError> {
        let client = open_storage_client(path, owner_id)?;
        Ok(Self::from_client(client, owner_id))
    }

    #[cfg(test)]
    fn with_store(store: Arc<dyn CredentialStore>, owner_id: u64) -> Self {
        Self {
            store,
            owner_id,
            touches: Mutex::new(BTreeMap::new()),
            inflight: Arc::new(Mutex::new(BTreeMap::new())),
            invalidation_generation: AtomicU64::new(0),
        }
    }

    pub fn owner_id(&self) -> u64 {
        self.owner_id
    }

    pub fn invalidation_generation(&self) -> u64 {
        self.invalidation_generation.load(Ordering::SeqCst)
    }

    pub fn invalidate_token(&self, _token: &str) {
        self.invalidation_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn invalidate_key_id(&self, key_id: &str) {
        self.touches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key_id);
        self.invalidation_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn invalidate_owner(&self, _owner_user_id: i64) {
        self.touches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.invalidation_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn invalidate_all(&self) {
        self.touches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.invalidation_generation.fetch_add(1, Ordering::SeqCst);
    }

    fn validate_only_sync(
        &self,
        token: &str,
    ) -> Result<(Option<AuthContext>, Option<Map<String, Value>>), AuthError> {
        let normalized = token.trim();
        if !TOKEN_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
        {
            return Ok((None, None));
        }
        let secret_hash = sha256_hex(normalized);
        let (flight, leader) = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(&secret_hash) {
                Some(existing) => (Arc::clone(existing), false),
                None => {
                    let flight = Arc::new(InflightValidation::new());
                    map.insert(secret_hash.clone(), Arc::clone(&flight));
                    (flight, true)
                }
            }
        };
        if !leader {
            let mut slot = flight.result.lock().unwrap_or_else(|e| e.into_inner());
            while slot.is_none() {
                slot = flight
                    .ready
                    .wait(slot)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            return match slot.as_ref().expect("published above") {
                Ok((context, _shared_touch)) => Ok((context.clone(), None)),
                Err(error) => Err(error.clone()),
            };
        }
        let mut guard = InflightGuard {
            flight: Arc::clone(&flight),
            map: Arc::clone(&self.inflight),
            key: secret_hash.clone(),
            armed: true,
        };
        let outcome = self.validate_uncached(&secret_hash);
        flight.publish(&outcome);
        guard.armed = false;
        drop(guard);
        {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if map
                .get(&secret_hash)
                .is_some_and(|current| Arc::ptr_eq(current, &flight))
            {
                map.remove(&secret_hash);
            }
        }
        outcome
    }

    fn validate_uncached(
        &self,
        secret_hash: &str,
    ) -> Result<(Option<AuthContext>, Option<Map<String, Value>>), AuthError> {
        let now = unix_seconds();
        let row = self.store.validate(secret_hash, now)?;
        let Some(row) = row else {
            return Ok((None, None));
        };
        let context = context_from_row(&row)?;
        let touch_payload = self.prepare_touch_payload(&row, now);
        Ok((Some(context), touch_payload))
    }

    fn validate_sync(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        let (context, touch_payload) = self.validate_only_sync(token)?;
        if let Some(payload) = touch_payload {
            let _ = self.store.touch(&payload);
        }
        Ok(context)
    }

    fn prepare_touch_payload(&self, row: &Value, now: f64) -> Option<Map<String, Value>> {
        let credential_id = row.get("id").and_then(Value::as_str)?;
        let last_used = row.get("last_used_at").and_then(Value::as_f64);
        let now_instant = Instant::now();
        {
            let mut touches = self
                .touches
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(next) = touches.get(credential_id) {
                if *next > now_instant {
                    return None;
                }
            }
            if let Some(last_used) = last_used {
                if now - last_used < TOUCH_INTERVAL.as_secs_f64() {
                    touches.insert(credential_id.to_string(), now_instant + TOUCH_INTERVAL);
                    return None;
                }
            }
            touches.insert(credential_id.to_string(), now_instant + TOUCH_INTERVAL);
            while touches.len() > TOUCH_CACHE_MAX {
                let Some(first) = touches.keys().next().cloned() else {
                    break;
                };
                touches.remove(&first);
            }
        }
        Some(Map::from_iter([
            (
                "credential_id".to_string(),
                Value::String(credential_id.to_string()),
            ),
            (
                "owner_user_id".to_string(),
                row.get("owner_user_id").cloned().unwrap_or(Value::from(0)),
            ),
            (
                "tenant_id".to_string(),
                row.get("tenant_id")
                    .and_then(Value::as_str)
                    .map(|value| Value::String(value.to_string()))
                    .unwrap_or_else(|| Value::String(String::new())),
            ),
            ("used_at".to_string(), Value::from(now)),
            (
                "touch_if_before".to_string(),
                Value::from((now - TOUCH_INTERVAL.as_secs_f64()).max(0.0)),
            ),
        ]))
    }
}

impl CredentialValidator for StorageAuth {
    fn try_cached(&self, _token: &str) -> Option<AuthContext> {
        // Mutable storage credentials (desktop bridge tokens, sessions, API keys)
        // can be revoked in-process or out-of-process at any time; never serve
        // an unvalidated TTL-cached credential.
        None
    }

    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        self.validate_sync(token)
    }

    fn validate_with_deferred_touch(
        &self,
        token: &str,
    ) -> Result<(Option<AuthContext>, Option<DeferredTouch>), AuthError> {
        let (context, touch_payload) = self.validate_only_sync(token)?;
        let touch = touch_payload.map(|payload| {
            let store = Arc::clone(&self.store);
            Box::new(move || {
                let _ = store.touch(&payload);
            }) as DeferredTouch
        });
        Ok((context, touch))
    }

    fn validate_async<'a>(&'a self, token: &'a str) -> Option<AsyncValidateFuture<'a>> {
        let normalized = token.trim();
        if !TOKEN_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
        {
            return Some(Box::pin(async { Ok((None, None)) }));
        }
        let secret_hash = sha256_hex(normalized);
        let now = unix_seconds();
        let fut = self.store.validate_async(secret_hash, now)?;
        Some(Box::pin(async move {
            let row = fut.await?;
            let Some(row) = row else {
                return Ok((None, None));
            };
            let context = context_from_row(&row)?;
            let touch_payload = self.prepare_touch_payload(&row, now);
            let touch = touch_payload.map(|payload| {
                if let Some(fut) = self.store.touch_async(payload.clone()) {
                    Box::pin(async move {
                        let _ = fut.await;
                    }) as AsyncDeferredTouch
                } else {
                    let store = Arc::clone(&self.store);
                    Box::pin(async move {
                        let _ = crate::spawn_blocking(move || {
                            let _ = store.touch(&payload);
                        })
                        .await;
                    }) as AsyncDeferredTouch
                }
            });
            Ok((Some(context), touch))
        }))
    }

    fn invalidate_token(&self, token: &str) {
        StorageAuth::invalidate_token(self, token);
    }

    fn invalidate_key_id(&self, key_id: &str) {
        StorageAuth::invalidate_key_id(self, key_id);
    }

    fn invalidate_owner(&self, owner_user_id: i64) {
        StorageAuth::invalidate_owner(self, owner_user_id);
    }

    fn invalidate_all(&self) {
        StorageAuth::invalidate_all(self);
    }
}

/// The auth decision returned to the host. `Allow` continues to the proxy,
/// carrying the resolved [`AuthContext`] when one was authenticated; every
/// other variant is rendered before any upstream request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GateDecision {
    Allow(Option<AuthContext>),
    Unauthorized,
    Forbidden { missing_scope: String },
    ForbiddenCrossSite,
    MethodNotAllowed,
    NotFound,
    Unavailable { code: String },
}

impl GateDecision {
    pub fn status(&self) -> http::StatusCode {
        match self {
            Self::Allow(_) => http::StatusCode::OK,
            Self::Unauthorized => http::StatusCode::UNAUTHORIZED,
            Self::Forbidden { .. } | Self::ForbiddenCrossSite => http::StatusCode::FORBIDDEN,
            Self::MethodNotAllowed => http::StatusCode::METHOD_NOT_ALLOWED,
            Self::NotFound => http::StatusCode::NOT_FOUND,
            Self::Unavailable { .. } => http::StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    pub fn body(&self) -> Value {
        match self {
            Self::Allow(_) => Value::Null,
            Self::Unauthorized => {
                serde_json::json!({"error": "Authentication required"})
            }
            Self::Forbidden { missing_scope } => serde_json::json!({
                "error": format!("Missing required scope: {missing_scope}"),
                "missing_scope": missing_scope,
            }),
            Self::ForbiddenCrossSite => serde_json::json!({
                "error": "Cross-site request refused",
            }),
            Self::MethodNotAllowed => serde_json::json!({"error": "Method not allowed"}),
            Self::NotFound => serde_json::json!({"error": "Not found"}),
            Self::Unavailable { code } => serde_json::json!({
                "error": "Storage authority unavailable",
                "code": code,
            }),
        }
    }
}

/// Shared set of lowercase hostnames currently fronted by a managed public
/// tunnel (Cloudflare Quick/Named, FRP, Tailscale, or custom public URL).
///
/// Requests arriving for any registered host—or carrying Cloudflare tunnel
/// proxy headers (`cf-connecting-ip`, `cf-ray`) or a `.trycloudflare.com`
/// host—are NEVER granted `AuthMode::Open` loopback/remote bypass and must
/// always authenticate with a valid credential or session cookie.
#[derive(Clone, Default, Debug)]
pub struct ProtectedHosts {
    hosts: Arc<RwLock<BTreeSet<String>>>,
}

impl ProtectedHosts {
    pub fn insert(&self, host: impl Into<String>) {
        let normalized = normalize_host_header(&host.into());
        if normalized.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.hosts.write() {
            guard.insert(normalized);
        }
    }

    pub fn remove(&self, host: &str) {
        let normalized = normalize_host_header(host);
        if normalized.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.hosts.write() {
            guard.remove(&normalized);
        }
    }

    pub fn replace_single(&self, host: Option<&str>) {
        if let Ok(mut guard) = self.hosts.write() {
            guard.clear();
            if let Some(raw) = host {
                let normalized = normalize_host_header(raw);
                if !normalized.is_empty() {
                    guard.insert(normalized);
                }
            }
        }
    }

    pub fn contains(&self, host: &str) -> bool {
        let normalized = normalize_host_header(host);
        if normalized.is_empty() {
            return false;
        }
        self.hosts
            .read()
            .map(|guard| guard.contains(&normalized))
            .unwrap_or(false)
    }

    pub fn request_is_tunneled(&self, headers: &HeaderMap, host: &str) -> bool {
        if headers.contains_key("cf-connecting-ip") || headers.contains_key("cf-ray") {
            return true;
        }
        let check_host = |raw: &str| -> bool {
            let norm = normalize_host_header(raw);
            !norm.is_empty() && (norm.ends_with(".trycloudflare.com") || self.contains(&norm))
        };
        if check_host(host) {
            return true;
        }
        if let Some(xfh) = headers
            .get("x-forwarded-host")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
        {
            if check_host(xfh) {
                return true;
            }
        }
        false
    }
}

fn normalize_host_header(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(authority) = trimmed.parse::<http::uri::Authority>() {
        return authority
            .host()
            .trim_matches(['[', ']'])
            .to_ascii_lowercase();
    }
    trimmed
        .split(':')
        .next()
        .unwrap_or(trimmed)
        .trim_matches(['[', ']'])
        .to_ascii_lowercase()
}

type AsyncInflightOutcome = Result<Option<AuthContext>, GateDecision>;
type AsyncInflightMap = Mutex<BTreeMap<String, watch::Receiver<Option<AsyncInflightOutcome>>>>;

struct AsyncInflightLeaderGuard {
    map: Arc<AsyncInflightMap>,
    key: String,
    tx: Option<watch::Sender<Option<AsyncInflightOutcome>>>,
}

impl AsyncInflightLeaderGuard {
    fn publish(mut self, outcome: AsyncInflightOutcome) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(outcome));
        }
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&self.key);
    }
}

impl Drop for AsyncInflightLeaderGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(Err(GateDecision::Unavailable {
                code: "validator_task_failed".to_string(),
            })));
            let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
        }
    }
}

pub struct AuthGate {
    validator: Arc<dyn CredentialValidator>,
    /// `Some(mode)` pins a fixed policy (tests and explicit overrides);
    /// `None` resolves `AuthMode::current()` live (with exact `(mtime, len)`
    /// caching on `auth.json`) so runtime `PUT /api/v4/auth/mode` changes
    /// take effect immediately without restarting `tofu-server`.
    fixed_mode: Option<AuthMode>,
    /// Optional explicit `auth.json` override used by live-reload tests.
    live_auth_path: Option<std::path::PathBuf>,
    open_allow_remote: bool,
    open_mode_admin: AuthContext,
    /// One-shot capability handed by the native desktop launcher to its own
    /// server child. It is accepted only at the desktop poll boundary.
    process_agent_token: Option<String>,
    /// Active managed public-tunnel hostnames that must never bypass auth.
    protected_hosts: ProtectedHosts,
    /// Bounded concurrency budget for background best-effort `credential.touch`
    /// RPCs; excess touches are dropped rather than stalling requests.
    touch_permits: Arc<Semaphore>,
    /// Async in-flight coalescing map keyed by token SHA-256 so concurrent
    /// cold-cache bursts consume one `spawn_blocking` worker instead of
    /// parking N blocking OS threads on a `Condvar`.
    async_inflight: Arc<AsyncInflightMap>,
}

impl AuthGate {
    pub fn new(validator: Arc<dyn CredentialValidator>) -> Self {
        Self {
            validator,
            fixed_mode: None,
            live_auth_path: None,
            open_allow_remote: open_mode_allows_remote(),
            open_mode_admin: local_admin_context(),
            process_agent_token: None,
            protected_hosts: ProtectedHosts::default(),
            touch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_TOUCHES)),
            async_inflight: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn with_policy(
        validator: Arc<dyn CredentialValidator>,
        mode: AuthMode,
        open_allow_remote: bool,
    ) -> Self {
        Self {
            validator,
            fixed_mode: Some(mode),
            live_auth_path: None,
            open_allow_remote,
            open_mode_admin: local_admin_context(),
            process_agent_token: None,
            protected_hosts: ProtectedHosts::default(),
            touch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_TOUCHES)),
            async_inflight: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Bind the personal open-mode grant to the selected native authority's owner.
    pub fn with_open_mode_owner(mut self, owner_id: u64) -> Result<Self, String> {
        if self.fixed_mode.is_none() || self.fixed_mode == Some(AuthMode::Open) {
            let owner_id = i64::try_from(owner_id)
                .map_err(|_| "open-mode owner exceeds the supported identity range".to_owned())?;
            self.open_mode_admin = open_mode_admin_context(owner_id, None)?;
        }
        Ok(self)
    }

    pub fn with_protected_hosts(mut self, hosts: ProtectedHosts) -> Self {
        self.protected_hosts = hosts;
        self
    }

    pub fn request_is_tunneled(&self, headers: &HeaderMap, host: &str) -> bool {
        self.protected_hosts.request_is_tunneled(headers, host)
    }

    pub fn mode(&self) -> AuthMode {
        if let Some(mode) = self.fixed_mode {
            return mode;
        }
        if let Some(path) = &self.live_auth_path {
            return crate::auth_mode::read_file_state_cached(path)
                .map(|state| state.mode)
                .unwrap_or(AuthMode::Open);
        }
        AuthMode::current()
    }

    pub fn invalidate_token(&self, token: &str) {
        self.validator.invalidate_token(token);
    }

    pub fn invalidate_key_id(&self, key_id: &str) {
        self.validator.invalidate_key_id(key_id);
    }

    pub fn invalidate_owner(&self, owner_user_id: i64) {
        self.validator.invalidate_owner(owner_user_id);
    }

    pub fn invalidate_all(&self) {
        self.validator.invalidate_all();
    }

    /// Admit the packaged app's in-process node with the launcher-provided
    /// capability. An empty value disables the grant.
    pub fn with_process_agent_token(mut self, token: Option<String>) -> Self {
        self.process_agent_token = token.filter(|token| !token.trim().is_empty());
        self
    }

    /// Whether open mode grants this peer the application shell at `/`.
    ///
    /// The shell path is static, not a generated API operation, so the gate
    /// cannot decide it through [`authz::operation_for`]. In open mode every
    /// allowed peer may load the shell; API calls still pass through the
    /// ordinary operation/scope decision. Private modes never use this grant.
    pub fn open_mode_grants_shell(&self, peer: SocketAddr) -> bool {
        self.mode() == AuthMode::Open && (self.open_allow_remote || address_is_loopback(peer))
    }

    async fn authorize_bridge(
        &self,
        operation: &Operation,
        headers: &HeaderMap,
        path: &str,
    ) -> GateDecision {
        let secret = headers
            .get("x-bridge-secret")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(secret) = secret else {
            return GateDecision::Unauthorized;
        };
        if matches!(path, "/api/desktop/poll" | "/api/v4/desktop/poll")
            && self
                .process_agent_token
                .as_deref()
                .is_some_and(|expected| constant_time_eq(secret.as_bytes(), expected.as_bytes()))
        {
            return GateDecision::Allow(Some(process_agent_context()));
        }
        match self.validate_credential(secret.to_string()).await {
            Ok(Some(context))
                if context.scopes.contains("agents:bridge") && context.owner_user_id.is_some() =>
            {
                decide_scopes(operation, &context)
            }
            Ok(_) => GateDecision::Unauthorized,
            Err(refusal) => refusal,
        }
    }

    fn spawn_best_effort_touch(&self, touch: DeferredTouch) {
        let Ok(permit) = Arc::clone(&self.touch_permits).try_acquire_owned() else {
            return;
        };
        crate::spawn_task(async move {
            let _ = crate::spawn_blocking(move || {
                let _permit = permit;
                touch();
            })
            .await;
        });
    }

    fn spawn_best_effort_touch_async(&self, touch: AsyncDeferredTouch) {
        let Ok(permit) = Arc::clone(&self.touch_permits).try_acquire_owned() else {
            return;
        };
        crate::spawn_task(async move {
            let _permit = permit;
            touch.await;
        });
    }

    async fn validate_credential(
        &self,
        token: String,
    ) -> Result<Option<AuthContext>, GateDecision> {
        if let Some(context) = self.validator.try_cached(&token) {
            return Ok(Some(context));
        }
        let key = sha256_hex(token.trim());
        enum Role {
            Leader(AsyncInflightLeaderGuard),
            Follower(watch::Receiver<Option<AsyncInflightOutcome>>),
        }
        let role = {
            let mut map = self
                .async_inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(rx) = map.get(&key) {
                Role::Follower(rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(key.clone(), rx);
                Role::Leader(AsyncInflightLeaderGuard {
                    map: Arc::clone(&self.async_inflight),
                    key,
                    tx: Some(tx),
                })
            }
        };
        let leader_guard = match role {
            Role::Follower(mut rx) => loop {
                if let Some(outcome) = rx.borrow().clone() {
                    return outcome;
                }
                if rx.changed().await.is_err() {
                    return Err(GateDecision::Unavailable {
                        code: "validator_task_failed".to_string(),
                    });
                }
            },
            Role::Leader(guard) => guard,
        };
        let async_outcome = match self.validator.validate_async(&token) {
            Some(fut) => Some(fut.await),
            None => None,
        };
        let outcome = if let Some(result) = async_outcome {
            match result {
                Ok((context, touch)) => {
                    if let Some(touch) = touch {
                        self.spawn_best_effort_touch_async(touch);
                    }
                    Ok(context)
                }
                Err(AuthError::Storage(code)) => Err(GateDecision::Unavailable { code }),
                Err(_) => Ok(None),
            }
        } else {
            let validator = Arc::clone(&self.validator);
            match crate::spawn_blocking(move || validator.validate_with_deferred_touch(&token))
                .await
            {
                Ok(Ok((context, touch))) => {
                    if let Some(touch) = touch {
                        self.spawn_best_effort_touch(touch);
                    }
                    Ok(context)
                }
                Ok(Err(AuthError::Storage(code))) => Err(GateDecision::Unavailable { code }),
                Ok(Err(_)) => Ok(None),
                Err(_) => Err(GateDecision::Unavailable {
                    code: "validator_task_failed".to_string(),
                }),
            }
        };
        leader_guard.publish(outcome.clone());
        outcome
    }

    /// Validate a bridge secret for `/api/browser/ws`, enforcing the exact same
    /// `agents:bridge` scope and positive owner boundary as `/api/browser/poll`.
    pub(crate) async fn authorize_browser_ws_secret(&self, secret: &str) -> GateDecision {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return GateDecision::Unauthorized;
        }
        match self.validate_credential(trimmed.to_string()).await {
            Ok(Some(context))
                if context.scopes.contains("agents:bridge") && context.owner_user_id.is_some() =>
            {
                GateDecision::Allow(Some(context))
            }
            Ok(_) => GateDecision::Unauthorized,
            Err(refusal) => refusal,
        }
    }

    /// Authenticate an upgrade before a connection can read subscriptions or stop a task.
    pub(crate) async fn authorize_push(
        &self,
        headers: &HeaderMap,
        peer: SocketAddr,
        host: &str,
    ) -> GateDecision {
        // Explicit cross-site Fetch Metadata always refuses, even if a client
        // somehow supplied an origin proof.
        let explicit_cross_site = headers
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_some_and(|site| {
                let lower = site.to_ascii_lowercase();
                lower != "same-origin" && lower != "none"
            });
        if explicit_cross_site {
            return GateDecision::ForbiddenCrossSite;
        }
        let valid_origin_proof = has_valid_push_origin_proof(headers);
        if browser_request_is_cross_site(headers, host) && !valid_origin_proof {
            return GateDecision::ForbiddenCrossSite;
        }
        let candidate = select_credential(headers, None);
        if !candidate.token.is_empty() {
            match self.validate_credential(candidate.token).await {
                Ok(Some(context)) => return decide_push_scopes(&context),
                Ok(None) => {}
                Err(refusal) => return refusal,
            }
        }
        // An untrusted hostname pointing at loopback must not acquire an open
        // local-admin socket. Explicit remote-open mode is the existing opt-in;
        // a valid server-minted push origin proof also proves the page shell
        // came from this instance behind a local forwarder / reverse proxy.
        let local_host = host
            .parse::<http::uri::Authority>()
            .ok()
            .is_some_and(|authority| {
                let hostname = authority.host();
                hostname.eq_ignore_ascii_case("localhost")
                    || hostname
                        .trim_matches(['[', ']'])
                        .parse()
                        .is_ok_and(crate::auth_mode::is_loopback_ip)
            });
        if self.mode() == AuthMode::Open
            && !self.protected_hosts.request_is_tunneled(headers, host)
            && (self.open_allow_remote
                || (address_is_loopback(peer) && (local_host || valid_origin_proof)))
        {
            return GateDecision::Allow(Some(self.open_mode_admin.clone()));
        }
        GateDecision::Unauthorized
    }

    /// Decide one API request. The generated operation table decides
    /// `public` / `required_scopes`; this method selects a credential, verifies
    /// it through the storage-backed port, and applies the auth mode's
    /// open-mode/CSRF policy.
    pub async fn authorize(
        &self,
        headers: &HeaderMap,
        method: &str,
        path: &str,
        query: Option<&str>,
        peer: SocketAddr,
        host: &str,
    ) -> GateDecision {
        // `/` and `/index.html` are the authenticated SPA shell, not a
        // published API operation. They still accept a bearer, cookie or
        // first-link `?token=` credential; open mode keeps its loopback grant.
        if matches!(path, "/" | "/index.html")
            && (method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD"))
        {
            let candidate = select_credential(headers, query);
            let has_token = candidate.source != Source::None && !candidate.token.is_empty();
            if has_token {
                return match self.validate_credential(candidate.token).await {
                    Ok(Some(context)) => {
                        if context.via_open_mode
                            || context.scopes.iter().any(|scope| scope != MOBILE_APK_SCOPE)
                        {
                            GateDecision::Allow(Some(context))
                        } else {
                            GateDecision::Forbidden {
                                missing_scope: "conversations".to_string(),
                            }
                        }
                    }
                    Ok(None) => GateDecision::Unauthorized,
                    Err(refusal) => refusal,
                };
            }
            let tunneled = self.protected_hosts.request_is_tunneled(headers, host);
            if self.mode() == AuthMode::Open
                && !tunneled
                && (self.open_allow_remote || address_is_loopback(peer))
            {
                return GateDecision::Allow(Some(self.open_mode_admin.clone()));
            }
            return GateDecision::Unauthorized;
        }
        let Some(operation) = authz::operation_for(method, path) else {
            return if authz::path_has_any_operation(path) {
                GateDecision::MethodNotAllowed
            } else {
                GateDecision::NotFound
            };
        };
        if operation.bridge {
            return self.authorize_bridge(operation, headers, path).await;
        }
        let public = operation.public == Some(true);
        let candidate = select_credential(headers, query);
        let has_token = candidate.source != Source::None && !candidate.token.is_empty();
        let context = if has_token {
            match self.validate_credential(candidate.token).await {
                Ok(context) => context,
                Err(refusal) => return refusal,
            }
        } else {
            None
        };

        let tunneled = self.protected_hosts.request_is_tunneled(headers, host);
        if self.mode() == AuthMode::Open && !tunneled {
            if let Some(context) = &context {
                return decide_scopes(operation, context);
            }
            if !is_safe_method(method) && browser_request_is_cross_site(headers, host) {
                return GateDecision::ForbiddenCrossSite;
            }
            if self.open_allow_remote || address_is_loopback(peer) {
                return decide_scopes(operation, &self.open_mode_admin);
            }
        }

        if public {
            // Python validates a presented token before the public shortcut in
            // private modes; an explicitly bad credential is a 401 even here.
            if has_token && context.is_none() {
                return GateDecision::Unauthorized;
            }
            return GateDecision::Allow(context);
        }
        let Some(context) = context else {
            return GateDecision::Unauthorized;
        };
        decide_scopes(operation, &context)
    }
}

fn decide_push_scopes(context: &AuthContext) -> GateDecision {
    let Some(operation) = authz::websocket_operation_for("/api/push") else {
        return GateDecision::Forbidden {
            missing_scope: ADMIN_SCOPE.to_string(),
        };
    };
    decide_scopes(operation, context)
}

fn decide_scopes(operation: &Operation, context: &AuthContext) -> GateDecision {
    match authz::decide_for_operation(operation, Some(context)) {
        AuthDecision::Allow => GateDecision::Allow(Some(context.clone())),
        AuthDecision::Unauthorized => GateDecision::Unauthorized,
        AuthDecision::Forbidden { missing_scope } => GateDecision::Forbidden { missing_scope },
        AuthDecision::NotFound => GateDecision::NotFound,
    }
}

fn context_from_row(row: &Value) -> Result<AuthContext, AuthError> {
    let text = |name: &str| {
        row.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let scopes = row
        .get("scopes")
        .and_then(Value::as_array)
        .map(|values| normalise_scopes(values))
        .unwrap_or_default();
    let owner = row
        .get("owner_user_id")
        .and_then(Value::as_u64)
        .and_then(|value| i64::try_from(value).ok());
    let key_id = text("id");
    if key_id.is_empty() || owner.is_none() {
        return Err(AuthError::InvalidRow);
    }
    AuthContext {
        key_id,
        name: text("name"),
        scopes,
        rate_limit_rpm: row
            .get("rate_limit_rpm")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        rate_limit_tpd: row
            .get("rate_limit_tpd")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        via_open_mode: false,
        owner_user_id: owner,
        account_user_id: text("account_user_id"),
        tenant_id: row
            .get("tenant_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    }
    .validate()
    .map_err(|_| AuthError::InvalidRow)
}

use tofu_bytes_util::sha256_hex_str as sha256_hex;

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn default_owner_id() -> u64 {
    std::env::var("TOFUDB_OWNER_ID")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|value: &u64| *value > 0)
        .unwrap_or(PERSONAL_USER_ID as u64)
}

pub fn contains_scope(context: &AuthContext, scope: &str) -> bool {
    context.has_scope(scope) || context.scopes.contains(ADMIN_SCOPE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::local_admin_context;
    use http::header::HeaderValue;
    use serde_json::json;

    struct FakeValidator {
        token: String,
        result: Result<Option<AuthContext>, AuthError>,
    }

    impl CredentialValidator for FakeValidator {
        fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
            if token == self.token {
                self.result.clone()
            } else {
                Ok(None)
            }
        }
    }

    fn header(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_str(value).unwrap());
        headers
    }

    fn context_with(scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "key".to_string(),
            name: "key".to_string(),
            scopes: scopes.iter().map(|scope| (*scope).to_string()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    fn peer() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 50000))
    }

    fn make_gate(result: Result<Option<AuthContext>, AuthError>) -> AuthGate {
        AuthGate::with_policy(
            Arc::new(FakeValidator {
                token: "tofu_live_valid".to_string(),
                result,
            }),
            AuthMode::Private,
            false,
        )
    }

    #[tokio::test]
    async fn protected_route_requires_a_credential() {
        let usage = context_with(&["usage"]);
        let gate = make_gate(Ok(Some(usage.clone())));
        assert_eq!(
            gate.authorize(
                &HeaderMap::new(),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Unauthorized
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_unknown"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Unauthorized
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Allow(Some(usage))
        );
    }

    #[tokio::test]
    async fn scope_and_admin_are_decided_from_the_generated_table() {
        let gate = make_gate(Ok(Some(context_with(&["chat"]))));
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Forbidden {
                missing_scope: "usage".to_string()
            }
        );
        let admin = local_admin_context();
        let gate = make_gate(Ok(Some(admin.clone())));
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/oauth/subscriptions",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Allow(Some(admin))
        );
    }

    #[tokio::test]
    async fn native_owner_applies_to_open_mode_grants_only() {
        let credential = AuthContext {
            owner_user_id: Some(9),
            ..context_with(&["usage"])
        };
        let validator: Arc<dyn CredentialValidator> = Arc::new(FakeValidator {
            token: "tofu_live_valid".to_string(),
            result: Ok(Some(credential.clone())),
        });
        let open = AuthGate::with_policy(Arc::clone(&validator), AuthMode::Open, false)
            .with_open_mode_owner(7)
            .unwrap();
        let expected = GateDecision::Allow(Some(open_mode_admin_context(7, None).unwrap()));
        for path in ["/", "/api/v4/model-routing"] {
            assert_eq!(
                open.authorize(&HeaderMap::new(), "GET", path, None, peer(), "localhost")
                    .await,
                expected
            );
        }
        assert_eq!(
            open.authorize_push(&HeaderMap::new(), peer(), "localhost")
                .await,
            expected
        );
        assert!(open.with_open_mode_owner(u64::MAX).is_err());

        for mode in [AuthMode::Private, AuthMode::MultiUser] {
            let gate = AuthGate::with_policy(Arc::clone(&validator), mode, false)
                .with_open_mode_owner(7)
                .unwrap();
            assert_eq!(
                gate.authorize(
                    &HeaderMap::new(),
                    "GET",
                    "/api/v4/usage",
                    None,
                    peer(),
                    "localhost"
                )
                .await,
                GateDecision::Unauthorized
            );
            assert_eq!(
                gate.authorize(
                    &header("Bearer tofu_live_valid"),
                    "GET",
                    "/api/v4/usage",
                    None,
                    peer(),
                    "localhost",
                )
                .await,
                GateDecision::Allow(Some(credential.clone()))
            );
        }
    }

    #[tokio::test]
    async fn open_mode_is_loopback_only_and_rejects_cross_site_writes() {
        let validator: Arc<dyn CredentialValidator> = Arc::new(FakeValidator {
            token: "tofu_live_valid".to_string(),
            result: Ok(Some(context_with(&["usage"]))),
        });
        let open = AuthGate::with_policy(Arc::clone(&validator), AuthMode::Open, false);
        let loopback = SocketAddr::from(([127, 0, 0, 1], 50000));
        let remote = SocketAddr::from(([192, 168, 1, 2], 50000));
        assert_eq!(
            open.authorize(
                &HeaderMap::new(),
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Allow(Some(local_admin_context()))
        );
        assert_eq!(
            open.authorize(
                &HeaderMap::new(),
                "GET",
                "/api/v4/usage",
                None,
                remote,
                "front"
            )
            .await,
            GateDecision::Unauthorized
        );
        let allow_remote = AuthGate::with_policy(Arc::clone(&validator), AuthMode::Open, true);
        assert_eq!(
            allow_remote
                .authorize(
                    &HeaderMap::new(),
                    "GET",
                    "/api/v4/usage",
                    None,
                    remote,
                    "front"
                )
                .await,
            GateDecision::Allow(Some(local_admin_context()))
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::ORIGIN,
            http::HeaderValue::from_static("http://evil.test"),
        );
        assert_eq!(
            open.authorize(
                &headers,
                "POST",
                "/v1/chat/completions",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::ForbiddenCrossSite
        );
    }

    #[tokio::test]
    async fn bridge_paths_require_the_header_even_in_open_mode() {
        let bridge = context_with(&["agents:bridge"]);
        let open = AuthGate::with_policy(
            Arc::new(FakeValidator {
                token: "tofu_live_bridge".to_string(),
                result: Ok(Some(bridge.clone())),
            }),
            AuthMode::Open,
            true,
        );
        let loopback = SocketAddr::from(([127, 0, 0, 1], 50000));
        assert_eq!(
            open.authorize(
                &HeaderMap::new(),
                "POST",
                "/api/browser/poll",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Unauthorized
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-bridge-secret",
            http::HeaderValue::from_static("tofu_live_bridge"),
        );
        assert_eq!(
            open.authorize(
                &headers,
                "POST",
                "/api/browser/poll",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Allow(Some(bridge))
        );
        let mut wrong = HeaderMap::new();
        wrong.insert(
            "x-bridge-secret",
            http::HeaderValue::from_static("tofu_live_wrong"),
        );
        assert_eq!(
            open.authorize(&wrong, "POST", "/api/browser/poll", None, loopback, "front")
                .await,
            GateDecision::Unauthorized
        );
    }

    #[tokio::test]
    async fn process_capability_is_scoped_to_the_desktop_poll() {
        let gate = make_gate(Ok(None)).with_process_agent_token(Some("launcher-token".into()));
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-bridge-secret",
            HeaderValue::from_static("launcher-token"),
        );
        assert_eq!(
            gate.authorize(&headers, "POST", "/api/desktop/poll", None, peer(), "front")
                .await,
            GateDecision::Allow(Some(crate::auth::process_agent_context()))
        );
        // The same capability cannot authenticate another bridge surface.
        assert_eq!(
            gate.authorize(&headers, "POST", "/api/browser/poll", None, peer(), "front")
                .await,
            GateDecision::Unauthorized
        );
        let disabled = make_gate(Ok(None));
        assert_eq!(
            disabled
                .authorize(&headers, "POST", "/api/desktop/poll", None, peer(), "front")
                .await,
            GateDecision::Unauthorized
        );
    }

    #[tokio::test]
    async fn private_public_paths_accept_no_token_but_reject_a_bad_token() {
        let usage = context_with(&["usage"]);
        let gate = make_gate(Ok(Some(usage.clone())));
        let peer = peer();
        assert_eq!(
            gate.authorize(&HeaderMap::new(), "GET", "/api/health", None, peer, "front")
                .await,
            GateDecision::Allow(None)
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/health",
                None,
                peer,
                "front"
            )
            .await,
            GateDecision::Allow(Some(usage))
        );
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_bad"),
                "GET",
                "/api/health",
                None,
                peer,
                "front"
            )
            .await,
            GateDecision::Unauthorized
        );
    }

    #[tokio::test]
    async fn storage_failure_is_unavailable_not_unauthorized() {
        let gate = make_gate(Err(AuthError::Storage("database_timeout".to_string())));
        assert_eq!(
            gate.authorize(
                &header("Bearer tofu_live_valid"),
                "GET",
                "/api/v4/usage",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Unavailable {
                code: "database_timeout".to_string()
            }
        );
        assert_eq!(
            gate.authorize(
                &HeaderMap::new(),
                "GET",
                "/api/v4/nope",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::NotFound
        );
        assert_eq!(
            gate.authorize(
                &HeaderMap::new(),
                "GET",
                "/api/health",
                None,
                peer(),
                "front"
            )
            .await,
            GateDecision::Allow(None)
        );
    }

    #[test]
    fn token_hash_and_prefix_are_python_compatible() {
        assert_eq!(
            sha256_hex("tofu_live_abc"),
            "f360d3ae5ad2e941106832ef9843dd64e89bb523cfb164e01bebd6425cf279ab"
        );
        assert!(["tofu_live_", "tofu_admin_"]
            .iter()
            .any(|prefix| "tofu_live_x".starts_with(prefix)));
        assert!(context_from_row(&json!({
            "id": "key",
            "name": "name",
            "scopes": ["usage"],
            "rate_limit_rpm": 1,
            "rate_limit_tpd": 2,
            "owner_user_id": 7,
            "account_user_id": "",
            "tenant_id": null
        }))
        .is_ok());
    }

    #[test]
    fn open_mode_shell_grant_follows_mode_and_peer_policy() {
        let validator = || {
            Arc::new(FakeValidator {
                token: "tofu_live_valid".to_string(),
                result: Ok(None),
            }) as Arc<dyn CredentialValidator>
        };
        let open = AuthGate::with_policy(validator(), AuthMode::Open, false);
        assert!(open.open_mode_grants_shell(peer()));
        assert!(!open.open_mode_grants_shell(SocketAddr::from(([192, 168, 1, 7], 50000))));
        let open_remote = AuthGate::with_policy(validator(), AuthMode::Open, true);
        assert!(open_remote.open_mode_grants_shell(SocketAddr::from(([192, 168, 1, 7], 50000))));
        let private = AuthGate::with_policy(validator(), AuthMode::Private, true);
        assert!(!private.open_mode_grants_shell(peer()));
    }
}

#[cfg(test)]
mod credential_store_tests {
    use super::*;
    use serde_json::json;

    struct FakeStore {
        row: Option<Value>,
        validate_error: Option<AuthError>,
        touch_error: Option<AuthError>,
        seen_hash: Mutex<Option<String>>,
        touches: Mutex<Vec<Map<String, Value>>>,
    }

    impl CredentialStore for FakeStore {
        fn validate(&self, secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
            *self.seen_hash.lock().unwrap() = Some(secret_hash.to_string());
            if let Some(error) = &self.validate_error {
                return Err(error.clone());
            }
            Ok(self.row.clone())
        }

        fn touch(&self, payload: &Map<String, Value>) -> Result<(), AuthError> {
            self.touches.lock().unwrap().push(payload.clone());
            if let Some(error) = &self.touch_error {
                return Err(error.clone());
            }
            Ok(())
        }
    }

    fn auth(store: FakeStore) -> StorageAuth {
        StorageAuth::with_store(Arc::new(store), 1)
    }

    fn row() -> Value {
        json!({
            "id": "key-1",
            "name": "owner key",
            "scopes": ["usage"],
            "rate_limit_rpm": 10,
            "rate_limit_tpd": 20,
            "owner_user_id": 7,
            "account_user_id": "acct-1",
            "tenant_id": "tenant-1",
            "last_used_at": 1.0
        })
    }

    #[test]
    fn unknown_prefix_never_reaches_storage() {
        let store = Arc::new(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        let auth = StorageAuth::with_store(store.clone(), 1);
        assert_eq!(auth.validate("not-a-tofu-token").unwrap(), None);
        assert!(store.seen_hash.lock().unwrap().is_none());
    }

    #[test]
    fn valid_token_hashes_and_returns_the_auth_context() {
        let auth = auth(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        let context = auth.validate("  tofu_live_abc  ").unwrap().unwrap();
        assert_eq!(context.key_id, "key-1");
        assert_eq!(context.owner_user_id, Some(7));
        assert_eq!(context.tenant_id.as_deref(), Some("tenant-1"));
    }

    #[test]
    fn unknown_token_and_storage_failure_are_distinct() {
        let absent = auth(FakeStore {
            row: None,
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        assert_eq!(absent.validate("tofu_live_none").unwrap(), None);
        let failed = auth(FakeStore {
            row: None,
            validate_error: Some(AuthError::Storage("database_timeout".to_string())),
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        assert!(matches!(
            failed.validate("tofu_live_none"),
            Err(AuthError::Storage(code)) if code == "database_timeout"
        ));
    }

    #[test]
    fn concurrent_validations_of_one_token_coalesce_to_one_store_call() {
        struct GatedCountingStore {
            row: Value,
            calls: std::sync::atomic::AtomicUsize,
            entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl CredentialStore for GatedCountingStore {
            fn validate(&self, _secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(Some(self.row.clone()))
            }

            fn touch(&self, _payload: &Map<String, Value>) -> Result<(), AuthError> {
                Ok(())
            }
        }

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let store = Arc::new(GatedCountingStore {
            row: row(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let auth = Arc::new(StorageAuth::with_store(store.clone(), 1));
        let secret_hash = sha256_hex("tofu_live_abc");

        // Start leader thread and wait deterministically until it is inside `store.validate`.
        let leader_auth = Arc::clone(&auth);
        let leader = std::thread::spawn(move || {
            leader_auth
                .validate("tofu_live_abc")
                .unwrap()
                .unwrap()
                .key_id
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("leader must enter store.validate");

        // Spawn 7 followers and wait until every follower has attached to the
        // single in-flight entry (leader + InflightGuard + inflight map + 7 followers = 10).
        let mut handles = Vec::with_capacity(8);
        handles.push(leader);
        for _ in 0..7 {
            let follower_auth = Arc::clone(&auth);
            handles.push(std::thread::spawn(move || {
                follower_auth
                    .validate("tofu_live_abc")
                    .unwrap()
                    .unwrap()
                    .key_id
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let count = auth
                .inflight
                .lock()
                .unwrap()
                .get(&secret_hash)
                .map(Arc::strong_count)
                .unwrap_or(0);
            if count >= 10 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "followers did not attach to in-flight validation (strong_count={count})"
            );
            std::thread::yield_now();
        }
        release_tx.send(()).expect("release leader");

        for handle in handles {
            assert_eq!(handle.join().unwrap(), "key-1");
        }
        assert_eq!(
            store.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent same-token validations must share one storage RPC"
        );

        // A later sequential validation re-checks the authority directly so
        // any revocation committed in-process or out-of-process takes effect
        // immediately (no stale TTL window).
        assert!(auth.validate("tofu_live_abc").unwrap().is_some());
        assert_eq!(store.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn revoked_desktop_session_and_api_credentials_immediately_return_unauthorized() {
        struct RevocableStore {
            rows: Mutex<BTreeMap<String, Value>>,
            calls: std::sync::atomic::AtomicUsize,
        }

        impl RevocableStore {
            fn new() -> Self {
                Self {
                    rows: Mutex::new(BTreeMap::new()),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                }
            }

            fn insert_token(&self, token: &str, row: Value) {
                self.rows
                    .lock()
                    .unwrap()
                    .insert(sha256_hex(token.trim()), row);
            }

            fn revoke_token(&self, token: &str) {
                self.rows.lock().unwrap().remove(&sha256_hex(token.trim()));
            }
        }

        impl CredentialStore for RevocableStore {
            fn validate(&self, secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.rows.lock().unwrap().get(secret_hash).cloned())
            }

            fn touch(&self, _payload: &Map<String, Value>) -> Result<(), AuthError> {
                Ok(())
            }

            fn validate_async<'a>(
                &'a self,
                secret_hash: String,
                _now: f64,
            ) -> Option<Pin<Box<dyn Future<Output = Result<Option<Value>, AuthError>> + Send + 'a>>>
            {
                Some(Box::pin(async move {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Ok(self.rows.lock().unwrap().get(&secret_hash).cloned())
                }))
            }
        }

        let store = Arc::new(RevocableStore::new());
        let desktop_token = "tofu_live_desktop_bridge_1";
        let session_token = "tofu_live_password_session_1";
        let api_token = "tofu_live_owner_api_key_1";
        store.insert_token(
            desktop_token,
            json!({
                "id": "desktop-1",
                "name": "Desktop Node",
                "scopes": ["agents:bridge"],
                "owner_user_id": 7,
                "account_user_id": "",
                "tenant_id": null,
            }),
        );
        store.insert_token(
            session_token,
            json!({
                "id": "session-1",
                "name": "Browser Session",
                "scopes": ["usage", "chat"],
                "owner_user_id": 7,
                "account_user_id": "acct-1",
                "tenant_id": null,
            }),
        );
        store.insert_token(
            api_token,
            json!({
                "id": "api-key-1",
                "name": "API Key",
                "scopes": ["usage", "conversations"],
                "owner_user_id": 7,
                "account_user_id": "acct-1",
                "tenant_id": null,
            }),
        );

        let auth = Arc::new(StorageAuth::with_store(
            Arc::clone(&store) as Arc<dyn CredentialStore>,
            7,
        ));
        let gate = AuthGate::with_policy(
            Arc::clone(&auth) as Arc<dyn CredentialValidator>,
            AuthMode::Private,
            false,
        );
        let loopback = SocketAddr::from(([127, 0, 0, 1], 50000));

        // 1. Desktop bridge token: allowed before revocation, IMMEDIATELY 401 after revoke/replace.
        let mut desktop_headers = HeaderMap::new();
        desktop_headers.insert(
            "x-bridge-secret",
            http::HeaderValue::from_static(desktop_token),
        );
        assert!(matches!(
            gate.authorize(
                &desktop_headers,
                "POST",
                "/api/desktop/poll",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Allow(Some(_))
        ));
        assert!(auth.try_cached(desktop_token).is_none());
        store.revoke_token(desktop_token);
        gate.invalidate_key_id("desktop-1");
        assert_eq!(
            gate.authorize(
                &desktop_headers,
                "POST",
                "/api/desktop/poll",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Unauthorized,
            "revoked desktop token must never return a stale cached 200 OK"
        );

        // 2. Session cookie token: allowed before logout, IMMEDIATELY 401 after logout/revoke
        //    (even when revoked out-of-process without calling gate.invalidate_*).
        let mut session_headers = HeaderMap::new();
        session_headers.insert(
            http::header::COOKIE,
            http::HeaderValue::from_str(&format!("tofu_session={session_token}")).unwrap(),
        );
        assert!(matches!(
            gate.authorize(
                &session_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Allow(Some(_))
        ));
        store.revoke_token(session_token);
        assert_eq!(
            gate.authorize(
                &session_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Unauthorized,
            "logged-out session cookie must immediately fail with 401"
        );

        // 3. API bearer token: allowed before revocation, IMMEDIATELY 401 on HTTP & push after revoke.
        let mut api_headers = HeaderMap::new();
        api_headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_str(&format!("Bearer {api_token}")).unwrap(),
        );
        assert!(matches!(
            gate.authorize(
                &api_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Allow(Some(_))
        ));
        assert!(matches!(
            gate.authorize_push(&api_headers, loopback, "front").await,
            GateDecision::Allow(Some(_))
        ));
        store.revoke_token(api_token);
        assert_eq!(
            gate.authorize(
                &api_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front"
            )
            .await,
            GateDecision::Unauthorized
        );
        assert_eq!(
            gate.authorize_push(&api_headers, loopback, "front").await,
            GateDecision::Unauthorized
        );
        assert!(auth.validate(api_token).unwrap().is_none());
        assert_eq!(auth.invalidation_generation(), 1);
        gate.invalidate_all();
        assert_eq!(auth.invalidation_generation(), 2);
    }

    #[test]
    fn audit_touch_failure_never_rejects_a_validated_credential() {
        let auth = auth(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: Some(AuthError::Storage("database_busy".to_string())),
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        assert!(auth.validate("tofu_live_abc").unwrap().is_some());
    }

    #[tokio::test]
    async fn authorize_push_does_not_block_on_slow_audit_touch() {
        struct BlockingTouchStore {
            row: Value,
            started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl CredentialStore for BlockingTouchStore {
            fn validate(&self, _secret_hash: &str, _now: f64) -> Result<Option<Value>, AuthError> {
                Ok(Some(self.row.clone()))
            }

            fn touch(&self, _payload: &Map<String, Value>) -> Result<(), AuthError> {
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = self.release.lock().unwrap().take();
                if let Some(rx) = rx {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                Ok(())
            }
        }

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut push_row = row();
        push_row["scopes"] = json!(["usage", "conversations"]);
        let store = Arc::new(BlockingTouchStore {
            row: push_row,
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let gate = AuthGate::with_policy(
            Arc::new(StorageAuth::with_store(store, 1)),
            AuthMode::Private,
            false,
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            http::header::HeaderValue::from_static("Bearer tofu_live_abc"),
        );
        let decision = gate
            .authorize_push(&headers, SocketAddr::from(([127, 0, 0, 1], 50000)), "front")
            .await;
        assert!(matches!(decision, GateDecision::Allow(Some(_))));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), started_rx).await,
            Ok(Ok(()))
        ));
        let _ = release_tx.send(());
    }

    #[tokio::test]
    async fn tunnel_traffic_never_bypasses_auth_in_open_mode() {
        let protected = ProtectedHosts::default();
        let store = Arc::new(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        let gate = AuthGate::with_policy(
            Arc::new(StorageAuth::with_store(store, 1)),
            AuthMode::Open,
            true, // even with open_allow_remote, tunneled requests MUST require auth
        )
        .with_protected_hosts(protected.clone());
        let loopback = SocketAddr::from(([127, 0, 0, 1], 51234));

        // 1. Plain loopback request without tunnel headers is allowed in Open mode.
        let plain = HeaderMap::new();
        assert!(matches!(
            gate.authorize(&plain, "GET", "/", None, loopback, "localhost:15000")
                .await,
            GateDecision::Allow(Some(_))
        ));

        // 2. Cloudflare tunnel headers force auth even from loopback TCP peer.
        let mut cf_headers = HeaderMap::new();
        cf_headers.insert(
            "cf-connecting-ip",
            http::header::HeaderValue::from_static("203.0.113.10"),
        );
        assert!(matches!(
            gate.authorize(&cf_headers, "GET", "/", None, loopback, "localhost:15000")
                .await,
            GateDecision::Unauthorized
        ));
        assert!(matches!(
            gate.authorize(
                &cf_headers,
                "GET",
                "/api/v4/resources/hub",
                None,
                loopback,
                "localhost:15000"
            )
            .await,
            GateDecision::Unauthorized
        ));
        assert!(matches!(
            gate.authorize_push(&cf_headers, loopback, "localhost:15000")
                .await,
            GateDecision::Unauthorized
        ));

        // 3. *.trycloudflare.com host blocks open bypass even without CF headers.
        assert!(matches!(
            gate.authorize(
                &plain,
                "GET",
                "/",
                None,
                loopback,
                "campus-demo-42.trycloudflare.com"
            )
            .await,
            GateDecision::Unauthorized
        ));

        // 4. Registered custom tunnel host blocks open bypass until cleared.
        protected.replace_single(Some("tofu.lab.example.com"));
        assert!(matches!(
            gate.authorize(
                &plain,
                "GET",
                "/api/v4/resources/hub",
                None,
                loopback,
                "tofu.lab.example.com"
            )
            .await,
            GateDecision::Unauthorized
        ));

        // 5. Valid bearer token passes cleanly through the protected tunnel host.
        let mut authed = HeaderMap::new();
        authed.insert(
            "authorization",
            http::header::HeaderValue::from_static("Bearer tofu_live_abc"),
        );
        authed.insert(
            "cf-ray",
            http::header::HeaderValue::from_static("9abc1234-HKG"),
        );
        assert!(matches!(
            gate.authorize(&authed, "GET", "/", None, loopback, "tofu.lab.example.com")
                .await,
            GateDecision::Allow(Some(_))
        ));

        // 6. Stopping the tunnel clears the custom host protection.
        protected.replace_single(None);
        assert!(matches!(
            gate.authorize(&plain, "GET", "/", None, loopback, "tofu.lab.example.com")
                .await,
            GateDecision::Allow(Some(_))
        ));
    }

    #[tokio::test]
    async fn authorize_push_accepts_valid_origin_proof_across_proxy_host_rewrite_and_rejects_forged(
    ) {
        let store = Arc::new(FakeStore {
            row: Some(row()),
            validate_error: None,
            touch_error: None,
            seen_hash: Mutex::new(None),
            touches: Mutex::new(Vec::new()),
        });
        let gate = AuthGate::with_policy(
            Arc::new(StorageAuth::with_store(store, 1)),
            AuthMode::Open,
            false,
        );
        let loopback = SocketAddr::from(([127, 0, 0, 1], 51235));
        let nonce = "abcdef0123456789abcdef0123456789";
        let secret = std::env::var("TOFU_PUSH_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_PUSH_PROOF_SECRET.to_owned());
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(b"push-origin-proof::");
        mac.update(nonce.as_bytes());
        let valid_proof = hex::encode(mac.finalize().into_bytes());

        // 1. Reverse-proxied / port-forwarded browser: Origin != Host, valid proof + cookie -> Allow.
        let mut proxied = HeaderMap::new();
        proxied.insert(
            http::header::ORIGIN,
            http::header::HeaderValue::from_static("https://ide.example.com"),
        );
        proxied.insert(
            http::header::COOKIE,
            http::header::HeaderValue::from_str(&format!("{PUSH_SESSION_COOKIE}={nonce}")).unwrap(),
        );
        proxied.insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            http::header::HeaderValue::from_str(&format!(
                "tofu.push.v1, tofu.origin-proof.{valid_proof}"
            ))
            .unwrap(),
        );
        assert!(matches!(
            gate.authorize_push(&proxied, loopback, "127.0.0.1:15000")
                .await,
            GateDecision::Allow(Some(_))
        ));
        // Also works when reverse proxy forwards external/LAN Host to loopback.
        assert!(matches!(
            gate.authorize_push(&proxied, loopback, "10.0.0.5:15000")
                .await,
            GateDecision::Allow(Some(_))
        ));

        // 2. Missing proof when Origin != Host -> 403 ForbiddenCrossSite.
        let mut missing_proof = HeaderMap::new();
        missing_proof.insert(
            http::header::ORIGIN,
            http::header::HeaderValue::from_static("https://evil.example.com"),
        );
        missing_proof.insert(
            http::header::COOKIE,
            http::header::HeaderValue::from_str(&format!("{PUSH_SESSION_COOKIE}={nonce}")).unwrap(),
        );
        assert_eq!(
            gate.authorize_push(&missing_proof, loopback, "127.0.0.1:15000")
                .await,
            GateDecision::ForbiddenCrossSite
        );

        // 3. Forged proof -> 403 ForbiddenCrossSite.
        let mut forged = proxied.clone();
        forged.insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            http::header::HeaderValue::from_str(&format!(
                "tofu.push.v1, tofu.origin-proof.{}",
                "0".repeat(64)
            ))
            .unwrap(),
        );
        assert_eq!(
            gate.authorize_push(&forged, loopback, "127.0.0.1:15000")
                .await,
            GateDecision::ForbiddenCrossSite
        );

        // 4. Explicit Sec-Fetch-Site: cross-site -> always 403 even with proof.
        let mut cross_fetch = proxied.clone();
        cross_fetch.insert(
            "sec-fetch-site",
            http::header::HeaderValue::from_static("cross-site"),
        );
        assert_eq!(
            gate.authorize_push(&cross_fetch, loopback, "127.0.0.1:15000")
                .await,
            GateDecision::ForbiddenCrossSite
        );
    }

    #[tokio::test]
    async fn authorize_push_and_shell_enforce_scope_boundary() {
        struct FixedContextValidator(AuthContext);
        impl CredentialValidator for FixedContextValidator {
            fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
                Ok(Some(self.0.clone()))
            }
        }
        let make_gate = |scopes: &[&str]| {
            let ctx = AuthContext {
                key_id: "k-push".to_string(),
                name: "push".to_string(),
                scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(7),
                account_user_id: "acct-7".to_string(),
                tenant_id: None,
            };
            AuthGate::with_policy(
                Arc::new(FixedContextValidator(ctx)),
                AuthMode::Private,
                false,
            )
        };
        let loopback = SocketAddr::from(([127, 0, 0, 1], 51236));
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_static("Bearer tofu_live_push_scope_test"),
        );

        for denied in [&[][..], &["mobile:apk"][..], &["usage"][..]] {
            let decision = make_gate(denied)
                .authorize_push(&headers, loopback, "127.0.0.1:15000")
                .await;
            assert!(
                matches!(decision, GateDecision::Forbidden { .. }),
                "authorize_push must reject {denied:?} with Forbidden, got {decision:?}"
            );
        }
        for allowed in [&["conversations"][..], &["admin"][..]] {
            let decision = make_gate(allowed)
                .authorize_push(&headers, loopback, "127.0.0.1:15000")
                .await;
            assert!(
                matches!(decision, GateDecision::Allow(Some(_))),
                "authorize_push must allow {allowed:?}, got {decision:?}"
            );
        }
        for shell_denied in [&[][..], &["mobile:apk"][..]] {
            let decision = make_gate(shell_denied)
                .authorize(&headers, "GET", "/", None, loopback, "127.0.0.1:15000")
                .await;
            assert!(
                matches!(decision, GateDecision::Forbidden { .. }),
                "GET / must reject {shell_denied:?} with Forbidden, got {decision:?}"
            );
        }
        let usage_shell = make_gate(&["usage"])
            .authorize(&headers, "GET", "/", None, loopback, "127.0.0.1:15000")
            .await;
        assert!(matches!(usage_shell, GateDecision::Allow(Some(_))));
    }
}

#[cfg(test)]
mod real_storage_tests {
    use super::*;
    use serde_json::json;
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use tofu_contracts::storage_protocol::{
        derive_auth_token, read_frame_or_eof_with_admission, write_frame, Message, Response,
    };

    /// Minimal hermetic loopback `storage.v2` wire responder for end-to-end
    /// `StorageAuth::from_connection_file` -> `StorageV2Client` -> `AuthGate` testing.
    struct MockStorageV2Server {
        addr: SocketAddr,
        unavailable: Arc<AtomicBool>,
        seen_hashes: Arc<Mutex<Vec<String>>>,
        shutdown: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockStorageV2Server {
        fn start(secret: &[u8], known_hash: String, known_row: Value) -> Self {
            let expected_auth = derive_auth_token(secret).expect("valid storage secret");
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind storage.v2 listener");
            let addr = listener.local_addr().expect("listener local_addr");
            let unavailable = Arc::new(AtomicBool::new(false));
            let seen_hashes = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));

            let srv_unavailable = Arc::clone(&unavailable);
            let srv_hashes = Arc::clone(&seen_hashes);
            let srv_shutdown = Arc::clone(&shutdown);

            let handle = std::thread::spawn(move || {
                while !srv_shutdown.load(AtomicOrdering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if srv_shutdown.load(AtomicOrdering::Acquire) {
                        break;
                    }
                    let expected_auth = expected_auth;
                    let known_hash = known_hash.clone();
                    let known_row = known_row.clone();
                    let unavailable = Arc::clone(&srv_unavailable);
                    let seen_hashes = Arc::clone(&srv_hashes);
                    let shutdown = Arc::clone(&srv_shutdown);

                    std::thread::spawn(move || {
                        let Ok(reader_stream) = stream.try_clone() else {
                            return;
                        };
                        let mut reader = BufReader::new(reader_stream);
                        let Ok(Some(Message::Hello(hello))) =
                            read_frame_or_eof_with_admission(&mut reader, |_| Ok(()))
                        else {
                            return;
                        };
                        let schema_id = *hello.schema_ids.last().unwrap_or(&1);
                        let hello_resp = if hello.auth_token == expected_auth {
                            Message::Response(Response {
                                correlation_id: hello.correlation_id,
                                schema_id,
                                payload: Vec::new(),
                                status: 0,
                                error_code: None,
                                error_message: None,
                                retryable: false,
                            })
                        } else {
                            Message::Response(Response {
                                correlation_id: hello.correlation_id,
                                schema_id,
                                payload: Vec::new(),
                                status: 1,
                                error_code: Some("authentication_failed".to_owned()),
                                error_message: Some("invalid storage token".to_owned()),
                                retryable: false,
                            })
                        };
                        if write_frame(&mut stream, &hello_resp).is_err() {
                            return;
                        }
                        if hello.auth_token != expected_auth {
                            return;
                        }

                        while !shutdown.load(AtomicOrdering::Acquire) {
                            let Ok(Some(Message::Request(req))) =
                                read_frame_or_eof_with_admission(&mut reader, |_| Ok(()))
                            else {
                                break;
                            };
                            let response = if unavailable.load(AtomicOrdering::Acquire) {
                                Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: Vec::new(),
                                    status: 1,
                                    error_code: Some("database_unavailable".to_owned()),
                                    error_message: Some("storage authority unavailable".to_owned()),
                                    retryable: false,
                                }
                            } else {
                                match req.operation.as_str() {
                                    "credential.validate" => {
                                        let body: Value = serde_json::from_slice(&req.payload)
                                            .unwrap_or(Value::Null);
                                        let hash = body
                                            .get("secret_hash")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_owned();
                                        seen_hashes.lock().unwrap().push(hash.clone());
                                        let payload = if hash == known_hash {
                                            serde_json::to_vec(&known_row).unwrap()
                                        } else {
                                            b"null".to_vec()
                                        };
                                        Response {
                                            correlation_id: req.correlation_id,
                                            schema_id: req.schema_id,
                                            payload,
                                            status: 0,
                                            error_code: None,
                                            error_message: None,
                                            retryable: false,
                                        }
                                    }
                                    "credential.touch" => Response {
                                        correlation_id: req.correlation_id,
                                        schema_id: req.schema_id,
                                        payload: b"{}".to_vec(),
                                        status: 0,
                                        error_code: None,
                                        error_message: None,
                                        retryable: false,
                                    },
                                    other => Response {
                                        correlation_id: req.correlation_id,
                                        schema_id: req.schema_id,
                                        payload: Vec::new(),
                                        status: 1,
                                        error_code: Some("unsupported_operation".to_owned()),
                                        error_message: Some(format!("unexpected op: {other}")),
                                        retryable: false,
                                    },
                                }
                            };
                            if write_frame(&mut stream, &Message::Response(response)).is_err() {
                                break;
                            }
                        }
                    });
                }
            });

            Self {
                addr,
                unavailable,
                seen_hashes,
                shutdown,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockStorageV2Server {
        fn drop(&mut self) {
            self.shutdown.store(true, AtomicOrdering::Release);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[tokio::test]
    async fn real_storage_unknown_token_fails_closed() {
        let secret = "tofu_storage_v2_hermetic_test_secret_0123456789abcdef";
        let known_token = "tofu_live_valid_wire_token_1234";
        let unknown_token = "tofu_live_this_token_does_not_exist";
        let known_hash = sha256_hex(known_token);
        let unknown_hash = sha256_hex(unknown_token);

        let server = MockStorageV2Server::start(
            secret.as_bytes(),
            known_hash.clone(),
            json!({
                "id": "wire-key-1",
                "name": "Wire Key",
                "scopes": ["usage", "chat"],
                "rate_limit_rpm": 0,
                "rate_limit_tpd": 0,
                "owner_user_id": 7,
                "account_user_id": "acct-wire",
                "tenant_id": null,
            }),
        );

        let dir = tempfile::tempdir().expect("temp dir");
        let conn_path = dir.path().join("storage.connection.json");
        std::fs::write(
            &conn_path,
            json!({
                "host": "127.0.0.1",
                "port": server.addr.port(),
                "owner_user_id": 7,
                "backend": "tofudb",
                "protocol": "storage.v2",
                "token": secret,
            })
            .to_string(),
        )
        .expect("write connection file");

        let auth = Arc::new(
            StorageAuth::from_connection_file(&conn_path, 7)
                .expect("hermetic storage.v2 connection"),
        );
        let gate = AuthGate::with_policy(
            Arc::clone(&auth) as Arc<dyn CredentialValidator>,
            AuthMode::Private,
            false,
        );
        let loopback = SocketAddr::from(([127, 0, 0, 1], 50001));

        // 1. Valid credential authenticates over real storage.v2 framing.
        let mut valid_headers = HeaderMap::new();
        valid_headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_str(&format!("Bearer {known_token}")).unwrap(),
        );
        match gate
            .authorize(
                &valid_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front",
            )
            .await
        {
            GateDecision::Allow(Some(ctx)) => {
                assert_eq!(ctx.key_id, "wire-key-1");
                assert_eq!(ctx.owner_user_id, Some(7));
                assert_eq!(ctx.account_user_id, "acct-wire");
            }
            other => panic!("expected Allow for known wire token, got {other:?}"),
        }

        // 2. Unknown token fails closed with Ok(None) and 401 Unauthorized.
        assert_eq!(
            auth.validate(unknown_token).expect("unknown token query"),
            None
        );
        let mut unknown_headers = HeaderMap::new();
        unknown_headers.insert(
            http::header::AUTHORIZATION,
            http::HeaderValue::from_str(&format!("Bearer {unknown_token}")).unwrap(),
        );
        let decision = gate
            .authorize(
                &unknown_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front",
            )
            .await;
        assert_eq!(decision, GateDecision::Unauthorized);
        assert_eq!(decision.status(), http::StatusCode::UNAUTHORIZED);

        // Verify the exact SHA-256 hashes (never raw tokens) crossed the wire.
        let seen = server.seen_hashes.lock().unwrap().clone();
        assert!(seen.contains(&known_hash), "expected known hash on wire");
        assert!(
            seen.contains(&unknown_hash),
            "expected unknown hash on wire"
        );

        // 3. Storage-unavailable fails closed with Err(AuthError::Storage) and 503 Service Unavailable.
        server.unavailable.store(true, AtomicOrdering::Release);
        assert_eq!(
            auth.validate(known_token),
            Err(AuthError::Storage("database_unavailable".to_owned()))
        );
        let unavailable_decision = gate
            .authorize(
                &valid_headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "front",
            )
            .await;
        assert_eq!(
            unavailable_decision,
            GateDecision::Unavailable {
                code: "database_unavailable".to_owned(),
            }
        );
        assert_eq!(
            unavailable_decision.status(),
            http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn auth_gate_reloads_live_auth_json_without_restart() {
        struct RejectAllValidator;
        impl CredentialValidator for RejectAllValidator {
            fn validate(&self, _token: &str) -> Result<Option<AuthContext>, AuthError> {
                Ok(None)
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let auth_path = dir.path().join("auth.json");
        std::fs::write(&auth_path, r#"{"mode":"open","since":1.0,"set_by":"test"}"#).unwrap();

        let validator: Arc<dyn CredentialValidator> = Arc::new(RejectAllValidator);
        let mut gate = AuthGate::new(validator);
        gate.live_auth_path = Some(auth_path.clone());
        let headers = HeaderMap::new();
        let loopback = SocketAddr::from(([127, 0, 0, 1], 40000));

        assert_eq!(gate.mode(), AuthMode::Open);
        assert!(matches!(
            gate.authorize(&headers, "GET", "/api/v4/usage", None, loopback, "127.0.0.1")
                .await,
            GateDecision::Allow(Some(ctx)) if ctx.via_open_mode
        ));

        // Simulate runtime `PUT /api/v4/auth/mode` switching to private without restart.
        std::fs::write(
            &auth_path,
            r#"{"mode":"private","since":2.0,"set_by":"owner"}"#,
        )
        .unwrap();
        assert_eq!(gate.mode(), AuthMode::Private);
        assert_eq!(
            gate.authorize(
                &headers,
                "GET",
                "/api/v4/usage",
                None,
                loopback,
                "127.0.0.1"
            )
            .await,
            GateDecision::Unauthorized
        );

        // Switching back to open takes effect immediately too.
        std::fs::write(
            &auth_path,
            r#"{"mode":"open","since":3.0,"set_by":"owner"}"#,
        )
        .unwrap();
        assert_eq!(gate.mode(), AuthMode::Open);
        assert!(matches!(
            gate.authorize(&headers, "GET", "/api/v4/usage", None, loopback, "127.0.0.1")
                .await,
            GateDecision::Allow(Some(ctx)) if ctx.via_open_mode
        ));
    }
}
