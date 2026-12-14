//! Pure-Rust OAuth token resolution, automatic refresh, and Fernet-sealed
//! storage persistence for `tofu-engine serve` (matching `packages/tofu-oauth`).
//!
//! Supports `claude`, `codex`, `kimi`, and `gemini` OAuth provider credentials
//! stored under owner-scoped `model_routing.secret.*` (`oauth_*` references).
//! Never logs or includes access/refresh tokens in `Debug` output.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_oauth::cloaking::{
    build_claude_headers, build_codex_headers, resolve_codex_client_identity_from_env,
    SessionIdCache,
};
use tofu_oauth::jwt::{codex_access_token_account_id, decode_jwt_exp};
use tofu_oauth::providers::kimi_identity_headers;
use tofu_oauth::token_store::{
    read_legacy_codex_login, read_owned_codex_record, token_store_prepare_save, LocalCodexFiles,
};
use tofu_storage_client::StorageV2Client;

use super::cancel::CancelToken;
use super::provider_routing::{
    open_secret, seal_secret, RouteResolveError, RouteResolveErrorKind, SecretKeySource,
};
use super::provider_wire::{HttpStreamingTransport, StreamingTransportPort};
use super::tools::web::{http_fetch, WebToolConfig};
use crate::wire::SealedRequest;

/// Refresh tokens proactively when within 5 minutes of expiry
/// (`packages/tofu-oauth/src/providers.rs::TOKEN_REFRESH_BUFFER_SECS`).
pub const TOKEN_REFRESH_BUFFER_SECS: f64 = 300.0;

pub const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

pub const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

pub const KIMI_TOKEN_URL: &str = "https://auth.kimi.com/api/oauth/token";
pub const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";

pub const GEMINI_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

const TERMINAL_REFRESH_ERRORS: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "refresh_token_invalidated",
    "refresh_token_reused",
    "unauthorized_client",
    "access_denied",
];

/// Supported OAuth subscription providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OAuthProviderKind {
    Claude,
    Codex,
    Kimi,
    Gemini,
}

impl OAuthProviderKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "anthropic" => Some(Self::Claude),
            "codex" | "openai" | "chatgpt" => Some(Self::Codex),
            "kimi" | "moonshot" => Some(Self::Kimi),
            "gemini" | "google" => Some(Self::Gemini),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Kimi => "kimi",
            Self::Gemini => "gemini",
        }
    }

    pub fn default_token_url(self) -> &'static str {
        match self {
            Self::Claude => CLAUDE_TOKEN_URL,
            Self::Codex => CODEX_TOKEN_URL,
            Self::Kimi => KIMI_TOKEN_URL,
            Self::Gemini => GEMINI_TOKEN_URL,
        }
    }

    pub fn default_client_id(self) -> &'static str {
        match self {
            Self::Claude => CLAUDE_CLIENT_ID,
            Self::Codex => CODEX_CLIENT_ID,
            Self::Kimi => KIMI_CLIENT_ID,
            Self::Gemini => "",
        }
    }

    pub fn uses_json_refresh(self) -> bool {
        matches!(self, Self::Claude)
    }
}

/// Decrypted OAuth token envelope (secret fields redacted in `Debug`).
#[derive(Clone, PartialEq)]
pub struct OAuthTokenRecord {
    pub provider: OAuthProviderKind,
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expire_unix_secs: f64,
    pub client_id: String,
    pub client_secret: String,
    pub token_url: String,
    pub account_id: String,
    pub device_id: String,
    pub credential_source: String,
    pub extra_headers: Vec<(String, String)>,
}

impl fmt::Debug for OAuthTokenRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokenRecord")
            .field("provider", &self.provider)
            .field("access_token", &"[redacted]")
            .field("refresh_token", &"[redacted]")
            .field("token_type", &self.token_type)
            .field("expire_unix_secs", &self.expire_unix_secs)
            .field("account_id", &self.account_id)
            .finish()
    }
}

impl OAuthTokenRecord {
    fn refresh_headers(&self) -> Vec<(String, String)> {
        if self.provider != OAuthProviderKind::Kimi {
            return Vec::new();
        }
        self.kimi_headers()
    }

    fn kimi_headers(&self) -> Vec<(String, String)> {
        static HOST: LazyLock<(String, String)> = LazyLock::new(|| {
            (
                std::env::var("HOSTNAME").unwrap_or_default(),
                std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default(),
            )
        });
        let model = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
        kimi_identity_headers(
            include_str!("../../../../VERSION").trim(),
            &HOST.0,
            &model,
            HOST.1.trim(),
            &self.device_id,
        )
        .into_iter()
        .filter_map(|(name, value)| value.as_str().map(|value| (name, value.to_owned())))
        .collect()
    }

