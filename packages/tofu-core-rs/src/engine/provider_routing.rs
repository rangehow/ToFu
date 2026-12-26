//! Storage-backed model/provider route and credential resolution
//! (`packages/tofu-model-routing/src/` + `tofu_storage_client::ModelRoutingKnownSecrets`).
//!
//! Responsibility: resolve a Turn's logical model selection against the
//! authenticated owner's `tofu.model-routing/v2` aggregate in `tofu-db`
//! (`model_routing.get` + `model_routing.secret.get`), open the Fernet-sealed
//! credential envelope with strict `(version, purpose, owner_user_id,
//! record_id)` ownership binding, merge connection/deployment/secret headers,
//! select the highest-ranked authorized endpoint and wire dialect
//! (`Chat` / `Responses` / `Anthropic`), and bind the owner's
//! `CredentialRedactor`.
//!
//! Security & fail-closed invariants:
//! - Cross-owner reads are refused before any query is sent.
//! - Disabled accesses, offerings, connections, or credentials are never
//!   selected; revoked grants (`revocation_history`) and wire exclusions fail
//!   closed with typed `CredentialRevoked` / `NoAuthorizedRoute` errors.
//! - Missing or tampered secrets, wrong encryption keys, or mismatched
//!   ownership bindings fail closed without falling back to plaintext or empty
//!   credentials.
//! - `Debug` output redacts all secret material (`api_key`, secret headers).

pub use tofu_contracts::direct_model_pricing::{single_request_note, SINGLE_REQUEST_FORMAT};

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(test)]
use base64::engine::general_purpose::URL_SAFE;
#[cfg(test)]
use base64::Engine;
use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_bounded;
#[cfg(test)]
use tofu_model_routing::aa_index::{AaDatasetIndex, AA_CACHE_SCHEMA, AA_CACHE_TTL_SECS};
use tofu_model_routing::capability_rank::{
    annotate_pool_dominance, build_capability_entry, compare_capability, load_cached_aa_snapshot,
    AaCapabilitySnapshot, CapabilityEntry, CapabilityGoal,
};
use tofu_storage_client::{CredentialRedactor, KnownCredentialRedactor, StorageV2Client};

use crate::wire::Protocol;

use super::oauth::{OAuthProviderKind, OAuthTokenManager};
use super::provider_adapters::ProviderVendor;
use super::provider_wire::{
    CircuitState, ParsedHttpUrl, ProviderCircuitBreaker, WireEndpointTarget,
};

/// `packages/tofu-model-routing/src`.
pub const MODEL_ROUTING_CONTRACT_VERSION: &str = "tofu.model-routing/v2";
/// `packages/tofu-model-routing/src/repository._SECRET_PURPOSE`.
const SECRET_PURPOSE: &str = "model-routing-credential";
/// `lib/secret_envelope._ENVELOPE_VERSION`.
const SECRET_ENVELOPE_VERSION: i64 = 1;
/// Registered environment knob (`contracts/config_knobs_v1.json`) shared with
/// `tofu_storage_client::model_routing_secrets`.
const SECRET_KEY_ENVIRONMENT: &str = "TOFU_SECRET_ENCRYPTION_KEY";
/// Personal key file name under the configuration directory.
const SECRET_KEY_FILE: &str = ".secret_encryption.key";
/// `packages/tofu-model-routing/src`.
const CREDENTIAL_ENVELOPE_FORMAT: &str = "tofu.credential-secret/v1";
/// `lib/secret_envelope._binding`: record IDs hold 1..=256 characters.
const MAX_RECORD_ID_CHARS: usize = 256;

fn now_seconds_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Load the fresh AA enrichment cache for routing evidence via the unified
/// O(1) file-metadata-cached [`tofu_model_routing::capability_rank`] loader.
/// `config_dir` may be `<data_root>/config` or `<data_root>`; both layouts are
/// accepted and a missing/stale/malformed cache leaves routing on its existing
/// ranking (`None`).
#[cfg(test)]
fn load_fresh_aa_snapshot(
    config_dir: &Path,
    now_secs: f64,
) -> Option<(AaDatasetIndex, Vec<Value>, f64)> {
    let snap = load_cached_aa_snapshot(config_dir, now_secs)?;
    let rows = snap.rows().to_vec();
    let index = AaDatasetIndex::build(&rows);
    Some((index, rows, snap.fetched_at()))
}

/// Supported outbound provider wire dialects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderDialect {
    Chat,
    Responses,
    Anthropic,
    Gemini,
}

impl ProviderDialect {
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        if tofu_model_routing::health::GEMINI_WIRE_PROTOCOLS.contains(&normalized.as_str()) {
            return Some(Self::Gemini);
        }
        match normalized.as_str() {
            "openai" | "openai_chat" | "chat" | "openai_compat" | "openai-compatible"
            | "deepseek" | "openrouter" | "kimi" | "moonshot" | "minimax" | "qwen"
            | "dashscope" | "local" | "local_serve" | "ollama" | "vllm" | "lmstudio" | "groq"
            | "mistral" | "xai" | "doubao" | "glm" | "zhipu" => Some(Self::Chat),
            "openai_responses" | "responses" | "codex" => Some(Self::Responses),
            "anthropic" | "anthropic_messages" | "claude" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub fn to_protocol(self) -> Protocol {
        match self {
            Self::Chat => Protocol::OpenAi,
            Self::Responses => Protocol::Responses,
            Self::Anthropic => Protocol::Anthropic,
            Self::Gemini => Protocol::Gemini,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "openai",
            Self::Responses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}

/// Typed fail-closed route resolution errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteResolveErrorKind {
    OwnerScopeMismatch,
    StorageUnavailable,
    AuthorityMissing,
    AuthorityCorrupt,
    ModelNotFound,
    ModelAmbiguous,
    NoAuthorizedRoute,
    CredentialRevoked,
    CredentialSecretMissing,
    CredentialSecretInvalid,
    UnsupportedProtocol,
    UnsupportedCredentialKind,
    InvalidEndpoint,
    InvalidHeaders,
}

impl RouteResolveErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerScopeMismatch => "owner_scope_mismatch",
            Self::StorageUnavailable => "storage_unavailable",
            Self::AuthorityMissing => "model_routing_missing",
            Self::AuthorityCorrupt => "model_routing_corrupt",
            Self::ModelNotFound => "model_not_found",
            Self::ModelAmbiguous => "model_identity_ambiguous",
            Self::NoAuthorizedRoute => "model_route_unavailable",
            Self::CredentialRevoked => "credential_revoked",
            Self::CredentialSecretMissing => "credential_secret_missing",
            Self::CredentialSecretInvalid => "credential_secret_invalid",
            Self::UnsupportedProtocol => "unsupported_protocol",
            Self::UnsupportedCredentialKind => "unsupported_credential_kind",
            Self::InvalidEndpoint => "model_route_endpoint_invalid",
            Self::InvalidHeaders => "invalid_route_headers",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteResolveError {
    pub kind: RouteResolveErrorKind,
    pub detail: String,
}

impl RouteResolveError {
    pub fn new(kind: RouteResolveErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.kind.as_str()
    }
}

impl fmt::Display for RouteResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.detail)
    }
}

impl std::error::Error for RouteResolveError {}

/// Lookup parameters for resolving one model's provider route.
#[derive(Debug, Clone, Default)]
pub struct RouteLookup {
    pub owner_user_id: u64,
    pub tenant_id: String,
    pub creator_id: Option<String>,
    pub model_id: String,
    pub preferred_provider_id: Option<String>,
    pub offering_id: Option<String>,
    pub deployment_id: Option<String>,
}

fn strip_models_resource_prefix(raw: &str) -> Option<&str> {
    let (head, id) = raw.split_once('/')?;
    (head.eq_ignore_ascii_case("models")
        && !id.is_empty()
        && !id.contains('/')
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric))
    .then_some(id)
}

impl RouteLookup {
    pub fn for_model(owner_user_id: u64, model: impl Into<String>) -> Self {
        let raw = model.into();
        let trimmed = raw.trim();
        let (creator_id, model_id) = if let Some(id) = strip_models_resource_prefix(trimmed) {
            let inferred =
                tofu_model_routing::creator_identity::creator_family(id).map(str::to_owned);
            (inferred, id.to_owned())
        } else {
            match trimmed.split_once('/') {
                Some((creator, id)) if !creator.is_empty() && !id.is_empty() => {
                    (Some(creator.to_owned()), id.to_owned())
                }
                _ => (None, trimmed.to_owned()),
            }
        };
        Self {
            owner_user_id,
            tenant_id: String::new(),
            creator_id,
            model_id,
            preferred_provider_id: None,
            offering_id: None,
            deployment_id: None,
        }
    }
}

/// Resolved, authorized outbound provider endpoint and credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthRouteContext {
    pub owner_user_id: u64,
    pub tenant_id: String,
    pub secret_reference: String,
    pub provider_kind: OAuthProviderKind,
}

#[derive(Clone)]
pub struct ResolvedProviderRoute {
    pub provider_id: String,
    pub offering_id: String,
    pub deployment_id: String,
    pub connection_id: String,
    pub credential_id: String,
    pub creator_id: String,
    pub logical_model_id: String,
    pub wire_model_id: String,
    pub base_url: String,
    pub dialect: ProviderDialect,
    pub vendor: ProviderVendor,
    pub keyless_local: bool,
    pub oauth_bearer: bool,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
    pub inference_profile: Option<Value>,
    pub max_output_tokens: Option<u64>,
    pub context_window: Option<u64>,
    explicit_zero_price: bool,
    pub revision: u64,
    /// Canonical subscription identifier when billed against a subscription pool
    /// (e.g. `"codex"`, `"claude"`, `"kimi"`, `"gemini"`, `"opencode_go"`).
    pub subscription_provider: String,
    /// Stable linked subscription/OAuth account identifier (e.g. `oa_...` or provider account id).
    pub account_id: String,
    /// Safe human-readable account label/alias (never secrets/tokens).
    pub account_label: String,
    /// Present for OAuth-authenticated routes so runtime 401 recovery can trigger
    /// singleflight `force_refresh_access_token` on the exact account secret.
    pub oauth_context: Option<OAuthRouteContext>,
}

impl fmt::Debug for ResolvedProviderRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.extra_headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("ResolvedProviderRoute")
            .field("provider_id", &self.provider_id)
            .field("offering_id", &self.offering_id)
            .field("deployment_id", &self.deployment_id)
            .field("connection_id", &self.connection_id)
            .field("credential_id", &self.credential_id)
            .field("creator_id", &self.creator_id)
            .field("logical_model_id", &self.logical_model_id)
            .field("wire_model_id", &self.wire_model_id)
            .field("base_url", &self.base_url)
            .field("dialect", &self.dialect)
            .field("api_key", &"[redacted]")
            .field("extra_header_names", &header_names)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("context_window", &self.context_window)
            .field("revision", &self.revision)
            .field("subscription_provider", &self.subscription_provider)
            .field("account_id", &self.account_id)
            .finish()
    }
}

impl ResolvedProviderRoute {
    /// Prove that this local Chat Completions route can run without a wallet
    /// hold. Capacity and rates come from the same
    /// authorized Offering used to materialize the wire endpoint.
    pub fn local_zero_price_context(&self, output_tokens: u64) -> Option<u64> {
        let window = self.context_window?;
        let max_output = self.max_output_tokens?;
        let endpoint = ParsedHttpUrl::parse(&self.base_url).ok()?;
        (self.explicit_zero_price
            && self.dialect == ProviderDialect::Chat
            && self.keyless_local
            && !self.oauth_bearer
            && self.api_key.is_empty()
            && self.extra_headers.is_empty()
            && self.vendor.default_headers().is_empty()
            && self.inference_profile.is_none()
            && endpoint
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
            && output_tokens > 0
            && output_tokens <= max_output
            && output_tokens < window)
            .then_some(window)
    }

    /// Build a fingerprint-only `KnownCredentialRedactor` covering this route's
    /// resolved API key and any secret-bearing extra headers.
    pub fn credential_redactor(&self) -> KnownCredentialRedactor {
        let mut pairs: Vec<(String, Option<String>)> = Vec::new();
        if !self.api_key.is_empty() {
            pairs.push((
                format!("model-routing {}", self.credential_id),
                Some(self.api_key.clone()),
            ));
        }
        for (name, value) in &self.extra_headers {
            if is_sensitive_header_name(name) && !value.is_empty() {
                pairs.push((
                    format!("model-routing {}:{}", self.credential_id, name),
                    Some(value.clone()),
                ));
            }
        }
        KnownCredentialRedactor::build(pairs)
    }
}

#[cfg(test)]
pub(crate) fn test_resolved_media_route(
    provider_id: &str,
    base_url: &str,
    creator_id: &str,
    model_id: &str,
    wire_model_id: &str,
) -> ResolvedProviderRoute {
    let base_url = base_url.trim_end_matches('/').to_owned();
    ResolvedProviderRoute {
        provider_id: provider_id.to_owned(),
        offering_id: format!("offering_{provider_id}"),
        deployment_id: format!("deployment_{provider_id}"),
        connection_id: format!("connection_{provider_id}"),
        credential_id: format!("credential_{provider_id}"),
        creator_id: creator_id.to_owned(),
        logical_model_id: model_id.to_owned(),
        wire_model_id: wire_model_id.to_owned(),
        vendor: ProviderVendor::detect(provider_id, &base_url, wire_model_id),
        base_url,
        dialect: ProviderDialect::parse("gemini").unwrap_or(ProviderDialect::Chat),
        keyless_local: true,
        oauth_bearer: false,
        api_key: String::new(),
        extra_headers: Vec::new(),
        inference_profile: None,
        max_output_tokens: None,
        context_window: None,
        explicit_zero_price: false,
        revision: 1,
        subscription_provider: String::new(),
        account_id: String::new(),
        account_label: String::new(),
        oauth_context: None,
    }
}

fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("auth")
        || lower.contains("key")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("cookie")
}

/// Abstract read-only storage port for `model_routing.get` and
/// `model_routing.secret.get`. Implemented for `Arc<StorageV2Client>` and
/// mock stores in unit tests.
pub trait ModelRoutingStore: Send + Sync {
    fn get_authority(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
    ) -> Result<Option<Value>, RouteResolveError>;

