//! Pure-Rust OAuth token resolution, automatic refresh, and Fernet-sealed
//! storage persistence for `tofu-engine serve` (matching `packages/tofu-oauth`).
//!
//! Supports `claude`, `codex`, `kimi`, and `gemini` OAuth provider credentials
//! stored under owner-scoped `model_routing.secret.*` (`oauth_*` references).
//! Never logs or includes access/refresh tokens in `Debug` output.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::{read_regular_nofollow_bounded, write_private_bytes_atomic};
use tofu_oauth::cloaking::{
    build_claude_headers, build_codex_headers, resolve_codex_client_identity_from_env,
    SessionIdCache,
};
use tofu_oauth::jwt::{codex_access_token_account_id, decode_jwt_exp};
use tofu_oauth::providers::{invalidate_refresh_token_record, kimi_identity_headers};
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

fn read_oauth_refresh_body<R: std::io::Read>(
    mut reader: R,
    max_body_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut resp_bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(&mut reader, (max_body_bytes as u64).saturating_add(1)),
        &mut resp_bytes,
    )
    .map_err(|err| format!("OAuth refresh response read failed: {err}"))?;
    if resp_bytes.len() > max_body_bytes {
        return Err(format!(
            "OAuth refresh response body exceeded limit of {max_body_bytes} bytes"
        ));
    }
    Ok(resp_bytes)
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
            let resp_bytes =
                read_oauth_refresh_body(&mut stream.reader, self.web_config.max_body_bytes)?;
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

    /// Persist `ciphertext` tagged with the lifecycle `phase` (`"refresh"` or
    /// `"invalidate"`) so storage idempotency keys never collide across writes
    /// occurring within the same wall-clock second.
    fn write_ciphertext_with_phase(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        ciphertext: &str,
        _phase: &str,
    ) -> Result<(), RouteResolveError> {
        self.write_ciphertext(owner_user_id, tenant_id, secret_reference, ciphertext)
    }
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
        self.write_ciphertext_with_phase(
            owner_user_id,
            tenant_id,
            secret_reference,
            ciphertext,
            "refresh",
        )
    }

    fn write_ciphertext_with_phase(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        ciphertext: &str,
        phase: &str,
    ) -> Result<(), RouteResolveError> {
        if owner_user_id == 0 || owner_user_id != self.owner_id() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "OAuth secret write belongs to another owner's client",
            ));
        }
        let now_secs = now_unix_secs();
        let now_nanos = now_unix_nanos();
        let payload = json!({
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
            "secret_reference": secret_reference,
            "ciphertext": ciphertext,
            "key_hint": "oauth",
            "updated_at": now_secs,
        });
        let cmd_id = oauth_write_idempotency_key(
            secret_reference,
            phase,
            ciphertext,
            now_nanos,
            next_oauth_write_seq(),
        );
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
        let provider = record.provider;
        let failed_access_token = record.access_token.clone();
        // Coordinate cross-process refreshes on the personal host file using
        // the same lock ordering as `tofu-front-host` (`*.refresh.lock` before
        // `*.lock`). Borrowed `local_codex`/`desktop_codex` records never lock
        // or touch `~/.codex/auth.json`.
        let _host_refresh_lock =
            self.acquire_personal_host_refresh_lock(owner_user_id, tenant_id, &record);
        if _host_refresh_lock.is_some() {
            if let Some(rotated) = self.read_rotated_record(
                owner_user_id,
                tenant_id,
                secret_reference,
                key_bytes,
                &record,
                record.refresh_token.trim(),
                &failed_access_token,
                now,
            ) {
                return Ok(rotated);
            }
        }
        let failed_refresh_token = record.refresh_token.trim().to_owned();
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
                let reason = if err_code.is_empty() {
                    format!("http_{}", response.status)
                } else {
                    err_code.clone()
                };
                // Re-read storage before invalidating so a losing refresh race
                // never wipes a newer rotated refresh_token written by a winner.
                let current_storage_json = self
                    .store
                    .read_ciphertext(owner_user_id, tenant_id, secret_reference)
                    .ok()
                    .flatten()
                    .and_then(|ct| {
                        open_secret(&ct, owner_user_id, secret_reference, key_bytes).ok()
                    })
                    .and_then(|pt| serde_json::from_str::<Value>(&pt).ok());
                let current_storage_record = current_storage_json
                    .as_ref()
                    .and_then(|v| OAuthTokenRecord::from_json(v, provider).ok());
                if let Some(ref latest) = current_storage_record {
                    let latest_rt = latest.refresh_token.trim();
                    if !latest_rt.is_empty() && latest_rt != failed_refresh_token {
                        if !latest.access_token.is_empty() && !latest.is_expired(now) {
                            return Ok(latest.clone());
                        }
                        return Err(RouteResolveError::new(
                            RouteResolveErrorKind::StorageUnavailable,
                            format!(
                                "OAuth refresh token for {} was concurrently rotated; retry with the updated credential",
                                provider.as_str()
                            ),
                        ));
                    }
                }
                // CAS-invalidate the service-owned personal host file under its
                // advisory lock; if the file already rotated to a newer token,
                // keep it and return it instead of wiping either store.
                if let Some(rotated_host) = self.invalidate_personal_host_record_cas(
                    owner_user_id,
                    tenant_id,
                    &record,
                    &failed_refresh_token,
                    &reason,
                    now,
                ) {
                    if !rotated_host.access_token.is_empty() && !rotated_host.is_expired(now) {
                        if current_storage_record
                            .as_ref()
                            .is_some_and(|s| s.refresh_token.trim() == failed_refresh_token)
                        {
                            let iv = random_iv(now as u64, owner_user_id);
                            if let Ok(new_ct) = seal_secret(
                                &rotated_host.to_json().to_string(),
                                owner_user_id,
                                secret_reference,
                                key_bytes,
                                iv,
                                now.max(1.0) as u64,
                            ) {
                                let _ = self.store.write_ciphertext_with_phase(
                                    owner_user_id,
                                    tenant_id,
                                    secret_reference,
                                    &new_ct,
                                    "refresh",
                                );
                            }
                        }
                        return Ok(rotated_host);
                    }
                    return Err(RouteResolveError::new(
                        RouteResolveErrorKind::StorageUnavailable,
                        format!(
                            "OAuth refresh token for {} was concurrently rotated; retry with the updated credential",
                            provider.as_str()
                        ),
                    ));
                }
                // Neither store rotated away from `failed_refresh_token`: CAS-clear
                // the dead refresh_token in storage using the shared `tofu_oauth`
                // helper so subsequent turns fail fast with a re-auth prompt.
                if let Some(ref storage_val) = current_storage_json {
                    let stored_obj = storage_val.as_object();
                    let expected_rt = stored_obj
                        .and_then(|o| o.get("refresh_token"))
                        .and_then(Value::as_str)
                        .filter(|raw| raw.trim() == failed_refresh_token);
                    if let Some(expected_rt) = expected_rt {
                        let cas =
                            invalidate_refresh_token_record(stored_obj, expected_rt, &reason, now);
                        if cas.get("changed").and_then(Value::as_bool) == Some(true) {
                            if let Some(mut invalidated) = cas.get("stored").cloned() {
                                if let Some(obj) = invalidated.as_object_mut() {
                                    obj.insert("expire".to_owned(), json!(0.0));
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
                                    let _ = self.store.write_ciphertext_with_phase(
                                        owner_user_id,
                                        tenant_id,
                                        secret_reference,
                                        &new_ciphertext,
                                        "invalidate",
                                    );
                                }
                            }
                        }
                    }
                }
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
        self.store.write_ciphertext_with_phase(
            owner_user_id,
            tenant_id,
            secret_reference,
            &new_ciphertext,
            "refresh",
        )?;
        self.sync_personal_host_record(
            owner_user_id,
            tenant_id,
            &record,
            &failed_refresh_token,
            now,
        );

        Ok(record)
    }

    fn personal_host_record_path(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        record: &OAuthTokenRecord,
    ) -> Option<PathBuf> {
        if owner_user_id != 1 || !tenant_id.is_empty() {
            return None;
        }
        if matches!(
            record.credential_source.as_str(),
            "local_codex" | "desktop_codex"
        ) {
            return None;
        }
        let provider_file = match record.provider {
            OAuthProviderKind::Codex => "codex.json",
            OAuthProviderKind::Claude => "claude.json",
            OAuthProviderKind::Kimi => "kimi.json",
            OAuthProviderKind::Gemini => return None,
        };
        let config_dir = self.key_source.config_dir()?;
        let path = config_dir.join("oauth").join(provider_file);
        path.is_file().then_some(path)
    }

    fn acquire_personal_host_refresh_lock(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        record: &OAuthTokenRecord,
    ) -> Option<std::fs::File> {
        let path = self.personal_host_record_path(owner_user_id, tenant_id, record)?;
        let lock_path = path.with_extension("json.refresh.lock");
        acquire_advisory_file_lock(&lock_path)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_rotated_record(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
        key_bytes: &[u8],
        record: &OAuthTokenRecord,
        previous_refresh_token: &str,
        previous_access_token: &str,
        now: f64,
    ) -> Option<OAuthTokenRecord> {
        let is_fresher = |cand: &OAuthTokenRecord| -> bool {
            let rt_changed = !cand.refresh_token.trim().is_empty()
                && cand.refresh_token.trim() != previous_refresh_token;
            let at_changed = !cand.access_token.is_empty()
                && !previous_access_token.is_empty()
                && cand.access_token != previous_access_token;
            !cand.access_token.is_empty() && !cand.needs_refresh(now) && (rt_changed || at_changed)
        };
        if let Some(storage_rec) = self
            .store
            .read_ciphertext(owner_user_id, tenant_id, secret_reference)
            .ok()
            .flatten()
            .and_then(|ct| open_secret(&ct, owner_user_id, secret_reference, key_bytes).ok())
            .and_then(|pt| parse_token_record(&pt, record.provider).ok())
        {
            if is_fresher(&storage_rec) {
                return Some(storage_rec);
            }
        }
        let path = self.personal_host_record_path(owner_user_id, tenant_id, record)?;
        let _record_lock = acquire_advisory_file_lock(&path.with_extension("json.lock"))?;
        let bytes = read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES).ok()?;
        let existing: Value = serde_json::from_slice(&bytes).ok()?;
        let obj = existing.as_object()?;
        if !host_record_matches_owned_subject(obj, record) {
            return None;
        }
        let host_rec = OAuthTokenRecord::from_json(&existing, record.provider).ok()?;
        is_fresher(&host_rec).then_some(host_rec)
    }

    /// CAS-invalidate the service-owned personal host's `config/oauth/{provider}.json`
    /// under an advisory lockfile. Returns `Some(rotated)` without modifying disk if
    /// another writer already rotated `refresh_token` away from `failed_refresh_token`.
    /// Never mutates borrowed `local_codex` / `desktop_codex` files.
    fn invalidate_personal_host_record_cas(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        record: &OAuthTokenRecord,
        failed_refresh_token: &str,
        reason: &str,
        now: f64,
    ) -> Option<OAuthTokenRecord> {
        let path = self.personal_host_record_path(owner_user_id, tenant_id, record)?;
        let _lock = acquire_advisory_file_lock(&path.with_extension("json.lock"))?;
        let bytes = read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES).ok()?;
        let existing: Value = serde_json::from_slice(&bytes).ok()?;
        let obj = existing.as_object()?;
        if !host_record_matches_owned_subject(obj, record) {
            return None;
        }
        let raw_rt = obj.get("refresh_token").and_then(Value::as_str);
        if let Some(rt) = raw_rt {
            let trimmed = rt.trim();
            if !trimmed.is_empty() && trimmed != failed_refresh_token {
                return OAuthTokenRecord::from_json(&existing, record.provider).ok();
            }
        }
        let expected_rt = raw_rt.filter(|rt| rt.trim() == failed_refresh_token)?;
        let cas = invalidate_refresh_token_record(Some(obj), expected_rt, reason, now);
        if cas.get("changed").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let mut invalidated = cas.get("stored")?.clone();
        if let Some(inv_obj) = invalidated.as_object_mut() {
            inv_obj.insert("expire".to_owned(), json!(0.0));
        }
        let prepared = token_store_prepare_save(Some(&invalidated), now);
        let payload = prepared
            .get("ok")
            .and_then(Value::as_bool)
            .filter(|&ok| ok)
            .and_then(|_| prepared.get("payload"))?;
        let serialized = serde_json::to_vec_pretty(payload).ok()?;
        let _ = write_host_file_atomic(&path, &serialized);
        None
    }

    /// Best-effort atomic writeback to the personal host's `config/oauth/{provider}.json`
    /// ONLY for service-owned files belonging to the same subject so Settings / Status /
    /// Live Quota views stay consistent with refreshed storage tokens. Serialized via an
    /// advisory lockfile (`{provider}.json.lock`) and unique temp filenames so concurrent
    /// threads/processes never collide. Never mutates borrowed `local_codex` / `desktop_codex`
    /// files or overwrites a newer rotated refresh token.
    fn sync_personal_host_record(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        record: &OAuthTokenRecord,
        previous_refresh_token: &str,
        now: f64,
    ) {
        let Some(path) = self.personal_host_record_path(owner_user_id, tenant_id, record) else {
            return;
        };
        let Some(_lock) = acquire_advisory_file_lock(&path.with_extension("json.lock")) else {
            return;
        };
        let Ok(bytes) = read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES) else {
            return;
        };
        let Ok(mut existing) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        let Some(obj) = existing.as_object_mut() else {
            return;
        };
        if !host_record_matches_owned_subject(obj, record) {
            return;
        }
        let existing_rt = obj
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let existing_expire = obj.get("expire").and_then(Value::as_f64).unwrap_or(0.0);
        if !existing_rt.is_empty()
            && existing_rt != previous_refresh_token
            && existing_rt != record.refresh_token.trim()
            && existing_expire >= record.expire_unix_secs
        {
            return;
        }
        obj.insert("access_token".to_owned(), json!(record.access_token));
        if !record.refresh_token.is_empty() {
            obj.insert("refresh_token".to_owned(), json!(record.refresh_token));
        }
        if record.expire_unix_secs > 0.0 {
            obj.insert("expire".to_owned(), json!(record.expire_unix_secs));
        }
        obj.remove("refresh_invalidated_at");
        obj.remove("refresh_invalidated_reason");
        obj.remove("access_invalidated_at");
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
        let _ = write_host_file_atomic(&path, &serialized);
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
            let bytes = read_regular_nofollow_bounded(&path, MAX_FRAME_BODY_BYTES).ok()?;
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

