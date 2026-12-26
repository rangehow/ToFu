//! Retry backoff configuration, WireEndpointTarget, ProviderCircuitBreaker, and header merging.

use super::*;

// ── Bounded transient HTTP 429/5xx retry & multi-endpoint failover ──────────

/// HTTP status codes considered transiently retryable when ZERO output has been
/// emitted to the caller (`408`, `429`, `500`, `502`, `503`, `504`, `529`).
pub fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// Bounded retry and exponential backoff budget for transient upstream errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBackoffConfig {
    /// Additional retry passes after the initial attempt across ranked endpoints.
    pub max_retries_per_endpoint: u32,
    /// Hard ceiling across all endpoints and retries for a single provider request.
    pub max_total_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryBackoffConfig {
    fn default() -> Self {
        Self {
            max_retries_per_endpoint: 2,
            max_total_attempts: 6,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(8),
        }
    }
}

impl RetryBackoffConfig {
    pub fn backoff_for_retry(&self, retry_index: u32, retry_after_secs: Option<u64>) -> Duration {
        let shift = retry_index.min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let exp = self
            .initial_backoff
            .saturating_mul(factor)
            .min(self.max_backoff);
        match retry_after_secs {
            Some(secs) => exp.max(Duration::from_secs(secs)).min(self.max_backoff),
            None => exp,
        }
    }
}

/// One resolved, authorized upstream provider endpoint for a logical model.
#[derive(Clone)]
pub struct WireEndpointTarget {
    pub wire_model_id: String,
    pub base_url: String,
    pub api_key: String,
    pub protocol: Protocol,
    pub extra_headers: Vec<(String, String)>,
    pub inference_profile: Option<Value>,
    pub max_tokens: u64,
    pub provider_id: String,
    pub credential_id: String,
    pub key_tail: String,
    /// Canonical subscription pool identifier (`"codex"`, `"claude"`, `"kimi"`, `"gemini"`,
    /// `"opencode_go"`, etc.) when billed against a subscription instead of pay-per-token API.
    pub subscription_provider: String,
    /// Stable linked subscription/OAuth account identifier (isolated in circuit/quota pool).
    pub account_id: String,
    /// Safe human-readable account label/alias (never tokens/secrets).
    pub account_label: String,
    /// Present for OAuth routes so HTTP 401 triggers singleflight forced refresh + 1x retry.
    pub oauth_context: Option<OAuthRouteContext>,
}

impl Default for WireEndpointTarget {
    fn default() -> Self {
        Self {
            wire_model_id: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            protocol: Protocol::OpenAi,
            extra_headers: Vec::new(),
            inference_profile: None,
            max_tokens: 4096,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            subscription_provider: String::new(),
            account_id: String::new(),
            account_label: String::new(),
            oauth_context: None,
        }
    }
}

impl std::fmt::Debug for WireEndpointTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireEndpointTarget")
            .field("wire_model_id", &self.wire_model_id)
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .field("protocol", &self.protocol)
            .field("max_tokens", &self.max_tokens)
            .field("provider_id", &self.provider_id)
            .field("credential_id", &self.credential_id)
            .field("key_tail", &self.key_tail)
            .field("subscription_provider", &self.subscription_provider)
            .field("account_id", &self.account_id)
            .finish()
    }
}

pub(in crate::engine) fn safe_key_tail(raw_key: &str, oauth_bearer: bool) -> String {
    if oauth_bearer {
        return String::new();
    }
    let trimmed = raw_key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 8 {
        return String::new();
    }
    chars[chars.len() - 4..].iter().collect()
}

impl WireEndpointTarget {
    /// Convert a storage-resolved route into a wire endpoint target, preserving
    /// vendor defaults, OAuth bearer authentication, and keyless local-serve semantics.
    pub fn from_resolved(resolved: ResolvedProviderRoute, default_max_tokens: u64) -> Self {
        let mut extra_headers = resolved.extra_headers;
        for &(name, value) in resolved.vendor.default_headers() {
            if !extra_headers
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                extra_headers.push((name.to_owned(), value.to_owned()));
            }
        }
        let key_tail = safe_key_tail(&resolved.api_key, resolved.oauth_bearer);
        let api_key = if resolved.oauth_bearer {
            // Send OAuth token strictly as `Authorization: Bearer <token>` and
            // omit API-key-only headers (`x-api-key`, `x-goog-api-key`).
            let bearer = format!("Bearer {}", resolved.api_key);
            if let Some(slot) = extra_headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            {
                slot.1 = bearer;
            } else {
                extra_headers.push(("Authorization".to_owned(), bearer));
            }
            String::new()
        } else {
            resolved.api_key
        };
        Self {
            wire_model_id: resolved.wire_model_id,
            base_url: resolved.base_url,
            api_key,
            protocol: resolved.dialect.to_protocol(),
            extra_headers,
            inference_profile: resolved.inference_profile,
            max_tokens: resolved.max_output_tokens.unwrap_or(default_max_tokens),
            provider_id: resolved.provider_id,
            credential_id: resolved.credential_id,
            key_tail,
            subscription_provider: resolved.subscription_provider,
            account_id: resolved.account_id,
            account_label: resolved.account_label,
            oauth_context: resolved.oauth_context,
        }
    }

    /// Convert a storage-resolved route into a compaction wire target with an
    /// explicit output-token cap (`compaction_target_max_tokens`).
    ///
    /// Unlike [`Self::from_resolved`], this enforces `compaction_max_tokens`
    /// even when the resolved route declares a larger `max_output_tokens`, so
    /// non-reasoning and thinking-disableable endpoints honor the compact
    /// 2,048-token JSON seal bound while always-on reasoning endpoints preserve
    /// their declared output headroom.
    pub fn from_resolved_for_compaction(
        resolved: ResolvedProviderRoute,
        compaction_max_tokens: u64,
    ) -> Self {
        let mut target = Self::from_resolved(resolved, compaction_max_tokens);
        target.max_tokens = compaction_max_tokens;
        target
    }

    /// Account-isolated endpoint identity so a 429/401 on Account A never poisons Account B.
    pub fn endpoint_key(&self) -> String {
        let base = format!(
            "{}|{}|{}",
            self.protocol.name(),
            self.base_url.trim_end_matches('/'),
            self.wire_model_id
        );
        if self.credential_id.is_empty() && self.account_id.is_empty() {
            base
        } else {
            format!("{base}|{}|{}", self.credential_id, self.account_id)
        }
    }

    /// Credential/account-scoped circuit key shared across every model served by
    /// the same upstream credential/account (e.g. a Bailian Token Plan key whose
    /// monthly quota applies across all models on that credential). Matches
    /// `tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id`.
    pub fn credential_scope_key(&self) -> String {
        if self.credential_id.is_empty() && self.account_id.is_empty() {
            String::new()
        } else {
            tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                &self.provider_id,
                &self.credential_id,
                &self.account_id,
            )
        }
    }

    /// Build the canonical [`tofu_model_routing::resilience::RouteIdentity`]
    /// for blast-radius failure classification and [`SupplyHealthAuthority`] evaluation.
    pub fn to_route_identity(
        &self,
        logical_model_id: &str,
        routing_revision: u64,
    ) -> tofu_model_routing::resilience::RouteIdentity {
        let model = if logical_model_id.trim().is_empty() {
            self.wire_model_id.clone()
        } else {
            logical_model_id.trim().to_owned()
        };
        tofu_model_routing::resilience::RouteIdentity {
            provider_id: self.provider_id.clone(),
            connection_id: self.base_url.trim_end_matches('/').to_owned(),
            deployment_id: self.endpoint_key(),
            credential_id: self.credential_id.clone(),
            account_id: self.account_id.clone(),
            logical_model_id: model,
            wire_model_id: self.wire_model_id.clone(),
            routing_revision,
            external_runtime: None,
            is_codex_chatgpt_account: self.is_codex_endpoint(),
        }
    }

    pub(in crate::engine) fn is_codex_endpoint(&self) -> bool {
        self.base_url
            .to_ascii_lowercase()
            .contains("chatgpt.com/backend-api/codex")
            || self.provider_id.eq_ignore_ascii_case("oauth_codex")
            || self.subscription_provider.eq_ignore_ascii_case("codex")
    }

    pub(in crate::engine) fn is_claude_oauth_endpoint(&self) -> bool {
        self.protocol == Protocol::Anthropic
            && (self.provider_id.eq_ignore_ascii_case("oauth_claude")
                || self.subscription_provider.eq_ignore_ascii_case("claude")
                || self
                    .extra_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-claude-code-session-id")))
    }

    pub(in crate::engine) fn responses_account_hint(&self) -> Option<String> {
        if self.protocol != Protocol::Responses {
            return None;
        }
        let scope = if !self.account_id.trim().is_empty() {
            self.account_id.trim()
        } else if !self.credential_id.trim().is_empty() {
            self.credential_id.trim()
        } else {
            return Some("responses".to_owned());
        };
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(scope.as_bytes()));
        Some(format!("responses:{}", &digest[..16]))
    }

    pub(in crate::engine) fn bearer_token(&self) -> String {
        self.extra_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, v)| {
                v.strip_prefix("Bearer ")
                    .or_else(|| v.strip_prefix("bearer "))
                    .map(str::trim)
            })
            .unwrap_or("")
            .to_owned()
    }

    pub(in crate::engine) fn with_refreshed_oauth_token(
        &self,
        token: &crate::engine::oauth::OAuthTokenRecord,
    ) -> Self {
        let mut next = self.clone();
        let identity = token.model_headers();
        next.extra_headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("authorization")
                && !identity
                    .iter()
                    .any(|(field, _)| name.eq_ignore_ascii_case(field))
        });
        next.extra_headers.push((
            "Authorization".to_owned(),
            format!("Bearer {}", token.access_token),
        ));
        next.extra_headers.extend(identity);
        next
    }
}