    fn get_secret(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError>;
}

impl ModelRoutingStore for Arc<StorageV2Client> {
    fn get_authority(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
    ) -> Result<Option<Value>, RouteResolveError> {
        if owner_user_id == 0 || owner_user_id != self.owner_id() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "model-routing authority belongs to another owner's client",
            ));
        }
        let payload = json!({
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
        });
        let row = self
            .query("model_routing.get", payload.as_object(), None, None)
            .map_err(|err| {
                RouteResolveError::new(
                    RouteResolveErrorKind::StorageUnavailable,
                    format!("model_routing.get failed ({}): {}", err.code, err.message),
                )
            })?;
        if row.is_null() {
            Ok(None)
        } else {
            Ok(Some(row))
        }
    }

    fn get_secret(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        if owner_user_id == 0 || owner_user_id != self.owner_id() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "model-routing secret belongs to another owner's client",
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
                    format!(
                        "model_routing.secret.get failed ({}): {}",
                        err.code, err.message
                    ),
                )
            })?;
        if row.is_null() {
            return Ok(None);
        }
        let ciphertext = row
            .get("ciphertext")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::CredentialSecretInvalid,
                    "stored secret row missing string ciphertext",
                )
            })?;
        Ok(Some(ciphertext.to_owned()))
    }
}

/// Turn-scoped caching wrapper around a [`ModelRoutingStore`].
///
/// Deduplicates `model_routing.get` and `model_routing.secret.get` within a
/// single Turn (primary model, fallback model, resource context, compaction)
/// with exact turn-lifetime scoping and zero cross-turn staleness or TTL knobs.
pub struct CachedModelRoutingStore<S: ModelRoutingStore = Arc<StorageV2Client>> {
    inner: S,
    authorities: Mutex<HashMap<(u64, String), Option<Value>>>,
    secrets: Mutex<HashMap<(u64, String, String), (Option<String>, u64)>>,
}

impl<S: ModelRoutingStore> CachedModelRoutingStore<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            authorities: Mutex::new(HashMap::new()),
            secrets: Mutex::new(HashMap::new()),
        }
    }

    /// Evict one cached secret entry (for example after explicit rotation).
    pub fn invalidate_secret(&self, owner_user_id: u64, tenant_id: &str, secret_reference: &str) {
        self.secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(
                owner_user_id,
                tenant_id.to_owned(),
                secret_reference.to_owned(),
            ));
    }

    /// Evict all cached secret entries.
    pub fn invalidate_all_secrets(&self) {
        self.secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Return a previously fetched authority snapshot for `(owner_user_id, tenant_id)`,
    /// if one was already loaded during this Turn.
    pub fn cached_authority(&self, owner_user_id: u64, tenant_id: &str) -> Option<Value> {
        let guard = self.authorities.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(owner_user_id, tenant_id.to_owned()))
            .and_then(Clone::clone)
    }

    /// Seed the Turn-scoped authority cache from a batched startup read
    /// (`model_routing.get`) without issuing a second storage roundtrip.
    pub fn seed_authority(&self, owner_user_id: u64, tenant_id: &str, authority: Option<Value>) {
        self.authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((owner_user_id, tenant_id.to_owned()), authority);
    }
}

impl<S: ModelRoutingStore> ModelRoutingStore for CachedModelRoutingStore<S> {
    fn get_authority(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
    ) -> Result<Option<Value>, RouteResolveError> {
        let key = (owner_user_id, tenant_id.to_owned());
        if let Some(hit) = self
            .authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            return Ok(hit);
        }
        let fetched = self.inner.get_authority(owner_user_id, tenant_id)?;
        self.authorities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, fetched.clone());
        Ok(fetched)
    }

    fn get_secret(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        let key = (
            owner_user_id,
            tenant_id.to_owned(),
            secret_reference.to_owned(),
        );
        let current_epoch =
            super::oauth::oauth_secret_rotation_epoch(owner_user_id, tenant_id, secret_reference);
        if let Some((hit, cached_epoch)) = self
            .secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
        {
            if cached_epoch == current_epoch {
                return Ok(hit);
            }
        }
        let fetched = self
            .inner
            .get_secret(owner_user_id, tenant_id, secret_reference)?;
        let post_epoch =
            super::oauth::oauth_secret_rotation_epoch(owner_user_id, tenant_id, secret_reference);
        if post_epoch == current_epoch {
            self.secrets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, (fetched.clone(), current_epoch));
        }
        Ok(fetched)
    }
}

impl<S: ModelRoutingStore> ModelRoutingStore for Arc<CachedModelRoutingStore<S>> {
    fn get_authority(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
    ) -> Result<Option<Value>, RouteResolveError> {
        (**self).get_authority(owner_user_id, tenant_id)
    }

    fn get_secret(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        secret_reference: &str,
    ) -> Result<Option<String>, RouteResolveError> {
        (**self).get_secret(owner_user_id, tenant_id, secret_reference)
    }
}