    fn identity_headers(&self) -> Vec<(String, String)> {
        match self.provider {
            OAuthProviderKind::Kimi => self.kimi_headers(),
            OAuthProviderKind::Codex => {
                let account_id = if !self.account_id.trim().is_empty() {
                    self.account_id.trim().to_owned()
                } else {
                    codex_access_token_account_id(&self.access_token)
                };
                let (client_version, user_agent) = resolve_codex_client_identity_from_env();
                build_codex_headers(
                    &Map::new(),
                    "",
                    &client_version,
                    &user_agent,
                    None,
                    &account_id,
                    "",
                )
                .into_iter()
                .filter_map(|(name, value)| value.as_str().map(|value| (name, value.to_owned())))
                .collect()
            }
            OAuthProviderKind::Claude => {
                static SESSIONS: LazyLock<Mutex<SessionIdCache>> =
                    LazyLock::new(|| Mutex::new(SessionIdCache::new(256)));
                let mut guard = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
                build_claude_headers(&Map::new(), true, &self.access_token, &mut guard)
                    .into_iter()
                    .filter_map(|(name, value)| {
                        value.as_str().map(|value| (name, value.to_owned()))
                    })
                    .collect()
            }
            OAuthProviderKind::Gemini => Vec::new(),
        }
    }

    pub(super) fn model_headers(&self) -> Vec<(String, String)> {
        let identity = self.identity_headers();
        let mut headers = self.extra_headers.clone();
        headers.retain(|(name, _)| {
            !identity
                .iter()
                .any(|(field, _)| name.eq_ignore_ascii_case(field))
        });
        headers.extend(identity);
        headers
    }

    /// True strictly when the access token is empty or past its actual expiry timestamp.
    /// Used for borrowed `local_codex` tokens (owned by the local Codex CLI, which ToFu
    /// must not proactively reject during the 300s refresh buffer while still valid).
    pub fn is_expired(&self, now_unix_secs: f64) -> bool {
        if self.access_token.trim().is_empty() {
            return true;
        }
        self.expire_unix_secs > 0.0 && now_unix_secs >= self.expire_unix_secs
    }

    pub fn needs_refresh(&self, now_unix_secs: f64) -> bool {
        if self.access_token.trim().is_empty() {
            return true;
        }
        self.expire_unix_secs > 0.0
            && now_unix_secs >= (self.expire_unix_secs - TOKEN_REFRESH_BUFFER_SECS)
    }