/// Circuit breaker state for one upstream provider endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone)]
pub(in crate::engine) struct EndpointCircuit {
    pub(in crate::engine) consecutive_failures: u32,
    pub(in crate::engine) opened_at_ms: Option<u64>,
    pub(in crate::engine) last_failure_ms: u64,
    /// Exact protocol rate-limit/quota reset timestamp (unix ms) returned by upstream
    /// (`Retry-After`, `x-codex-*-reset-*`, `anthropic-ratelimit-*`, 429 `resets_at`,
    /// or body reset prose like `"12-24 16:00:00 UTC"`).
    /// Never populated from client-invented magic constants (AGENTS.md Principle 5).
    pub(in crate::engine) exact_reset_until_ms: Option<u64>,
    /// True when upstream explicitly declared quota exhaustion (`402` or
    /// `insufficient_quota`); such circuits are never probed before their reset.
    pub(in crate::engine) quota_exhausted: bool,
    /// Bounded upstream failure detail recorded when quota exhausted.
    pub(in crate::engine) exhausted_detail: Option<String>,
    /// Latest observed upstream quota snapshot for this endpoint/account.
    pub(in crate::engine) quota: Option<UpstreamQuotaSnapshot>,
}

/// Callback invoked whenever a credential/endpoint trips due to upstream quota
/// exhaustion, receiving `(owner_user_id, target, reset_until_ms, detail)` so
/// the host can persist exact `cooled_until_ms` into the owner's durable
/// `SupplyHealthLedger`.
pub type QuotaExhaustedObserver = Arc<dyn Fn(u64, &WireEndpointTarget, u64, &str) + Send + Sync>;

/// Host observer invoked when a previously unhealthy/exhausted target recovers
/// via a real upstream HTTP 200 so durable `SupplyHealthLedger` clears in lockstep.
pub type SupplyRecoveryObserver = Arc<dyn Fn(u64, &WireEndpointTarget) + Send + Sync>;

/// Host observer invoked when a target records a persistent or dead-loopback
/// supply failure (`AuthInvalid`, `PermissionOrRegion`, `ModelUnsupported`, or
/// unreachable loopback `TransportOrUpstream`) so durable `SupplyHealthLedger`
/// immediately reflects it for `plan_supply` and cross-process callers.
pub type SupplyFailureObserver = Arc<
    dyn Fn(u64, &WireEndpointTarget, &tofu_model_routing::resilience::FailureVerdict) + Send + Sync,
>;