/// Where the Fernet encryption key for `model_routing.secret.get` lives.
#[derive(Clone)]
pub enum SecretKeySource {
    /// Checks `TOFU_SECRET_ENCRYPTION_KEY`, else `<config_dir>/.secret_encryption.key`.
    ConfigDir(PathBuf),
    /// Explicit base64url Fernet key bytes (for deterministic tests without env mutation).
    Explicit(Vec<u8>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SecretKeyFileStamp {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl SecretKeyFileStamp {
    fn of_regular_nofollow(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                len: meta.len(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec() as u32,
                dev: meta.dev(),
                ino: meta.ino(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            Some(Self {
                len: meta.len(),
                mtime_sec: mtime.map(|d| d.as_secs() as i64).unwrap_or(0),
                mtime_nsec: mtime.map(|d| d.subsec_nanos()).unwrap_or(0),
            })
        }
    }
}

fn secret_key_file_cache() -> &'static Mutex<HashMap<PathBuf, (SecretKeyFileStamp, Vec<u8>)>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (SecretKeyFileStamp, Vec<u8>)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_cached_secret_key_file(path: &Path) -> Option<Vec<u8>> {
    let stamp = SecretKeyFileStamp::of_regular_nofollow(path)?;
    if let Some((cached_stamp, cached_bytes)) = secret_key_file_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
    {
        if *cached_stamp == stamp {
            return Some(cached_bytes.clone());
        }
    }
    let raw = read_regular_nofollow_bounded(path, MAX_FRAME_BODY_BYTES).ok()?;
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.to_vec();
    secret_key_file_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.to_path_buf(), (stamp, bytes.clone()));
    Some(bytes)
}

impl SecretKeySource {
    pub fn config_dir(&self) -> Option<PathBuf> {
        match self {
            Self::ConfigDir(dir) => {
                if dir.join("oauth").is_dir() {
                    Some(dir.clone())
                } else if dir.join("config").is_dir() {
                    Some(dir.join("config"))
                } else {
                    Some(dir.clone())
                }
            }
            Self::Explicit(_) => None,
        }
    }

    pub fn resolve_key_bytes(&self) -> Result<Vec<u8>, RouteResolveError> {
        self.resolve_key()
    }

    fn resolve_key(&self) -> Result<Vec<u8>, RouteResolveError> {
        match self {
            Self::Explicit(bytes) => {
                let trimmed = bytes.trim_ascii();
                if trimmed.is_empty() {
                    return Err(RouteResolveError::new(
                        RouteResolveErrorKind::CredentialSecretInvalid,
                        "secret encryption key is empty",
                    ));
                }
                Ok(trimmed.to_vec())
            }
            Self::ConfigDir(dir) => {
                if let Ok(env_val) = std::env::var(SECRET_KEY_ENVIRONMENT) {
                    let trimmed = env_val.trim();
                    if !trimmed.is_empty() {
                        return Ok(trimmed.as_bytes().to_vec());
                    }
                }
                let primary = dir.join(SECRET_KEY_FILE);
                let fallback = dir.join("config").join(SECRET_KEY_FILE);
                if let Some(bytes) = read_cached_secret_key_file(&primary)
                    .or_else(|| read_cached_secret_key_file(&fallback))
                {
                    return Ok(bytes);
                }
                let raw = read_regular_nofollow_bounded(&primary, MAX_FRAME_BODY_BYTES)
                    .or_else(|_| read_regular_nofollow_bounded(&fallback, MAX_FRAME_BODY_BYTES))
                    .map_err(|_| {
                        RouteResolveError::new(
                            RouteResolveErrorKind::CredentialSecretInvalid,
                            "secret encryption key could not be read",
                        )
                    })?;
                let trimmed = raw.trim_ascii();
                if trimmed.is_empty() {
                    return Err(RouteResolveError::new(
                        RouteResolveErrorKind::CredentialSecretInvalid,
                        "secret encryption key file is empty",
                    ));
                }
                Ok(trimmed.to_vec())
            }
        }
    }
}

/// Storage-backed provider route and credential resolver.
pub struct StorageProviderResolver<S: ModelRoutingStore = Arc<StorageV2Client>> {
    store: S,
    key_source: SecretKeySource,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
    aa_cache_root: Option<PathBuf>,
}

impl StorageProviderResolver<Arc<StorageV2Client>> {
    /// Build a production resolver over `StorageV2Client` and `config_dir`
    /// (typically `<data_root>/config` or `<data_root>`).
    pub fn for_storage_client(client: Arc<StorageV2Client>, config_dir: PathBuf) -> Self {
        Self {
            store: client,
            key_source: SecretKeySource::ConfigDir(config_dir),
            oauth_manager: None,
            aa_cache_root: None,
        }
    }

    /// Install the authoritative `CredentialRedactor` (vault, `server_config.json`,
    /// and `ModelRoutingKnownSecrets`) onto the storage client and return it for
    /// tool-settlement redaction.
    pub fn install_storage_redactor(
        client: &Arc<StorageV2Client>,
        config_dir: &Path,
    ) -> Arc<CredentialRedactor> {
        client.install_credential_redaction(config_dir)
    }
}

impl<S: ModelRoutingStore> StorageProviderResolver<S> {
    pub fn new(store: S, key_source: SecretKeySource) -> Self {
        Self {
            store,
            key_source,
            oauth_manager: None,
            aa_cache_root: None,
        }
    }

    /// Explicit data root holding the shared `aa_index/models.json` cache.
    /// When unset, the cache is looked up under the secret config directory
    /// and its parent (`<data_root>/config` or `<data_root>`).
    pub fn with_aa_cache_root(mut self, root: PathBuf) -> Self {
        self.aa_cache_root = Some(root);
        self
    }

    /// Attach a pure-Rust [`OAuthTokenManager`] so `oauth` credentials resolve
    /// and automatically refresh expired tokens.
    pub fn with_oauth_manager(mut self, manager: Arc<OAuthTokenManager>) -> Self {
        self.oauth_manager = Some(manager);
        self
    }

    /// Load the cached fresh AA intelligence snapshot from this resolver's
    /// configured data/config root (O(1) mtime-validated cache).
    pub fn aa_snapshot(&self, now_secs: f64) -> Option<Arc<AaCapabilitySnapshot>> {
        self.aa_cache_root
            .clone()
            .or_else(|| self.key_source.config_dir())
            .and_then(|dir| load_cached_aa_snapshot(&dir, now_secs))
    }

    /// Resolve a Turn's model selection against the owner's `model_routing`
    /// authority snapshot and decrypt the highest-ranked authorized credential.
    pub fn resolve(
        &self,
        lookup: &RouteLookup,
    ) -> Result<ResolvedProviderRoute, RouteResolveError> {
        self.resolve_all(lookup)?.into_iter().next().ok_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::NoAuthorizedRoute,
                "no candidate could be materialized",
            )
        })
    }

    /// Resolve the owner's cheapest enabled, non-stale offering tagged with
    /// the managed `"cheap"` capability tier using input-weighted `aa-cheapest`
    /// scoring (`0.85 * input + 0.15 * output`, matching compaction's ~85/15
    /// input-heavy workload).
    pub fn resolve_cheap_compaction_routes(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
    ) -> Result<Option<(String, Vec<ResolvedProviderRoute>)>, RouteResolveError> {
        self.resolve_cheap_compaction_routes_vs_main(owner_user_id, tenant_id, None)
    }

    /// Resolve the owner's cheapest input-weighted `"cheap"` offering that is
    /// strictly cheaper than `main_model_id` (when provided and priced).
    pub fn resolve_cheap_compaction_routes_vs_main(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        main_model_id: Option<&str>,
    ) -> Result<Option<(String, Vec<ResolvedProviderRoute>)>, RouteResolveError> {
        self.resolve_cheap_compaction_routes_vs_main_with_health(
            owner_user_id,
            tenant_id,
            main_model_id,
            None,
        )
    }

    /// Health-aware variant of [`Self::resolve_cheap_compaction_routes_vs_main`]
    /// that skips endpoints whose circuit breaker is currently `CircuitState::Open`
    /// and falls back from explicitly `"cheap"`-tagged offerings to verified,
    /// non-stale, strictly-cheaper text offerings when `main_model_id` is priced
    /// (so flagship models such as `gpt-6.3-astra` never compact with themselves
    /// just because the owner's catalog lacks manual `"cheap"` tags).
    pub fn resolve_cheap_compaction_routes_vs_main_with_health(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        main_model_id: Option<&str>,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
    ) -> Result<Option<(String, Vec<ResolvedProviderRoute>)>, RouteResolveError> {
        Ok(self
            .resolve_cheap_compaction_candidates_vs_main_with_health(
                owner_user_id,
                tenant_id,
                main_model_id,
                circuit_breaker,
            )?
            .into_iter()
            .next())
    }

    /// Ranked multi-candidate variant of
    /// [`Self::resolve_cheap_compaction_routes_vs_main_with_health`] returning
    /// every healthy, strictly-cheaper compaction model in Pareto-value order
    /// (deduplicated by `model_id` with distinct healthy routes merged), so
    /// compaction failover walks cheaper healthy alternatives before ever
    /// falling back to the flagship main model.
    pub fn resolve_cheap_compaction_candidates_vs_main_with_health(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        main_model_id: Option<&str>,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
    ) -> Result<Vec<(String, Vec<ResolvedProviderRoute>)>, RouteResolveError> {
        if owner_user_id == 0 {
            return Ok(Vec::new());
        }
        let Some(row) = self.store.get_authority(owner_user_id, tenant_id)? else {
            return Ok(Vec::new());
        };
        let Some(document) = row.get("document").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let models = collect_objects(document.get("models"));
        let weighted_price = |offering: &serde_json::Map<String, Value>,
                              model_row: Option<&serde_json::Map<String, Value>>,
                              model_id_hint: Option<&str>|
         -> Option<u64> {
            let extract = |val: Option<&Value>| -> Option<u64> {
                let pricing = val.and_then(Value::as_object)?;
                let input = pricing.get("input").and_then(Value::as_f64)?;
                let output = pricing.get("output").and_then(Value::as_f64)?;
                if input.is_finite() && output.is_finite() && input >= 0.0 && output >= 0.0 {
                    Some(((0.85 * input + 0.15 * output) * 1_000_000.0) as u64)
                } else {
                    None
                }
            };
            let actual = extract(offering.get("actual_pricing"));
            if actual.is_some_and(|p| p > 0) {
                return actual;
            }
            if offering.get("free_tier").and_then(Value::as_bool) == Some(true)
                || offering.get("service_tier").and_then(Value::as_str) == Some("free")
            {
                return Some(0);
            }
            // Paid subscription offerings (e.g. `oauth_codex`, `opencode_go`,
            // `bailian_token_plan`) often record `actual_pricing: 0` while still
            // consuming flagship vs flash quota. Resolve their real market price
            // from `list_pricing` / catalog table before accepting `$0` so a
            // flagship subscription route never pretends to be cheaper than a
            // flash/cheap model.
            let list = model_row.and_then(|m| extract(m.get("list_pricing")));
            if list.is_some_and(|p| p > 0) {
                return list;
            }
            let model_id = model_id_hint.or_else(|| {
                offering
                    .get("model")
                    .and_then(|m| m.get("model_id"))
                    .and_then(Value::as_str)
            });
            if let Some(mid) = model_id {
                if let Some(pricing) = super::cost::lookup_model_pricing(mid, None) {
                    let table_price = ((0.85 * pricing.input_per_million
                        + 0.15 * pricing.output_per_million)
                        * 1_000_000.0) as u64;
                    if table_price > 0 {
                        return Some(table_price);
                    }
                }
            }
            actual.or(list)
        };
        let offerings = collect_objects(document.get("offerings"));
        // For flagship subscription routes (e.g. `oauth_codex` `gpt-6.3-astra`),
        // `actual_pricing` may be 0 even though the model consumes expensive
        // flagship quota; fall back to positive list/table pricing so strictly
        // cheaper compaction models remain eligible.
        let main_weighted_floor: Option<u64> = main_model_id.and_then(|target_model| {
            offerings
                .iter()
                .filter(|off| {
                    off.get("enabled").and_then(Value::as_bool) != Some(false)
                        && off
                            .get("model")
                            .and_then(|m| m.get("model_id"))
                            .and_then(Value::as_str)
                            .is_some_and(|mid| {
                                mid == target_model || target_model.ends_with(&format!("/{mid}"))
                            })
                })
                .filter_map(|off| {
                    let m_obj = off.get("model").and_then(Value::as_object);
                    let cid = m_obj
                        .and_then(|m| m.get("creator_id"))
                        .and_then(Value::as_str);
                    let mid = m_obj
                        .and_then(|m| m.get("model_id"))
                        .and_then(Value::as_str);
                    let mrow = models.iter().find(|m| {
                        m.get("creator_id").and_then(Value::as_str) == cid
                            && m.get("model_id").and_then(Value::as_str) == mid
                    });
                    weighted_price(off, mrow.copied(), Some(target_model))
                })
                .filter(|&p| p > 0)
                .min()
                .or_else(|| {
                    let pricing = super::cost::lookup_model_pricing(target_model, None)?;
                    Some(
                        ((0.85 * pricing.input_per_million + 0.15 * pricing.output_per_million)
                            * 1_000_000.0) as u64,
                    )
                })
                .filter(|&p| p > 0)
        });
        let model_has_cheap = |creator_id: &str, model_id: &str| -> bool {
            models.iter().any(|model| {
                model.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                    && model.get("model_id").and_then(Value::as_str) == Some(model_id)
                    && model
                        .get("capabilities")
                        .and_then(Value::as_array)
                        .is_some_and(|caps| caps.iter().any(|cap| cap.as_str() == Some("cheap")))
            })
        };
        let access_provider_by_id: HashMap<&str, &str> =
            collect_objects(document.get("provider_accesses"))
                .into_iter()
                .filter_map(|acc| {
                    let aid = acc.get("provider_access_id").and_then(Value::as_str)?;
                    let pid = acc.get("provider_id").and_then(Value::as_str)?;
                    Some((aid, pid))
                })
                .collect();
        let mut plan_subscription_ids =
            tofu_model_routing::subscriptions::known_plan_subscription_ids();
        for acct in collect_objects(document.get("subscription_accounts")) {
            if acct.get("method").and_then(Value::as_str) == Some("api_key") {
                if let Some(pid) = acct
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    plan_subscription_ids.insert(pid.to_owned());
                }
            }
        }
        let now_s = now_seconds_f64();
        let aa_snapshot = self.aa_snapshot(now_s);
        let is_unverified_map = |offering: &serde_json::Map<String, Value>,
                                 model_row: Option<&serde_json::Map<String, Value>>|
         -> bool {
            let off_prov = offering
                .get("metadata_provenance")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(prov) = off_prov {
                return prov == "unverified";
            }
            model_row
                .and_then(|m| m.get("metadata_provenance"))
                .and_then(Value::as_str)
                == Some("unverified")
        };

        struct CheapCompactionCandidate {
            entry: CapabilityEntry,
            cheap_tier_rank: u8,
            priority: u64,
            is_auto_admitted: bool,
            offering_id: String,
            model_id: String,
        }

        let mut candidates: Vec<CheapCompactionCandidate> = Vec::new();
        for offering in offerings {
            if offering.get("enabled").and_then(Value::as_bool) == Some(false)
                || offering.get("stale").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let Some(offering_id) = offering.get("offering_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(model_obj) = offering.get("model").and_then(Value::as_object) else {
                continue;
            };
            let creator_id = model_obj
                .get("creator_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(model_id) = model_obj.get("model_id").and_then(Value::as_str) else {
                continue;
            };
            // Never select the main conversation model as a "cheaper" compaction
            // alternative to itself (even if its subscription offering has `$0`
            // actual_pricing).
            if main_model_id.is_some_and(|target| {
                model_id == target
                    || target.ends_with(&format!("/{model_id}"))
                    || model_id.ends_with(&format!("/{target}"))
            }) {
                continue;
            }
            let model_row = models.iter().find(|model| {
                model.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                    && model.get("model_id").and_then(Value::as_str) == Some(model_id)
            });
            if is_unverified_map(offering, model_row.copied()) {
                continue;
            }
            let off_caps: Vec<String> = offering
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if tofu_model_routing::auto_discovery::is_chat_picker_excluded(model_id, &off_caps) {
                continue;
            }
            let offering_cheap = off_caps.iter().any(|cap| cap == "cheap");
            let is_cheap_tagged = offering_cheap || model_has_cheap(creator_id, model_id);
            let is_text_capable = off_caps.is_empty()
                || off_caps
                    .iter()
                    .any(|cap| matches!(cap.as_str(), "text" | "thinking" | "cheap"))
                || model_row
                    .and_then(|m| m.get("capabilities"))
                    .and_then(Value::as_array)
                    .is_some_and(|caps| {
                        caps.iter()
                            .any(|c| matches!(c.as_str(), Some("text" | "thinking" | "cheap")))
                    });
            if !is_text_capable {
                continue;
            }
            // Without a main-model floor, keep the legacy contract requiring an
            // explicit `"cheap"` capability tag. When a priced main model is
            // supplied, also admit verified text offerings strictly cheaper than
            // the main model as fallback so flagship models never compact with
            // themselves just because no offering was manually tagged `"cheap"`.
            if !is_cheap_tagged && main_weighted_floor.is_none() {
                continue;
            }
            let known_price = weighted_price(offering, model_row.copied(), Some(model_id));
            let (unpriced_rank, price_score) = match known_price {
                Some(price) => (0u8, price),
                None => (1u8, u64::MAX),
            };
            // Enforce strict savings when the main model's weighted price is known.
            if let Some(main_price) = main_weighted_floor {
                if main_price > 0 && (unpriced_rank == 1 || price_score >= main_price) {
                    continue;
                }
            }
            let provider_id = offering
                .get("provider_access_id")
                .and_then(Value::as_str)
                .and_then(|aid| access_provider_by_id.get(aid).copied())
                .or_else(|| offering.get("provider_id").and_then(Value::as_str))
                .unwrap_or("");
            let channel_tier = tofu_model_routing::subscriptions::channel_tier(
                provider_id,
                &plan_subscription_ids,
            );
            let context_window = offering
                .get("context_window")
                .and_then(Value::as_i64)
                .or_else(|| {
                    model_row
                        .and_then(|m| m.get("context_window"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            let display_name = model_row
                .and_then(|m| m.get("display_name"))
                .and_then(Value::as_str);
            let is_auto_admitted =
                offering.get("enablement_source").and_then(Value::as_str) == Some("auto_admitted");
            let is_speed_premium =
                tofu_model_routing::creator_identity::is_speed_premium_model_id(model_id)
                    && offering.get("free_tier").and_then(Value::as_bool) != Some(true)
                    && offering.get("service_tier").and_then(Value::as_str) != Some("free");
            let lc_mid = model_id.to_ascii_lowercase();
            let is_local_small = (!provider_id.is_empty()
                && (provider_id.starts_with("auto_")
                    || provider_id.contains("vllm")
                    || provider_id.contains("ollama")))
                || lc_mid.contains("7b")
                || lc_mid.contains("3b")
                || lc_mid.contains("1.5b");
            let weighted_usd = known_price.map(|micros| (micros as f64) / 1_000_000.0);
            let entry = build_capability_entry(
                creator_id,
                model_id,
                display_name,
                Some(offering),
                model_row.copied(),
                false,
                is_auto_admitted,
                is_speed_premium,
                is_local_small,
                channel_tier,
                context_window,
                weighted_usd,
                aa_snapshot.as_deref(),
                now_s,
            );
            let cheap_tier_rank = u8::from(!is_cheap_tagged);
            let priority = offering
                .get("priority")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            candidates.push(CheapCompactionCandidate {
                entry,
                cheap_tier_rank,
                priority,
                is_auto_admitted,
                offering_id: offering_id.to_owned(),
                model_id: model_id.to_owned(),
            });
        }
        let mut cap_entries: Vec<CapabilityEntry> =
            candidates.iter().map(|c| c.entry.clone()).collect();
        annotate_pool_dominance(&mut cap_entries, CapabilityGoal::ValueFirst);
        let any_aa = cap_entries.iter().any(|e| e.aa_intelligence.is_some());
        for (cand, entry) in candidates.iter_mut().zip(cap_entries) {
            cand.entry = entry;
        }
        candidates.sort_by(|a, b| {
            compare_capability(&a.entry, &b.entry, CapabilityGoal::ValueFirst, any_aa)
                .then_with(|| a.cheap_tier_rank.cmp(&b.cheap_tier_rank))
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.offering_id.cmp(&b.offering_id))
        });
        let mut ranked_owner: Vec<(String, Vec<ResolvedProviderRoute>)> = Vec::new();
        let mut index_owner: HashMap<String, usize> = HashMap::new();
        let mut ranked_auto: Vec<(String, Vec<ResolvedProviderRoute>)> = Vec::new();
        let mut index_auto: HashMap<String, usize> = HashMap::new();
        for cand in candidates {
            let offering_id = cand.offering_id;
            let model_id = cand.model_id;
            let is_auto = cand.is_auto_admitted;
            let lookup = RouteLookup {
                tenant_id: tenant_id.to_owned(),
                offering_id: Some(offering_id),
                ..RouteLookup::for_model(owner_user_id, model_id.clone())
            };
            if let Ok(routes) = self.resolve_all(&lookup) {
                let healthy: Vec<ResolvedProviderRoute> = if let Some(cb) = circuit_breaker {
                    routes
                        .into_iter()
                        .filter(|route| {
                            let probe = WireEndpointTarget::from_resolved(route.clone(), 1);
                            cb.state_for_target_for_owner(owner_user_id, &probe)
                                != CircuitState::Open
                        })
                        .collect()
                } else {
                    routes
                };
                if !healthy.is_empty() {
                    let (ranked, index_by_model) = if is_auto {
                        (&mut ranked_auto, &mut index_auto)
                    } else {
                        (&mut ranked_owner, &mut index_owner)
                    };
                    if let Some(&pos) = index_by_model.get(&model_id) {
                        let existing = &mut ranked[pos].1;
                        for route in healthy {
                            let duplicate = existing.iter().any(|r| {
                                r.provider_id == route.provider_id
                                    && r.base_url == route.base_url
                                    && r.wire_model_id == route.wire_model_id
                                    && r.credential_id == route.credential_id
                            });
                            if !duplicate {
                                existing.push(route);
                            }
                        }
                    } else {
                        index_by_model.insert(model_id.clone(), ranked.len());
                        ranked.push((model_id, healthy));
                    }
                }
            }
        }
        // Prefer owner-enabled healthy cheap routes over silently `auto_admitted`
        // local endpoints (such as `auto_vllm_8000`) whenever any owner-enabled
        // healthy cheap route exists, matching `traversal.rs` and `resolve_diverse_review_panel_routes`.
        Ok(if !ranked_owner.is_empty() {
            ranked_owner
        } else {
            ranked_auto
        })
    }

    /// Resolve a genuinely diverse panel of enabled chat models across distinct
    /// `(creator_family, model_id)` identities for unbiased multi-model CCF-A paper review
    /// and adversarial novelty prosecution.
    ///
    /// Selection contract:
    /// 1. When `requested_models` contains any non-empty model ID, strictly honor ONLY
    ///    those explicitly requested models in order — NEVER padding with unrequested
    ///    auto-discovered providers/models behind the caller's back.
    /// 2. When `requested_models` is empty, auto-discover enabled, non-stale chat
    ///    offerings ranked by AA intelligence (descending) and offering priority,
    ///    preferring distinct creator families, excluding `exclude_model_id` (the
    ///    author/writer model) whenever independent alternatives exist, excluding
    ///    `metadata_provenance == "unverified"` offerings, and excluding silently
    ///    `auto_admitted` offerings whenever any owner-enabled offering exists.
    pub fn resolve_diverse_review_panel_routes(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        exclude_model_id: Option<&str>,
        requested_models: &[String],
        max_panel_size: usize,
    ) -> Result<Vec<(String, String, Vec<ResolvedProviderRoute>)>, RouteResolveError> {
        self.resolve_diverse_review_panel_routes_with_health(
            owner_user_id,
            tenant_id,
            exclude_model_id,
            requested_models,
            max_panel_size,
            None,
        )
    }

    /// Health-aware variant of [`Self::resolve_diverse_review_panel_routes`] that
    /// also filters out routes whose endpoints are currently `CircuitState::Open`
    /// in the shared [`ProviderCircuitBreaker`] during automatic panel selection
    /// so quota-exhausted providers are skipped immediately instead of hammered.
    pub fn resolve_diverse_review_panel_routes_with_health(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        exclude_model_id: Option<&str>,
        requested_models: &[String],
        max_panel_size: usize,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
    ) -> Result<Vec<(String, String, Vec<ResolvedProviderRoute>)>, RouteResolveError> {
        if owner_user_id == 0 || max_panel_size == 0 {
            return Ok(Vec::new());
        }
        let mut selected: Vec<(String, String, Vec<ResolvedProviderRoute>)> = Vec::new();
        let mut seen_models: HashSet<String> = HashSet::new();
        let mut seen_families: HashSet<String> = HashSet::new();
        let has_explicit_request = requested_models.iter().any(|r| !r.trim().is_empty());

        // 1. Resolve explicitly requested models first; when explicit models are
        //    supplied, strictly scope the panel to those models without padding
        //    with unrequested auto-discovered models.
        for req in requested_models {
            let m = req.trim();
            if m.is_empty() || seen_models.contains(&m.to_ascii_lowercase()) {
                continue;
            }
            let lookup = RouteLookup {
                tenant_id: tenant_id.to_owned(),
                ..RouteLookup::for_model(owner_user_id, m.to_owned())
            };
            if let Ok(routes) = self.resolve_all(&lookup) {
                if !routes.is_empty() {
                    let fam = tofu_research::research::iteration::infer_creator_family(
                        m,
                        routes.first().and_then(|r| {
                            if r.creator_id.is_empty() {
                                None
                            } else {
                                Some(r.creator_id.as_str())
                            }
                        }),
                    );
                    seen_models.insert(m.to_ascii_lowercase());
                    seen_families.insert(fam.clone());
                    selected.push((m.to_owned(), fam, routes));
                    if selected.len() >= max_panel_size {
                        return Ok(selected);
                    }
                }
            }
        }
        if has_explicit_request {
            return Ok(selected);
        }

        let Some(row) = self.store.get_authority(owner_user_id, tenant_id)? else {
            return Ok(selected);
        };
        let Some(document) = row.get("document").and_then(Value::as_object) else {
            return Ok(selected);
        };
        let offerings = collect_objects(document.get("offerings"));
        let models = collect_objects(document.get("models"));
        let access_provider_by_id: HashMap<&str, &str> =
            collect_objects(document.get("provider_accesses"))
                .into_iter()
                .filter_map(|acc| {
                    let aid = acc.get("provider_access_id").and_then(Value::as_str)?;
                    let pid = acc.get("provider_id").and_then(Value::as_str)?;
                    Some((aid, pid))
                })
                .collect();
        let mut plan_subscription_ids =
            tofu_model_routing::subscriptions::known_plan_subscription_ids();
        for acct in collect_objects(document.get("subscription_accounts")) {
            if acct.get("method").and_then(Value::as_str) == Some("api_key") {
                if let Some(pid) = acct
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    plan_subscription_ids.insert(pid.to_owned());
                }
            }
        }
        let weighted_panel_price = |offering: &serde_json::Map<String, Value>,
                                    model_row: Option<&serde_json::Map<String, Value>>,
                                    model_id: &str|
         -> Option<u64> {
            let extract = |val: Option<&Value>| -> Option<u64> {
                let pricing = val.and_then(Value::as_object)?;
                let input = pricing.get("input").and_then(Value::as_f64)?;
                let output = pricing.get("output").and_then(Value::as_f64)?;
                if input.is_finite() && output.is_finite() && input >= 0.0 && output >= 0.0 {
                    Some(((0.85 * input + 0.15 * output) * 1_000_000.0) as u64)
                } else {
                    None
                }
            };
            if let Some(price) = extract(offering.get("actual_pricing")) {
                return Some(price);
            }
            if let Some(price) = model_row.and_then(|m| extract(m.get("list_pricing"))) {
                return Some(price);
            }
            if offering.get("free_tier").and_then(Value::as_bool) == Some(true)
                || offering.get("service_tier").and_then(Value::as_str) == Some("free")
            {
                return Some(0);
            }
            let pricing = super::cost::lookup_model_pricing(model_id, None)?;
            Some(
                ((0.85 * pricing.input_per_million + 0.15 * pricing.output_per_million)
                    * 1_000_000.0) as u64,
            )
        };
        let now_s = now_seconds_f64();
        let aa_snapshot = self.aa_snapshot(now_s);
        let exclude_lc = exclude_model_id
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        struct PanelCandidate {
            entry: CapabilityEntry,
            is_excluded: u8,
            aa_score_rev: std::cmp::Reverse<u64>,
            unpriced_rank: u8,
            price_micros: u64,
            priority: u64,
            family: String,
            creator_id: String,
            offering_id: String,
            model_id: String,
        }

        let mut scored: Vec<PanelCandidate> = Vec::new();
        for offering in &offerings {
            if offering.get("enabled").and_then(Value::as_bool) == Some(false)
                || offering.get("stale").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let Some(offering_id) = offering
                .get("offering_id")
                .or_else(|| offering.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(model_ref) = offering.get("model").and_then(Value::as_object) else {
                continue;
            };
            let Some(creator_id) = model_ref.get("creator_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(model_id) = model_ref.get("model_id").and_then(Value::as_str) else {
                continue;
            };
            // Skip pure media/embedding/TTS/ASR/auxiliary models — panel reviewers need text/vision chat LLMs.
            let model_row = models.iter().find(|m| {
                m.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                    && m.get("model_id").and_then(Value::as_str) == Some(model_id)
            });
            let off_prov = offering
                .get("metadata_provenance")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    model_row
                        .and_then(|m| m.get("metadata_provenance"))
                        .and_then(Value::as_str)
                });
            if off_prov == Some("unverified") {
                continue;
            }
            let lc_mid = model_id.to_ascii_lowercase();
            let off_caps: Vec<String> = offering
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let caps_non_chat = model_row
                .and_then(|m| m.get("capabilities").and_then(Value::as_array))
                .is_some_and(|caps| {
                    let has_text = caps
                        .iter()
                        .filter_map(Value::as_str)
                        .any(|c| matches!(c, "text" | "thinking" | "cheap"));
                    let has_media_or_embed = caps.iter().filter_map(Value::as_str).any(|c| {
                        matches!(
                            c,
                            "image_gen"
                                | "video_gen"
                                | "audio_gen"
                                | "tts"
                                | "transcription"
                                | "embedding"
                                | "reranking"
                        )
                    });
                    !has_text && has_media_or_embed
                });
            let non_chat = caps_non_chat
                || tofu_model_routing::auto_discovery::is_chat_picker_excluded(model_id, &off_caps)
                || lc_mid.contains("embedding")
                || lc_mid.contains("whisper")
                || lc_mid.contains("tts")
                || lc_mid.contains("speech")
                || lc_mid.contains("audio")
                || lc_mid.contains("realtime")
                || lc_mid.contains("transcribe")
                || lc_mid.contains("-asr")
                || lc_mid.contains("asr-")
                || lc_mid.contains("decision-")
                || lc_mid.ends_with("-decision")
                || lc_mid == "decision-model"
                || lc_mid.contains("computer-use")
                || lc_mid == "aqa"
                || lc_mid.contains("imagen")
                || lc_mid.contains("veo")
                || lc_mid.contains("sora")
                || lc_mid.contains("seedream")
                || lc_mid.contains("seedance")
                || lc_mid.contains("gpt-image")
                || lc_mid.contains("qwen-image")
                || lc_mid.contains("wan2.")
                || lc_mid.contains("nano-banana")
                || lc_mid.contains("lyria")
                || lc_mid.contains("-image")
                || lc_mid.contains("music")
                || lc_mid.contains("native-audio")
                || lc_mid.contains("deep-research")
                || model_row
                    .and_then(|m| m.get("kind").and_then(Value::as_str))
                    .is_some_and(|k| !k.is_empty() && k != "chat" && k != "llm");
            if non_chat {
                continue;
            }
            let is_auto_admitted =
                offering.get("enablement_source").and_then(Value::as_str) == Some("auto_admitted");
            let provider_id = offering
                .get("provider_access_id")
                .and_then(Value::as_str)
                .and_then(|aid| access_provider_by_id.get(aid).copied())
                .or_else(|| offering.get("provider_id").and_then(Value::as_str))
                .unwrap_or("");
            let is_speed_premium = tofu_model_routing::traversal::is_speed_premium_offering_map(
                model_id,
                Some(offering),
                model_row.copied(),
            );
            let channel_tier = tofu_model_routing::subscriptions::channel_tier(
                provider_id,
                &plan_subscription_ids,
            );
            let known_price = weighted_panel_price(offering, model_row.copied(), model_id);
            let (unpriced_rank, price_micros) = match known_price {
                Some(price) => (0u8, price),
                None => (1u8, u64::MAX),
            };
            let is_local_small = (!provider_id.is_empty()
                && (provider_id.starts_with("auto_")
                    || provider_id.contains("vllm")
                    || provider_id.contains("ollama")))
                || lc_mid.contains("7b")
                || lc_mid.contains("3b")
                || lc_mid.contains("1.5b");
            let is_excluded = exclude_lc.as_deref().is_some_and(|ex| {
                lc_mid == ex
                    || ex.ends_with(&format!("/{lc_mid}"))
                    || lc_mid.ends_with(&format!("/{ex}"))
            });
            let display_name = model_row
                .and_then(|m| m.get("display_name"))
                .and_then(Value::as_str);
            let context_window = offering
                .get("context_window")
                .and_then(Value::as_i64)
                .or_else(|| {
                    model_row
                        .and_then(|m| m.get("context_window"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            let weighted_usd = known_price.map(|micros| (micros as f64) / 1_000_000.0);
            let entry = build_capability_entry(
                creator_id,
                model_id,
                display_name,
                Some(offering),
                model_row.copied(),
                false,
                is_auto_admitted,
                is_speed_premium,
                is_local_small,
                channel_tier,
                context_window,
                weighted_usd,
                aa_snapshot.as_deref(),
                now_s,
            );
            let aa_score = entry
                .aa_intelligence
                .map(|s| (s * 100.0).round() as u64)
                .unwrap_or(0);
            let priority = offering
                .get("priority")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            let family = tofu_research::research::iteration::infer_creator_family(
                model_id,
                Some(creator_id),
            );
            scored.push(PanelCandidate {
                entry,
                is_excluded: u8::from(is_excluded),
                aa_score_rev: std::cmp::Reverse(aa_score),
                unpriced_rank,
                price_micros,
                priority,
                family,
                creator_id: creator_id.to_owned(),
                offering_id: offering_id.to_owned(),
                model_id: model_id.to_owned(),
            });
        }
        // Unsolicited auto-panel discipline: strictly exclude `auto_admitted`
        // offerings whenever the owner has at least one explicitly enabled
        // offering, falling back only for brand-new accounts with exclusively
        // auto-admitted supply.
        if scored.iter().any(|c| !c.entry.is_auto_admitted) {
            scored.retain(|c| !c.entry.is_auto_admitted);
        }
        let mut cap_entries: Vec<CapabilityEntry> =
            scored.iter().map(|c| c.entry.clone()).collect();
        annotate_pool_dominance(&mut cap_entries, CapabilityGoal::QualityFirst);
        let any_aa = cap_entries.iter().any(|e| e.aa_intelligence.is_some());
        for (cand, entry) in scored.iter_mut().zip(cap_entries) {
            cand.entry = entry;
        }
        scored.sort_by(|a, b| {
            a.entry
                .is_speed_premium
                .cmp(&b.entry.is_speed_premium)
                .then_with(|| a.entry.is_local_small.cmp(&b.entry.is_local_small))
                .then_with(|| a.is_excluded.cmp(&b.is_excluded))
                .then_with(|| a.entry.lineage_superseded.cmp(&b.entry.lineage_superseded))
                .then_with(|| {
                    if any_aa {
                        b.entry
                            .aa_intelligence
                            .is_some()
                            .cmp(&a.entry.aa_intelligence.is_some())
                            .then_with(|| a.aa_score_rev.cmp(&b.aa_score_rev))
                            .then_with(|| a.entry.pareto_dominated.cmp(&b.entry.pareto_dominated))
                    } else {
                        a.entry.pareto_dominated.cmp(&b.entry.pareto_dominated)
                    }
                })
                .then_with(|| a.entry.channel_tier.cmp(&b.entry.channel_tier))
                .then_with(|| a.unpriced_rank.cmp(&b.unpriced_rank))
                .then_with(|| a.price_micros.cmp(&b.price_micros))
                .then_with(|| b.entry.release_date.cmp(&a.entry.release_date))
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.family.cmp(&b.family))
                .then_with(|| a.creator_id.cmp(&b.creator_id))
                .then_with(|| a.offering_id.cmp(&b.offering_id))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });

        let filter_healthy = |routes: Vec<ResolvedProviderRoute>| -> Vec<ResolvedProviderRoute> {
            let Some(cb) = circuit_breaker else {
                return routes;
            };
            routes
                .into_iter()
                .filter(|route| {
                    let probe = WireEndpointTarget::from_resolved(route.clone(), 1);
                    cb.state_for_target_for_owner(owner_user_id, &probe) != CircuitState::Open
                })
                .collect()
        };

        let resolve_model_routes = |creator_id: &str, offering_id: &str, model_id: &str| {
            // Resolve across ALL authorized offerings for this `(creator_id, model_id)` so
            // multi-provider failover (e.g. quota-exhausted token plan -> subscription endpoint)
            // works automatically inside `ResilientStreamingProvider`, falling back to the
            // specific offering if creator-scoped resolution fails.
            let broad_lookup = RouteLookup {
                tenant_id: tenant_id.to_owned(),
                creator_id: Some(creator_id.to_owned()),
                model_id: model_id.to_owned(),
                preferred_provider_id: None,
                offering_id: None,
                deployment_id: None,
                owner_user_id,
            };
            if let Ok(routes) = self.resolve_all(&broad_lookup) {
                let healthy = filter_healthy(routes);
                if !healthy.is_empty() {
                    return Some(healthy);
                }
            }
            let pinned_lookup = RouteLookup {
                tenant_id: tenant_id.to_owned(),
                offering_id: Some(offering_id.to_owned()),
                ..RouteLookup::for_model(owner_user_id, model_id.to_owned())
            };
            self.resolve_all(&pinned_lookup)
                .ok()
                .map(filter_healthy)
                .filter(|r| !r.is_empty())
        };

        // Pass 1a: maximize creator family diversity across frontier standard
        // (non-speed-premium, non-local-small, non-superseded, non-dominated,
        // and AA-benchmarked whenever AA evidence exists) models first so
        // review panels & Senior Area Chair never reach unscored/superseded
        // legacy models or local 7B stubs while frontier models remain.
        let is_frontier_tier = |c: &PanelCandidate| {
            !c.entry.is_speed_premium
                && !c.entry.is_local_small
                && !c.entry.lineage_superseded
                && if any_aa {
                    c.entry.aa_intelligence.is_some()
                } else {
                    !c.entry.pareto_dominated
                }
        };
        for cand in scored.iter().filter(|c| is_frontier_tier(c)) {
            if selected.len() >= max_panel_size {
                break;
            }
            if seen_families.contains(&cand.family)
                || seen_models.contains(&cand.model_id.to_ascii_lowercase())
            {
                continue;
            }
            if let Some(routes) =
                resolve_model_routes(&cand.creator_id, &cand.offering_id, &cand.model_id)
            {
                seen_models.insert(cand.model_id.to_ascii_lowercase());
                seen_families.insert(cand.family.clone());
                selected.push((cand.model_id.clone(), cand.family.clone(), routes));
            }
        }

        // Pass 1b: remaining healthy frontier models (e.g. `gpt-6.2-sol`,
        // `gemini-4-hydrogen`) strictly ahead of unscored/superseded/local tail.
        for cand in scored.iter().filter(|c| is_frontier_tier(c)) {
            if selected.len() >= max_panel_size {
                break;
            }
            if seen_models.contains(&cand.model_id.to_ascii_lowercase()) {
                continue;
            }
            if let Some(routes) =
                resolve_model_routes(&cand.creator_id, &cand.offering_id, &cand.model_id)
            {
                seen_models.insert(cand.model_id.to_ascii_lowercase());
                seen_families.insert(cand.family.clone());
                selected.push((cand.model_id.clone(), cand.family.clone(), routes));
            }
        }

        // Pass 2: remaining standard models (unscored modern, then dominated/
        // superseded, then local_small) — diverse families first, then rest.
        for cand in scored.iter().filter(|c| !c.entry.is_speed_premium) {
            if selected.len() >= max_panel_size {
                break;
            }
            if seen_families.contains(&cand.family)
                || seen_models.contains(&cand.model_id.to_ascii_lowercase())
            {
                continue;
            }
            if let Some(routes) =
                resolve_model_routes(&cand.creator_id, &cand.offering_id, &cand.model_id)
            {
                seen_models.insert(cand.model_id.to_ascii_lowercase());
                seen_families.insert(cand.family.clone());
                selected.push((cand.model_id.clone(), cand.family.clone(), routes));
            }
        }
        for cand in scored.iter().filter(|c| !c.entry.is_speed_premium) {
            if selected.len() >= max_panel_size {
                break;
            }
            if seen_models.contains(&cand.model_id.to_ascii_lowercase()) {
                continue;
            }
            if let Some(routes) =
                resolve_model_routes(&cand.creator_id, &cand.offering_id, &cand.model_id)
            {
                seen_models.insert(cand.model_id.to_ascii_lowercase());
                selected.push((cand.model_id.clone(), cand.family.clone(), routes));
            }
        }

        // Pass 3: last-resort fallback to speed-premium variants ONLY when zero
        // healthy standard models resolved (prevents dead-ending an account that
        // enabled exclusively `-fast` / `-highspeed` models or has all standard
        // routes circuit-broken).
        if selected.is_empty() {
            for cand in scored.iter().filter(|c| c.entry.is_speed_premium) {
                if selected.len() >= max_panel_size {
                    break;
                }
                if seen_models.contains(&cand.model_id.to_ascii_lowercase()) {
                    continue;
                }
                if let Some(routes) =
                    resolve_model_routes(&cand.creator_id, &cand.offering_id, &cand.model_id)
                {
                    seen_models.insert(cand.model_id.to_ascii_lowercase());
                    selected.push((cand.model_id.clone(), cand.family.clone(), routes));
                }
            }
        }
        Ok(selected)
    }

    /// Resolve the highest-ranked authorized endpoint for an owner-scoped media
    /// capability (`"image_gen"`, `"image"`, `"video_gen"`, `"audio_gen"`, `"tts"`),
    /// optionally preferring a specific `requested_model` and/or
    /// `preferred_provider_id`.
    pub fn resolve_media_capability(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        capability: &str,
        requested_model: Option<&str>,
        preferred_provider_id: Option<&str>,
    ) -> Result<ResolvedProviderRoute, RouteResolveError> {
        let mut candidates = self.resolve_media_candidates(
            owner_user_id,
            tenant_id,
            capability,
            requested_model,
            preferred_provider_id,
        )?;
        Ok(candidates.remove(0))
    }

    /// Resolve ALL runnable authorized endpoints for an owner-scoped media
    /// capability in deterministic rank order (explicit offerings plus
    /// `tofu-model-routing` single-subscription auto-discovery and companion
    /// `sub_credit_*` overflow accounts) so callers can overflow on 401/402/429.
    pub fn resolve_media_candidates(
        &self,
        owner_user_id: u64,
        tenant_id: &str,
        capability: &str,
        requested_model: Option<&str>,
        preferred_provider_id: Option<&str>,
    ) -> Result<Vec<ResolvedProviderRoute>, RouteResolveError> {
        if owner_user_id == 0 {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "owner_user_id must be positive",
            ));
        }
        let row = self
            .store
            .get_authority(owner_user_id, tenant_id)?
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::AuthorityMissing,
                    "no model-routing authority configured for owner",
                )
            })?;
        let document = row
            .get("document")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::AuthorityCorrupt,
                    "model-routing row missing document object",
                )
            })?;

        let cap_want = capability.trim().to_ascii_lowercase();
        let req_model = requested_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let pref_provider = preferred_provider_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let offerings = collect_objects(document.get("offerings"));
        let models = collect_objects(document.get("models"));
        let accesses = index_by_id(document.get("provider_accesses"), "provider_access_id");

        let has_cap = |caps: Option<&Value>| -> bool {
            caps.and_then(Value::as_array).is_some_and(|arr| {
                arr.iter().any(|v| {
                    v.as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(&cap_want))
                })
            })
        };
        let model_has_cap = |creator_id: &str, model_id: &str| -> bool {
            models.iter().any(|m| {
                m.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                    && m.get("model_id").and_then(Value::as_str) == Some(model_id)
                    && has_cap(m.get("capabilities"))
            })
        };

        let mut ranked: Vec<(u8, u8, u64, String, String)> = Vec::new();
        for offering in offerings {
            if offering.get("enabled").and_then(Value::as_bool) == Some(false)
                || offering.get("stale").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let Some(offering_id) = offering.get("offering_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(model_obj) = offering.get("model").and_then(Value::as_object) else {
                continue;
            };
            let creator_id = model_obj
                .get("creator_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(model_id) = model_obj.get("model_id").and_then(Value::as_str) else {
                continue;
            };
            let cap_match =
                has_cap(offering.get("capabilities")) || model_has_cap(creator_id, model_id);
            let full_id = format!("{creator_id}/{model_id}").to_ascii_lowercase();
            let model_l = model_id.to_ascii_lowercase();
            let model_match = req_model.as_deref().is_some_and(|want| {
                model_l == want || full_id == want || want.ends_with(&format!("/{model_l}"))
            });
            if !cap_match && !model_match {
                continue;
            }
            let access_provider = offering
                .get("provider_access_id")
                .and_then(Value::as_str)
                .and_then(|aid| accesses.get(aid))
                .and_then(|a| a.get("provider_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let provider_match = pref_provider.as_deref().is_some_and(|want| {
                access_provider.eq_ignore_ascii_case(want) || creator_id.eq_ignore_ascii_case(want)
            });
            let priority = offering
                .get("priority")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            ranked.push((
                if model_match { 0 } else { 1 },
                if provider_match { 0 } else { 1 },
                priority,
                offering_id.to_owned(),
                model_id.to_owned(),
            ));
        }

        ranked.sort_by_key(|(mm, pm, prio, oid, _)| (*mm, *pm, *prio, oid.clone()));

        let mut out: Vec<ResolvedProviderRoute> = Vec::new();
        let mut seen: std::collections::HashSet<(String, String, String, String, String, String)> =
            std::collections::HashSet::new();
        let mut push_unique = |route: ResolvedProviderRoute| {
            let key = (
                route.provider_id.clone(),
                route.deployment_id.clone(),
                route.connection_id.clone(),
                route.credential_id.clone(),
                route.account_id.clone(),
                route.wire_model_id.clone(),
            );
            if seen.insert(key) {
                out.push(route);
            }
        };

        let mut last_err: Option<RouteResolveError> = None;
        for (_, _, _, offering_id, model_id) in ranked {
            let lookup = RouteLookup {
                tenant_id: tenant_id.to_owned(),
                offering_id: Some(offering_id),
                preferred_provider_id: preferred_provider_id.map(str::to_owned),
                ..RouteLookup::for_model(owner_user_id, model_id)
            };
            match self.resolve(&lookup) {
                Ok(route) => push_unique(route),
                Err(err) => last_err = Some(err),
            }
        }

        if let Some(model) = requested_model.map(str::trim).filter(|s| !s.is_empty()) {
            let mut lookup = RouteLookup::for_model(owner_user_id, model);
            lookup.tenant_id = tenant_id.to_owned();
            lookup.preferred_provider_id = preferred_provider_id.map(str::to_owned);
            if let Ok(route) = self.resolve(&lookup) {
                push_unique(route);
            }
        }

        // Single-subscription auto-discovery & companion-credit overflow:
        // compile unlocked multimodal routes via `tofu-model-routing` so
        // binding ONE subscription unlocks all supported image/video/music/speech
        // tools and automatically overflows across OAuth accounts + companion credits.
        if let Some(modality) =
            tofu_contracts::generated_media_generation::MediaModality::parse(capability)
        {
            let ctx = tofu_model_routing::media_capabilities::MediaDiscoveryContext::default();
            let candidates = tofu_model_routing::media_capabilities::select_media_routes(
                document,
                modality,
                requested_model,
                preferred_provider_id,
                &ctx,
            );
            let mut cached_key: Option<Vec<u8>> = None;
            let row_rev = row.get("revision").and_then(Value::as_u64).unwrap_or(0);
            for cand in candidates {
                let mut api_key = String::new();
                let mut oauth_bearer = cand.credential_kind.eq_ignore_ascii_case("oauth")
                    || cand.capability.provider_id.starts_with("oauth_");
                let mut extra_headers = cand.extra_headers.clone();
                let secret_ref = cand
                    .account_secret_reference
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(cand.secret_reference.as_str());
                if !secret_ref.is_empty() {
                    if let Ok(Some(ct)) =
                        self.store.get_secret(owner_user_id, tenant_id, secret_ref)
                    {
                        if cached_key.is_none() {
                            cached_key = self.key_source.resolve_key().ok();
                        }
                        if let Some(key_bytes) = cached_key.as_deref() {
                            if let Ok(pt) = open_secret(&ct, owner_user_id, secret_ref, key_bytes) {
                                if oauth_bearer || plaintext_is_oauth_envelope(&pt) {
                                    if let Some(ref oauth_mgr) = self.oauth_manager {
                                        let fallback_kind = OAuthProviderKind::parse(
                                            cand.capability
                                                .subscription_source
                                                .subscription_id
                                                .as_deref()
                                                .unwrap_or(&cand.capability.provider_id),
                                        )
                                        .unwrap_or(OAuthProviderKind::Codex);
                                        if let Ok(tok) = oauth_mgr.resolve_access_token(
                                            owner_user_id,
                                            tenant_id,
                                            secret_ref,
                                            fallback_kind,
                                            Some(&pt),
                                        ) {
                                            api_key = tok.access_token.clone();
                                            oauth_bearer = true;
                                            extra_headers.extend(tok.model_headers());
                                        }
                                    } else if let Ok(Value::Object(obj)) =
                                        serde_json::from_str::<Value>(&pt)
                                    {
                                        if let Some(tok) = obj
                                            .get("access_token")
                                            .or_else(|| obj.get("accessToken"))
                                            .and_then(Value::as_str)
                                        {
                                            api_key = tok.trim().to_owned();
                                            oauth_bearer = true;
                                        }
                                    }
                                } else if let Ok((key, hdrs)) =
                                    decode_credential_secret(&pt, &cand.credential_kind)
                                {
                                    api_key = key;
                                    extra_headers.extend(hdrs);
                                }
                            }
                        }
                    }
                }
                let keyless_local = cand.credential_kind == "none";
                if !keyless_local && api_key.is_empty() {
                    continue;
                }
                let dialect =
                    ProviderDialect::parse(&cand.protocol).unwrap_or(ProviderDialect::Chat);
                let vendor = ProviderVendor::detect(
                    &cand.capability.provider_id,
                    &cand.base_url,
                    &cand.capability.creator_id,
                );
                push_unique(ResolvedProviderRoute {
                    provider_id: cand.capability.provider_id.clone(),
                    offering_id: cand.capability.offering_id.clone(),
                    deployment_id: cand.capability.deployment_id.clone(),
                    connection_id: cand.connection_id.clone(),
                    credential_id: cand.credential_id.clone(),
                    creator_id: cand.capability.creator_id.clone(),
                    logical_model_id: cand.capability.model_id.clone(),
                    wire_model_id: cand.capability.wire_model_id.clone(),
                    base_url: cand.base_url.clone(),
                    dialect,
                    vendor,
                    keyless_local,
                    oauth_bearer,
                    api_key,
                    extra_headers,
                    inference_profile: None,
                    max_output_tokens: None,
                    context_window: None,
                    explicit_zero_price: false,
                    revision: row_rev,
                    subscription_provider: cand
                        .capability
                        .subscription_source
                        .subscription_id
                        .clone()
                        .unwrap_or_default(),
                    account_id: cand.account_id.clone().unwrap_or_default(),
                    account_label: cand
                        .capability
                        .subscription_source
                        .account_alias
                        .clone()
                        .unwrap_or_default(),
                    oauth_context: None,
                });
            }
        }

        if !out.is_empty() {
            return Ok(out);
        }

        Err(last_err.unwrap_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::NoAuthorizedRoute,
                format!("no enabled provider offering supports capability '{capability}'"),
            )
        }))
    }

    /// Resolve ALL runnable authorized endpoints for a Turn's model selection
    /// in deterministic rank order so callers can perform bounded failover on
    /// transient 429/5xx upstream failures.
    pub fn resolve_all(
        &self,
        lookup: &RouteLookup,
    ) -> Result<Vec<ResolvedProviderRoute>, RouteResolveError> {
        if lookup.owner_user_id == 0 {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::OwnerScopeMismatch,
                "owner_user_id must be positive",
            ));
        }
        if lookup.model_id.trim().is_empty() && lookup.offering_id.is_none() {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::ModelNotFound,
                "model_id or offering_id is required",
            ));
        }

        let row = self
            .store
            .get_authority(lookup.owner_user_id, &lookup.tenant_id)?
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::AuthorityMissing,
                    "no model-routing authority configured for owner",
                )
            })?;

        let document = row
            .get("document")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                RouteResolveError::new(
                    RouteResolveErrorKind::AuthorityCorrupt,
                    "model-routing row missing document object",
                )
            })?;
        let row_rev = parse_u64_field(row.get("revision")).ok_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::AuthorityCorrupt,
                "model-routing row missing integer revision",
            )
        })?;
        let doc_rev = parse_u64_field(document.get("revision")).ok_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::AuthorityCorrupt,
                "model-routing document missing integer revision",
            )
        })?;
        if row_rev != doc_rev {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::AuthorityCorrupt,
                "stored aggregate revision does not match its repository row",
            ));
        }
        if document.get("contract_version").and_then(Value::as_str)
            != Some(MODEL_ROUTING_CONTRACT_VERSION)
        {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::AuthorityCorrupt,
                format!("contract_version must be {MODEL_ROUTING_CONTRACT_VERSION:?}"),
            ));
        }

        let providers = index_by_id(document.get("providers"), "provider_id");
        let accesses = index_by_id(document.get("provider_accesses"), "provider_access_id");
        let connections = index_by_id(document.get("connections"), "connection_id");
        let offerings = index_by_id(document.get("offerings"), "offering_id");
        let models = collect_objects(document.get("models"));
        let models_by_ref: HashMap<(&str, &str), &Map<String, Value>> = models
            .iter()
            .copied()
            .filter_map(|m| {
                let cid = m.get("creator_id")?.as_str()?;
                let mid = m.get("model_id")?.as_str()?;
                Some(((cid, mid), m))
            })
            .collect();
        let deployments = collect_objects(document.get("deployments"));
        let credentials = collect_objects(document.get("credentials"));
        let subscription_accounts = collect_objects(document.get("subscription_accounts"));
        let plan_subscription_ids =
            tofu_model_routing::subscriptions::known_plan_subscription_ids();
        let revocations = index_revocations(document.get("revocation_history"));

        type ResolvedTargets<'a> = (Option<(String, String)>, Vec<&'a Map<String, Value>>);
        // 1. Identify target (creator_id, model_id) and candidate offerings.
        let (target_model_ref, target_offerings): ResolvedTargets<'_> =
            if let Some(ref offering_id) = lookup.offering_id {
                let offering = offerings
                    .get(offering_id.as_str())
                    .copied()
                    .ok_or_else(|| {
                        RouteResolveError::new(
                            RouteResolveErrorKind::ModelNotFound,
                            format!("offering {offering_id:?} does not exist"),
                        )
                    })?;
                let model_ref = offering
                    .get("model")
                    .and_then(Value::as_object)
                    .and_then(|m| {
                        Some((
                            m.get("creator_id")?.as_str()?.to_owned(),
                            m.get("model_id")?.as_str()?.to_owned(),
                        ))
                    });
                (model_ref, vec![offering])
            } else {
                let (effective_creator, effective_model_id) = if let Some(rest) =
                    strip_models_resource_prefix(&lookup.model_id)
                {
                    let inferred = lookup
                        .creator_id
                        .as_deref()
                        .filter(|c| !c.eq_ignore_ascii_case("models"))
                        .or_else(|| tofu_model_routing::creator_identity::creator_family(rest));
                    (inferred, rest)
                } else {
                    let creator = match lookup.creator_id.as_deref() {
                        Some(c) if c.eq_ignore_ascii_case("models") => {
                            tofu_model_routing::creator_identity::creator_family(&lookup.model_id)
                        }
                        other => other,
                    };
                    (creator, lookup.model_id.as_str())
                };
                let matched_models: Vec<&Map<String, Value>> = models
                    .iter()
                    .copied()
                    .filter(|m| {
                        let mid = m.get("model_id").and_then(Value::as_str).unwrap_or("");
                        let cid = m.get("creator_id").and_then(Value::as_str).unwrap_or("");
                        mid == effective_model_id
                            && effective_creator.is_none_or(|want| want == cid)
                    })
                    .collect();
                if matched_models.len() > 1 {
                    return Err(RouteResolveError::new(
                        RouteResolveErrorKind::ModelAmbiguous,
                        format!(
                            "logical model ID {:?} has multiple creator identities",
                            lookup.model_id
                        ),
                    ));
                }
                if let Some(model) = matched_models.first() {
                    let cid = model
                        .get("creator_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let mid = model
                        .get("model_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let matching_offerings: Vec<&Map<String, Value>> = offerings
                        .values()
                        .copied()
                        .filter(|off| {
                            off.get("identity_state").and_then(Value::as_str) == Some("confirmed")
                                && off
                                    .get("model")
                                    .and_then(Value::as_object)
                                    .is_some_and(|m| {
                                        m.get("creator_id").and_then(Value::as_str)
                                            == Some(cid.as_str())
                                            && m.get("model_id").and_then(Value::as_str)
                                                == Some(mid.as_str())
                                    })
                        })
                        .collect();
                    (Some((cid, mid)), matching_offerings)
                } else {
                    // Fallback: check if `lookup.model_id` (or the reconstructed
                    // `"{creator_id}/{model_id}"` raw ID for slash-containing provider
                    // IDs like `"models/gemini-3-flash-preview"` or `"Qwen/Qwen3-..."`)
                    // directly names a deployment `wire_model_id` or a `pending_identity`
                    // offering's `pending_model_id`.
                    let mut raw_candidates = vec![lookup.model_id.clone()];
                    if effective_model_id != lookup.model_id {
                        raw_candidates.push(effective_model_id.to_owned());
                    }
                    for prefix in [lookup.creator_id.as_deref(), effective_creator]
                        .into_iter()
                        .flatten()
                    {
                        let reconstructed = format!("{prefix}/{effective_model_id}");
                        if !raw_candidates.contains(&reconstructed) {
                            raw_candidates.push(reconstructed);
                        }
                    }
                    if !effective_model_id.contains('/')
                        && (effective_creator.is_none()
                            || effective_creator == Some("google")
                            || lookup
                                .creator_id
                                .as_deref()
                                .is_some_and(|c| c.eq_ignore_ascii_case("models"))
                            || effective_model_id != lookup.model_id)
                    {
                        let models_prefixed = format!("models/{effective_model_id}");
                        if !raw_candidates.contains(&models_prefixed) {
                            raw_candidates.push(models_prefixed);
                        }
                    }
                    let matches_raw = |val: Option<&str>| -> bool {
                        val.is_some_and(|s| raw_candidates.iter().any(|c| c == s))
                    };
                    let mut wire_offering_ids: HashSet<&str> = HashSet::new();
                    for dep in &deployments {
                        if matches_raw(dep.get("wire_model_id").and_then(Value::as_str)) {
                            if let Some(oid) = dep.get("offering_id").and_then(Value::as_str) {
                                wire_offering_ids.insert(oid);
                            }
                        }
                    }
                    for (oid, off) in &offerings {
                        if off.get("identity_state").and_then(Value::as_str)
                            == Some("pending_identity")
                            && matches_raw(off.get("pending_model_id").and_then(Value::as_str))
                        {
                            wire_offering_ids.insert(oid);
                        }
                    }
                    if wire_offering_ids.is_empty() {
                        let display_id = lookup
                            .creator_id
                            .as_deref()
                            .map(|p| format!("{p}/{}", lookup.model_id))
                            .unwrap_or_else(|| lookup.model_id.clone());
                        return Err(RouteResolveError::new(
                            RouteResolveErrorKind::ModelNotFound,
                            format!("model {:?} is not registered in owner routing", display_id),
                        ));
                    }
                    let matching_offerings: Vec<&Map<String, Value>> = wire_offering_ids
                        .into_iter()
                        .filter_map(|oid| offerings.get(oid).copied())
                        .collect();
                    let model_ref = matching_offerings.first().and_then(|off| {
                        let m = off.get("model")?.as_object()?;
                        Some((
                            m.get("creator_id")?.as_str()?.to_owned(),
                            m.get("model_id")?.as_str()?.to_owned(),
                        ))
                    });
                    (model_ref, matching_offerings)
                }
            };

        // 2. Enumerate & score authorized candidates (matching candidate_compiler).
        struct Candidate<'a> {
            rank: (u8, u64, u8, u64, u64, String, String, String),
            provider_id: String,
            offering: &'a Map<String, Value>,
            deployment: &'a Map<String, Value>,
            connection: &'a Map<String, Value>,
            credential: &'a Map<String, Value>,
            dialect: ProviderDialect,
            creator_id: String,
            logical_model_id: String,
            wire_model_id: String,
            account_grant_scope: AccountGrantScope,
        }

        let mut candidates: Vec<Candidate<'_>> = Vec::new();
        let mut saw_revoked = false;
        let mut saw_unsupported_protocol = false;
        let mut saw_local_cli_protocol = false;
        let mut saw_unsupported_credential_kind = false;

        for offering in target_offerings {
            if !offering
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            if offering
                .get("stale")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let Some(access_id) = offering.get("provider_access_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(access) = accesses.get(access_id).copied() else {
                continue;
            };
            if !access
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let Some(provider_id) = access.get("provider_id").and_then(Value::as_str) else {
                continue;
            };
            if !providers.contains_key(provider_id) {
                continue;
            }
            let Some(offering_id) = offering.get("offering_id").and_then(Value::as_str) else {
                continue;
            };
            let is_pending_identity =
                offering.get("identity_state").and_then(Value::as_str) == Some("pending_identity");
            let (creator_id, logical_model_id) = offering
                .get("model")
                .and_then(Value::as_object)
                .and_then(|m| {
                    Some((
                        m.get("creator_id")?.as_str()?.to_owned(),
                        m.get("model_id")?.as_str()?.to_owned(),
                    ))
                })
                .or_else(|| target_model_ref.clone())
                .unwrap_or_else(|| {
                    (
                        provider_id.to_owned(),
                        offering
                            .get("pending_model_id")
                            .and_then(Value::as_str)
                            .unwrap_or(&lookup.model_id)
                            .to_owned(),
                    )
                });
            // Skip explicitly disabled models while keeping pending_metadata /
            // pending_validation drafts callable.
            if !is_pending_identity {
                if let Some(model_obj) =
                    models_by_ref.get(&(creator_id.as_str(), logical_model_id.as_str()))
                {
                    if model_obj.get("registration_state").and_then(Value::as_str)
                        == Some("disabled")
                    {
                        continue;
                    }
                }
            }
            // Capability boundary: the Codex ChatGPT-account endpoint rejects
            // models outside its accessible catalog with 400 model_not_found.
            // Never route those to `oauth_codex` (API-key `openai` /
            // `sub_credit_codex` offerings of the same model remain eligible).
            if tofu_model_routing::provider_capabilities::is_codex_chatgpt_account_provider(
                provider_id,
            ) && !tofu_model_routing::provider_capabilities::codex_chatgpt_account_supports_model(
                &logical_model_id,
            ) {
                continue;
            }

            let offering_deployments: Vec<&Map<String, Value>> = deployments
                .iter()
                .copied()
                .filter(|d| {
                    d.get("offering_id").and_then(Value::as_str) == Some(offering_id)
                        && lookup.deployment_id.as_deref().is_none_or(|want| {
                            d.get("deployment_id").and_then(Value::as_str) == Some(want)
                        })
                })
                .collect();

            for deployment in offering_deployments {
                let Some(connection_id) = deployment.get("connection_id").and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(connection) = connections.get(connection_id).copied() else {
                    continue;
                };
                if !connection
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    continue;
                }
                let raw_protocol = connection
                    .get("protocol")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(dialect) = ProviderDialect::parse(raw_protocol) else {
                    if raw_protocol.trim().eq_ignore_ascii_case("local_cli") {
                        saw_local_cli_protocol = true;
                    } else {
                        saw_unsupported_protocol = true;
                    }
                    continue;
                };
                let Some(wire_model_id) = deployment.get("wire_model_id").and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(deployment_id) = deployment.get("deployment_id").and_then(Value::as_str)
                else {
                    continue;
                };

                for credential in &credentials {
                    if credential.get("provider_access_id").and_then(Value::as_str)
                        != Some(access_id)
                    {
                        continue;
                    }
                    if !credential
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        saw_revoked = true;
                        continue;
                    }
                    let kind = credential.get("kind").and_then(Value::as_str).unwrap_or("");
                    let kind_allowed = matches!(kind, "api_key" | "local_identity")
                        || (kind == "oauth" && self.oauth_manager.is_some());
                    if !kind_allowed {
                        saw_unsupported_credential_kind = true;
                        continue;
                    }
                    let Some(credential_id) =
                        credential.get("credential_id").and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let account_grant_scope = match check_credential_authorization_with_accounts(
                        credential,
                        connection_id,
                        &creator_id,
                        &logical_model_id,
                        offering_id,
                        is_pending_identity,
                        wire_model_id,
                        &revocations,
                    ) {
                        (AuthCheck::Allowed, scope) => scope,
                        (AuthCheck::Revoked, _) => {
                            saw_revoked = true;
                            continue;
                        }
                        (AuthCheck::Denied, _) => continue,
                    };
                    let preferred_rank = lookup
                        .preferred_provider_id
                        .as_deref()
                        .map(|pref| {
                            tofu_model_routing::subscriptions::preferred_provider_rank_for_protocol(
                                provider_id,
                                pref,
                                raw_protocol,
                                &plan_subscription_ids,
                            )
                        })
                        .unwrap_or(1);
                    let channel_tier = tofu_model_routing::subscriptions::channel_tier(
                        provider_id,
                        &plan_subscription_ids,
                    );
                    let rank = (
                        preferred_rank,
                        offering
                            .get("priority")
                            .and_then(Value::as_u64)
                            .unwrap_or(100),
                        channel_tier,
                        connection
                            .get("priority")
                            .and_then(Value::as_u64)
                            .unwrap_or(100),
                        deployment
                            .get("priority")
                            .and_then(Value::as_u64)
                            .unwrap_or(100),
                        provider_id.to_owned(),
                        deployment_id.to_owned(),
                        credential_id.to_owned(),
                    );
                    candidates.push(Candidate {
                        rank,
                        provider_id: provider_id.to_owned(),
                        offering,
                        deployment,
                        connection,
                        credential,
                        dialect,
                        creator_id: creator_id.clone(),
                        logical_model_id: logical_model_id.clone(),
                        wire_model_id: wire_model_id.to_owned(),
                        account_grant_scope,
                    });
                }
            }
        }

        if candidates.is_empty() {
            if saw_revoked {
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::CredentialRevoked,
                    format!(
                        "all matching credentials for {:?} are disabled or revoked",
                        lookup.model_id
                    ),
                ));
            }
            if saw_unsupported_credential_kind {
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::UnsupportedCredentialKind,
                    format!(
                        "no api_key/local_identity credential authorized for {:?}",
                        lookup.model_id
                    ),
                ));
            }
            if saw_local_cli_protocol && !saw_unsupported_protocol {
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::UnsupportedProtocol,
                    format!(
                        "model {:?} is only configured for a local_cli runtime (no native Chat/Responses/Anthropic/Gemini wire protocol); submit through the local CLI turn path or configure a native API route",
                        lookup.model_id
                    ),
                ));
            }
            if saw_unsupported_protocol || saw_local_cli_protocol {
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::UnsupportedProtocol,
                    format!(
                        "no supported wire protocol (Chat/Responses/Anthropic/Gemini) for {:?}",
                        lookup.model_id
                    ),
                ));
            }
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::NoAuthorizedRoute,
                format!(
                    "no authorized enabled deployment satisfies model {:?}",
                    lookup.model_id
                ),
            ));
        }

        candidates.sort_by(|a, b| a.rank.cmp(&b.rank));

        // 3. Materialize runnable candidates in rank order; fail closed if
        //    no candidate has a valid endpoint and decryptable credential secret.
        let mut first_error: Option<RouteResolveError> = None;
        let mut cached_key: Option<Vec<u8>> = None;
        let mut resolved: Vec<ResolvedProviderRoute> = Vec::new();

        for candidate in candidates {
            let raw_base_url = candidate
                .connection
                .get("base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .trim_end_matches('/');
            let vendor = ProviderVendor::detect(
                &candidate.provider_id,
                raw_base_url,
                &candidate.wire_model_id,
            );
            let base_url = vendor.normalize_base_url(raw_base_url);
            if ParsedHttpUrl::parse(&base_url).is_err() {
                first_error.get_or_insert_with(|| {
                    RouteResolveError::new(
                        RouteResolveErrorKind::InvalidEndpoint,
                        format!("invalid connection base_url {base_url:?}"),
                    )
                });
                continue;
            }

            let kind = candidate
                .credential
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("");
            let secret_reference = candidate
                .credential
                .get("secret_reference")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            struct MaterializedAuth {
                oauth_bearer: bool,
                api_key: String,
                secret_headers: Vec<(String, String)>,
                subscription_provider: String,
                account_id: String,
                account_label: String,
                oauth_context: Option<OAuthRouteContext>,
            }

            let keyless_local = kind == "local_identity" && secret_reference.is_empty();
            let mut materialized: Vec<MaterializedAuth> = Vec::new();
            if keyless_local {
                materialized.push(MaterializedAuth {
                    oauth_bearer: false,
                    api_key: String::new(),
                    secret_headers: Vec::new(),
                    subscription_provider: String::new(),
                    account_id: String::new(),
                    account_label: String::new(),
                    oauth_context: None,
                });
            } else {
                if secret_reference.is_empty() {
                    first_error.get_or_insert_with(|| {
                        RouteResolveError::new(
                            RouteResolveErrorKind::CredentialSecretMissing,
                            "credential requires non-empty secret_reference",
                        )
                    });
                    continue;
                }
                let ciphertext = match self.store.get_secret(
                    lookup.owner_user_id,
                    &lookup.tenant_id,
                    secret_reference,
                )? {
                    Some(ct) => ct,
                    None => {
                        first_error.get_or_insert_with(|| {
                            RouteResolveError::new(
                                RouteResolveErrorKind::CredentialSecretMissing,
                                format!("secret {secret_reference:?} is missing or deleted"),
                            )
                        });
                        continue;
                    }
                };
                if cached_key.is_none() {
                    cached_key = Some(self.key_source.resolve_key()?);
                }
                let key_bytes = cached_key.as_deref().expect("resolved above");
                let plaintext = match open_secret(
                    &ciphertext,
                    lookup.owner_user_id,
                    secret_reference,
                    key_bytes,
                ) {
                    Ok(pt) => pt,
                    Err(err) => {
                        first_error.get_or_insert(err);
                        continue;
                    }
                };
                if kind == "oauth"
                    || (self.oauth_manager.is_some() && plaintext_is_oauth_envelope(&plaintext))
                {
                    let Some(ref oauth_mgr) = self.oauth_manager else {
                        first_error.get_or_insert_with(|| {
                            RouteResolveError::new(
                                RouteResolveErrorKind::UnsupportedCredentialKind,
                                "OAuth credential requires OAuthTokenManager",
                            )
                        });
                        continue;
                    };
                    let fallback_provider = OAuthProviderKind::parse(
                        candidate
                            .provider_id
                            .strip_prefix("oauth_")
                            .unwrap_or(&candidate.provider_id),
                    )
                    .or(match candidate.dialect {
                        ProviderDialect::Anthropic => Some(OAuthProviderKind::Claude),
                        ProviderDialect::Gemini => Some(OAuthProviderKind::Gemini),
                        ProviderDialect::Responses => Some(OAuthProviderKind::Codex),
                        ProviderDialect::Chat => Some(OAuthProviderKind::Kimi),
                    })
                    .unwrap_or(OAuthProviderKind::Codex);

                    // Expand all linked `subscription_accounts[]` for this OAuth provider
                    // (default account ranked first, healthy sibling accounts preserved for
                    // zero-downtime exact-reset failover). When `codex_account_grants`
                    // scopes this model to specific accounts, strictly filter out
                    // unauthorized sibling accounts.
                    let all_provider_accounts: Vec<&Map<String, Value>> = subscription_accounts
                        .iter()
                        .copied()
                        .filter(|acct| {
                            acct.get("provider")
                                .and_then(Value::as_str)
                                .is_some_and(|p| p.eq_ignore_ascii_case(fallback_provider.as_str()))
                        })
                        .collect();
                    let provider_has_linked_accounts = !all_provider_accounts.is_empty();
                    let mut linked_accounts: Vec<&Map<String, Value>> = match &candidate
                        .account_grant_scope
                    {
                        AccountGrantScope::AllAccounts => all_provider_accounts,
                        AccountGrantScope::ScopedAccounts { allowed, .. } => all_provider_accounts
                            .into_iter()
                            .filter(|acct| subscription_account_matches_allowlist(acct, allowed))
                            .collect(),
                    };
                    linked_accounts.sort_by(|a, b| {
                        let a_def = if a.get("is_default").and_then(Value::as_bool) == Some(true) {
                            0u8
                        } else {
                            1u8
                        };
                        let b_def = if b.get("is_default").and_then(Value::as_bool) == Some(true) {
                            0u8
                        } else {
                            1u8
                        };
                        let a_id = a.get("account_id").and_then(Value::as_str).unwrap_or("");
                        let b_id = b.get("account_id").and_then(Value::as_str).unwrap_or("");
                        (a_def, a_id).cmp(&(b_def, b_id))
                    });

                    let mut seen_refs: HashSet<(String, String)> = HashSet::new();
                    for acct in linked_accounts {
                        let acct_id = acct
                            .get("account_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        let acct_alias = acct
                            .get("alias")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        let acct_secret_ref = acct
                            .get("secret_reference")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(secret_reference);
                        let existing_pt = if acct_secret_ref == secret_reference {
                            Some(plaintext.as_str())
                        } else {
                            None
                        };
                        match oauth_mgr.resolve_access_token(
                            lookup.owner_user_id,
                            &lookup.tenant_id,
                            acct_secret_ref,
                            fallback_provider,
                            existing_pt,
                        ) {
                            Ok(tok) => {
                                let resolved_acct_id = if !acct_id.is_empty() {
                                    acct_id
                                } else {
                                    tok.account_id.clone()
                                };
                                let resolved_label = if !acct_alias.is_empty() {
                                    acct_alias
                                } else {
                                    resolved_acct_id.clone()
                                };
                                let dedup_key =
                                    (acct_secret_ref.to_owned(), resolved_acct_id.clone());
                                if !seen_refs.insert(dedup_key) {
                                    continue;
                                }
                                let headers = tok.model_headers();
                                let provider_kind = tok.provider;
                                materialized.push(MaterializedAuth {
                                    oauth_bearer: true,
                                    api_key: tok.access_token,
                                    secret_headers: headers,
                                    subscription_provider: provider_kind.as_str().to_owned(),
                                    account_id: resolved_acct_id,
                                    account_label: resolved_label,
                                    oauth_context: Some(OAuthRouteContext {
                                        owner_user_id: lookup.owner_user_id,
                                        tenant_id: lookup.tenant_id.clone(),
                                        secret_reference: acct_secret_ref.to_owned(),
                                        provider_kind,
                                    }),
                                });
                            }
                            Err(err) => {
                                first_error.get_or_insert(err);
                            }
                        }
                    }

                    // Fallback to the primary credential secret when no `subscription_accounts`
                    // rows exist or none could be materialized — enforcing `codex_account_grants`
                    // so an unauthorized primary account never bypasses the allowlist.
                    if materialized.is_empty() {
                        match oauth_mgr.resolve_access_token(
                            lookup.owner_user_id,
                            &lookup.tenant_id,
                            secret_reference,
                            fallback_provider,
                            Some(&plaintext),
                        ) {
                            Ok(tok) => {
                                let headers = tok.model_headers();
                                let provider_kind = tok.provider;
                                let resolved_acct_id = if !tok.account_id.trim().is_empty() {
                                    tok.account_id.trim().to_owned()
                                } else if provider_kind == OAuthProviderKind::Codex {
                                    tofu_oauth::jwt::codex_access_token_account_id(
                                        &tok.access_token,
                                    )
                                } else {
                                    String::new()
                                };
                                let primary_allowed = match &candidate.account_grant_scope {
                                    AccountGrantScope::AllAccounts => true,
                                    AccountGrantScope::ScopedAccounts {
                                        allowed,
                                        flat_model_allowed,
                                    } => {
                                        resolved_account_matches_allowlist(
                                            &resolved_acct_id,
                                            allowed,
                                        ) || (!provider_has_linked_accounts && *flat_model_allowed)
                                    }
                                };
                                if !primary_allowed {
                                    continue;
                                }
                                materialized.push(MaterializedAuth {
                                    oauth_bearer: true,
                                    api_key: tok.access_token,
                                    secret_headers: headers,
                                    subscription_provider: provider_kind.as_str().to_owned(),
                                    account_id: resolved_acct_id.clone(),
                                    account_label: resolved_acct_id,
                                    oauth_context: Some(OAuthRouteContext {
                                        owner_user_id: lookup.owner_user_id,
                                        tenant_id: lookup.tenant_id.clone(),
                                        secret_reference: secret_reference.to_owned(),
                                        provider_kind,
                                    }),
                                });
                            }
                            Err(err) => {
                                first_error.get_or_insert(err);
                                continue;
                            }
                        }
                    }
                } else {
                    match decode_credential_secret(&plaintext, kind) {
                        Ok((key, headers)) => {
                            let (role, sub_id) =
                                tofu_model_routing::subscriptions::classify_provider(
                                    &candidate.provider_id,
                                    &plan_subscription_ids,
                                );
                            let subscription_provider = if matches!(
                                role,
                                tofu_model_routing::subscriptions::ProviderRole::SubscriptionPrimary
                            ) {
                                sub_id.unwrap_or_default()
                            } else {
                                String::new()
                            };
                            let account_id = if !subscription_provider.is_empty() {
                                let cred_id = candidate
                                    .credential
                                    .get("credential_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if cred_id.is_empty() {
                                    String::new()
                                } else {
                                    tofu_oauth::accounts::account_id_for_credential(
                                        &subscription_provider,
                                        cred_id,
                                    )
                                }
                            } else {
                                String::new()
                            };
                            materialized.push(MaterializedAuth {
                                oauth_bearer: false,
                                api_key: key,
                                secret_headers: headers,
                                subscription_provider,
                                account_id,
                                account_label: String::new(),
                                oauth_context: None,
                            });
                        }
                        Err(err) => {
                            first_error.get_or_insert(err);
                            continue;
                        }
                    }
                }
            }

            let model_obj = models_by_ref
                .get(&(
                    candidate.creator_id.as_str(),
                    candidate.logical_model_id.as_str(),
                ))
                .copied();
            let inference_profile = resolve_candidate_inference_profile(
                model_obj,
                candidate.offering,
                candidate.connection,
                candidate.deployment,
            );
            let max_output_tokens = candidate
                .deployment
                .get("max_output_tokens")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0);
            let context_window = candidate
                .offering
                .get("context_window")
                .and_then(Value::as_u64)
                .filter(|&window| window > 0);
            let explicit_zero_price = candidate
                .offering
                .get("actual_pricing")
                .and_then(tofu_contracts::direct_model_pricing::usd_rates)
                == Some([0.0; 4]);
            let offering_id = candidate
                .offering
                .get("offering_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let deployment_id = candidate
                .deployment
                .get("deployment_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let connection_id = candidate
                .connection
                .get("connection_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let credential_id = candidate
                .credential
                .get("credential_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            for auth in materialized {
                // Require either non-empty API key or explicit credential headers
                // for `api_key` credentials so an empty/cleared secret fails closed.
                if kind == "api_key" && auth.api_key.is_empty() && auth.secret_headers.is_empty() {
                    first_error.get_or_insert_with(|| {
                        RouteResolveError::new(
                            RouteResolveErrorKind::CredentialSecretInvalid,
                            "api_key credential secret contains neither api_key nor extra_headers",
                        )
                    });
                    continue;
                }

                let extra_headers = match merge_route_headers(
                    candidate.connection.get("extra_headers"),
                    candidate.deployment.get("extra_headers"),
                    &auth.secret_headers,
                ) {
                    Ok(h) => h,
                    Err(err) => {
                        first_error.get_or_insert(err);
                        continue;
                    }
                };

                resolved.push(ResolvedProviderRoute {
                    provider_id: candidate.provider_id.clone(),
                    offering_id: offering_id.clone(),
                    deployment_id: deployment_id.clone(),
                    connection_id: connection_id.clone(),
                    credential_id: credential_id.clone(),
                    creator_id: candidate.creator_id.clone(),
                    logical_model_id: candidate.logical_model_id.clone(),
                    wire_model_id: candidate.wire_model_id.clone(),
                    base_url: base_url.clone(),
                    dialect: candidate.dialect,
                    vendor,
                    keyless_local,
                    oauth_bearer: auth.oauth_bearer,
                    api_key: auth.api_key,
                    extra_headers,
                    inference_profile: inference_profile.clone(),
                    max_output_tokens,
                    context_window,
                    explicit_zero_price,
                    revision: row_rev,
                    subscription_provider: auth.subscription_provider,
                    account_id: auth.account_id,
                    account_label: auth.account_label,
                    oauth_context: auth.oauth_context,
                });
            }
        }

        if !resolved.is_empty() {
            return Ok(resolved);
        }

        Err(first_error.unwrap_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::NoAuthorizedRoute,
                "no candidate could be materialized",
            )
        }))
    }
}