    pub fn from_json(
        value: &Value,
        fallback_provider: OAuthProviderKind,
    ) -> Result<Self, RouteResolveError> {
        let obj = value.as_object().ok_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::CredentialSecretInvalid,
                "OAuth token record must be a JSON object",
            )
        })?;
        let provider = obj
            .get("provider")
            .or_else(|| obj.get("type"))
            .or_else(|| obj.get("oauth"))
            .and_then(Value::as_str)
            .and_then(OAuthProviderKind::parse)
            .unwrap_or(fallback_provider);
        let access_token = obj
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let refresh_token = obj
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let token_type = obj
            .get("token_type")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Bearer")
            .to_owned();
        let mut expire_unix_secs = obj
            .get("expire")
            .or_else(|| obj.get("expires_at"))
            .and_then(|v| match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            })
            .filter(|f| f.is_finite() && *f >= 0.0)
            .unwrap_or(0.0);
        if expire_unix_secs <= 0.0
            && !access_token.is_empty()
            && provider == OAuthProviderKind::Codex
        {
            if let Some(jwt_exp) = decode_jwt_exp(&access_token) {
                if jwt_exp.is_finite() && jwt_exp > 0.0 {
                    expire_unix_secs = jwt_exp;
                }
            }
        }
        let client_id = obj
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.default_client_id())
            .to_owned();
        let client_secret = obj
            .get("client_secret")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let token_url = obj
            .get("token_url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| provider.default_token_url())
            .to_owned();
        let account_id = obj
            .get("account_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let device_id = obj
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let credential_source = obj
            .get("credential_source")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut extra_headers = Vec::new();
        if let Some(hdrs) = obj.get("extra_headers").and_then(Value::as_object) {
            for (k, v) in hdrs {
                if let Some(vs) = v.as_str() {
                    extra_headers.push((k.clone(), vs.to_owned()));
                }
            }
        }
        Ok(Self {
            provider,
            access_token,
            refresh_token,
            token_type,
            expire_unix_secs,
            client_id,
            client_secret,
            token_url,
            account_id,
            device_id,
            credential_source,
            extra_headers,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut extra = serde_json::Map::new();
        for (k, v) in &self.extra_headers {
            extra.insert(k.clone(), json!(v));
        }
        json!({
            "format": "tofu.credential-secret/v1",
            "oauth": self.provider.as_str(),
            "type": self.provider.as_str(),
            "credential_source": self.credential_source,
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "token_type": self.token_type,
            "expire": self.expire_unix_secs,
            "client_id": self.client_id,
            "client_secret": self.client_secret,
            "token_url": self.token_url,
            "account_id": self.account_id,
            "device_id": self.device_id,
            "extra_headers": Value::Object(extra),
        })
    }
}

/// HTTP response from an upstream OAuth token endpoint.
#[derive(Debug, Clone)]
pub struct OAuthHttpResponse {
    pub status: u16,
    pub body: String,
}

/// Pluggable HTTP transport for OAuth refresh exchanges (production uses `rustls`,
/// unit tests inject deterministic mock responses).
pub trait OAuthRefreshTransport: Send + Sync {
    fn post_refresh(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
        identity_headers: &[(String, String)],
    ) -> Result<OAuthHttpResponse, String>;
}

/// Production pure-Rust HTTPS/HTTP OAuth refresh transport backed by `rustls`.
#[derive(Clone, Default)]
pub struct RustlsOAuthRefreshTransport {
    pub web_config: WebToolConfig,
}

impl OAuthRefreshTransport for RustlsOAuthRefreshTransport {
    fn post_refresh(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
        identity_headers: &[(String, String)],
    ) -> Result<OAuthHttpResponse, String> {
        let mut headers = vec![
            ("Content-Type".to_owned(), content_type.to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        headers.extend_from_slice(identity_headers);
        let resp = http_fetch(
            &self.web_config,
            "POST",
            url,
            &headers,
            Some(body),
            false,
            &CancelToken::new(),
        )
        .map_err(|err| err.to_string())?;
        Ok(OAuthHttpResponse {
            status: resp.status,
            body: String::from_utf8_lossy(&resp.body).into_owned(),
        })
    }
}

/// Route-aware OAuth refresh transport backed by the shared `OutboundRouteService`
/// (`docs/NETWORK.md`) with subscription scope so refresh exchanges traverse the
/// same admitted proxy/direct routes as model calls.
pub struct RoutedOAuthRefreshTransport {
    pub web_config: WebToolConfig,
    pub owner_id: u64,
    pub route_service: Arc<tofu_core_utils::network_auth::route_service::OutboundRouteService>,
}

impl OAuthRefreshTransport for RoutedOAuthRefreshTransport {
    fn post_refresh(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
        identity_headers: &[(String, String)],
    ) -> Result<OAuthHttpResponse, String> {
        let mut headers = vec![
            ("Content-Type".to_owned(), content_type.to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        headers.extend_from_slice(identity_headers);
        if self.web_config.proxy_url.is_none() && self.web_config.tls_config.is_none() {
            let transport = HttpStreamingTransport::new()
                .map_err(|err| format!("OAuth refresh transport init failed: {err:?}"))?
                .with_route_service_scope(
                    self.owner_id,
                    Arc::clone(&self.route_service),
                    "subscription",
                );
            let sealed = SealedRequest {
                url: url.to_owned(),
                headers,
                payload: body.to_vec(),
                tool_names: Vec::new(),
            };
            let mut stream = transport
                .open_stream(&sealed, "oauth-refresh", &CancelToken::new())
                .map_err(|err| format!("OAuth refresh request failed: {err:?}"))?;
            let mut resp_bytes = Vec::new();
            std::io::Read::read_to_end(&mut stream.reader, &mut resp_bytes)
                .map_err(|err| format!("OAuth refresh response read failed: {err}"))?;
            return Ok(OAuthHttpResponse {
                status: stream.status,
                body: String::from_utf8_lossy(&resp_bytes).into_owned(),
            });
        }
        let resp = http_fetch(
            &self.web_config,
            "POST",
            url,
            &headers,
            Some(body),
            false,
            &CancelToken::new(),
        )
        .map_err(|err| err.to_string())?;
        Ok(OAuthHttpResponse {
            status: resp.status,
            body: String::from_utf8_lossy(&resp.body).into_owned(),
        })
    }
}

/// Storage persistence port for reading/updating Fernet-sealed OAuth secrets.
pub trait OAuthSecretStore: Send + Sync {
    fn read_ciphertext(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError>;

    fn write_ciphertext(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        ciphertext: &str,
    ) -> Result<(), RouteResolveError>;
}

impl OAuthSecretStore for Arc<StorageV2Client> {
    fn read_ciphertext(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        if owner_user_id == 0 || owner_user_id != self.owner_id() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "OAuth secret belongs to another owner's client",
            ));
        }
        let payload = json!({
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
            "secret_reference": secret_reference,
        });
        let row = self
            .query("model_routing.secret.get", payload.as_object(), None, None)
            .map_err(|err| {
                RouteResolveError::new(
                    RouteResolveErrorKind::StorageUnavailable,
                    format!("model_routing.secret.get failed: {}", err.message),
                )
            })?;
        if row.is_null() {
            return Ok(None);
        }
        Ok(row
            .get("ciphertext")
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    fn write_ciphertext(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        ciphertext: &str,
    ) -> Result<(), RouteResolveError> {
        if owner_user_id == 0 || owner_user_id != self.owner_id() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "OAuth secret write belongs to another owner's client",
            ));
        }
        let now_secs = now_unix_secs();
        let payload = json!({
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
            "secret_reference": secret_reference,
            "ciphertext": ciphertext,
            "key_hint": "oauth",
            "updated_at": now_secs,
        });
        let cmd_id = format!("oauth-refresh:{secret_reference}:{}", now_secs as u64);
        self.command(
            "model_routing.secret.put",
            payload.as_object(),
            Some(&cmd_id),
            None,
        )
        .map_err(|err| {
            RouteResolveError::new(
                RouteResolveErrorKind::StorageUnavailable,
                format!("model_routing.secret.put failed: {}", err.message),
            )
        })?;
        Ok(())
    }
}

type RefreshScope = (u64, String, String);
type RefreshLocks = HashMap<RefreshScope, Arc<Mutex<()>>>;
static ACTIVE_REFRESHES: LazyLock<Mutex<RefreshLocks>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct RefreshGate {
    scope: RefreshScope,
    lock: Arc<Mutex<()>>,
}

impl RefreshGate {
    fn for_secret(owner_user_id: u64, tenant_id: &str, secret_reference: &str) -> Self {
        let scope = (owner_user_id, tenant_id.into(), secret_reference.into());
        let mut active = ACTIVE_REFRESHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let lock = Arc::clone(active.entry(scope.clone()).or_default());
        Self { scope, lock }
    }
}

impl Drop for RefreshGate {
    fn drop(&mut self) {
        let mut active = ACTIVE_REFRESHES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Keep the shared gate while any caller holds or waits for it.
        if Arc::strong_count(&self.lock) == 2 {
            active.remove(&self.scope);
        }
    }
}

/// Pure-Rust OAuth token manager resolving and auto-refreshing per-owner tokens.
pub struct OAuthTokenManager {
    store: Arc<dyn OAuthSecretStore>,
    transport: Arc<dyn OAuthRefreshTransport>,
    key_source: SecretKeySource,
    now_fn: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
}

impl OAuthTokenManager {
    pub fn new(
        store: Arc<dyn OAuthSecretStore>,
        transport: Arc<dyn OAuthRefreshTransport>,
        key_source: SecretKeySource,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            transport,
            key_source,
            now_fn: None,
        })
    }

    pub fn with_clock(
        store: Arc<dyn OAuthSecretStore>,
        transport: Arc<dyn OAuthRefreshTransport>,
        key_source: SecretKeySource,
        now_fn: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            transport,
            key_source,
            now_fn: Some(now_fn),
        })
    }

    fn now_secs(&self) -> f64 {
        match &self.now_fn {
            Some(f) => f(),
            None => now_unix_secs(),
        }
    }

    /// Resolve a fresh OAuth access token for `(owner_user_id, tenant_id, secret_reference)`,
    /// automatically performing an RFC 6749 refresh-token exchange and persisting
    /// the newly Fernet-sealed record when nearing expiry.
    pub fn resolve_access_token(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        fallback_provider: OAuthProviderKind,
        existing_plaintext: Option<&str>,
    ) -> Result<OAuthTokenRecord, RouteResolveError> {
        let key_bytes = self.key_source.resolve_key_bytes()?;
        let read_current = || {
            let ciphertext = self
                .store
                .read_ciphertext(owner_user_id, tenant_id, secret_reference)?
                .ok_or_else(|| {
                    RouteResolveError::new(
                        RouteResolveErrorKind::CredentialSecretMissing,
                        format!("OAuth secret {secret_reference:?} is missing"),
                    )
                })?;
            let plaintext = open_secret(&ciphertext, owner_user_id, secret_reference, &key_bytes)?;
            parse_token_record(&plaintext, fallback_provider)
        };
        let record = match existing_plaintext {
            Some(plaintext) => parse_token_record(plaintext, fallback_provider)?,
            None => read_current()?,
        };
        let now_initial = self.now_secs();
        // Resolve borrowed `local_codex` credentials or legacy sentinel envelopes
        // (`{"format":"tofu.credential-secret/v1","oauth":"codex"}` with no inline tokens)
        // from the personal host's `config/oauth/{provider}.json` (and `~/.codex/auth.json`).
        if let Some(host_record) =
            self.resolve_personal_host_record(owner_user_id, tenant_id, &record, now_initial)
        {
            if host_record.credential_source == "local_codex" {
                if !host_record.is_expired(now_initial) {
                    return Ok(host_record);
                }
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::CredentialRevoked,
                    "Shared local Codex login expired — run `codex login` or sign in again",
                ));
            }
            if !host_record.needs_refresh(now_initial) {
                return Ok(host_record);
            }
            // Service-owned host file has a refresh_token: refresh under the gate below.
        }
        if !record.needs_refresh(now_initial) {
            return Ok(record);
        }

        let gate = RefreshGate::for_secret(owner_user_id, tenant_id, secret_reference);
        let _refresh = gate.lock.lock().unwrap_or_else(PoisonError::into_inner);
        // Waiting callers may hold a snapshot from before a successful rotation.
        let mut record = read_current()?;
        let now = self.now_secs();
        if let Some(host_record) =
            self.resolve_personal_host_record(owner_user_id, tenant_id, &record, now)
        {
            if host_record.credential_source == "local_codex" {
                if !host_record.is_expired(now) {
                    return Ok(host_record);
                }
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::CredentialRevoked,
                    "Shared local Codex login expired — run `codex login` or sign in again",
                ));
            }
            if !host_record.needs_refresh(now) {
                return Ok(host_record);
            }
            if record.refresh_token.is_empty() && !host_record.refresh_token.is_empty() {
                record = host_record;
            }
        }
        if !record.needs_refresh(now) {
            return Ok(record);
        }
        if record.refresh_token.is_empty() {
            if !record.access_token.is_empty() && record.expire_unix_secs <= 0.0 {
                return Ok(record);
            }
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::CredentialRevoked,
                format!(
                    "OAuth token for {} expired and has no refresh_token — please sign in again in Settings > OAuth",
                    record.provider.as_str()
                ),
            ));
        }

        self.execute_refresh_locked(
            owner_user_id,
            tenant_id,
            secret_reference,
            &key_bytes,
            record,
            now,
        )
    }

    /// Singleflight forced refresh invoked after an upstream HTTP 401 on an active OAuth
    /// bearer token (early revocation, server-side rotation, or clock skew).
    ///
    /// Guarantees:
    /// - Concurrent 401 callers on the same `(owner, tenant, secret_reference)` share one
    ///   refresh gate; followers immediately observe the rotated token with zero extra
    ///   upstream token-endpoint calls.
    /// - Borrowed `local_codex` credentials re-read `~/.codex/auth.json` fresh from disk
    ///   (succeeding if `codex` CLI already rotated it) without mutating that file.
    /// - Terminal refresh failures (`401`/`403`/`invalid_grant`/`refresh_token_reused`)
    ///   atomically clear the dead `refresh_token` and return `CredentialRevoked` so
    ///   callers never loop infinitely.
    pub fn force_refresh_access_token(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        fallback_provider: OAuthProviderKind,
        failed_access_token: &str,
    ) -> Result<OAuthTokenRecord, RouteResolveError> {
        let key_bytes = self.key_source.resolve_key_bytes()?;
        let gate = RefreshGate::for_secret(owner_user_id, tenant_id, secret_reference);
        let _refresh = gate.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.now_secs();

        let ciphertext = self
            .store
            .read_ciphertext(owner_user_id, tenant_id, secret_reference)?
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::CredentialSecretMissing,
                    format!("OAuth secret {secret_reference:?} is missing"),
                )
            })?;
        let plaintext = open_secret(&ciphertext, owner_user_id, secret_reference, &key_bytes)?;
        let mut record = parse_token_record(&plaintext, fallback_provider)?;

        if let Some(host_record) =
            self.resolve_personal_host_record(owner_user_id, tenant_id, &record, now)
        {
            if host_record.credential_source == "local_codex" {
                if !host_record.access_token.is_empty()
                    && host_record.access_token != failed_access_token
                    && !host_record.is_expired(now)
                {
                    return Ok(host_record);
                }
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::CredentialRevoked,
                    "Shared local Codex token was rejected (HTTP 401) — run `codex login` or sign in again",
                ));
            }
            if !host_record.access_token.is_empty()
                && host_record.access_token != failed_access_token
                && !host_record.is_expired(now)
            {
                return Ok(host_record);
            }
            if record.refresh_token.is_empty() && !host_record.refresh_token.is_empty() {
                record = host_record;
            }
        }

        // Another concurrent caller may already have refreshed this secret while we waited
        // on the singleflight gate.
        if !record.access_token.is_empty()
            && !failed_access_token.is_empty()
            && record.access_token != failed_access_token
            && !record.is_expired(now)
        {
            return Ok(record);
        }

        if record.credential_source == "local_codex" {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::CredentialRevoked,
                "Shared local Codex token was rejected (HTTP 401) — run `codex login` or sign in again",
            ));
        }

        if record.refresh_token.is_empty() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::CredentialRevoked,
                format!(
                    "OAuth token for {} was rejected (HTTP 401) and cannot be refreshed — please sign in again in Settings > OAuth",
                    record.provider.as_str()
                ),
            ));
        }

        self.execute_refresh_locked(
            owner_user_id,
            tenant_id,
            secret_reference,
            &key_bytes,
            record,
            now,
        )
    }

    fn execute_refresh_locked(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        key_bytes: &[u8],
        mut record: OAuthTokenRecord,
        now: f64,
    ) -> Result<OAuthTokenRecord, RouteResolveError> {
        let (content_type, body) = build_refresh_body(&record);
        let response = self
            .transport
            .post_refresh(
                &record.token_url,
                content_type,
                &body,
                &record.refresh_headers(),
            )
            .map_err(|err| {
                RouteResolveError::new(
                    RouteResolveErrorKind::StorageUnavailable,
                    format!("OAuth refresh request failed: {err}"),
                )
            })?;

        let resp_json: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
        if !(200..300).contains(&response.status) {
            let err_code = extract_oauth_error_code(&resp_json);
            let is_terminal = response.status == 401
                || response.status == 403
                || TERMINAL_REFRESH_ERRORS.contains(&err_code.as_str());
            if is_terminal {
                // Atomically clear the invalidated refresh_token so subsequent turns
                // fail fast with an actionable re-auth prompt instead of retrying forever.
                record.refresh_token.clear();
                record.expire_unix_secs = 0.0;
                let mut invalidated = record.to_json();
                if let Some(obj) = invalidated.as_object_mut() {
                    obj.insert("refresh_invalidated_at".to_owned(), json!(now));
                }
                let iv = random_iv(now as u64, owner_user_id);
                if let Ok(new_ciphertext) = seal_secret(
                    &invalidated.to_string(),
                    owner_user_id,
                    secret_reference,
                    key_bytes,
                    iv,
                    now.max(1.0) as u64,
                ) {
                    let _ = self.store.write_ciphertext(
                        owner_user_id,
                        tenant_id,
                        secret_reference,
                        &new_ciphertext,
                    );
                }
                self.sync_personal_host_record(owner_user_id, tenant_id, &record, Some(now), now);
            }
            let kind = if is_terminal {
                RouteResolveErrorKind::CredentialRevoked
            } else {
                RouteResolveErrorKind::StorageUnavailable
            };
            let hint = if is_terminal {
                " — please sign in again in Settings > OAuth"
            } else {
                ""
            };
            return Err(RouteResolveError::new(
                kind,
                format!(
                    "OAuth refresh failed for {} (HTTP {}, error={err_code:?}){hint}",
                    record.provider.as_str(),
                    response.status
                ),
            ));
        }

        let new_access = resp_json
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::CredentialSecretInvalid,
                    "OAuth refresh response missing access_token",
                )
            })?;
        record.access_token = new_access.to_owned();
        if let Some(new_rt) = resp_json
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            record.refresh_token = new_rt.to_owned();
        }
        if let Some(expires_in) = resp_json
            .get("expires_in")
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .filter(|&f| f.is_finite() && f > 0.0)
        {
            record.expire_unix_secs = now + expires_in;
        } else if record.provider == OAuthProviderKind::Codex {
            if let Some(jwt_exp) = decode_jwt_exp(&record.access_token) {
                if jwt_exp.is_finite() && jwt_exp > 0.0 {
                    record.expire_unix_secs = jwt_exp;
                }
            }
        }
        if record.provider == OAuthProviderKind::Codex && record.account_id.trim().is_empty() {
            let derived = codex_access_token_account_id(&record.access_token);
            if !derived.is_empty() {
                record.account_id = derived;
            }
        }

        // Re-seal refreshed token with strict ownership binding and write back to storage.
        let iv = random_iv(now as u64, owner_user_id);
        let new_plaintext = record.to_json().to_string();
        let new_ciphertext = seal_secret(
            &new_plaintext,
            owner_user_id,
            secret_reference,
            key_bytes,
            iv,
            now.max(1.0) as u64,
        )?;
        self.store
            .write_ciphertext(owner_user_id, tenant_id, secret_reference, &new_ciphertext)?;
        self.sync_personal_host_record(owner_user_id, tenant_id, &record, None, now);

        Ok(record)
    }

    /// Best-effort atomic writeback to the personal host's `config/oauth/{provider}.json`
    /// ONLY for service-owned files belonging to the same subject so Settings / Status /
    /// Live Quota views stay consistent with refreshed storage tokens. Never mutates
    /// borrowed `local_codex` / `desktop_codex` files.
    fn sync_personal_host_record(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        record: &OAuthTokenRecord,
        invalidated_at: Option<f64>,
        now: f64,
    ) {
        if owner_user_id != 1 || !tenant_id.is_empty() {
            return;
        }
        if matches!(
            record.credential_source.as_str(),
            "local_codex" | "desktop_codex"
        ) {
            return;
        }
        let provider_file = match record.provider {
            OAuthProviderKind::Codex => "codex.json",
            OAuthProviderKind::Claude => "claude.json",
            OAuthProviderKind::Kimi => "kimi.json",
            OAuthProviderKind::Gemini => return,
        };
        let Some(config_dir) = self.key_source.config_dir() else {
            return;
        };
        let path = config_dir.join("oauth").join(provider_file);
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let Ok(mut existing) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        let Some(obj) = existing.as_object_mut() else {
            return;
        };
        if obj
            .get("codex_shared_reference")
            .is_some_and(|v| !v.is_null())
            || matches!(
                obj.get("credential_source").and_then(Value::as_str),
                Some("local_codex" | "desktop_codex")
            )
        {
            return;
        }
        // Only sync when the host file matches this account (avoid overwriting the
        // default host file when refreshing a secondary multi-account secret).
        let existing_acct = obj
            .get("account_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !existing_acct.is_empty()
            && !record.account_id.trim().is_empty()
            && existing_acct != record.account_id.trim()
        {
            return;
        }
        if let Some(ts) = invalidated_at {
            obj.insert("refresh_token".to_owned(), json!(""));
            obj.insert("refresh_invalidated_at".to_owned(), json!(ts));
            obj.insert("expire".to_owned(), json!(0.0));
        } else {
            obj.insert("access_token".to_owned(), json!(record.access_token));
            if !record.refresh_token.is_empty() {
                obj.insert("refresh_token".to_owned(), json!(record.refresh_token));
            }
            if record.expire_unix_secs > 0.0 {
                obj.insert("expire".to_owned(), json!(record.expire_unix_secs));
            }
            obj.remove("refresh_invalidated_at");
            obj.remove("access_invalidated_at");
        }
        let prepared = token_store_prepare_save(Some(&existing), now);
        let Some(payload) = prepared
            .get("ok")
            .and_then(Value::as_bool)
            .filter(|&ok| ok)
            .and_then(|_| prepared.get("payload"))
        else {
            return;
        };
        let Ok(serialized) = serde_json::to_vec_pretty(payload) else {
            return;
        };
        let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
        if std::fs::write(&tmp_path, serialized).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
            }
            if std::fs::rename(&tmp_path, &path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        }
    }

    fn resolve_personal_host_record(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        record: &OAuthTokenRecord,
        now: f64,
    ) -> Option<OAuthTokenRecord> {
        let is_shared_ref = record.credential_source == "local_codex";
        let is_sentinel = record.access_token.is_empty() && record.refresh_token.is_empty();
        if !is_shared_ref && !is_sentinel {
            return None;
        }
        if owner_user_id != 1 || !tenant_id.is_empty() {
            return None;
        }
        let config_dir = self.key_source.config_dir()?;
        if record.provider == OAuthProviderKind::Codex {
            let home_dir = std::env::var("HOME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let codex_home = std::env::var("CODEX_HOME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            #[cfg(unix)]
            let expected_uid = {
                use std::os::unix::fs::MetadataExt as _;
                std::fs::metadata("/proc/self")
                    .or_else(|_| std::fs::metadata(&config_dir))
                    .map(|meta| meta.uid())
                    .ok()
            };
            #[cfg(not(unix))]
            let expected_uid = None;
            let local_files = home_dir.as_deref().map(|home| LocalCodexFiles {
                codex_home: codex_home.as_deref(),
                home_dir: home,
                expected_uid,
            });
            if let Some(live) =
                read_legacy_codex_login(&config_dir, 1, "", Some(1), now, local_files)
            {
                let mut tok = OAuthTokenRecord::from_json(&live, OAuthProviderKind::Codex).ok()?;
                if is_shared_ref {
                    tok.credential_source = "local_codex".to_owned();
                }
                return Some(tok);
            }
            if !is_shared_ref {
                if let Some((stored, _)) = read_owned_codex_record(&config_dir, 1, "", Some(1)) {
                    return OAuthTokenRecord::from_json(&stored, OAuthProviderKind::Codex).ok();
                }
            }
            return None;
        }
        if record.provider == OAuthProviderKind::Claude && is_sentinel {
            let path = config_dir.join("oauth").join("claude.json");
            let bytes = std::fs::read(path).ok()?;
            let val: Value = serde_json::from_slice(&bytes).ok()?;
            return OAuthTokenRecord::from_json(&val, OAuthProviderKind::Claude).ok();
        }
        None
    }
}