/// True when `base_url` points at a local loopback interface (`127.0.0.0/8`,
/// `::1`, `localhost`, or `0.0.0.0`) such as an auto-discovered local vLLM/Ollama
/// server (`auto_vllm_8000`). Uses standard RFC loopback definitions with zero
/// tuning heuristics.
pub fn is_loopback_base_url(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim();
    if authority.is_empty() {
        return false;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.eq_ignore_ascii_case("localhost") || host == "0.0.0.0" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Thread-safe per-endpoint circuit breaker, exact-reset quota pool, and per-lineage
/// sticky affinity coordinator shared across Turns in `tofu-engine serve`.
///
/// Design invariants:
/// - Opens an endpoint after `failure_threshold` consecutive transient 5xx/dropped
///   failures, OR immediately (across both endpoint and credential/account scope)
///   until the upstream's **exact protocol reset timestamp** when a 429/402/403
///   quota exhaustion or 100%-exhausted quota header reports a reset time (zero
///   magic cooldown constants, AGENTS.md Principle 5).
/// - Keeps each conversation (`lineage`) sticky to its healthy account to maximize
///   upstream KV Prompt Cache hit rate, failing over in 0 ms to the next healthy
///   account when the sticky account cools down or returns 429/401/402.
/// - Tracks the latest `x-codex-turn-state` per `(lineage, endpoint_key)`.
pub struct ProviderCircuitBreaker {
    failure_threshold: u32,
    cooldown_ms: u64,
    endpoints: Mutex<HashMap<(u64, String), EndpointCircuit>>,
    lineage_affinity: Mutex<HashMap<(u64, String), String>>,
    codex_turn_states: Mutex<HashMap<(u64, String, String), String>>,
    clock_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    quota_observer: Mutex<Option<QuotaExhaustedObserver>>,
    recovery_observer: Mutex<Option<SupplyRecoveryObserver>>,
    failure_observer: Mutex<Option<SupplyFailureObserver>>,
    authority: Arc<tofu_model_routing::resilience::SupplyHealthAuthority>,
}

impl ProviderCircuitBreaker {
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Arc<Self> {
        Arc::new(Self {
            failure_threshold: failure_threshold.max(1),
            cooldown_ms: cooldown.as_millis() as u64,
            endpoints: Mutex::new(HashMap::new()),
            lineage_affinity: Mutex::new(HashMap::new()),
            codex_turn_states: Mutex::new(HashMap::new()),
            clock_ms: None,
            quota_observer: Mutex::new(None),
            recovery_observer: Mutex::new(None),
            failure_observer: Mutex::new(None),
            authority: Arc::new(tofu_model_routing::resilience::SupplyHealthAuthority::new()),
        })
    }

    pub fn with_clock(
        failure_threshold: u32,
        cooldown: Duration,
        clock_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Arc<Self> {
        let authority = Arc::new(
            tofu_model_routing::resilience::SupplyHealthAuthority::with_clock(Arc::clone(
                &clock_ms,
            )),
        );
        Arc::new(Self {
            failure_threshold: failure_threshold.max(1),
            cooldown_ms: cooldown.as_millis() as u64,
            endpoints: Mutex::new(HashMap::new()),
            lineage_affinity: Mutex::new(HashMap::new()),
            codex_turn_states: Mutex::new(HashMap::new()),
            clock_ms: Some(clock_ms),
            quota_observer: Mutex::new(None),
            recovery_observer: Mutex::new(None),
            failure_observer: Mutex::new(None),
            authority,
        })
    }

    /// Underlying unified [`tofu_model_routing::resilience::SupplyHealthAuthority`]
    /// shared across native HTTP, External CLI, Swarm, Compaction, and control RPCs.
    pub fn authority(&self) -> Arc<tofu_model_routing::resilience::SupplyHealthAuthority> {
        Arc::clone(&self.authority)
    }

    /// Ingest a cross-process or operator [`SupplyObservation`] into both the
    /// unified [`SupplyHealthAuthority`] and this breaker's legacy endpoint map
    /// so UI resets, routing revision changes, and live OAuth plan quotas take
    /// effect immediately with zero split-brain.
    pub fn ingest_observation(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        obs: tofu_model_routing::resilience::SupplyObservation,
    ) -> usize {
        use tofu_model_routing::resilience::SupplyObservation;
        match &obs {
            SupplyObservation::OperatorReset {
                scope,
                legacy_supply_id,
                ..
            } => {
                let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(target_scope) = scope {
                    let canonical = target_scope.canonical_id();
                    let provider = target_scope.provider_id().to_owned();
                    map.retain(|(entry_owner, key), _| {
                        if *entry_owner != owner_user_id {
                            return true;
                        }
                        !(key == &canonical
                            || (!provider.is_empty()
                                && key.starts_with(&format!("cred:{provider}:"))))
                    });
                } else if let Some(legacy) = legacy_supply_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let provider_prefix = legacy
                        .strip_prefix("provider:")
                        .map(|p| format!("cred:{}:", p.trim()));
                    map.retain(|(entry_owner, key), _| {
                        if *entry_owner != owner_user_id {
                            return true;
                        }
                        if key == legacy {
                            return false;
                        }
                        if let Some(ref prefix) = provider_prefix {
                            if key.starts_with(prefix) {
                                return false;
                            }
                        }
                        true
                    });
                } else {
                    map.retain(|(entry_owner, _), _| *entry_owner != owner_user_id);
                }
            }
            SupplyObservation::OAuthPlanQuota {
                provider_id,
                credential_id,
                account_id,
                used_percent,
                resets_at_ms,
                has_credits_override,
                detail,
                observed_at_ms,
            } => {
                let cred_key =
                    tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                        provider_id,
                        credential_id,
                        account_id,
                    );
                if !has_credits_override && *used_percent >= 100.0 {
                    if let Some(reset_ms) = resets_at_ms.filter(|&ms| ms > *observed_at_ms) {
                        self.hydrate_quota_exhausted_for_owner(
                            owner_user_id,
                            &cred_key,
                            reset_ms,
                            detail.as_deref().unwrap_or("OAuth plan quota exhausted"),
                        );
                    }
                } else {
                    let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
                    map.remove(&(owner_user_id, cred_key));
                }
            }
            _ => {}
        }
        self.authority
            .ingest_observation(tenant_id, owner_user_id, obs)
    }

    /// Attach or replace a host observer notified when any target hits upstream
    /// quota exhaustion (used to persist into owner-scoped `SupplyHealthLedger`).
    pub fn set_quota_observer(&self, observer: Option<QuotaExhaustedObserver>) {
        *self
            .quota_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    /// Attach or replace a host observer notified when a previously exhausted
    /// target succeeds with HTTP 200 (used to clear stale durable
    /// `SupplyHealthLedger` rows in lockstep with in-memory recovery).
    pub fn set_recovery_observer(&self, observer: Option<SupplyRecoveryObserver>) {
        *self
            .recovery_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    /// Attach or replace a host observer notified when a target records a
    /// persistent (`AuthInvalid`, `PermissionOrRegion`, `ModelUnsupported`) or
    /// dead-loopback `TransportOrUpstream` failure so durable `SupplyHealthLedger`
    /// stays synchronized with [`SupplyHealthAuthority`].
    pub fn set_failure_observer(&self, observer: Option<SupplyFailureObserver>) {
        *self
            .failure_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    /// Classify and record a non-quota supply failure (`401`/`403`/`404`/`410`,
    /// geo-block, or tripped dead-loopback transport error) into the unified
    /// [`SupplyHealthAuthority`] and notify any attached durable failure observer.
    #[allow(clippy::too_many_arguments)]
    pub fn record_supply_failure_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        logical_model_id: &str,
        http_status: Option<u16>,
        error_code: Option<&str>,
        detail: &str,
        oauth_refresh_exhausted: bool,
    ) -> tofu_model_routing::resilience::FailureVerdict {
        use tofu_model_routing::resilience::{
            classify_supply_signal, FailureClass, ObservationSource, RawFailureSignal,
        };
        let now = self.now_ms();
        let route = target.to_route_identity(logical_model_id, 0);
        let verdict = classify_supply_signal(&RawFailureSignal {
            source: ObservationSource::LiveHttp,
            http_status,
            headers: &[],
            error_code,
            body_or_detail: detail,
            route: &route,
            now_ms: now,
            oauth_refresh_exhausted,
        });
        if verdict.class.marks_supply_unhealthy() {
            self.authority.record_verdict(
                "",
                owner_user_id,
                &verdict,
                ObservationSource::LiveHttp,
                now,
            );
            let should_notify = verdict.persist_durable
                || (verdict.class == FailureClass::TransportOrUpstream
                    && is_loopback_base_url(&target.base_url));
            if should_notify && verdict.class != FailureClass::QuotaExhausted {
                let observer = self
                    .failure_observer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(obs) = observer {
                    obs(owner_user_id, target, &verdict);
                }
            }
        }
        verdict
    }

    /// True when `target` must NOT be force-probed even if every sibling is
    /// unavailable: covers quota exhaustion with future reset, persistent
    /// auth/permission/model-unsupported (`NeedsAttention` / `UntilConfigChange`),
    /// and dead loopback endpoints actively cooling down along the backoff ladder.
    pub fn is_target_hard_blocked_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> bool {
        let now = self.now_ms();
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let cred_key = target.credential_scope_key();
        let legacy_exhausted = [target.endpoint_key(), cred_key].into_iter().any(|k| {
            !k.is_empty()
                && map.get(&(owner_user_id, k)).is_some_and(|e| {
                    e.quota_exhausted && e.exact_reset_until_ms.is_some_and(|reset| reset > now)
                })
        });
        drop(map);
        if legacy_exhausted {
            return true;
        }
        let route = target.to_route_identity("", 0);
        match self
            .authority
            .evaluate_route("", owner_user_id, &route, 0, now)
        {
            tofu_model_routing::resilience::RouteAvailability::Unavailable {
                status,
                failure_class,
                earliest_wake_at_ms,
                ..
            } => {
                use tofu_model_routing::resilience::{FailureClass, ScopeHealthStatus};
                matches!(
                    status,
                    ScopeHealthStatus::Exhausted | ScopeHealthStatus::NeedsAttention
                ) || matches!(
                    failure_class,
                    Some(
                        FailureClass::QuotaExhausted
                            | FailureClass::AuthInvalid
                            | FailureClass::PermissionOrRegion
                            | FailureClass::ModelUnsupported
                    )
                ) || (is_loopback_base_url(&target.base_url)
                    && matches!(failure_class, Some(FailureClass::TransportOrUpstream))
                    && earliest_wake_at_ms.is_some_and(|wake| wake > now))
            }
            _ => false,
        }
    }

    /// True when EVERY target in `targets` is hard-blocked for `owner_user_id`.
    pub fn all_targets_hard_blocked_for_owner(
        &self,
        owner_user_id: u64,
        targets: &[WireEndpointTarget],
    ) -> bool {
        !targets.is_empty()
            && targets
                .iter()
                .all(|t| self.is_target_hard_blocked_for_owner(owner_user_id, t))
    }

    pub fn now_ms(&self) -> u64 {
        match &self.clock_ms {
            Some(f) => f(),
            None => current_unix_ms(),
        }
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    /// Prefer [`Self::state_for_owner`] so distinct owners stay isolated.
    pub fn state(&self, endpoint_key: &str) -> CircuitState {
        self.state_for_owner(0, endpoint_key)
    }

    pub fn state_for_owner(&self, owner_user_id: u64, endpoint_key: &str) -> CircuitState {
        let now = self.now_ms();
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(&(owner_user_id, endpoint_key.to_owned())) else {
            return CircuitState::Closed;
        };
        if let Some(reset_until) = entry.exact_reset_until_ms {
            return if now < reset_until {
                CircuitState::Open
            } else {
                CircuitState::HalfOpen
            };
        }
        let Some(opened_at) = entry.opened_at_ms else {
            return CircuitState::Closed;
        };
        if now.saturating_sub(opened_at) >= self.cooldown_ms {
            CircuitState::HalfOpen
        } else {
            CircuitState::Open
        }
    }

    /// Combined circuit state for one target checking both its model-endpoint key
    /// and its shared credential/account scope key (legacy unattributed delegate,
    /// `owner_user_id = 0`).
    pub fn state_for_target(&self, target: &WireEndpointTarget) -> CircuitState {
        self.state_for_target_for_owner(0, target)
    }

    /// Combined circuit state for one owner's target checking both its
    /// model-endpoint key and its shared credential/account scope key.
    pub fn state_for_target_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> CircuitState {
        let ep_state = self.state_for_owner(owner_user_id, &target.endpoint_key());
        if ep_state == CircuitState::Open {
            return CircuitState::Open;
        }
        let cred_key = target.credential_scope_key();
        if !cred_key.is_empty() {
            let cred_state = self.state_for_owner(owner_user_id, &cred_key);
            if cred_state == CircuitState::Open {
                return CircuitState::Open;
            }
            if ep_state == CircuitState::HalfOpen || cred_state == CircuitState::HalfOpen {
                return CircuitState::HalfOpen;
            }
        }
        let route = target.to_route_identity("", 0);
        match self
            .authority
            .evaluate_route("", owner_user_id, &route, 0, self.now_ms())
        {
            tofu_model_routing::resilience::RouteAvailability::Unavailable { .. } => {
                CircuitState::Open
            }
            tofu_model_routing::resilience::RouteAvailability::HalfOpenReady { .. } => {
                CircuitState::HalfOpen
            }
            tofu_model_routing::resilience::RouteAvailability::Healthy => ep_state,
        }
    }

    /// Returns `true` when at least one target in `targets` is currently
    /// `Closed` or `HalfOpen` (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn has_available_target(&self, targets: &[WireEndpointTarget]) -> bool {
        self.has_available_target_for_owner(0, targets)
    }

    /// Returns `true` when at least one target in `targets` is currently
    /// `Closed` or `HalfOpen` (not cooling down) for `owner_user_id`.
    pub fn has_available_target_for_owner(
        &self,
        owner_user_id: u64,
        targets: &[WireEndpointTarget],
    ) -> bool {
        targets
            .iter()
            .any(|t| self.state_for_target_for_owner(owner_user_id, t) != CircuitState::Open)
    }

    /// If `target` (or its shared credential/account scope) is currently `Open`,
    /// returns `(reset_until_ms, is_exact_upstream_reset, is_quota_exhausted, detail)`
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn target_open_until(
        &self,
        target: &WireEndpointTarget,
    ) -> Option<(u64, bool, bool, Option<String>)> {
        self.target_open_until_for_owner(0, target)
    }

    /// If `target` (or its shared credential/account scope) is currently `Open`
    /// for `owner_user_id`, returns
    /// `(reset_until_ms, is_exact_upstream_reset, is_quota_exhausted, detail)`.
    pub fn target_open_until_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> Option<(u64, bool, bool, Option<String>)> {
        let now = self.now_ms();
        let mut best: Option<(u64, bool, bool, Option<String>)> = None;
        let cred_key = target.credential_scope_key();
        {
            let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            for key in [target.endpoint_key(), cred_key] {
                if key.is_empty() {
                    continue;
                }
                let Some(entry) = map.get(&(owner_user_id, key)) else {
                    continue;
                };
                let candidate =
                    if let Some(reset) = entry.exact_reset_until_ms.filter(|&ms| ms > now) {
                        Some((
                            reset,
                            true,
                            entry.quota_exhausted,
                            entry.exhausted_detail.clone(),
                        ))
                    } else if let Some(opened_at) = entry.opened_at_ms {
                        let until = opened_at.saturating_add(self.cooldown_ms);
                        (until > now).then(|| {
                            (
                                until,
                                false,
                                entry.quota_exhausted,
                                entry.exhausted_detail.clone(),
                            )
                        })
                    } else {
                        None
                    };
                if let Some(cand) = candidate {
                    if best.as_ref().is_none_or(|prev| cand.0 > prev.0) {
                        best = Some(cand);
                    }
                }
            }
        }
        let route = target.to_route_identity("", 0);
        if let tofu_model_routing::resilience::RouteAvailability::Unavailable {
            blocking_scope,
            status,
            failure_class,
            earliest_wake_at_ms: Some(wake),
            detail,
            ..
        } = self
            .authority
            .evaluate_route("", owner_user_id, &route, 0, now)
        {
            if wake > now {
                use tofu_model_routing::resilience::{
                    FailureClass, OutageHorizon, ScopeHealthStatus,
                };
                let is_quota = status == ScopeHealthStatus::Exhausted
                    || failure_class == Some(FailureClass::QuotaExhausted);
                let is_exact = if is_quota {
                    true
                } else if failure_class == Some(FailureClass::RateLimitBurst) {
                    best.as_ref().is_some_and(|prev| prev.0 == wake && prev.1)
                        || self
                            .authority
                            .export_snapshot("", owner_user_id, 0, now)
                            .into_iter()
                            .any(|rec| {
                                rec.scope == blocking_scope
                                    && matches!(
                                        rec.horizon,
                                        Some(OutageHorizon::KnownResetAt { .. })
                                    )
                            })
                } else {
                    false
                };
                let replace = best.as_ref().is_none_or(|prev| {
                    wake > prev.0
                        || (wake == prev.0 && ((is_quota && !prev.2) || (is_exact && !prev.1)))
                });
                if replace {
                    best = Some((wake, is_exact, is_quota, detail));
                }
            }
        }
        best
    }

    /// Return all currently active credential/account-scoped (`cred:...`)
    /// `Open` entries as `(supply_id, reset_until_ms, is_quota_exhausted, detail)`
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn active_credential_cooldowns(&self) -> Vec<(String, u64, bool, String)> {
        self.active_credential_cooldowns_for_owner(0)
    }

    /// Return all currently active credential/account-scoped (`cred:...`)
    /// `Open` entries for `owner_user_id` as
    /// `(supply_id, reset_until_ms, is_quota_exhausted, detail)`.
    pub fn active_credential_cooldowns_for_owner(
        &self,
        owner_user_id: u64,
    ) -> Vec<(String, u64, bool, String)> {
        let now = self.now_ms();
        let mut by_id: HashMap<String, (u64, bool, String)> = HashMap::new();
        {
            let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            for ((entry_owner, key), entry) in map.iter() {
                if *entry_owner != owner_user_id || !key.starts_with("cred:") {
                    continue;
                }
                let until = if let Some(reset) = entry.exact_reset_until_ms.filter(|&ms| ms > now) {
                    Some(reset)
                } else {
                    entry
                        .opened_at_ms
                        .map(|opened| opened.saturating_add(self.cooldown_ms))
                        .filter(|&ms| ms > now)
                };
                if let Some(reset_ms) = until {
                    by_id.insert(
                        key.clone(),
                        (
                            reset_ms,
                            entry.quota_exhausted,
                            entry.exhausted_detail.clone().unwrap_or_default(),
                        ),
                    );
                }
            }
        }
        for (supply_id, reset_ms, is_quota, detail) in
            self.authority
                .active_credential_incidents("", owner_user_id, 0, now)
        {
            if reset_ms == u64::MAX || reset_ms <= now {
                continue;
            }
            by_id
                .entry(supply_id)
                .and_modify(|prev| {
                    if reset_ms > prev.0 || (reset_ms == prev.0 && is_quota && !prev.1) {
                        *prev = (reset_ms, is_quota, detail.clone());
                    }
                })
                .or_insert((reset_ms, is_quota, detail));
        }
        by_id
            .into_iter()
            .map(|(k, (ms, q, d))| (k, ms, q, d))
            .collect()
    }

    /// If the target (or its credential/account scope) is currently open due to
    /// exact-reset quota exhaustion, returns `(reset_until_ms, detail)`
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn target_quota_exhausted_until(
        &self,
        target: &WireEndpointTarget,
    ) -> Option<(u64, Option<String>)> {
        self.target_quota_exhausted_until_for_owner(0, target)
    }

    /// If the target (or its credential/account scope) is currently open for
    /// `owner_user_id` due to exact-reset quota exhaustion, returns
    /// `(reset_until_ms, detail)`.
    pub fn target_quota_exhausted_until_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> Option<(u64, Option<String>)> {
        let now = self.now_ms();
        let mut best: Option<(u64, Option<String>)> = None;
        let cred_key = target.credential_scope_key();
        {
            let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            for key in [target.endpoint_key(), cred_key] {
                if key.is_empty() {
                    continue;
                }
                if let Some(entry) = map.get(&(owner_user_id, key)) {
                    if let Some(reset) = entry.exact_reset_until_ms.filter(|&ms| ms > now) {
                        if entry.quota_exhausted
                            && best.as_ref().is_none_or(|(prev, _)| reset > *prev)
                        {
                            best = Some((reset, entry.exhausted_detail.clone()));
                        }
                    }
                }
            }
        }
        let route = target.to_route_identity("", 0);
        if let tofu_model_routing::resilience::RouteAvailability::Unavailable {
            status,
            failure_class,
            earliest_wake_at_ms: Some(wake),
            detail,
            ..
        } = self
            .authority
            .evaluate_route("", owner_user_id, &route, 0, now)
        {
            use tofu_model_routing::resilience::{FailureClass, ScopeHealthStatus};
            let is_quota = status == ScopeHealthStatus::Exhausted
                || failure_class == Some(FailureClass::QuotaExhausted);
            if is_quota && wake > now && best.as_ref().is_none_or(|(prev, _)| wake > *prev) {
                best = Some((wake, detail));
            }
        }
        best
    }

    /// Hydrate an active exact-reset quota exhaustion from durable storage
    /// (`SupplyHealthLedger`) so process restarts preserve multi-day resets
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn hydrate_quota_exhausted(
        &self,
        credential_scope_key: &str,
        reset_until_ms: u64,
        detail: &str,
    ) {
        self.hydrate_quota_exhausted_for_owner(0, credential_scope_key, reset_until_ms, detail);
    }

    /// Hydrate an active exact-reset quota exhaustion for `owner_user_id` from
    /// durable storage (`SupplyHealthLedger`) so restarts preserve multi-day resets.
    pub fn hydrate_quota_exhausted_for_owner(
        &self,
        owner_user_id: u64,
        credential_scope_key: &str,
        reset_until_ms: u64,
        detail: &str,
    ) {
        let now = self.now_ms();
        if credential_scope_key.is_empty()
            || reset_until_ms <= now
            || tofu_model_routing::health::is_misclassified_transient_rate_limit_detail(detail)
        {
            return;
        }
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry((owner_user_id, credential_scope_key.to_owned()))
            .or_insert(EndpointCircuit {
                consecutive_failures: 1,
                opened_at_ms: Some(now),
                last_failure_ms: now,
                exact_reset_until_ms: Some(reset_until_ms),
                quota_exhausted: true,
                exhausted_detail: None,
                quota: None,
            });
        entry.quota_exhausted = true;
        entry.exact_reset_until_ms = Some(
            entry
                .exact_reset_until_ms
                .map_or(reset_until_ms, |prev| prev.max(reset_until_ms)),
        );
        if !detail.is_empty() {
            let normalized =
                unwrap_provider_error_message(detail).unwrap_or_else(|| detail.trim().to_owned());
            entry.exhausted_detail = Some(normalized.chars().take(400).collect());
        }
        drop(map);
        if let Some(scope) =
            tofu_model_routing::resilience::authority::parse_legacy_supply_id(credential_scope_key)
        {
            self.authority.ingest_observation(
                "",
                owner_user_id,
                tofu_model_routing::resilience::SupplyObservation::Failure {
                    scope,
                    class: tofu_model_routing::resilience::FailureClass::QuotaExhausted,
                    horizon: tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                        reset_at_ms: reset_until_ms,
                        is_quota_window: true,
                    },
                    source: tofu_model_routing::resilience::ObservationSource::LiveHttp,
                    upstream_code: Some("insufficient_quota".to_owned()),
                    detail: (!detail.is_empty()).then(|| detail.to_owned()),
                    persist_durable: true,
                    observed_at_ms: now,
                },
            );
        }
    }

    /// Record upstream quota exhaustion (`402` or `429/403 insufficient_quota`) on
    /// BOTH the endpoint key and the shared credential/account scope key until
    /// the exact upstream reset timestamp (falling back to UTC midnight only
    /// when upstream omits a reset time). Notifies any attached durable observer.
    pub fn record_quota_exhausted(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        exact_reset_at_ms: Option<u64>,
        detail: &str,
        quota: Option<UpstreamQuotaSnapshot>,
    ) -> u64 {
        let now = self.now_ms();
        let reset_until = exact_reset_at_ms
            .filter(|&ms| ms > now)
            .unwrap_or_else(|| next_utc_midnight_ms(now));
        let normalized_detail =
            unwrap_provider_error_message(detail).unwrap_or_else(|| detail.trim().to_owned());
        let bounded_detail: String = normalized_detail.chars().take(400).collect();
        let ep_key = target.endpoint_key();
        let cred_key = target.credential_scope_key();
        {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            for key in [ep_key, cred_key] {
                if key.is_empty() {
                    continue;
                }
                let entry = map.entry((owner_user_id, key)).or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: Some(now),
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: true,
                    exhausted_detail: None,
                    quota: None,
                });
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                entry.opened_at_ms = Some(now);
                entry.last_failure_ms = now;
                entry.quota_exhausted = true;
                entry.exact_reset_until_ms = Some(
                    entry
                        .exact_reset_until_ms
                        .map_or(reset_until, |prev| prev.max(reset_until)),
                );
                if !bounded_detail.is_empty() {
                    entry.exhausted_detail = Some(bounded_detail.clone());
                }
                if quota.is_some() {
                    entry.quota = quota.clone();
                }
            }
        }
        let observer = self
            .quota_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let route = target.to_route_identity("", 0);
        let auth_scope = if route.has_credential_identity() {
            route.credential_scope()
        } else {
            route.deployment_scope()
        };
        let verdict = tofu_model_routing::resilience::FailureVerdict {
            class: tofu_model_routing::resilience::FailureClass::QuotaExhausted,
            scope: auth_scope,
            horizon: tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                reset_at_ms: reset_until,
                is_quota_window: true,
            },
            persist_durable: true,
            upstream_code: Some("insufficient_quota".to_owned()),
            reset_at_ms: Some(reset_until),
            quota_snapshot: quota,
            detail: bounded_detail.clone(),
        };
        self.authority.record_verdict(
            "",
            owner_user_id,
            &verdict,
            tofu_model_routing::resilience::ObservationSource::LiveHttp,
            now,
        );
        if let Some(obs) = observer {
            obs(owner_user_id, target, reset_until, &bounded_detail);
        }
        reset_until
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    pub fn record_success(&self, endpoint_key: &str) {
        self.record_success_for_owner(0, endpoint_key);
    }

    pub fn record_success_for_owner(&self, owner_user_id: u64, endpoint_key: &str) {
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(owner_user_id, endpoint_key.to_owned()));
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    pub fn record_success_for_target(&self, target: &WireEndpointTarget) {
        self.record_success_for_target_for_owner(0, target);
    }

    pub fn record_success_for_target_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) {
        let now = self.now_ms();
        let ep_key = target.endpoint_key();
        let cred_key = target.credential_scope_key();
        let route = target.to_route_identity("", 0);
        let was_exhausted = {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let ep_ex = map
                .remove(&(owner_user_id, ep_key.clone()))
                .is_some_and(|e| e.quota_exhausted);
            let cred_ex = !cred_key.is_empty()
                && map
                    .remove(&(owner_user_id, cred_key))
                    .is_some_and(|e| e.quota_exhausted);
            ep_ex || cred_ex
        } || matches!(
            self.authority
                .evaluate_route("", owner_user_id, &route, 0, now),
            tofu_model_routing::resilience::RouteAvailability::Unavailable { .. }
                | tofu_model_routing::resilience::RouteAvailability::HalfOpenReady { .. }
        );
        self.authority.record_route_success(
            "",
            owner_user_id,
            &route,
            &ep_key,
            "",
            "",
            false,
            &UpstreamResponseMeta::default(),
            now,
        );
        if was_exhausted {
            let observer = self
                .recovery_observer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(obs) = observer {
                obs(owner_user_id, target);
            }
        }
    }

    /// Record a completed HTTP 200 response for `target`, clearing both the
    /// endpoint/credential breaker entries AND [`SupplyHealthAuthority`] in
    /// lockstep, recording telemetry/sticky lineage affinity, and notifying
    /// `recovery_observer` when recovering from a previously exhausted state
    /// (unless response headers proactively declare a 100%-exhausted window).
    pub fn record_target_success_with_telemetry_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
    ) -> Option<Value> {
        let now = self.now_ms();
        let ep_key = target.endpoint_key();
        let cred_key = target.credential_scope_key();
        let route = target.to_route_identity("", 0);
        let proactive_reset_ms = meta.quota.as_ref().and_then(|q| {
            (!q.has_credits_override)
                .then_some(q.exhausted_reset_at_ms)
                .flatten()
                .filter(|&ms| ms > now)
        });
        let proactive_exhausted = proactive_reset_ms.is_some();
        let was_exhausted = {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let ep_ex = map
                .get(&(owner_user_id, ep_key.clone()))
                .is_some_and(|e| e.quota_exhausted);
            let cred_ex = if !cred_key.is_empty() && !proactive_exhausted {
                map.remove(&(owner_user_id, cred_key.clone()))
                    .is_some_and(|e| e.quota_exhausted)
            } else {
                !cred_key.is_empty()
                    && map
                        .get(&(owner_user_id, cred_key.clone()))
                        .is_some_and(|e| e.quota_exhausted)
            };
            ep_ex || cred_ex
        } || matches!(
            self.authority
                .evaluate_route("", owner_user_id, &route, 0, now),
            tofu_model_routing::resilience::RouteAvailability::Unavailable { .. }
                | tofu_model_routing::resilience::RouteAvailability::HalfOpenReady { .. }
        );
        let projected_quota = self.record_success_with_telemetry_for_owner(
            owner_user_id,
            &ep_key,
            lineage,
            lineage_model_key,
            bind_sticky_affinity,
            meta,
        );
        self.authority.record_route_success(
            "",
            owner_user_id,
            &route,
            &ep_key,
            lineage,
            lineage_model_key,
            bind_sticky_affinity,
            meta,
            now,
        );
        if let Some(reset_ms) = proactive_reset_ms {
            const PROACTIVE_DETAIL: &str =
                "Upstream response header reported 100% quota window utilization.";
            if !cred_key.is_empty() {
                let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
                let entry = map
                    .entry((owner_user_id, cred_key))
                    .or_insert(EndpointCircuit {
                        consecutive_failures: 1,
                        opened_at_ms: Some(now),
                        last_failure_ms: now,
                        exact_reset_until_ms: Some(reset_ms),
                        quota_exhausted: true,
                        exhausted_detail: Some(PROACTIVE_DETAIL.to_owned()),
                        quota: meta.quota.clone(),
                    });
                entry.quota_exhausted = true;
                entry.opened_at_ms = Some(now);
                entry.exact_reset_until_ms = Some(
                    entry
                        .exact_reset_until_ms
                        .map_or(reset_ms, |prev| prev.max(reset_ms)),
                );
                if entry.exhausted_detail.is_none() {
                    entry.exhausted_detail = Some(PROACTIVE_DETAIL.to_owned());
                }
                if meta.quota.is_some() {
                    entry.quota = meta.quota.clone();
                }
            }
            let observer = self
                .quota_observer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(obs) = observer {
                obs(owner_user_id, target, reset_ms, PROACTIVE_DETAIL);
            }
        } else if was_exhausted {
            let observer = self
                .recovery_observer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(obs) = observer {
                obs(owner_user_id, target);
            }
        }
        projected_quota
    }

    /// Record a successful response along with sticky lineage affinity (for
    /// multi-account subscription pools), latest `x-codex-turn-state`, and exact
    /// upstream quota telemetry (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn record_success_with_telemetry(
        &self,
        endpoint_key: &str,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
    ) -> Option<Value> {
        self.record_success_with_telemetry_for_owner(
            0,
            endpoint_key,
            lineage,
            lineage_model_key,
            bind_sticky_affinity,
            meta,
        )
    }

    /// Record a successful response for `owner_user_id` along with sticky lineage
    /// affinity (for multi-account subscription pools), latest `x-codex-turn-state`,
    /// and exact upstream quota telemetry. Returns a formatted `_subscription_quota`
    /// JSON snapshot (including exact observed delta against this account's previous
    /// reading) when upstream reported quota windows.
    pub fn record_success_with_telemetry_for_owner(
        &self,
        owner_user_id: u64,
        endpoint_key: &str,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
    ) -> Option<Value> {
        let now = self.now_ms();
        if bind_sticky_affinity && !lineage_model_key.is_empty() {
            self.lineage_affinity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    (owner_user_id, lineage_model_key.to_owned()),
                    endpoint_key.to_owned(),
                );
        }
        if !lineage.is_empty() {
            if let Some(ref ts) = meta.codex_turn_state {
                if !ts.is_empty() {
                    self.codex_turn_states
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            (owner_user_id, lineage.to_owned(), endpoint_key.to_owned()),
                            ts.clone(),
                        );
                }
            }
        }
        let key = (owner_user_id, endpoint_key.to_owned());
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let prev_quota = map.get(&key).and_then(|e| e.quota.clone());
        let mut projected_quota: Option<Value> = None;
        if let Some(ref quota) = meta.quota {
            projected_quota = project_subscription_quota_json(quota, prev_quota.as_ref());
            let exact_reset = quota
                .exhausted_reset_at_ms
                .filter(|&ms| !quota.has_credits_override && ms > now);
            map.insert(
                key,
                EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: 0,
                    exact_reset_until_ms: exact_reset,
                    quota_exhausted: exact_reset.is_some(),
                    exhausted_detail: None,
                    quota: Some(quota.clone()),
                },
            );
        } else {
            map.remove(&key);
        }
        projected_quota
    }

    /// Look up the latest `x-codex-turn-state` echoed by ChatGPT Codex for `(lineage, endpoint_key)`.
    pub fn codex_turn_state(&self, lineage: &str, endpoint_key: &str) -> Option<String> {
        self.codex_turn_state_for_owner(0, lineage, endpoint_key)
    }

    /// Owner-scoped lookup of the latest `x-codex-turn-state`.
    pub fn codex_turn_state_for_owner(
        &self,
        owner_user_id: u64,
        lineage: &str,
        endpoint_key: &str,
    ) -> Option<String> {
        if lineage.is_empty() {
            return None;
        }
        self.codex_turn_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(owner_user_id, lineage.to_owned(), endpoint_key.to_owned()))
            .cloned()
            .or_else(|| {
                self.authority
                    .codex_turn_state("", owner_user_id, lineage, endpoint_key)
            })
    }

    /// Record an upstream HTTP 429 / quota exhaustion for one account/endpoint
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn record_rate_limit(
        &self,
        endpoint_key: &str,
        exact_reset_at_ms: Option<u64>,
        quota: Option<UpstreamQuotaSnapshot>,
    ) -> CircuitState {
        self.record_rate_limit_for_owner(0, endpoint_key, exact_reset_at_ms, quota)
    }

    /// Record an upstream HTTP 429 / quota exhaustion for one owner's account/endpoint.
    /// When the upstream protocol supplies an exact reset timestamp (`exact_reset_at_ms`),
    /// cools down ONLY this owner's account until that exact timestamp (zero magic constants).
    pub fn record_rate_limit_for_owner(
        &self,
        owner_user_id: u64,
        endpoint_key: &str,
        exact_reset_at_ms: Option<u64>,
        quota: Option<UpstreamQuotaSnapshot>,
    ) -> CircuitState {
        let now = self.now_ms();
        let exact_reset = exact_reset_at_ms.filter(|&ms| ms > now);
        let state = if let Some(reset_ms) = exact_reset {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry((owner_user_id, endpoint_key.to_owned()))
                .or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: false,
                    exhausted_detail: None,
                    quota: None,
                });
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_failure_ms = now;
            entry.exact_reset_until_ms = Some(
                entry
                    .exact_reset_until_ms
                    .map_or(reset_ms, |prev| prev.max(reset_ms)),
            );
            if quota.is_some() {
                entry.quota = quota.clone();
            }
            CircuitState::Open
        } else {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry((owner_user_id, endpoint_key.to_owned()))
                .or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: false,
                    exhausted_detail: None,
                    quota: None,
                });
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_failure_ms = now;
            // Open immediately on HTTP 429/529 using the breaker's existing
            // `cooldown_ms` contract (no extra failure-threshold round-trips
            // against a rate-limited endpoint when a healthy sibling exists).
            entry.opened_at_ms = Some(now);
            if let Some(ref q) = quota {
                entry.quota = Some(q.clone());
            }
            if self.cooldown_ms > 0 {
                CircuitState::Open
            } else {
                CircuitState::HalfOpen
            }
        };
        if let Some(scope) =
            tofu_model_routing::resilience::authority::parse_legacy_supply_id(endpoint_key)
        {
            if let Some(horizon) = exact_reset
                .map(
                    |reset_at_ms| tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                        reset_at_ms,
                        is_quota_window: false,
                    },
                )
                .or_else(|| {
                    (self.cooldown_ms > 0)
                        .then_some(tofu_model_routing::resilience::OutageHorizon::TransientBackoff)
                })
            {
                let verdict = tofu_model_routing::resilience::FailureVerdict {
                    class: tofu_model_routing::resilience::FailureClass::RateLimitBurst,
                    scope,
                    horizon,
                    persist_durable: exact_reset.is_some_and(|ms| {
                        ms.saturating_sub(now)
                            > tofu_model_routing::resilience::MAX_BACKOFF_LADDER_MS
                    }),
                    upstream_code: Some("rate_limit_exceeded".to_owned()),
                    reset_at_ms: exact_reset,
                    quota_snapshot: quota,
                    detail: String::new(),
                };
                self.authority.record_verdict(
                    "",
                    owner_user_id,
                    &verdict,
                    tofu_model_routing::resilience::ObservationSource::LiveHttp,
                    now,
                );
            }
        }
        state
    }

    /// Record an upstream HTTP 429/529 rate-limit burst for `target`, updating
    /// BOTH the per-endpoint breaker entry and [`SupplyHealthAuthority`]
    /// (`deployment_scope`, keeping sibling models on the same credential
    /// unaffected by per-model burst limits).
    pub fn record_target_rate_limit_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        logical_model_id: &str,
        exact_reset_at_ms: Option<u64>,
        quota: Option<UpstreamQuotaSnapshot>,
        detail: &str,
    ) -> CircuitState {
        let now = self.now_ms();
        let exact_reset = exact_reset_at_ms.filter(|&ms| ms > now);
        let state = self.record_rate_limit_for_owner(
            owner_user_id,
            &target.endpoint_key(),
            exact_reset,
            quota.clone(),
        );
        let horizon = exact_reset
            .map(
                |reset_at_ms| tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                    reset_at_ms,
                    is_quota_window: false,
                },
            )
            .or_else(|| {
                (self.cooldown_ms > 0)
                    .then_some(tofu_model_routing::resilience::OutageHorizon::TransientBackoff)
            });
        if let Some(horizon) = horizon {
            let route = target.to_route_identity(logical_model_id, 0);
            let normalized =
                unwrap_provider_error_message(detail).unwrap_or_else(|| detail.trim().to_owned());
            let verdict = tofu_model_routing::resilience::FailureVerdict {
                class: tofu_model_routing::resilience::FailureClass::RateLimitBurst,
                scope: route.deployment_scope(),
                horizon,
                persist_durable: exact_reset.is_some_and(|ms| {
                    ms.saturating_sub(now) > tofu_model_routing::resilience::MAX_BACKOFF_LADDER_MS
                }),
                upstream_code: Some("rate_limit_exceeded".to_owned()),
                reset_at_ms: exact_reset,
                quota_snapshot: quota,
                detail: normalized.chars().take(400).collect(),
            };
            self.authority.record_verdict(
                "",
                owner_user_id,
                &verdict,
                tofu_model_routing::resilience::ObservationSource::LiveHttp,
                now,
            );
        }
        state
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    pub fn record_transient_failure(&self, endpoint_key: &str) -> CircuitState {
        self.record_transient_failure_for_owner(0, endpoint_key)
    }

    pub fn record_transient_failure_for_owner(
        &self,
        owner_user_id: u64,
        endpoint_key: &str,
    ) -> CircuitState {
        let now = self.now_ms();
        let state = {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry((owner_user_id, endpoint_key.to_owned()))
                .or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: false,
                    exhausted_detail: None,
                    quota: None,
                });
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_failure_ms = now;
            if entry.consecutive_failures >= self.failure_threshold {
                entry.opened_at_ms = Some(now);
                CircuitState::Open
            } else {
                CircuitState::Closed
            }
        };
        if state == CircuitState::Open {
            if let Some(scope) =
                tofu_model_routing::resilience::authority::parse_legacy_supply_id(endpoint_key)
            {
                let verdict = tofu_model_routing::resilience::FailureVerdict {
                    class: tofu_model_routing::resilience::FailureClass::TransportOrUpstream,
                    scope,
                    horizon: tofu_model_routing::resilience::OutageHorizon::TransientBackoff,
                    persist_durable: false,
                    upstream_code: None,
                    reset_at_ms: None,
                    quota_snapshot: None,
                    detail: String::new(),
                };
                self.authority.record_verdict(
                    "",
                    owner_user_id,
                    &verdict,
                    tofu_model_routing::resilience::ObservationSource::LiveHttp,
                    now,
                );
            }
        }
        state
    }

    /// Record a transient 5xx / transport failure for `target` and, once the
    /// endpoint circuit trips to `Open`, propagate the failure verdict into
    /// [`SupplyHealthAuthority`] (and durable failure observer for dead loopback).
    pub fn record_target_transient_failure_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        logical_model_id: &str,
        http_status: Option<u16>,
        error_code: Option<&str>,
        detail: &str,
    ) -> CircuitState {
        let state = self.record_transient_failure_for_owner(owner_user_id, &target.endpoint_key());
        if state == CircuitState::Open {
            let _ = self.record_supply_failure_for_owner(
                owner_user_id,
                target,
                logical_model_id,
                http_status,
                error_code,
                detail,
                false,
            );
        }
        state
    }

    /// Return endpoints that are `Closed` or `HalfOpen`; if EVERY endpoint is
    /// `Open`, fall back to probing the earliest-resetting (or oldest-failed)
    /// endpoint so recovery never stalls (legacy unattributed delegate,
    /// `owner_user_id = 0`).
    pub fn select_available<'a>(
        &self,
        targets: &'a [WireEndpointTarget],
    ) -> Vec<&'a WireEndpointTarget> {
        self.select_available_for_owner(0, targets)
    }

    /// Return endpoints that are `Closed` or `HalfOpen` for `owner_user_id`; if
    /// EVERY endpoint is `Open`, fall back to probing the earliest-resetting
    /// (or oldest-failed) non-exhausted endpoint so recovery never stalls.
    pub fn select_available_for_owner<'a>(
        &self,
        owner_user_id: u64,
        targets: &'a [WireEndpointTarget],
    ) -> Vec<&'a WireEndpointTarget> {
        self.select_available_for_lineage_for_owner(owner_user_id, targets, "")
    }

    /// Lineage-aware selection (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn select_available_for_lineage<'a>(
        &self,
        targets: &'a [WireEndpointTarget],
        lineage_model_key: &str,
    ) -> Vec<&'a WireEndpointTarget> {
        self.select_available_for_lineage_for_owner(0, targets, lineage_model_key)
    }

    /// Lineage-aware selection scoped to `owner_user_id`: keeps each conversation
    /// sticky to its healthy account to maximize KV Prompt Cache hits, while
    /// instantaneously failing over to the healthiest sibling account when the
    /// sticky account is cooled.
    pub fn select_available_for_lineage_for_owner<'a>(
        &self,
        owner_user_id: u64,
        targets: &'a [WireEndpointTarget],
        lineage_model_key: &str,
    ) -> Vec<&'a WireEndpointTarget> {
        if targets.is_empty() {
            return Vec::new();
        }
        let available: Vec<(usize, &'a WireEndpointTarget)> = targets
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                self.state_for_target_for_owner(owner_user_id, t) != CircuitState::Open
            })
            .collect();
        if available.is_empty() {
            // Never dispatch into endpoints whose upstream explicitly declared
            // quota exhaustion with a future reset timestamp, persistent
            // auth/permission/model-unsupported failures (`NeedsAttention`), or
            // dead loopback endpoints still cooling down: fail fast so
            // cross-model failover engages immediately with zero wasted calls.
            let candidates: Vec<(usize, &'a WireEndpointTarget)> = targets
                .iter()
                .enumerate()
                .filter(|(_, t)| !self.is_target_hard_blocked_for_owner(owner_user_id, t))
                .collect();
            return candidates
                .into_iter()
                .min_by_key(|(idx, t)| {
                    let wake = self
                        .target_open_until_for_owner(owner_user_id, t)
                        .map(|(ms, ..)| ms)
                        .unwrap_or(u64::MAX);
                    let last = self
                        .endpoints
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&(owner_user_id, t.endpoint_key()))
                        .map(|c| c.last_failure_ms)
                        .unwrap_or(0);
                    (wake, last, *idx)
                })
                .map(|(_, t)| t)
                .into_iter()
                .collect();
        }
        if available.len() > 1 {
            let sticky_key = if !lineage_model_key.is_empty() {
                self.lineage_affinity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(owner_user_id, lineage_model_key.to_owned()))
                    .cloned()
                    .or_else(|| {
                        self.authority
                            .sticky_endpoint("", owner_user_id, lineage_model_key)
                    })
            } else {
                None
            };
            let used_by_idx: Vec<(u8, f64, usize, &'a WireEndpointTarget)> = {
                let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
                available
                    .into_iter()
                    .map(|(idx, t)| {
                        let key = t.endpoint_key();
                        let sticky_rank = if sticky_key.as_deref() == Some(key.as_str()) {
                            0u8
                        } else {
                            1u8
                        };
                        let raw_used = map
                            .get(&(owner_user_id, key.clone()))
                            .and_then(|e| e.quota.as_ref())
                            .and_then(|q| q.max_used_percent)
                            .or_else(|| {
                                let cred_key = t.credential_scope_key();
                                (!cred_key.is_empty())
                                    .then(|| {
                                        self.authority.observed_used_percent(
                                            "",
                                            owner_user_id,
                                            &cred_key,
                                        )
                                    })
                                    .flatten()
                            })
                            .or_else(|| {
                                self.authority
                                    .observed_used_percent("", owner_user_id, &key)
                            });
                        let used = raw_used
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0.0, 100.0))
                            .unwrap_or(0.0);
                        (sticky_rank, used, idx, t)
                    })
                    .collect()
            };
            let mut ranked = used_by_idx;
            ranked.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            return ranked.into_iter().map(|(_, _, _, t)| t).collect();
        }
        available.into_iter().map(|(_, t)| t).collect()
    }
}