enum AuthCheck {
    Allowed,
    Revoked,
    Denied,
}

enum AccountGrantScope {
    AllAccounts,
    ScopedAccounts {
        allowed: HashSet<String>,
        flat_model_allowed: bool,
    },
}

fn subscription_account_matches_allowlist(
    acct: &Map<String, Value>,
    allowed: &HashSet<String>,
) -> bool {
    for field in ["subject_fingerprint", "account_fingerprint", "account_id"] {
        if let Some(val) = acct.get(field).and_then(Value::as_str).map(str::trim) {
            if !val.is_empty() && allowed.contains(val) {
                return true;
            }
        }
    }
    if let Some(acct_id) = acct
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        if !acct_id.is_empty() {
            let fp = tofu_oauth::jwt::account_fingerprint(acct_id);
            if !fp.is_empty() && allowed.contains(&fp) {
                return true;
            }
        }
    }
    false
}

fn resolved_account_matches_allowlist(account_id: &str, allowed: &HashSet<String>) -> bool {
    let trimmed = account_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    if allowed.contains(trimmed) {
        return true;
    }
    let fp = tofu_oauth::jwt::account_fingerprint(trimmed);
    !fp.is_empty() && allowed.contains(&fp)
}

struct RevocationEntry {
    model_revoked: bool,
    excluded_wire_model_ids: HashSet<String>,
}