fn parse_token_record(
    plaintext: &str,
    fallback_provider: OAuthProviderKind,
) -> Result<OAuthTokenRecord, RouteResolveError> {
    let parsed: Value = serde_json::from_str(plaintext).map_err(|_| {
        RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            "OAuth secret plaintext is not valid JSON",
        )
    })?;
    OAuthTokenRecord::from_json(&parsed, fallback_provider)
}

fn build_refresh_body(record: &OAuthTokenRecord) -> (&'static str, Vec<u8>) {
    if record.provider.uses_json_refresh() {
        let mut obj = json!({
            "grant_type": "refresh_token",
            "refresh_token": record.refresh_token,
            "client_id": record.client_id,
        });
        if !record.client_secret.is_empty() {
            obj["client_secret"] = json!(record.client_secret);
        }
        (
            "application/json",
            serde_json::to_vec(&obj).unwrap_or_default(),
        )
    } else {
        let mut parts = vec![
            "grant_type=refresh_token".to_string(),
            format!("refresh_token={}", form_encode(&record.refresh_token)),
        ];
        if !record.client_id.is_empty() {
            parts.push(format!("client_id={}", form_encode(&record.client_id)));
        }
        if !record.client_secret.is_empty() {
            parts.push(format!(
                "client_secret={}",
                form_encode(&record.client_secret)
            ));
        }
        (
            "application/x-www-form-urlencoded",
            parts.join("&").into_bytes(),
        )
    }
}