/// Merge route/deployment/credential headers into a sealed request without
/// clobbering transport framing headers (`host`, `content-length`, `connection`,
/// `content-type`).
pub fn merge_extra_headers(sealed: &mut SealedRequest, extra_headers: &[(String, String)]) {
    for (name, value) in extra_headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("content-type")
        {
            continue;
        }
        if let Some(slot) = sealed
            .headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            slot.1 = value.clone();
        } else {
            sealed.headers.push((name.clone(), value.clone()));
        }
    }
}

/// Sleep for `duration`, waking immediately if `cancel` is triggered.
/// Returns `true` if the full sleep elapsed, `false` if cancelled.
pub fn interruptible_sleep(duration: Duration, cancel: &CancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    if duration.is_zero() {
        return true;
    }
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let wake_state = Arc::clone(&state);
    let _guard = cancel.on_cancel(move || {
        let (lock, cv) = &*wake_state;
        let mut cancelled = lock.lock().unwrap_or_else(|e| e.into_inner());
        *cancelled = true;
        cv.notify_all();
    });
    let (lock, cv) = &*state;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard || cancel.is_cancelled() {
        return false;
    }
    let (guard, _) = cv
        .wait_timeout(guard, duration)
        .unwrap_or_else(|e| e.into_inner());
    !(*guard || cancel.is_cancelled())
}