fn index_revocations(value: Option<&Value>) -> HashMap<(String, String, String), RevocationEntry> {
    let mut map = HashMap::new();
    for row in collect_objects(value) {
        let (Some(cred), Some(creator), Some(model)) = (
            row.get("credential_id").and_then(Value::as_str),
            row.get("creator_id").and_then(Value::as_str),
            row.get("model_id").and_then(Value::as_str),
        ) else {
            continue;
        };
        let model_revoked = row
            .get("model_revoked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let excluded: HashSet<String> = row
            .get("excluded_wire_model_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        map.insert(
            (cred.to_owned(), creator.to_owned(), model.to_owned()),
            RevocationEntry {
                model_revoked,
                excluded_wire_model_ids: excluded,
            },
        );
    }
    map
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn check_credential_authorization(
    credential: &Map<String, Value>,
    connection_id: &str,
    creator_id: &str,
    model_id: &str,
    offering_id: &str,
    is_pending_identity: bool,
    wire_model_id: &str,
    revocations: &HashMap<(String, String, String), RevocationEntry>,
) -> AuthCheck {
    check_credential_authorization_with_accounts(
        credential,
        connection_id,
        creator_id,
        model_id,
        offering_id,
        is_pending_identity,
        wire_model_id,
        revocations,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn check_credential_authorization_with_accounts(
    credential: &Map<String, Value>,
    connection_id: &str,
    creator_id: &str,
    model_id: &str,
    offering_id: &str,
    is_pending_identity: bool,
    wire_model_id: &str,
    revocations: &HashMap<(String, String, String), RevocationEntry>,
) -> (AuthCheck, AccountGrantScope) {
    let Some(auth) = credential.get("authorization").and_then(Value::as_object) else {
        return (AuthCheck::Denied, AccountGrantScope::AllAccounts);
    };
    let conn_ok = auth
        .get("connection_ids")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(connection_id)));
    if !conn_ok {
        return (AuthCheck::Denied, AccountGrantScope::AllAccounts);
    }

    if is_pending_identity {
        if auth
            .get("codex_account_grants")
            .is_some_and(|v| v.as_object().is_some_and(|m| !m.is_empty()))
        {
            return (AuthCheck::Denied, AccountGrantScope::AllAccounts);
        }
        if let Some(offering_ids) = auth.get("offering_ids").and_then(Value::as_array) {
            let allowed = offering_ids
                .iter()
                .any(|id| id.as_str() == Some(offering_id));
            return (
                if allowed {
                    AuthCheck::Allowed
                } else {
                    AuthCheck::Denied
                },
                AccountGrantScope::AllAccounts,
            );
        }
        return (AuthCheck::Allowed, AccountGrantScope::AllAccounts);
    }

    if let Some(cred_id) = credential.get("credential_id").and_then(Value::as_str) {
        if let Some(rev) = revocations.get(&(
            cred_id.to_owned(),
            creator_id.to_owned(),
            model_id.to_owned(),
        )) {
            if rev.model_revoked || rev.excluded_wire_model_ids.contains(wire_model_id) {
                return (AuthCheck::Revoked, AccountGrantScope::AllAccounts);
            }
        }
    }

    let account_grants_obj = auth
        .get("codex_account_grants")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty());
    let flat_excluded = auth
        .get("models")
        .and_then(Value::as_array)
        .is_some_and(|grants| {
            grants.iter().filter_map(Value::as_object).any(|grant| {
                grant.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                    && grant.get("model_id").and_then(Value::as_str) == Some(model_id)
                    && grant
                        .get("excluded_wire_model_ids")
                        .and_then(Value::as_array)
                        .is_some_and(|ids| ids.iter().any(|w| w.as_str() == Some(wire_model_id)))
            })
        });
    if flat_excluded {
        return (AuthCheck::Revoked, AccountGrantScope::AllAccounts);
    }
    let Some(grants) = auth.get("models").and_then(Value::as_array) else {
        return (AuthCheck::Denied, AccountGrantScope::AllAccounts);
    };
    let flat_allowed = grants.iter().filter_map(Value::as_object).any(|grant| {
        grant.get("creator_id").and_then(Value::as_str) == Some(creator_id)
            && grant.get("model_id").and_then(Value::as_str) == Some(model_id)
    });
    if let Some(acct_map) = account_grants_obj {
        let mut allowed_accounts: HashSet<String> = HashSet::new();
        for (acct_key, rows) in acct_map {
            let matched = rows.as_array().is_some_and(|arr| {
                arr.iter().filter_map(Value::as_object).any(|g| {
                    g.get("creator_id").and_then(Value::as_str) == Some(creator_id)
                        && g.get("model_id").and_then(Value::as_str) == Some(model_id)
                        && g.get("wire_model_id").and_then(Value::as_str) == Some(wire_model_id)
                })
            });
            if matched {
                allowed_accounts.insert(acct_key.clone());
            }
        }
        if !allowed_accounts.is_empty() {
            return (
                AuthCheck::Allowed,
                AccountGrantScope::ScopedAccounts {
                    allowed: allowed_accounts,
                    flat_model_allowed: flat_allowed,
                },
            );
        }
    }
    if flat_allowed {
        return (AuthCheck::Allowed, AccountGrantScope::AllAccounts);
    }
    (AuthCheck::Denied, AccountGrantScope::AllAccounts)
}

fn collect_objects(value: Option<&Value>) -> Vec<&Map<String, Value>> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    }
}