fn form_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn extract_oauth_error_code(val: &Value) -> String {
    match val.get("error") {
        Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(Value::Object(obj)) => obj
            .get("code")
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(1_700_000_000.0)
}

fn random_iv(ts: u64, owner: u64) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let mut iv = [0u8; 16];
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(&mut iv).is_ok() {
                return iv;
            }
        }
    }
    let digest = Sha256::digest(format!("tofu-oauth-iv:{ts}:{owner}:{}", std::process::id()));
    iv.copy_from_slice(&digest[..16]);
    iv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_model_headers_emit_required_cloaking_and_refresh_headers_stay_empty() {
        let record = OAuthTokenRecord::from_json(
            &json!({
                "provider": "codex",
                "access_token": "tok-codex",
                "refresh_token": "rt-codex",
                "account_id": "acct-123",
                "expire": 2_000_000_000.0
            }),
            OAuthProviderKind::Codex,
        )
        .unwrap();
        let headers = record.model_headers();
        let has = |k: &str| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(has("originator"), Some("codex-tui"));
        assert_eq!(has("chatgpt-account-id"), Some("acct-123"));
        assert!(has("user-agent").is_some_and(|ua| ua.contains("codex-tui")));
        assert!(has("session-id").is_some_and(|s| !s.is_empty()));
        assert!(has("thread-id").is_some_and(|s| !s.is_empty()));
        assert!(record.refresh_headers().is_empty());
    }
}