pub(in crate::engine) type SleepHook = Arc<dyn Fn(Duration, &CancelToken) -> bool + Send + Sync>;

impl ProviderReport {
    /// Provider-assigned response / message identifier captured during streaming.
    pub fn response_id(&self) -> Option<&str> {
        self.stream_evidence
            .as_ref()
            .and_then(|e| e.response_id.as_deref())
    }

    /// Extract the unmodified usage object from a confirmed physical Chat exchange.
    /// A compatibility outcome alone cannot prove that its stream had an
    /// explicit terminal frame or that its provider usage was unambiguous.
    pub fn verified_openai_chat_usage(&self, protocol: Protocol) -> Option<Value> {
        let ProviderOutcome::Completed { finish_reason, .. } = &self.outcome else {
            return None;
        };
        if protocol != Protocol::OpenAi
            || self.response.status != Some(200)
            || self.response.failure.is_some()
        {
            return None;
        }
        if let Some(evidence) = &self.stream_evidence {
            return evidence.verified_openai_usage.clone();
        }
        let mut usage = tofu_contracts::direct_model_pricing::OpenAiChatUsage::default();
        for line in std::str::from_utf8(&self.response.body).ok()?.lines() {
            usage.observe(line);
        }
        usage.finish(finish_reason)
    }

    /// Extract native usage from one confirmed Anthropic Messages exchange.
    pub fn verified_anthropic_messages_usage(&self, expected_model: &str) -> Option<Value> {
        let ProviderOutcome::Completed { finish_reason, .. } = &self.outcome else {
            return None;
        };
        if self.response.status != Some(200) || self.response.failure.is_some() {
            return None;
        }
        if let Some(evidence) = &self.stream_evidence {
            return evidence
                .verified_anthropic_billing
                .as_ref()?
                .match_usage(expected_model, finish_reason);
        }
        stream::verified_anthropic_stream_usage(&self.response.body, expected_model, finish_reason)
    }
}

pub use crate::engine::ports::MeteredChatEvidence;

pub(in crate::engine) struct MeteredChatDispatch<'evidence, 'authorize> {
    pub(in crate::engine) evidence: &'evidence mut MeteredChatEvidence,
    pub(in crate::engine) authorize: Option<&'authorize mut dyn FnMut() -> Result<(), String>>,
}