fn index_by_id<'a>(
    value: Option<&'a Value>,
    id_field: &str,
) -> HashMap<&'a str, &'a Map<String, Value>> {
    let mut map = HashMap::new();
    for obj in collect_objects(value) {
        if let Some(id) = obj.get(id_field).and_then(Value::as_str) {
            if !id.is_empty() {
                map.insert(id, obj);
            }
        }
    }
    map
}

fn parse_u64_field(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn validate_header_pair(name: &str, value: &str) -> Result<(String, String), RouteResolveError> {
    let name = name.trim();
    if name.is_empty()
        || name
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b':' || b == b'\r' || b == b'\n')
    {
        return Err(RouteResolveError::new(
            RouteResolveErrorKind::InvalidHeaders,
            format!("invalid HTTP header name {name:?}"),
        ));
    }
    if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(RouteResolveError::new(
            RouteResolveErrorKind::InvalidHeaders,
            format!("control character in HTTP header {name:?}"),
        ));
    }
    Ok((name.to_owned(), value.to_owned()))
}

fn parse_header_map(value: Option<&Value>) -> Result<Vec<(String, String)>, RouteResolveError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let obj = value.as_object().ok_or_else(|| {
        RouteResolveError::new(
            RouteResolveErrorKind::InvalidHeaders,
            "extra_headers must be a JSON object",
        )
    })?;
    let mut out = Vec::with_capacity(obj.len());
    for (k, v) in obj {
        let Some(vs) = v.as_str() else {
            return Err(RouteResolveError::new(
                RouteResolveErrorKind::InvalidHeaders,
                format!("extra_headers[{k:?}] must be a string"),
            ));
        };
        out.push(validate_header_pair(k, vs)?);
    }
    Ok(out)
}