fn host_record_matches_owned_subject(obj: &Map<String, Value>, record: &OAuthTokenRecord) -> bool {
    if obj
        .get("codex_shared_reference")
        .is_some_and(|v| !v.is_null())
        || matches!(
            obj.get("credential_source").and_then(Value::as_str),
            Some("local_codex" | "desktop_codex")
        )
    {
        return false;
    }
    let existing_acct = obj
        .get("account_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    existing_acct.is_empty()
        || record.account_id.trim().is_empty()
        || existing_acct == record.account_id.trim()
}

fn next_oauth_write_seq() -> u64 {
    static OAUTH_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    OAUTH_WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn oauth_write_idempotency_key(
    secret_reference: &str,
    phase: &str,
    ciphertext: &str,
    now_nanos: u128,
    seq: u64,
) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(ciphertext.as_bytes());
    let short_hash = format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    );
    format!("oauth-refresh:{secret_reference}:{phase}:{short_hash}:{now_nanos}:{seq}")
}

fn acquire_advisory_file_lock(lock_path: &Path) -> Option<std::fs::File> {
    if let Ok(meta) = std::fs::symlink_metadata(lock_path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(lock_path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    // `fs2::FileExt::lock_exclusive` (blocking, retries EINTR) keeps this
    // Rust-1.85-compatible; `std::fs::File::lock` stabilized in 1.89.
    loop {
        match fs2::FileExt::lock_exclusive(&file) {
            Ok(()) => return Some(file),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

fn write_host_file_atomic(path: &Path, serialized: &[u8]) -> bool {
    write_private_bytes_atomic(path, serialized).is_ok()
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(1_700_000_000.0)
}

fn now_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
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

    const TEST_FERNET_KEY: &[u8] = b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    #[derive(Default)]
    struct MemStore {
        rows: Mutex<HashMap<(u64, String, String), String>>,
        phases: Mutex<Vec<String>>,
    }

    impl MemStore {
        fn seed(&self, owner: u64, tenant: &str, secret_ref: &str, doc: &Value) {
            let ct = seal_secret(
                &doc.to_string(),
                owner,
                secret_ref,
                TEST_FERNET_KEY,
                [9u8; 16],
                1_800_000_000,
            )
            .unwrap();
            self.rows
                .lock()
                .unwrap()
                .insert((owner, tenant.to_owned(), secret_ref.to_owned()), ct);
        }

        fn read_json(&self, owner: u64, tenant: &str, secret_ref: &str) -> Value {
            let ct = self
                .rows
                .lock()
                .unwrap()
                .get(&(owner, tenant.to_owned(), secret_ref.to_owned()))
                .cloned()
                .unwrap();
            let pt = open_secret(&ct, owner, secret_ref, TEST_FERNET_KEY).unwrap();
            serde_json::from_str(&pt).unwrap()
        }
    }

    impl OAuthSecretStore for MemStore {
        fn read_ciphertext(
            &self,
            owner_user_id: u64,
            tenant_id: &str,
            secret_reference: &str,
        ) -> Result<Option<String>, RouteResolveError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .get(&(
                    owner_user_id,
                    tenant_id.to_owned(),
                    secret_reference.to_owned(),
                ))
                .cloned())
        }

        fn write_ciphertext(
            &self,
            owner_user_id: u64,
            tenant_id: &str,
            secret_reference: &str,
            ciphertext: &str,
        ) -> Result<(), RouteResolveError> {
            self.rows.lock().unwrap().insert(
                (
                    owner_user_id,
                    tenant_id.to_owned(),
                    secret_reference.to_owned(),
                ),
                ciphertext.to_owned(),
            );
            Ok(())
        }

        fn write_ciphertext_with_phase(
            &self,
            owner_user_id: u64,
            tenant_id: &str,
            secret_reference: &str,
            ciphertext: &str,
            phase: &str,
        ) -> Result<(), RouteResolveError> {
            self.phases.lock().unwrap().push(phase.to_owned());
            self.write_ciphertext(owner_user_id, tenant_id, secret_reference, ciphertext)
        }
    }

    struct HookTransport<F>(F);

    impl<F> OAuthRefreshTransport for HookTransport<F>
    where
        F: Fn(&str, &[u8]) -> OAuthHttpResponse + Send + Sync,
    {
        fn post_refresh(
            &self,
            url: &str,
            _content_type: &str,
            body: &[u8],
            _identity_headers: &[(String, String)],
        ) -> Result<OAuthHttpResponse, String> {
            Ok((self.0)(url, body))
        }
    }

    fn temp_oauth_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-oauth-cas-{label}-{}-{}",
            std::process::id(),
            now_unix_nanos()
        ));
        std::fs::create_dir_all(dir.join("oauth")).unwrap();
        std::fs::write(dir.join(".secret_encryption.key"), TEST_FERNET_KEY).unwrap();
        dir
    }

    #[test]
    fn terminal_refresh_cas_preserves_and_returns_rotated_storage_token() {
        let now = 1_800_000_000.0;
        let secret_ref = "oauth_11111111111111111111111111111111";
        let store = Arc::new(MemStore::default());
        store.seed(
            1,
            "",
            secret_ref,
            &json!({
                "provider": "codex",
                "access_token": "at1-expired",
                "refresh_token": "rt1",
                "account_id": "acct-1",
                "expire": now - 10.0,
            }),
        );
        let winner_store = Arc::clone(&store);
        let transport = Arc::new(HookTransport(move |_: &str, body: &[u8]| {
            let body_str = String::from_utf8_lossy(body);
            assert!(body_str.contains("refresh_token=rt1"));
            // Simulate a concurrent winner process rotating rt1 -> rt2 in storage
            // while our request with stale rt1 is in flight.
            winner_store.seed(
                1,
                "",
                secret_ref,
                &json!({
                    "provider": "codex",
                    "access_token": "at2-fresh",
                    "refresh_token": "rt2",
                    "account_id": "acct-1",
                    "expire": now + 3600.0,
                }),
            );
            OAuthHttpResponse {
                status: 400,
                body: r#"{"error":"refresh_token_reused"}"#.to_owned(),
            }
        }));
        let mgr = OAuthTokenManager::with_clock(
            Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
            transport,
            SecretKeySource::Explicit(TEST_FERNET_KEY.to_vec()),
            Arc::new(move || now),
        );
        let resolved = mgr
            .resolve_access_token(1, "", secret_ref, OAuthProviderKind::Codex, None)
            .expect("losing refresh must return concurrently rotated rt2 instead of failing");
        assert_eq!(resolved.access_token, "at2-fresh");
        assert_eq!(resolved.refresh_token, "rt2");

        let persisted = store.read_json(1, "", secret_ref);
        assert_eq!(persisted["refresh_token"], "rt2");
        assert_eq!(persisted["access_token"], "at2-fresh");
        assert!(store.phases.lock().unwrap().is_empty());
    }

    #[test]
    fn terminal_refresh_cas_preserves_rotated_host_file_and_clears_unrotated_dead_token() {
        let now = 1_800_000_000.0;
        let secret_ref = "oauth_22222222222222222222222222222222";
        let cfg = temp_oauth_dir("host-race");
        let codex_file = cfg.join("oauth").join("codex.json");
        std::fs::write(
            &codex_file,
            json!({
                "type": "codex",
                "owner_user_id": 1,
                "account_id": "acct-1",
                "access_token": "at1-expired",
                "refresh_token": "rt1",
                "expire": now - 10.0,
            })
            .to_string(),
        )
        .unwrap();
        let store = Arc::new(MemStore::default());
        store.seed(
            1,
            "",
            secret_ref,
            &json!({
                "provider": "codex",
                "access_token": "at1-expired",
                "refresh_token": "rt1",
                "account_id": "acct-1",
                "expire": now - 10.0,
            }),
        );
        let host_for_winner = codex_file.clone();
        let transport = Arc::new(HookTransport(move |_: &str, _: &[u8]| {
            std::fs::write(
                &host_for_winner,
                json!({
                    "type": "codex",
                    "owner_user_id": 1,
                    "account_id": "acct-1",
                    "access_token": "at2-host-fresh",
                    "refresh_token": "rt2-host",
                    "expire": now + 3600.0,
                })
                .to_string(),
            )
            .unwrap();
            OAuthHttpResponse {
                status: 401,
                body: r#"{"error":"invalid_grant"}"#.to_owned(),
            }
        }));
        let mgr = OAuthTokenManager::with_clock(
            Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
            transport,
            SecretKeySource::ConfigDir(cfg.clone()),
            Arc::new(move || now),
        );
        let resolved = mgr
            .resolve_access_token(1, "", secret_ref, OAuthProviderKind::Codex, None)
            .expect("host rotation must rescue losing refresh");
        assert_eq!(resolved.access_token, "at2-host-fresh");
        assert_eq!(resolved.refresh_token, "rt2-host");
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&codex_file).unwrap()).unwrap();
        assert_eq!(on_disk["refresh_token"], "rt2-host");

        // Now verify a genuine revocation (no concurrent rotation) clears rt2-host.
        let mgr_revoke = OAuthTokenManager::with_clock(
            Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
            Arc::new(HookTransport(|_: &str, _: &[u8]| OAuthHttpResponse {
                status: 401,
                body: r#"{"error":"invalid_grant"}"#.to_owned(),
            })),
            SecretKeySource::ConfigDir(cfg.clone()),
            Arc::new(move || now + 7200.0),
        );
        let err = mgr_revoke
            .resolve_access_token(1, "", secret_ref, OAuthProviderKind::Codex, None)
            .unwrap_err();
        assert_eq!(err.kind, RouteResolveErrorKind::CredentialRevoked);
        assert_eq!(store.read_json(1, "", secret_ref)["refresh_token"], "");
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&codex_file).unwrap()).unwrap();
        assert_eq!(on_disk["refresh_token"], "");
        assert!(on_disk["refresh_invalidated_at"].as_f64().is_some());
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn idempotency_keys_within_same_second_are_distinct() {
        let sec_nanos: u128 = 1_800_000_000_000_000_000;
        let k1 = oauth_write_idempotency_key("oauth_ref", "refresh", "ct-a", sec_nanos, 1);
        let k2 = oauth_write_idempotency_key("oauth_ref", "refresh", "ct-b", sec_nanos, 2);
        let k3 = oauth_write_idempotency_key("oauth_ref", "invalidate", "ct-b", sec_nanos, 3);
        let k4 = oauth_write_idempotency_key("oauth_ref", "invalidate", "ct-b", sec_nanos, 4);
        assert_ne!(k1, k2);
        assert_ne!(k2, k3);
        assert_ne!(k3, k4);
        assert!(k1.contains(":refresh:"));
        assert!(k3.contains(":invalidate:"));
    }

    #[test]
    fn concurrent_sync_personal_host_record_temp_paths_do_not_collide() {
        let cfg = temp_oauth_dir("concurrent");
        let codex_file = cfg.join("oauth").join("codex.json");
        let now = 1_800_000_000.0;
        std::fs::write(
            &codex_file,
            json!({
                "type": "codex",
                "owner_user_id": 1,
                "account_id": "acct-1",
                "access_token": "at-init",
                "refresh_token": "rt-init",
                "expire": now + 100.0,
            })
            .to_string(),
        )
        .unwrap();
        let store = Arc::new(MemStore::default());
        let mgr = OAuthTokenManager::new(
            store,
            Arc::new(HookTransport(|_: &str, _: &[u8]| OAuthHttpResponse {
                status: 500,
                body: String::new(),
            })),
            SecretKeySource::ConfigDir(cfg.clone()),
        );
        std::thread::scope(|s| {
            for idx in 0..8u64 {
                let mgr = Arc::clone(&mgr);
                s.spawn(move || {
                    let rec = OAuthTokenRecord::from_json(
                        &json!({
                            "provider": "codex",
                            "access_token": format!("at-{idx}"),
                            "refresh_token": format!("rt-{idx}"),
                            "account_id": "acct-1",
                            "expire": now + 1000.0 + idx as f64,
                        }),
                        OAuthProviderKind::Codex,
                    )
                    .unwrap();
                    mgr.sync_personal_host_record(1, "", &rec, "rt-init", now);
                });
            }
        });
        let final_doc: Value =
            serde_json::from_slice(&std::fs::read(&codex_file).unwrap()).unwrap();
        assert_eq!(final_doc["account_id"], "acct-1");
        let leftover_tmps: Vec<_> = std::fs::read_dir(cfg.join("oauth"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );

        // Borrowed local_codex shared reference must never be modified.
        let borrowed_before = json!({
            "type": "codex",
            "credential_source": "local_codex",
            "codex_shared_reference": {"kind": "local", "owner_user_id": 1, "account_id": "acct-1"},
        })
        .to_string();
        std::fs::write(&codex_file, &borrowed_before).unwrap();
        let rec = OAuthTokenRecord::from_json(
            &json!({
                "provider": "codex",
                "access_token": "at-overwrite",
                "refresh_token": "rt-overwrite",
                "account_id": "acct-1",
                "expire": now + 9999.0,
            }),
            OAuthProviderKind::Codex,
        )
        .unwrap();
        mgr.sync_personal_host_record(1, "", &rec, "rt-init", now);
        assert_eq!(
            std::fs::read_to_string(&codex_file).unwrap(),
            borrowed_before
        );
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn oauth_refresh_stream_body_respects_max_body_bytes() {
        use std::io::Read;
        use std::sync::atomic::AtomicUsize;

        struct CountingCursor {
            data: Vec<u8>,
            pos: usize,
            bytes_read: Arc<AtomicUsize>,
        }

        impl Read for CountingCursor {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let remaining = self.data.len().saturating_sub(self.pos);
                let n = remaining.min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                self.bytes_read.fetch_add(n, Ordering::SeqCst);
                Ok(n)
            }
        }

        let run = |data: Vec<u8>, limit: usize| -> (Result<Vec<u8>, String>, usize) {
            let bytes_read = Arc::new(AtomicUsize::new(0));
            let mut reader = CountingCursor {
                data,
                pos: 0,
                bytes_read: Arc::clone(&bytes_read),
            };
            let res = read_oauth_refresh_body(&mut reader, limit);
            (res, bytes_read.load(Ordering::SeqCst))
        };

        let limit = 256;
        for over in [limit + 100, limit + 1] {
            let (res, read) = run(vec![b'a'; over], limit);
            let err = res.expect_err("oversized OAuth refresh body must fail");
            assert!(
                err.contains("OAuth refresh response"),
                "unexpected error: {err}"
            );
            assert_eq!(read, limit + 1, "over={over} consumed {read}");
        }

        for ok_len in [limit, limit - 10, 0] {
            let payload = vec![b'b'; ok_len];
            let (res, read) = run(payload.clone(), limit);
            assert_eq!(res.expect("bounded body must succeed"), payload);
            assert_eq!(read, ok_len);
        }

        // Zero-byte limit permits empty body and rejects 1 byte after reading 1 byte.
        let (res, read) = run(Vec::new(), 0);
        assert_eq!(res.expect("empty body at limit 0"), Vec::<u8>::new());
        assert_eq!(read, 0);
        let (res, read) = run(vec![b'z'; 10], 0);
        assert!(res.is_err());
        assert_eq!(read, 1);

        // Extreme limit must saturate without overflowing or pre-allocating.
        let (res, read) = run(b"hello".to_vec(), usize::MAX);
        assert_eq!(res.expect("usize::MAX limit must succeed"), b"hello");
        assert_eq!(read, 5);
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    #[cfg(unix)]
    fn run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::mpsc;
        use std::time::Duration;
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(value) => {
                let _ = handle.join();
                value
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                panic!("{label}: worker thread panicked on FIFO");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                let _ = handle.join();
                panic!("{label}: blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_lock_and_atomic_write_refuse_symlinked_lock_and_target() {
        use std::os::unix::fs::symlink;

        let dir = temp_oauth_dir("nofollow-write");
        let lock_path = dir.join("oauth").join("codex.json.lock");
        let lock_target = dir.join("lock-target");
        std::fs::write(&lock_target, b"lock-target").unwrap();
        symlink(&lock_target, &lock_path).unwrap();
        assert!(
            acquire_advisory_file_lock(&lock_path).is_none(),
            "symlinked lock file must be rejected"
        );
        std::fs::remove_file(&lock_path).unwrap();
        make_fifo(&lock_path);
        let lock_fifo = run_nonblocking(&lock_path, "oauth lock", {
            let lock_path = lock_path.clone();
            move || acquire_advisory_file_lock(&lock_path).is_none()
        });
        assert!(
            lock_fifo,
            "FIFO lock file must be rejected without blocking"
        );
        std::fs::remove_file(&lock_path).unwrap();

        let host_path = dir.join("oauth").join("codex.json");
        let outside = dir.join("outside-host.json");
        let original = br#"{"refresh_token":"keep"}"#;
        std::fs::write(&outside, original).unwrap();
        symlink(&outside, &host_path).unwrap();
        assert!(
            !write_host_file_atomic(&host_path, br#"{"refresh_token":"overwrite"}"#),
            "symlinked host target must be refused"
        );
        assert!(std::fs::symlink_metadata(&host_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&outside).unwrap(), original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn personal_host_record_reads_refuse_symlink_fifo_and_oversized_files() {
        use std::os::unix::fs::symlink;

        let dir = temp_oauth_dir("nofollow-read");
        let host_path = dir.join("oauth").join("claude.json");
        let outside = dir.join("outside-claude.json");
        std::fs::write(
            &outside,
            json!({
                "provider": "claude",
                "access_token": "target-token",
                "refresh_token": "target-refresh",
            })
            .to_string(),
        )
        .unwrap();
        symlink(&outside, &host_path).unwrap();
        let mgr = OAuthTokenManager::new(
            Arc::new(MemStore::default()),
            Arc::new(HookTransport(|_: &str, _: &[u8]| OAuthHttpResponse {
                status: 500,
                body: String::new(),
            })),
            SecretKeySource::ConfigDir(dir.clone()),
        );
        let sentinel = OAuthTokenRecord::from_json(
            &json!({"format": "tofu.credential-secret/v1", "oauth": "claude"}),
            OAuthProviderKind::Claude,
        )
        .unwrap();
        assert!(
            mgr.resolve_personal_host_record(1, "", &sentinel, 1_800_000_000.0)
                .is_none(),
            "symlinked host record must be rejected"
        );

        std::fs::remove_file(&host_path).unwrap();
        make_fifo(&host_path);
        let fifo_mgr = Arc::clone(&mgr);
        let fifo_sentinel = sentinel.clone();
        let fifo_result = run_nonblocking(&host_path, "oauth host record", move || {
            fifo_mgr.resolve_personal_host_record(1, "", &fifo_sentinel, 1_800_000_000.0)
        });
        assert!(
            fifo_result.is_none(),
            "FIFO host record must be rejected without blocking"
        );

        std::fs::remove_file(&host_path).unwrap();
        let oversized = format!(
            "{{\"provider\":\"claude\",\"access_token\":\"big\"}}{}",
            " ".repeat(tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES)
        );
        std::fs::write(&host_path, oversized).unwrap();
        assert!(
            mgr.resolve_personal_host_record(1, "", &sentinel, 1_800_000_000.0)
                .is_none(),
            "oversized host record must be rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
