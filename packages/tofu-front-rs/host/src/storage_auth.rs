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

#[derive(Clone)]
struct LocalKernelAdminCredential {
    secret_hash: String,
    context: AuthContext,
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
    /// Direct per-install private admin credential supplied on stdin when
    /// running under `TOFU_LOCAL_KERNEL=1`. Forces `AuthMode::Private` and
    /// admits matching Bearer / x-api-key / `tofu_session` cookie immediately
    /// via constant-time SHA-256 comparison without minting a random token.
    local_kernel_admin: Option<LocalKernelAdminCredential>,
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
            local_kernel_admin: None,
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
            local_kernel_admin: None,
            protected_hosts: ProtectedHosts::default(),
            touch_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_TOUCHES)),
            async_inflight: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Install the per-install stdin secret for `TOFU_LOCAL_KERNEL=1`.
    /// Forces `AuthMode::Private` and admits matching Bearer / cookie / header
    /// credentials directly as the personal owner's admin principal.
    pub fn with_local_kernel_admin_secret(
        mut self,
        secret: &str,
        owner_id: u64,
    ) -> Result<Self, String> {
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return Err("local kernel admin secret must not be empty".to_owned());
        }
        let owner_i64 = i64::try_from(owner_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| "local kernel owner_id must be a positive integer".to_owned())?;
        let context = AuthContext {
            key_id: "k_local_kernel".to_owned(),
            name: "local-kernel".to_owned(),
            scopes: BTreeSet::from([ADMIN_SCOPE.to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_i64),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()?;
        self.fixed_mode = Some(AuthMode::Private);
        self.local_kernel_admin = Some(LocalKernelAdminCredential {
            secret_hash: sha256_hex(trimmed),
            context,
        });
        Ok(self)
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
            return match crate::auth_mode::read_file_state_result_cached(path) {
                crate::auth_mode::AuthFileLoad::Loaded(state) => state.mode,
                crate::auth_mode::AuthFileLoad::Missing => AuthMode::Open,
                crate::auth_mode::AuthFileLoad::Invalid => AuthMode::Private,
            };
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

    fn spawn_best_effort_touch_with_permits(touch_permits: &Arc<Semaphore>, touch: DeferredTouch) {
        let Ok(permit) = Arc::clone(touch_permits).try_acquire_owned() else {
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

    fn spawn_best_effort_touch_async_with_permits(
        touch_permits: &Arc<Semaphore>,
        touch: AsyncDeferredTouch,
    ) {
        let Ok(permit) = Arc::clone(touch_permits).try_acquire_owned() else {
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
        if let Some(local_admin) = &self.local_kernel_admin {
            let candidate_hash = sha256_hex(token.trim());
            if constant_time_eq(
                candidate_hash.as_bytes(),
                local_admin.secret_hash.as_bytes(),
            ) {
                return Ok(Some(local_admin.context.clone()));
            }
        }
        if let Some(context) = self.validator.try_cached(&token) {
            return Ok(Some(context));
        }
        let key = sha256_hex(token.trim());
        let mut rx = {
            let mut map = self
                .async_inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key) {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(key.clone(), rx.clone());
                let leader_guard = AsyncInflightLeaderGuard {
                    map: Arc::clone(&self.async_inflight),
                    key,
                    tx: Some(tx),
                };
                let validator = Arc::clone(&self.validator);
                let touch_permits = Arc::clone(&self.touch_permits);
                // Run leader validation on a detached task so one aborted HTTP
                // client request never cancels in-flight validation and poisons
                // healthy concurrent followers with a spurious 503.
                crate::spawn_task(async move {
                    let async_outcome = match validator.validate_async(&token) {
                        Some(fut) => Some(fut.await),
                        None => None,
                    };
                    let outcome = if let Some(result) = async_outcome {
                        match result {
                            Ok((context, touch)) => {
                                if let Some(touch) = touch {
                                    Self::spawn_best_effort_touch_async_with_permits(
                                        &touch_permits,
                                        touch,
                                    );
                                }
                                Ok(context)
                            }
                            Err(AuthError::Storage(code)) => {
                                Err(GateDecision::Unavailable { code })
                            }
                            Err(_) => Ok(None),
                        }
                    } else {
                        match crate::spawn_blocking(move || {
                            validator.validate_with_deferred_touch(&token)
                        })
                        .await
                        {
                            Ok(Ok((context, touch))) => {
                                if let Some(touch) = touch {
                                    Self::spawn_best_effort_touch_with_permits(
                                        &touch_permits,
                                        touch,
                                    );
                                }
                                Ok(context)
                            }
                            Ok(Err(AuthError::Storage(code))) => {
                                Err(GateDecision::Unavailable { code })
                            }
                            Ok(Err(_)) => Ok(None),
                            Err(_) => Err(GateDecision::Unavailable {
                                code: "validator_task_failed".to_string(),
                            }),
                        }
                    };
                    leader_guard.publish(outcome);
                });
                rx
            }
        };
        loop {
            if let Some(outcome) = rx.borrow().clone() {
                return outcome;
            }
            if rx.changed().await.is_err() {
                return Err(GateDecision::Unavailable {
                    code: "validator_task_failed".to_string(),
                });
            }
        }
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
            return match self.validate_credential(candidate.token).await {
                Ok(Some(context)) => decide_push_scopes(&context),
                // Never upgrade an explicitly presented invalid/revoked token
                // to open-mode admin.
                Ok(None) => GateDecision::Unauthorized,
                Err(refusal) => refusal,
            };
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
        self.authorize_with_source(headers, method, path, query, peer, host)
            .await
            .0
    }

    /// Variant of [`Self::authorize`] that also returns the matched credential
    /// [`Source`] (or [`Source::None`] when authorized via open mode or a
    /// public endpoint without a credential) and the validated token when
    /// authenticated via [`Source::Query`].
    pub async fn authorize_with_source(
        &self,
        headers: &HeaderMap,
        method: &str,
        path: &str,
        query: Option<&str>,
        peer: SocketAddr,
        host: &str,
    ) -> (GateDecision, Source, Option<String>) {
        // `/` and `/index.html` are the authenticated SPA shell, not a
        // published API operation. They still accept a bearer, cookie or
        // first-link `?token=` credential; open mode keeps its loopback grant.
        if matches!(path, "/" | "/index.html")
            && (method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD"))
        {
            let candidate = select_credential(headers, query);
            let has_token = candidate.source != Source::None && !candidate.token.is_empty();
            if has_token {
                let source = candidate.source;
                let query_token = (source == Source::Query).then(|| candidate.token.clone());
                let decision = match self.validate_credential(candidate.token).await {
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
                let validated_query = if matches!(decision, GateDecision::Allow(Some(_))) {
                    query_token
                } else {
                    None
                };
                return (decision, source, validated_query);
            }
            let tunneled = self.protected_hosts.request_is_tunneled(headers, host);
            if self.mode() == AuthMode::Open
                && !tunneled
                && (self.open_allow_remote || address_is_loopback(peer))
            {
                return (
                    GateDecision::Allow(Some(self.open_mode_admin.clone())),
                    Source::None,
                    None,
                );
            }
            return (GateDecision::Unauthorized, Source::None, None);
        }
        let Some(operation) = authz::operation_for(method, path) else {
            let decision = if authz::path_has_any_operation(path) {
                GateDecision::MethodNotAllowed
            } else {
                GateDecision::NotFound
            };
            return (decision, Source::None, None);
        };
        if operation.bridge {
            return (
                self.authorize_bridge(operation, headers, path).await,
                Source::None,
                None,
            );
        }
        let public = operation.public == Some(true);
        let candidate = select_credential(headers, query);
        let has_token = candidate.source != Source::None && !candidate.token.is_empty();
        let source = candidate.source;
        let query_token = (source == Source::Query).then(|| candidate.token.clone());
        let context = if has_token {
            match self.validate_credential(candidate.token).await {
                Ok(context) => context,
                Err(refusal) => return (refusal, source, None),
            }
        } else {
            None
        };

        let tunneled = self.protected_hosts.request_is_tunneled(headers, host);
        if self.mode() == AuthMode::Open && !tunneled {
            if let Some(context) = &context {
                let decision = decide_scopes(operation, context);
                let validated_query = if matches!(decision, GateDecision::Allow(Some(_))) {
                    query_token
                } else {
                    None
                };
                return (decision, source, validated_query);
            }
            // Reject explicitly presented invalid/revoked credentials even in
            // open mode rather than silently upgrading to `open_mode_admin`.
            if has_token {
                return (GateDecision::Unauthorized, source, None);
            }
            if !is_safe_method(method) && browser_request_is_cross_site(headers, host) {
                return (GateDecision::ForbiddenCrossSite, Source::None, None);
            }
            if self.open_allow_remote || address_is_loopback(peer) {
                return (
                    decide_scopes(operation, &self.open_mode_admin),
                    Source::None,
                    None,
                );
            }
        }

        if public {
            // Python validates a presented token before the public shortcut in
            // private modes; an explicitly bad credential is a 401 even here.
            if has_token && context.is_none() {
                return (GateDecision::Unauthorized, source, None);
            }
            let matched_source = if context.is_some() {
                source
            } else {
                Source::None
            };
            let validated_query = if context.is_some() { query_token } else { None };
            return (
                GateDecision::Allow(context),
                matched_source,
                validated_query,
            );
        }
        let Some(context) = context else {
            return (GateDecision::Unauthorized, source, None);
        };
        let decision = decide_scopes(operation, &context);
        let validated_query = if matches!(decision, GateDecision::Allow(Some(_))) {
            query_token
        } else {
            None
        };
        (decision, source, validated_query)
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
#[path = "storage_auth_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "storage_auth_store_tests.rs"]
mod credential_store_tests;

#[cfg(test)]
#[path = "storage_auth_real_tests.rs"]
mod real_storage_tests;