fn merge_route_headers(
    connection_headers: Option<&Value>,
    deployment_headers: Option<&Value>,
    secret_headers: &[(String, String)],
) -> Result<Vec<(String, String)>, RouteResolveError> {
    let mut merged: Vec<(String, String)> = Vec::new();
    let mut apply = |pairs: Vec<(String, String)>| {
        for (name, value) in pairs {
            if let Some(slot) = merged
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(&name))
            {
                slot.1 = value;
            } else {
                merged.push((name, value));
            }
        }
    };
    apply(parse_header_map(connection_headers)?);
    apply(parse_header_map(deployment_headers)?);
    apply(secret_headers.to_vec());
    Ok(merged)
}

/// Merge `model -> offering -> connection -> deployment` inference profiles via
/// the canonical `tofu_model_routing::inference::resolve_inference_profile`
/// authority so offering-level `reasoning` and connection-level `features`
/// compose instead of shadowing each other, and offerings with an empty `{}`
/// profile properly inherit their model's declared profile.
fn resolve_candidate_inference_profile(
    model: Option<&Map<String, Value>>,
    offering: &Map<String, Value>,
    connection: &Map<String, Value>,
    deployment: &Map<String, Value>,
) -> Option<Value> {
    let model_val = model.map(|m| Value::Object(m.clone()));
    let offering_val = Value::Object(offering.clone());
    let connection_val = Value::Object(connection.clone());
    let deployment_val = Value::Object(deployment.clone());
    match tofu_model_routing::inference::resolve_inference_profile(
        model_val.as_ref(),
        Some(&offering_val),
        Some(&connection_val),
        Some(&deployment_val),
    ) {
        Ok(merged) if !merged.is_empty() => Some(Value::Object(merged)),
        Ok(_) => None,
        Err(_) => {
            let mut merged = Map::new();
            for entity in [model, Some(offering), Some(connection), Some(deployment)]
                .into_iter()
                .flatten()
            {
                let Some(Value::Object(profile)) = entity.get("inference_profile") else {
                    continue;
                };
                for (section, value) in profile {
                    if matches!(
                        section.as_str(),
                        "reasoning" | "sampling" | "responses" | "features"
                    ) {
                        if let Value::Object(src) = value {
                            let dst = merged
                                .entry(section.clone())
                                .or_insert_with(|| Value::Object(Map::new()));
                            if let Value::Object(dst_map) = dst {
                                for (k, v) in src {
                                    dst_map.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    } else {
                        merged.insert(section.clone(), value.clone());
                    }
                }
            }
            (!merged.is_empty()).then_some(Value::Object(merged))
        }
    }
}

fn plaintext_is_oauth_envelope(plaintext: &str) -> bool {
    if let Ok(Value::Object(envelope)) = serde_json::from_str::<Value>(plaintext) {
        if envelope
            .get("oauth")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
        if envelope
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || envelope
                .get("access_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn decode_credential_secret(
    plaintext: &str,
    kind: &str,
) -> Result<(String, Vec<(String, String)>), RouteResolveError> {
    if let Ok(Value::Object(envelope)) = serde_json::from_str::<Value>(plaintext) {
        if envelope.get("format").and_then(Value::as_str) == Some(CREDENTIAL_ENVELOPE_FORMAT) {
            let oauth = envelope.get("oauth").and_then(Value::as_str).unwrap_or("");
            if !oauth.is_empty() {
                return Err(RouteResolveError::new(
                    RouteResolveErrorKind::UnsupportedCredentialKind,
                    "OAuth credential envelopes are not supported on API-key wire transport",
                ));
            }
            let api_key = envelope
                .get("api_key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let extra_headers = parse_header_map(envelope.get("extra_headers"))?;
            return Ok((api_key, extra_headers));
        }
    }
    if kind == "api_key" {
        Ok((plaintext.to_owned(), Vec::new()))
    } else if kind == "local_identity" {
        Ok((String::new(), Vec::new()))
    } else {
        Err(RouteResolveError::new(
            RouteResolveErrorKind::UnsupportedCredentialKind,
            format!("unsupported credential kind {kind:?}"),
        ))
    }
}

/// Open a `packages/tofu-front-rs/host/src/routes/fernet.rs` Fernet-sealed secret with strict ownership binding.
pub fn open_secret(
    ciphertext: &str,
    owner_user_id: u64,
    record_id: &str,
    key_material: &[u8],
) -> Result<String, RouteResolveError> {
    let record_chars = record_id.chars().count();
    if record_chars == 0 || record_chars > MAX_RECORD_ID_CHARS {
        return Err(RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            "secret record_id must be 1-256 characters",
        ));
    }
    let raw = fernet_decrypt(key_material, ciphertext).ok_or_else(|| {
        RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            "stored secret could not be decrypted",
        )
    })?;
    let envelope: Value = std::str::from_utf8(&raw)
        .ok()
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| {
            RouteResolveError::new(
                RouteResolveErrorKind::CredentialSecretInvalid,
                "stored secret envelope is not valid JSON",
            )
        })?;
    let bound = envelope.as_object().is_some_and(|env| {
        env.get("version").and_then(Value::as_i64) == Some(SECRET_ENVELOPE_VERSION)
            && env.get("purpose").and_then(Value::as_str) == Some(SECRET_PURPOSE)
            && env.get("owner_user_id").and_then(Value::as_u64) == Some(owner_user_id)
            && env.get("record_id").and_then(Value::as_str) == Some(record_id)
    });
    if !bound {
        return Err(RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            "stored secret ownership binding is invalid",
        ));
    }
    match envelope.get("value") {
        Some(Value::String(v)) => Ok(v.clone()),
        _ => Err(RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            "stored secret payload value is invalid",
        )),
    }
}

/// Seal a `packages/tofu-front-rs/host/src/routes/fernet.rs`-compatible Fernet secret (useful for tests
/// and verifying interoperability with `tofu_storage_client::ModelRoutingKnownSecrets`).
pub fn seal_secret(
    plaintext: &str,
    owner_user_id: u64,
    record_id: &str,
    key_material: &[u8],
    iv: [u8; 16],
    timestamp_secs: u64,
) -> Result<String, RouteResolveError> {
    let envelope = json!({
        "version": SECRET_ENVELOPE_VERSION,
        "purpose": SECRET_PURPOSE,
        "owner_user_id": owner_user_id,
        "record_id": record_id,
        "value": plaintext,
    });
    let encoded = serde_json::to_vec(&envelope).map_err(|err| {
        RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            format!("envelope encode failed: {err}"),
        )
    })?;
    fernet_encrypt(key_material, &encoded, iv, timestamp_secs).ok_or_else(|| {
        RouteResolveError::new(
            RouteResolveErrorKind::CredentialSecretInvalid,
            "invalid Fernet key material",
        )
    })
}

// ── Audited Fernet codec (single authority in `tofu_core_utils::fernet`) ─────

/// Fernet (`cryptography.fernet`) verification and decryption (no TTL).
pub fn fernet_decrypt(key_b64: &[u8], token: &str) -> Option<Vec<u8>> {
    tofu_core_utils::fernet::fernet_decrypt(key_b64, token)
}

/// Fernet (`cryptography.fernet`) encryption with explicit IV and timestamp.
pub fn fernet_encrypt(
    key_b64: &[u8],
    plaintext: &[u8],
    iv: [u8; 16],
    timestamp_secs: u64,
) -> Option<String> {
    tofu_core_utils::fernet::fernet_encrypt(key_b64, plaintext, iv, timestamp_secs)
}

#[cfg(test)]
#[path = "provider_routing_capability_tests.rs"]
mod capability_tests;
#[cfg(test)]
#[path = "provider_routing_tests.rs"]
mod tests;
