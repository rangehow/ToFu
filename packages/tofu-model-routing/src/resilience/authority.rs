//! Unified L1/L2 owner-scoped `SupplyHealthAuthority` with blast-radius
//! isolation, Single-Flight Half-Open probing, protocol-exact outage horizons,
//! `routing_revision` auto-healing, proactive quota ingestion, and preemptible
//! recovery wakeups.
//!
//! Zero tuning hyperparameters: all cooldowns come from upstream protocol
//! timestamps, [`SHARED_BACKOFF_LADDER_MS`], or exact `routing_revision`
//! invalidation.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_contracts::generated_supply_resilience::{
    FailureClass, ObservationSource, OutageHorizon, ScopeHealthRecord, ScopeHealthStatus,
    SupplyHealthLedgerV2, SupplyObservation, SupplyScope, LEDGER_V2_SCHEMA,
};

use crate::health::{HealthTable, HealthTarget};
use crate::rate_limit::{UpstreamQuotaSnapshot, UpstreamQuotaWindow, UpstreamResponseMeta};

use super::classify::{FailureVerdict, RouteIdentity};
use super::{backoff_ladder_delay_ms, MAX_BACKOFF_LADDER_MS};

pub type DurableScopeObserver = Arc<dyn Fn(&str, u64, Option<&ScopeHealthRecord>) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ScopeKey {
    tenant_id: String,
    owner_user_id: u64,
    scope: SupplyScope,
}

#[derive(Clone, Debug)]
struct ScopeEntry {
    status: ScopeHealthStatus,
    failure_class: Option<FailureClass>,
    horizon: Option<OutageHorizon>,
    unavailable_until_ms: Option<u64>,
    routing_revision_at_failure: Option<u64>,
    consecutive_failures: u32,
    source: ObservationSource,
    upstream_code: Option<String>,
    detail: Option<String>,
    last_failure_at_ms: Option<u64>,
    last_success_at_ms: Option<u64>,
    updated_at_ms: u64,
    /// Active single-flight Half-Open probe lease token, if a probe is in flight.
    active_probe_token: Option<u64>,
    /// Latest observed upstream quota snapshot for this scope (telemetry & ranking).
    quota: Option<UpstreamQuotaSnapshot>,
}

impl ScopeEntry {
    fn to_record(&self, scope: &SupplyScope) -> ScopeHealthRecord {
        ScopeHealthRecord {
            scope: scope.clone(),
            status: if self.active_probe_token.is_some() {
                ScopeHealthStatus::HalfOpenProbing
            } else {
                self.status
            },
            failure_class: self.failure_class,
            horizon: self.horizon,
            unavailable_until_ms: self.unavailable_until_ms,
            routing_revision_at_failure: self.routing_revision_at_failure,
            consecutive_failures: self.consecutive_failures,
            source: self.source,
            upstream_code: self.upstream_code.clone(),
            detail: self.detail.clone(),
            last_failure_at_ms: self.last_failure_at_ms,
            last_success_at_ms: self.last_success_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }

    fn from_record(rec: &ScopeHealthRecord) -> Self {
        Self {
            status: match rec.status {
                ScopeHealthStatus::HalfOpenProbing => ScopeHealthStatus::Cooling,
                other => other,
            },
            failure_class: rec.failure_class,
            horizon: rec.horizon,
            unavailable_until_ms: rec.unavailable_until_ms,
            routing_revision_at_failure: rec.routing_revision_at_failure,
            consecutive_failures: rec.consecutive_failures,
            source: rec.source,
            upstream_code: rec.upstream_code.clone(),
            detail: rec.detail.clone(),
            last_failure_at_ms: rec.last_failure_at_ms,
            last_success_at_ms: rec.last_success_at_ms,
            updated_at_ms: rec.updated_at_ms,
            active_probe_token: None,
            quota: None,
        }
    }

    /// True when this scope entry should be persisted durably across restarts.
    fn is_durable(&self, now_ms: u64) -> bool {
        match self.status {
            ScopeHealthStatus::Healthy => false,
            ScopeHealthStatus::NeedsAttention => true,
            ScopeHealthStatus::Exhausted => self.unavailable_until_ms.is_none_or(|ms| ms > now_ms),
            ScopeHealthStatus::Cooling | ScopeHealthStatus::HalfOpenProbing => self
                .unavailable_until_ms
                .is_some_and(|ms| ms.saturating_sub(now_ms) > MAX_BACKOFF_LADDER_MS),
        }
    }
}

/// Evaluation of one scope at `(current_routing_revision, now_ms)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScopeAvailability {
    Healthy,
    HalfOpenReady,
    Unavailable {
        status: ScopeHealthStatus,
        failure_class: Option<FailureClass>,
        wake_at_ms: Option<u64>,
        detail: Option<String>,
        probing_in_flight: bool,
    },
}

/// Composite evaluation across all scopes governing a [`RouteIdentity`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteAvailability {
    Healthy,
    HalfOpenReady {
        scopes: Vec<SupplyScope>,
    },
    Unavailable {
        blocking_scope: SupplyScope,
        status: ScopeHealthStatus,
        failure_class: Option<FailureClass>,
        earliest_wake_at_ms: Option<u64>,
        detail: Option<String>,
        probing_in_flight: bool,
    },
}

impl RouteAvailability {
    pub fn is_admissible(&self) -> bool {
        matches!(self, Self::Healthy | Self::HalfOpenReady { .. })
    }
}

/// Result of attempting to acquire dispatch admissibility (and single-flight
/// Half-Open probe ownership if needed) for a route.
#[derive(Debug)]
pub enum ProbeAcquireResult {
    Healthy,
    Acquired(ProbeLease),
    Unavailable {
        blocking_scope: SupplyScope,
        status: ScopeHealthStatus,
        failure_class: Option<FailureClass>,
        earliest_wake_at_ms: Option<u64>,
        detail: Option<String>,
        probing_in_flight: bool,
    },
}

/// RAII single-flight Half-Open probe guard. Dropping without calling
/// [`ProbeLease::commit`] releases the probe lock and wakes waiting callers so
/// cancellations or panics can never strand a scope in `HalfOpenProbing`.
#[derive(Debug)]
pub struct ProbeLease {
    authority: Arc<SupplyHealthAuthorityInner>,
    tenant_id: String,
    owner_user_id: u64,
    scopes: Vec<SupplyScope>,
    token: u64,
    settled: bool,
}

impl ProbeLease {
    /// Mark this probe as settled (caller has already reported success or
    /// failure to the authority), preventing `Drop` from clearing the slot.
    pub fn commit(mut self) {
        self.settled = true;
    }

    pub fn scopes(&self) -> &[SupplyScope] {
        &self.scopes
    }
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut state = self
            .authority
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for scope in &self.scopes {
            let key = ScopeKey {
                tenant_id: self.tenant_id.clone(),
                owner_user_id: self.owner_user_id,
                scope: scope.clone(),
            };
            if let Some(entry) = state.scopes.get_mut(&key) {
                if entry.active_probe_token == Some(self.token) {
                    entry.active_probe_token = None;
                    changed = true;
                }
            }
        }
        if changed {
            state.generation = state.generation.saturating_add(1);
            self.authority.changed.notify_all();
        }
    }
}

/// Legacy v1 ledger entry shape for zero-loss migration into v2.
#[derive(Clone, Debug)]
pub struct LegacyLedgerEntry {
    pub supply_id: String,
    pub status: String,
    pub failure_class: Option<String>,
    pub detail: Option<String>,
    pub consecutive_failures: u32,
    pub cooled_until_ms: Option<i64>,
    pub last_failure_at_ms: Option<i64>,
    pub last_success_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    HealthChanged,
    DeadlineReached,
    Cancelled,
}

#[derive(Default)]
struct AuthorityState {
    scopes: HashMap<ScopeKey, ScopeEntry>,
    /// Owner's latest observed `routing_revision` (for auto-healing config-change scopes).
    owner_revisions: HashMap<(String, u64), u64>,
    /// Sticky KV-cache lineage affinity: `(tenant, owner, lineage_model_key) -> endpoint_key`.
    lineage_affinity: HashMap<(String, u64, String), String>,
    /// Latest `x-codex-turn-state` per `(tenant, owner, lineage, endpoint_key)`.
    codex_turn_states: HashMap<(String, u64, String, String), String>,
    /// Latest observed quota snapshot per `(tenant, owner, credential_or_endpoint_key)`.
    quota_telemetry: HashMap<(String, u64, String), UpstreamQuotaSnapshot>,
    /// Monotonic generation bumped on every recovery, reset, revision advance, or probe release.
    generation: u64,
}

struct SupplyHealthAuthorityInner {
    state: Mutex<AuthorityState>,
    changed: Condvar,
    next_probe_token: AtomicU64,
    clock_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    durable_observer: Mutex<Option<DurableScopeObserver>>,
}

impl std::fmt::Debug for SupplyHealthAuthorityInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupplyHealthAuthorityInner").finish()
    }
}

/// Single authoritative supply health store shared by execution engines and API
/// hosts. Thread-safe, tenant/owner isolated, zero hyperparameters.
#[derive(Clone, Debug)]
pub struct SupplyHealthAuthority {
    inner: Arc<SupplyHealthAuthorityInner>,
}

impl Default for SupplyHealthAuthority {
    fn default() -> Self {
        Self::new()
    }
}

impl SupplyHealthAuthority {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SupplyHealthAuthorityInner {
                state: Mutex::new(AuthorityState::default()),
                changed: Condvar::new(),
                next_probe_token: AtomicU64::new(1),
                clock_ms: None,
                durable_observer: Mutex::new(None),
            }),
        }
    }

    pub fn with_clock(clock_ms: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(SupplyHealthAuthorityInner {
                state: Mutex::new(AuthorityState::default()),
                changed: Condvar::new(),
                next_probe_token: AtomicU64::new(1),
                clock_ms: Some(clock_ms),
                durable_observer: Mutex::new(None),
            }),
        }
    }

    pub fn set_durable_observer(&self, observer: Option<DurableScopeObserver>) {
        *self
            .inner
            .durable_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    pub fn now_ms(&self) -> u64 {
        match &self.inner.clock_ms {
            Some(clock) => clock(),
            None => current_unix_ms(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Current routing configuration revision observed for `(tenant_id, owner_user_id)`.
    pub fn routing_revision(&self, tenant_id: &str, owner_user_id: u64) -> u64 {
        let tenant = normalize_tenant(tenant_id);
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owner_revisions
            .get(&(tenant, owner_user_id))
            .copied()
            .unwrap_or(0)
    }

    /// Earliest authoritative upstream reset timestamp (`KnownResetAt`) still in
    /// the future for `(tenant_id, owner_user_id)`. Returns `None` when no
    /// active scope carries a known future reset (so callers never schedule
    /// multi-hour deferrals from guessed backoff).
    pub fn earliest_known_recovery_ms(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        now_ms: u64,
    ) -> Option<u64> {
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .scopes
            .iter()
            .filter(|(k, _)| k.tenant_id == tenant && k.owner_user_id == owner_user_id)
            .filter_map(|(_, entry)| match entry.horizon {
                Some(OutageHorizon::KnownResetAt { reset_at_ms, .. }) => entry
                    .unavailable_until_ms
                    .or(Some(reset_at_ms))
                    .filter(|&ms| ms > now_ms),
                _ => None,
            })
            .min()
    }

    /// Return all applicable scopes for `route` in narrowest-to-broadest order.
    pub fn scopes_for_route(route: &RouteIdentity) -> Vec<SupplyScope> {
        if route.external_runtime.is_some() {
            return vec![route.deployment_scope()];
        }
        let mut scopes = Vec::with_capacity(4);
        if route.has_credential_identity() {
            scopes.push(route.credential_scope());
        }
        if !route.provider_id.trim().is_empty() {
            let conn = route.connection_scope();
            if !scopes.contains(&conn) {
                scopes.push(conn);
            }
            if !route.logical_model_id.trim().is_empty() || !route.wire_model_id.trim().is_empty() {
                let pmodel = route.provider_model_scope();
                if !scopes.contains(&pmodel) {
                    scopes.push(pmodel);
                }
            }
        }
        let dep = route.deployment_scope();
        if !scopes.contains(&dep) {
            scopes.push(dep);
        }
        scopes
    }

    /// Evaluate a single scope at `(current_routing_revision, now_ms)`.
    pub fn evaluate_scope(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        scope: &SupplyScope,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> ScopeAvailability {
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        let key = ScopeKey {
            tenant_id: tenant,
            owner_user_id,
            scope: scope.clone(),
        };
        match state.scopes.get(&key) {
            None => ScopeAvailability::Healthy,
            Some(entry) => evaluate_entry(entry, effective_rev, now_ms),
        }
    }

    /// Evaluate composite admissibility across all scopes governing `route`.
    pub fn evaluate_route(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        route: &RouteIdentity,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> RouteAvailability {
        let tenant = normalize_tenant(tenant_id);
        let scopes = Self::scopes_for_route(route);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        evaluate_scopes_locked(
            &state,
            &tenant,
            owner_user_id,
            &scopes,
            effective_rev,
            now_ms,
        )
    }

    /// Atomically check admissibility for `route` and, if any scope is Half-Open
    /// ready, claim the exclusive single-flight [`ProbeLease`] so concurrent
    /// callers immediately route around instead of stampeding a recovering route.
    pub fn try_acquire_probe(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        route: &RouteIdentity,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> ProbeAcquireResult {
        let tenant = normalize_tenant(tenant_id);
        let scopes = Self::scopes_for_route(route);
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        match evaluate_scopes_locked(
            &state,
            &tenant,
            owner_user_id,
            &scopes,
            effective_rev,
            now_ms,
        ) {
            RouteAvailability::Healthy => ProbeAcquireResult::Healthy,
            RouteAvailability::Unavailable {
                blocking_scope,
                status,
                failure_class,
                earliest_wake_at_ms,
                detail,
                probing_in_flight,
            } => ProbeAcquireResult::Unavailable {
                blocking_scope,
                status,
                failure_class,
                earliest_wake_at_ms,
                detail,
                probing_in_flight,
            },
            RouteAvailability::HalfOpenReady {
                scopes: ready_scopes,
            } => {
                let token = self.inner.next_probe_token.fetch_add(1, Ordering::Relaxed);
                for scope in &ready_scopes {
                    let key = ScopeKey {
                        tenant_id: tenant.clone(),
                        owner_user_id,
                        scope: scope.clone(),
                    };
                    if let Some(entry) = state.scopes.get_mut(&key) {
                        entry.active_probe_token = Some(token);
                    }
                }
                ProbeAcquireResult::Acquired(ProbeLease {
                    authority: Arc::clone(&self.inner),
                    tenant_id: tenant,
                    owner_user_id,
                    scopes: ready_scopes,
                    token,
                    settled: false,
                })
            }
        }
    }

    /// Record a classified [`FailureVerdict`] against its exact blast-radius scope.
    /// Returns the resulting [`ScopeHealthRecord`] when supply health was updated.
    pub fn record_verdict(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        verdict: &FailureVerdict,
        source: ObservationSource,
        now_ms: u64,
    ) -> Option<ScopeHealthRecord> {
        if !verdict.class.marks_supply_unhealthy() {
            return None;
        }
        self.record_failure_inner(
            tenant_id,
            owner_user_id,
            verdict.scope.clone(),
            verdict.class,
            verdict.horizon,
            source,
            verdict.upstream_code.clone(),
            (!verdict.detail.is_empty()).then(|| verdict.detail.clone()),
            verdict.quota_snapshot.clone(),
            verdict.persist_durable,
            now_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_failure_inner(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        scope: SupplyScope,
        class: FailureClass,
        horizon: OutageHorizon,
        source: ObservationSource,
        upstream_code: Option<String>,
        detail: Option<String>,
        quota_snapshot: Option<UpstreamQuotaSnapshot>,
        persist_durable: bool,
        now_ms: u64,
    ) -> Option<ScopeHealthRecord> {
        if matches!(horizon, OutageHorizon::ImmediateRepair) {
            return None;
        }
        let tenant = normalize_tenant(tenant_id);
        let key = ScopeKey {
            tenant_id: tenant.clone(),
            owner_user_id,
            scope: scope.clone(),
        };
        let (record, notify_durable) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = state.scopes.get(&key);
            let prev_failures = prev.map_or(0, |e| e.consecutive_failures);
            let prev_success = prev.and_then(|e| e.last_success_at_ms);
            let prev_until = prev
                .and_then(|e| e.unavailable_until_ms)
                .filter(|&ms| ms > now_ms);
            let prev_quota = prev.and_then(|e| e.quota.clone());
            let had_probe = prev.is_some_and(|e| e.active_probe_token.is_some());

            let consecutive = prev_failures.saturating_add(1);
            let (status, unavailable_until_ms, rev_at_failure) = match horizon {
                OutageHorizon::ImmediateRepair => return None,
                OutageHorizon::TransientBackoff => {
                    let delay = backoff_ladder_delay_ms(consecutive);
                    let target = now_ms.saturating_add(delay);
                    let merged = prev_until.map_or(target, |p| p.max(target));
                    (ScopeHealthStatus::Cooling, Some(merged), None)
                }
                OutageHorizon::KnownResetAt {
                    reset_at_ms,
                    is_quota_window,
                } => {
                    let merged = prev_until.map_or(reset_at_ms, |p| p.max(reset_at_ms));
                    let st = if is_quota_window || class == FailureClass::QuotaExhausted {
                        ScopeHealthStatus::Exhausted
                    } else {
                        ScopeHealthStatus::Cooling
                    };
                    (st, Some(merged), None)
                }
                OutageHorizon::UntilConfigChange { routing_revision } => (
                    ScopeHealthStatus::NeedsAttention,
                    None,
                    Some(routing_revision),
                ),
            };
            let entry = ScopeEntry {
                status,
                failure_class: Some(class),
                horizon: Some(horizon),
                unavailable_until_ms,
                routing_revision_at_failure: rev_at_failure,
                consecutive_failures: consecutive,
                source,
                upstream_code,
                detail: detail.map(|d| d.chars().take(500).collect()),
                last_failure_at_ms: Some(now_ms),
                last_success_at_ms: prev_success,
                updated_at_ms: now_ms,
                active_probe_token: None,
                quota: quota_snapshot.or(prev_quota),
            };
            let should_persist = persist_durable || entry.is_durable(now_ms);
            let rec = entry.to_record(&scope);
            state.scopes.insert(key, entry);
            if had_probe {
                state.generation = state.generation.saturating_add(1);
                self.inner.changed.notify_all();
            }
            (rec, should_persist)
        };
        if notify_durable {
            self.notify_durable(&tenant, owner_user_id, Some(&record));
        }
        Some(record)
    }

    /// Record a successful response for `route`, clearing all failure/probe
    /// states on its scopes, updating KV-cache lineage affinity, turn-state, and
    /// quota telemetry, and proactively tripping `QuotaExhausted` if upstream
    /// response headers declare 100% exhaustion on a rolling window.
    #[allow(clippy::too_many_arguments)]
    pub fn record_route_success(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        route: &RouteIdentity,
        endpoint_key: &str,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
        now_ms: u64,
    ) -> Option<Value> {
        let tenant = normalize_tenant(tenant_id);
        let scopes = Self::scopes_for_route(route);
        let mut proactive_exhaustion: Option<ScopeHealthRecord> = None;

        let formatted_quota = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut recovered_any = false;
            for scope in &scopes {
                let key = ScopeKey {
                    tenant_id: tenant.clone(),
                    owner_user_id,
                    scope: scope.clone(),
                };
                if let Some(prev) = state.scopes.remove(&key) {
                    if prev.status != ScopeHealthStatus::Healthy
                        || prev.active_probe_token.is_some()
                    {
                        recovered_any = true;
                    }
                }
            }

            if bind_sticky_affinity && !lineage.is_empty() && !lineage_model_key.is_empty() {
                state.lineage_affinity.insert(
                    (tenant.clone(), owner_user_id, lineage_model_key.to_owned()),
                    endpoint_key.to_owned(),
                );
            }
            if let Some(ref ts) = meta.codex_turn_state {
                if !lineage.is_empty() && !endpoint_key.is_empty() {
                    state.codex_turn_states.insert(
                        (
                            tenant.clone(),
                            owner_user_id,
                            lineage.to_owned(),
                            endpoint_key.to_owned(),
                        ),
                        ts.clone(),
                    );
                }
            }

            let quota_json = meta.quota.as_ref().map(|q| {
                let tele_key = if route.has_credential_identity() {
                    route.credential_scope().canonical_id()
                } else {
                    endpoint_key.to_owned()
                };
                let prev = state
                    .quota_telemetry
                    .insert((tenant.clone(), owner_user_id, tele_key), q.clone());
                format_quota_telemetry(q, prev.as_ref())
            });

            // Proactive 100%-exhausted window from response headers: immediately
            // mark the credential scope exhausted so the next call skips in 0ms.
            if let Some(ref q) = meta.quota {
                if !q.has_credits_override {
                    if let Some(reset_ms) = q.exhausted_reset_at_ms.filter(|&ms| ms > now_ms) {
                        let scope = if route.has_credential_identity() {
                            route.credential_scope()
                        } else {
                            route.deployment_scope()
                        };
                        let key = ScopeKey {
                            tenant_id: tenant.clone(),
                            owner_user_id,
                            scope: scope.clone(),
                        };
                        let entry = ScopeEntry {
                            status: ScopeHealthStatus::Exhausted,
                            failure_class: Some(FailureClass::QuotaExhausted),
                            horizon: Some(OutageHorizon::KnownResetAt {
                                reset_at_ms: reset_ms,
                                is_quota_window: true,
                            }),
                            unavailable_until_ms: Some(reset_ms),
                            routing_revision_at_failure: None,
                            consecutive_failures: 1,
                            source: ObservationSource::LiveHttp,
                            upstream_code: Some("quota_window_exhausted".to_owned()),
                            detail: Some(
                                "Upstream response header reported 100% quota window utilization."
                                    .to_owned(),
                            ),
                            last_failure_at_ms: Some(now_ms),
                            last_success_at_ms: Some(now_ms),
                            updated_at_ms: now_ms,
                            active_probe_token: None,
                            quota: Some(q.clone()),
                        };
                        proactive_exhaustion = Some(entry.to_record(&scope));
                        state.scopes.insert(key, entry);
                    }
                }
            }

            if recovered_any {
                state.generation = state.generation.saturating_add(1);
                self.inner.changed.notify_all();
            }
            quota_json
        };

        if let Some(ref rec) = proactive_exhaustion {
            self.notify_durable(&tenant, owner_user_id, Some(rec));
        }
        formatted_quota
    }

    /// Record success on one explicit scope (e.g. from external CLI or RPC sync).
    pub fn record_scope_success(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        scope: &SupplyScope,
        _now_ms: u64,
    ) {
        let tenant = normalize_tenant(tenant_id);
        let key = ScopeKey {
            tenant_id: tenant,
            owner_user_id,
            scope: scope.clone(),
        };
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.scopes.remove(&key).is_some() {
            state.generation = state.generation.saturating_add(1);
            self.inner.changed.notify_all();
        }
    }

    /// Ingest an external or cross-process [`SupplyObservation`] (operator reset,
    /// routing revision change, OAuth plan quota reading, or remote sync).
    pub fn ingest_observation(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        obs: SupplyObservation,
    ) -> usize {
        let tenant = normalize_tenant(tenant_id);
        match obs {
            SupplyObservation::Failure {
                scope,
                class,
                horizon,
                source,
                upstream_code,
                detail,
                persist_durable,
                observed_at_ms,
            } => usize::from(
                self.record_failure_inner(
                    &tenant,
                    owner_user_id,
                    scope,
                    class,
                    horizon,
                    source,
                    upstream_code,
                    detail,
                    None,
                    persist_durable,
                    observed_at_ms,
                )
                .is_some(),
            ),
            SupplyObservation::Success {
                scope,
                observed_at_ms,
            } => {
                self.record_scope_success(&tenant, owner_user_id, &scope, observed_at_ms);
                1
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
                let scope = SupplyScope::Credential {
                    provider_id,
                    credential_id,
                    account_id,
                };
                if !has_credits_override && used_percent >= 100.0 {
                    if let Some(reset_ms) = resets_at_ms.filter(|&ms| ms > observed_at_ms) {
                        let msg = detail.unwrap_or_else(|| {
                            format!("OAuth plan quota meter reported {used_percent:.0}% used.")
                        });
                        return usize::from(
                            self.record_failure_inner(
                                &tenant,
                                owner_user_id,
                                scope,
                                FailureClass::QuotaExhausted,
                                OutageHorizon::KnownResetAt {
                                    reset_at_ms: reset_ms,
                                    is_quota_window: true,
                                },
                                ObservationSource::OauthPlanQuotaApi,
                                Some("oauth_plan_quota_exhausted".to_owned()),
                                Some(msg),
                                Some(UpstreamQuotaSnapshot {
                                    max_used_percent: Some(used_percent),
                                    exhausted_reset_at_ms: Some(reset_ms),
                                    has_credits_override: false,
                                    primary: None,
                                    secondary: None,
                                }),
                                true,
                                observed_at_ms,
                            )
                            .is_some(),
                        );
                    }
                    0
                } else {
                    // Quota reading shows headroom (<100% or credits override):
                    // clear any stale quota exhaustion on this credential scope.
                    let key = ScopeKey {
                        tenant_id: tenant.clone(),
                        owner_user_id,
                        scope: scope.clone(),
                    };
                    let cleared = {
                        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                        let should_clear = state.scopes.get(&key).is_some_and(|e| {
                            e.status == ScopeHealthStatus::Exhausted
                                || e.failure_class == Some(FailureClass::QuotaExhausted)
                        });
                        if should_clear {
                            state.scopes.remove(&key);
                            state.generation = state.generation.saturating_add(1);
                            self.inner.changed.notify_all();
                        }
                        let tele_key = scope.canonical_id();
                        state.quota_telemetry.insert(
                            (tenant.clone(), owner_user_id, tele_key),
                            UpstreamQuotaSnapshot {
                                max_used_percent: Some(used_percent.clamp(0.0, 100.0)),
                                exhausted_reset_at_ms: None,
                                has_credits_override,
                                primary: None,
                                secondary: None,
                            },
                        );
                        should_clear
                    };
                    usize::from(cleared)
                }
            }
            SupplyObservation::OperatorReset {
                scope,
                legacy_supply_id,
                ..
            } => {
                let cleared = {
                    let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    let before = state.scopes.len();
                    if let Some(target_scope) = scope {
                        state.scopes.remove(&ScopeKey {
                            tenant_id: tenant.clone(),
                            owner_user_id,
                            scope: target_scope,
                        });
                    } else if let Some(ref legacy) = legacy_supply_id {
                        let trimmed = legacy.trim();
                        if trimmed.is_empty() {
                            state.scopes.retain(|k, _| {
                                k.tenant_id != tenant || k.owner_user_id != owner_user_id
                            });
                        } else {
                            state.scopes.retain(|k, _| {
                                if k.tenant_id != tenant || k.owner_user_id != owner_user_id {
                                    return true;
                                }
                                !scope_matches_legacy_id(&k.scope, trimmed)
                            });
                        }
                    } else {
                        state.scopes.retain(|k, _| {
                            k.tenant_id != tenant || k.owner_user_id != owner_user_id
                        });
                    }
                    let removed = before.saturating_sub(state.scopes.len());
                    if removed > 0 {
                        state.generation = state.generation.saturating_add(1);
                        self.inner.changed.notify_all();
                    }
                    removed
                };
                if cleared > 0 {
                    self.notify_durable(&tenant, owner_user_id, None);
                }
                cleared
            }
            SupplyObservation::ConfigRevisionAdvanced { new_revision, .. } => {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let prev = state
                    .owner_revisions
                    .entry((tenant.clone(), owner_user_id))
                    .or_insert(0);
                let advanced = new_revision > *prev;
                if advanced {
                    *prev = new_revision;
                }
                let before = state.scopes.len();
                state.scopes.retain(|k, entry| {
                    if k.tenant_id != tenant || k.owner_user_id != owner_user_id {
                        return true;
                    }
                    !matches!(
                        entry.horizon,
                        Some(OutageHorizon::UntilConfigChange { routing_revision })
                            if new_revision > routing_revision
                    )
                });
                let healed = before.saturating_sub(state.scopes.len());
                if healed > 0 || advanced {
                    state.generation = state.generation.saturating_add(1);
                    self.inner.changed.notify_all();
                }
                healed
            }
            SupplyObservation::SnapshotSync { records, .. } => {
                self.hydrate_from_records(&tenant, owner_user_id, &records, self.now_ms())
            }
        }
    }

    /// Hydrate v2 records deterministically (newer `updated_at_ms` or longer
    /// active reset window wins).
    pub fn hydrate_from_records(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        records: &[ScopeHealthRecord],
        now_ms: u64,
    ) -> usize {
        let tenant = normalize_tenant(tenant_id);
        let mut applied = 0usize;
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        for rec in records {
            if rec.status == ScopeHealthStatus::Healthy {
                continue;
            }
            if let Some(until) = rec.unavailable_until_ms {
                if until <= now_ms {
                    continue;
                }
            }
            let key = ScopeKey {
                tenant_id: tenant.clone(),
                owner_user_id,
                scope: rec.scope.clone(),
            };
            let should_apply = match state.scopes.get(&key) {
                None => true,
                Some(existing) => {
                    rec.updated_at_ms > existing.updated_at_ms
                        || (rec.updated_at_ms == existing.updated_at_ms
                            && rec
                                .unavailable_until_ms
                                .zip(existing.unavailable_until_ms)
                                .is_some_and(|(incoming, current)| incoming > current))
                }
            };
            if should_apply {
                state.scopes.insert(key, ScopeEntry::from_record(rec));
                applied += 1;
            }
        }
        applied
    }

    /// Backward-compatible hydration from legacy `resource_supply_health.v1`
    /// (`cred:...`, `opencode:...`, etc.) entries.
    pub fn hydrate_from_legacy_v1_entries(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        entries: &[LegacyLedgerEntry],
        now_ms: u64,
    ) -> usize {
        let mut records = Vec::new();
        for item in entries {
            let Some(scope) = parse_legacy_supply_id(&item.supply_id) else {
                continue;
            };
            let until_ms = item
                .cooled_until_ms
                .and_then(|ms| u64::try_from(ms).ok())
                .filter(|&ms| ms > now_ms);
            let (status, failure_class, horizon) = match item.status.as_str() {
                "exhausted" => {
                    let Some(until) = until_ms else {
                        continue;
                    };
                    (
                        ScopeHealthStatus::Exhausted,
                        Some(FailureClass::QuotaExhausted),
                        Some(OutageHorizon::KnownResetAt {
                            reset_at_ms: until,
                            is_quota_window: true,
                        }),
                    )
                }
                "cooled" => {
                    let Some(until) = until_ms else {
                        continue;
                    };
                    (
                        ScopeHealthStatus::Cooling,
                        Some(FailureClass::RateLimitBurst),
                        Some(OutageHorizon::KnownResetAt {
                            reset_at_ms: until,
                            is_quota_window: false,
                        }),
                    )
                }
                "evicted" => (
                    ScopeHealthStatus::NeedsAttention,
                    Some(FailureClass::ModelUnsupported),
                    Some(OutageHorizon::UntilConfigChange {
                        routing_revision: 0,
                    }),
                ),
                "attention" => (
                    ScopeHealthStatus::NeedsAttention,
                    Some(FailureClass::AuthInvalid),
                    Some(OutageHorizon::UntilConfigChange {
                        routing_revision: 0,
                    }),
                ),
                _ => continue,
            };
            records.push(ScopeHealthRecord {
                scope,
                status,
                failure_class,
                horizon,
                unavailable_until_ms: until_ms,
                routing_revision_at_failure: matches!(
                    horizon,
                    Some(OutageHorizon::UntilConfigChange { .. })
                )
                .then_some(0),
                consecutive_failures: item.consecutive_failures.max(1),
                source: ObservationSource::LiveHttp,
                upstream_code: None,
                detail: item.detail.clone(),
                last_failure_at_ms: item.last_failure_at_ms.and_then(|v| u64::try_from(v).ok()),
                last_success_at_ms: item.last_success_at_ms.and_then(|v| u64::try_from(v).ok()),
                updated_at_ms: u64::try_from(item.updated_at_ms).unwrap_or(now_ms),
            });
        }
        self.hydrate_from_records(tenant_id, owner_user_id, &records, now_ms)
    }

    /// Export all active (unexpired, unhealed) live + durable records for
    /// `(tenant_id, owner_user_id)` for Resource Hub / `tofu doctor` / RPC sync.
    pub fn export_snapshot(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> Vec<ScopeHealthRecord> {
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        let mut out: Vec<ScopeHealthRecord> = state
            .scopes
            .iter()
            .filter(|(k, _)| k.tenant_id == tenant && k.owner_user_id == owner_user_id)
            .filter_map(|(k, entry)| {
                if matches!(
                    evaluate_entry(entry, effective_rev, now_ms),
                    ScopeAvailability::Healthy
                ) {
                    return None;
                }
                Some(entry.to_record(&k.scope))
            })
            .collect();
        out.sort_by_key(|a| a.scope.canonical_id());
        out
    }

    /// Export a durable [`SupplyHealthLedgerV2`] containing only durable active
    /// records (quota exhaustion, auth/model/region faults, >120s rate limits).
    pub fn export_durable_ledger_v2(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> SupplyHealthLedgerV2 {
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        let mut records: Vec<ScopeHealthRecord> = state
            .scopes
            .iter()
            .filter(|(k, _)| k.tenant_id == tenant && k.owner_user_id == owner_user_id)
            .filter_map(|(k, entry)| {
                if !entry.is_durable(now_ms)
                    || matches!(
                        evaluate_entry(entry, effective_rev, now_ms),
                        ScopeAvailability::Healthy
                    )
                {
                    return None;
                }
                Some(entry.to_record(&k.scope))
            })
            .collect();
        records.sort_by_key(|a| a.scope.canonical_id());
        SupplyHealthLedgerV2 {
            schema: LEDGER_V2_SCHEMA.to_owned(),
            owner_user_id,
            tenant_id: tenant,
            records,
            updated_at_ms: now_ms,
        }
    }

    /// Project current active incidents directly into `tofu_model_routing`'s
    /// [`HealthTable`] for candidate compilation (`traversal.rs`) with zero
    /// manual translation drift.
    pub fn to_routing_health_table(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> HealthTable {
        let mut table = HealthTable::new(1024, 3600.0);
        self.merge_into_health_table(
            &mut table,
            tenant_id,
            owner_user_id,
            current_routing_revision,
            now_ms,
        );
        table
    }

    /// Merge all active incidents for `(tenant_id, owner_user_id)` into an
    /// existing [`HealthTable`].
    pub fn merge_into_health_table(
        &self,
        table: &mut HealthTable,
        tenant_id: &str,
        owner_user_id: u64,
        current_routing_revision: u64,
        now_ms: u64,
    ) {
        let now_s = (now_ms as f64) / 1000.0;
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        for (k, entry) in &state.scopes {
            if k.tenant_id != tenant || k.owner_user_id != owner_user_id {
                continue;
            }
            let ScopeAvailability::Unavailable {
                wake_at_ms, detail, ..
            } = evaluate_entry(entry, effective_rev, now_ms)
            else {
                continue;
            };
            let until_s = match wake_at_ms {
                Some(ms) => (ms as f64) / 1000.0,
                // NeedsAttention / UntilConfigChange stays unavailable until config changes.
                None => now_s + 86_400.0 * 365.0,
            };
            let reason = detail
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| entry.failure_class.map(FailureClass::as_str))
                .unwrap_or("unavailable");
            match &k.scope {
                SupplyScope::Credential {
                    provider_id,
                    credential_id,
                    account_id,
                } => {
                    let is_multi_account_oauth =
                        provider_id.starts_with("oauth_") && !account_id.is_empty();
                    if !credential_id.is_empty() && !is_multi_account_oauth {
                        table.record_unavailable_until(
                            HealthTarget::new("credential", credential_id.as_str(), ""),
                            reason,
                            until_s,
                            now_s,
                        );
                    }
                    if !account_id.is_empty() && !provider_id.is_empty() {
                        table.record_unavailable_until(
                            HealthTarget::new(
                                "subscription_account",
                                account_id.as_str(),
                                provider_id.as_str(),
                            ),
                            reason,
                            until_s,
                            now_s,
                        );
                    }
                }
                SupplyScope::Connection { connection_id, .. } if !connection_id.is_empty() => {
                    table.record_unavailable_until(
                        HealthTarget::new("connection", connection_id.as_str(), ""),
                        reason,
                        until_s,
                        now_s,
                    );
                }
                SupplyScope::Deployment { deployment_id, .. } if !deployment_id.is_empty() => {
                    table.record_unavailable_until(
                        HealthTarget::new("deployment", deployment_id.as_str(), ""),
                        reason,
                        until_s,
                        now_s,
                    );
                }
                SupplyScope::ProviderModel {
                    provider_id,
                    logical_model_id,
                } => {
                    table.record_unavailable_until(
                        HealthTarget::new(
                            "provider_model",
                            logical_model_id.as_str(),
                            provider_id.as_str(),
                        ),
                        reason,
                        until_s,
                        now_s,
                    );
                }
                _ => {}
            }
        }
    }

    /// Query the latest observed utilization percentage (`0.0..=100.0`) for a
    /// credential or endpoint (used by `SupplyBroker` to prefer accounts with
    /// more remaining quota headroom when breaking ties).
    pub fn observed_used_percent(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        scope_or_endpoint_key: &str,
    ) -> Option<f64> {
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .quota_telemetry
            .get(&(tenant, owner_user_id, scope_or_endpoint_key.to_owned()))
            .and_then(|q| q.max_used_percent)
    }

    pub fn sticky_endpoint(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        lineage_model_key: &str,
    ) -> Option<String> {
        let tenant = normalize_tenant(tenant_id);
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lineage_affinity
            .get(&(tenant, owner_user_id, lineage_model_key.to_owned()))
            .cloned()
    }

    pub fn codex_turn_state(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        lineage: &str,
        endpoint_key: &str,
    ) -> Option<String> {
        let tenant = normalize_tenant(tenant_id);
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .codex_turn_states
            .get(&(
                tenant,
                owner_user_id,
                lineage.to_owned(),
                endpoint_key.to_owned(),
            ))
            .cloned()
    }

    /// Block interruptibly until either `generation` advances (a route recovered,
    /// an operator reset health, or routing config changed), `deadline_ms`
    /// arrives, or `is_cancelled()` returns `true`.
    pub fn wait_for_change_or_deadline(
        &self,
        since_generation: u64,
        deadline_ms: u64,
        is_cancelled: impl Fn() -> bool,
    ) -> WaitOutcome {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if is_cancelled() {
                return WaitOutcome::Cancelled;
            }
            if state.generation != since_generation {
                return WaitOutcome::HealthChanged;
            }
            let now = self.now_ms();
            if now >= deadline_ms {
                return WaitOutcome::DeadlineReached;
            }
            let remaining_ms = deadline_ms.saturating_sub(now);
            // Poll cancel token cleanly in small slices while still waking
            // instantaneously on Condvar notification.
            let slice = Duration::from_millis(remaining_ms.min(200));
            let (guard, _) = self
                .inner
                .changed
                .wait_timeout(state, slice)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }

    fn notify_durable(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        record: Option<&ScopeHealthRecord>,
    ) {
        let obs = self
            .inner
            .durable_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(callback) = obs {
            callback(tenant_id, owner_user_id, record);
        }
    }

    /// Summarize all active credential cooldowns (`cred:...`) for compatibility
    /// with existing resource brief and circuit-breaker inspection APIs.
    pub fn active_credential_incidents(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        current_routing_revision: u64,
        now_ms: u64,
    ) -> Vec<(String, u64, bool, String)> {
        let tenant = normalize_tenant(tenant_id);
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let effective_rev =
            effective_revision(&state, &tenant, owner_user_id, current_routing_revision);
        let mut out = Vec::new();
        for (k, entry) in &state.scopes {
            if k.tenant_id != tenant || k.owner_user_id != owner_user_id {
                continue;
            }
            if !matches!(k.scope, SupplyScope::Credential { .. }) {
                continue;
            }
            let ScopeAvailability::Unavailable {
                status,
                wake_at_ms,
                detail,
                ..
            } = evaluate_entry(entry, effective_rev, now_ms)
            else {
                continue;
            };
            let reset_ms = wake_at_ms.unwrap_or(u64::MAX);
            out.push((
                k.scope.canonical_id(),
                reset_ms,
                status == ScopeHealthStatus::Exhausted,
                detail.unwrap_or_default(),
            ));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Merge records from a remote snapshot (e.g. `tofu-engine` live state) with
    /// a local snapshot deterministically, deduplicated by canonical scope ID.
    pub fn merge_snapshots(
        primary: &[ScopeHealthRecord],
        secondary: &[ScopeHealthRecord],
    ) -> Vec<ScopeHealthRecord> {
        let mut merged: BTreeMap<String, ScopeHealthRecord> = BTreeMap::new();
        for rec in primary.iter().chain(secondary.iter()) {
            let key = rec.scope.canonical_id();
            let replace = match merged.get(&key) {
                None => true,
                Some(existing) => {
                    rec.updated_at_ms > existing.updated_at_ms
                        || (rec.updated_at_ms == existing.updated_at_ms
                            && rec
                                .unavailable_until_ms
                                .zip(existing.unavailable_until_ms)
                                .is_some_and(|(a, b)| a > b))
                }
            };
            if replace {
                merged.insert(key, rec.clone());
            }
        }
        merged.into_values().collect()
    }
}

fn normalize_tenant(tenant_id: &str) -> String {
    tenant_id.trim().to_owned()
}

fn effective_revision(
    state: &AuthorityState,
    tenant: &str,
    owner_user_id: u64,
    caller_revision: u64,
) -> u64 {
    let recorded = state
        .owner_revisions
        .get(&(tenant.to_owned(), owner_user_id))
        .copied()
        .unwrap_or(0);
    caller_revision.max(recorded)
}

fn evaluate_entry(
    entry: &ScopeEntry,
    current_routing_revision: u64,
    now_ms: u64,
) -> ScopeAvailability {
    if entry.status == ScopeHealthStatus::Healthy {
        return ScopeAvailability::Healthy;
    }
    if let Some(OutageHorizon::UntilConfigChange { routing_revision }) = entry.horizon {
        if current_routing_revision > routing_revision {
            return ScopeAvailability::Healthy;
        }
        return ScopeAvailability::Unavailable {
            status: ScopeHealthStatus::NeedsAttention,
            failure_class: entry.failure_class,
            wake_at_ms: None,
            detail: entry.detail.clone(),
            probing_in_flight: false,
        };
    }
    if entry.active_probe_token.is_some() {
        return ScopeAvailability::Unavailable {
            status: ScopeHealthStatus::HalfOpenProbing,
            failure_class: entry.failure_class,
            wake_at_ms: Some(now_ms.saturating_add(1_000)),
            detail: entry.detail.clone(),
            probing_in_flight: true,
        };
    }
    if let Some(until) = entry.unavailable_until_ms {
        if now_ms < until {
            return ScopeAvailability::Unavailable {
                status: entry.status,
                failure_class: entry.failure_class,
                wake_at_ms: Some(until),
                detail: entry.detail.clone(),
                probing_in_flight: false,
            };
        }
        return ScopeAvailability::HalfOpenReady;
    }
    ScopeAvailability::Unavailable {
        status: entry.status,
        failure_class: entry.failure_class,
        wake_at_ms: None,
        detail: entry.detail.clone(),
        probing_in_flight: false,
    }
}

fn evaluate_scopes_locked(
    state: &AuthorityState,
    tenant: &str,
    owner_user_id: u64,
    scopes: &[SupplyScope],
    effective_rev: u64,
    now_ms: u64,
) -> RouteAvailability {
    let mut ready_scopes = Vec::new();
    let mut worst_unavailable: Option<(
        SupplyScope,
        ScopeHealthStatus,
        Option<FailureClass>,
        Option<u64>,
        Option<String>,
        bool,
    )> = None;

    for scope in scopes {
        let key = ScopeKey {
            tenant_id: tenant.to_owned(),
            owner_user_id,
            scope: scope.clone(),
        };
        let Some(entry) = state.scopes.get(&key) else {
            continue;
        };
        match evaluate_entry(entry, effective_rev, now_ms) {
            ScopeAvailability::Healthy => {}
            ScopeAvailability::HalfOpenReady => ready_scopes.push(scope.clone()),
            ScopeAvailability::Unavailable {
                status,
                failure_class,
                wake_at_ms,
                detail,
                probing_in_flight,
            } => {
                // Among multiple unavailable scopes governing the SAME route,
                // the route cannot wake until ALL of them clear (so `None`
                // [NeedsAttention] dominates finite timestamps, and larger
                // timestamps dominate smaller ones).
                let replace = match &worst_unavailable {
                    None => true,
                    Some((_, _, _, prev_wake, _, _)) => match (prev_wake, wake_at_ms) {
                        (None, _) => false,
                        (Some(_), None) => true,
                        (Some(prev), Some(curr)) => curr > *prev,
                    },
                };
                if replace {
                    worst_unavailable = Some((
                        scope.clone(),
                        status,
                        failure_class,
                        wake_at_ms,
                        detail,
                        probing_in_flight,
                    ));
                }
            }
        }
    }

    if let Some((
        blocking_scope,
        status,
        failure_class,
        earliest_wake_at_ms,
        detail,
        probing_in_flight,
    )) = worst_unavailable
    {
        RouteAvailability::Unavailable {
            blocking_scope,
            status,
            failure_class,
            earliest_wake_at_ms,
            detail,
            probing_in_flight,
        }
    } else if !ready_scopes.is_empty() {
        RouteAvailability::HalfOpenReady {
            scopes: ready_scopes,
        }
    } else {
        RouteAvailability::Healthy
    }
}

/// Parse a legacy `resource_supply_health.v1` string ID into a typed [`SupplyScope`].
pub fn parse_legacy_supply_id(supply_id: &str) -> Option<SupplyScope> {
    let trimmed = supply_id.trim();
    if let Some(rest) = trimmed.strip_prefix("cred:") {
        let (provider, tail) = if let Some(after_cli) = rest.strip_prefix("local_cli:") {
            let (cli_name, tail) = after_cli.split_once(':')?;
            if cli_name.is_empty() {
                return None;
            }
            (&rest[.."local_cli:".len() + cli_name.len()], tail)
        } else {
            let (provider, tail) = rest.split_once(':')?;
            if provider.is_empty() {
                return None;
            }
            (provider, tail)
        };
        let (cred_id, acct_id) = tail.split_once(':').unwrap_or((tail, ""));
        return Some(SupplyScope::Credential {
            provider_id: provider.to_owned(),
            credential_id: cred_id.to_owned(),
            account_id: acct_id.to_owned(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("ext:") {
        let mut parts = rest.splitn(3, ':');
        let runtime = parts.next()?.trim();
        let subscription = parts.next()?.trim();
        let model_id = parts.next()?.trim();
        if runtime.is_empty() || subscription.is_empty() {
            return None;
        }
        return Some(SupplyScope::ExternalRuntime {
            runtime: runtime.to_owned(),
            subscription: subscription.to_owned(),
            model_id: model_id.to_owned(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("opencode:") {
        return Some(SupplyScope::ExternalRuntime {
            runtime: "acp".to_owned(),
            subscription: "opencode".to_owned(),
            model_id: rest.trim().to_owned(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("antigravity:") {
        return Some(SupplyScope::ExternalRuntime {
            runtime: "acp".to_owned(),
            subscription: "antigravity".to_owned(),
            model_id: rest.trim().to_owned(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("dep:") {
        let mut parts = rest.splitn(3, ':');
        let provider_id = parts.next()?.trim();
        let connection_id = parts.next()?.trim();
        let deployment_id = parts.next()?.trim();
        if provider_id.is_empty() {
            return None;
        }
        return Some(SupplyScope::Deployment {
            provider_id: provider_id.to_owned(),
            connection_id: connection_id.to_owned(),
            deployment_id: deployment_id.to_owned(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("conn:") {
        let (provider_id, connection_id) = rest.split_once(':')?;
        if provider_id.is_empty() {
            return None;
        }
        return Some(SupplyScope::Connection {
            provider_id: provider_id.to_owned(),
            connection_id: connection_id.to_owned(),
        });
    }
    if let Some(rest) = trimmed.strip_prefix("pmodel:") {
        let (provider_id, logical_model_id) = rest.split_once(':')?;
        if provider_id.is_empty() || logical_model_id.is_empty() {
            return None;
        }
        return Some(SupplyScope::ProviderModel {
            provider_id: provider_id.to_owned(),
            logical_model_id: logical_model_id.to_owned(),
        });
    }
    None
}

fn scope_matches_legacy_id(scope: &SupplyScope, legacy_id: &str) -> bool {
    if scope.canonical_id() == legacy_id {
        return true;
    }
    if let Some(parsed) = parse_legacy_supply_id(legacy_id) {
        if &parsed == scope {
            return true;
        }
    }
    // Resetting `provider:<pid>` clears all scopes belonging to that provider.
    if let Some(pid) = legacy_id.strip_prefix("provider:") {
        return scope.provider_id() == pid.trim();
    }
    if let Some(sub) = legacy_id.strip_prefix("sub:") {
        let trimmed = sub.trim();
        let pid = scope.provider_id();
        return pid == trimmed || pid == format!("oauth_{trimmed}");
    }
    false
}

fn format_window(w: &UpstreamQuotaWindow, prev: Option<&UpstreamQuotaWindow>) -> Value {
    let delta = prev.map(|p| ((w.used_percent - p.used_percent) * 100.0).round() / 100.0);
    json!({
        "windowMinutes": w.window_minutes,
        "usedPercent": w.used_percent,
        "resetAtMs": w.reset_at_ms,
        "deltaUsedPercent": delta,
    })
}

fn format_quota_telemetry(
    curr: &UpstreamQuotaSnapshot,
    prev: Option<&UpstreamQuotaSnapshot>,
) -> Value {
    json!({
        "maxUsedPercent": curr.max_used_percent,
        "exhaustedResetAtMs": curr.exhausted_reset_at_ms,
        "hasCreditsOverride": curr.has_credits_override,
        "primary": curr.primary.as_ref().map(|w| format_window(w, prev.and_then(|p| p.primary.as_ref()))),
        "secondary": curr.secondary.as_ref().map(|w| format_window(w, prev.and_then(|p| p.secondary.as_ref()))),
    })
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn make_clock(initial: u64) -> (Arc<AtomicU64>, Arc<dyn Fn() -> u64 + Send + Sync>) {
        let now = Arc::new(AtomicU64::new(initial));
        let cloned = Arc::clone(&now);
        (now, Arc::new(move || cloned.load(Ordering::SeqCst)))
    }

    fn sample_route(cred: &str, acct: &str, model: &str, conn: &str) -> RouteIdentity {
        RouteIdentity {
            provider_id: "oauth_codex".into(),
            connection_id: conn.into(),
            deployment_id: format!("dep-{model}"),
            credential_id: cred.into(),
            account_id: acct.into(),
            logical_model_id: model.into(),
            wire_model_id: model.into(),
            routing_revision: 5,
            external_runtime: None,
            is_codex_chatgpt_account: true,
        }
    }

    #[test]
    fn blast_radius_scopes_isolate_sibling_accounts_connections_and_owners() {
        let (now, clock) = make_clock(1_800_000_000_000);
        let auth = SupplyHealthAuthority::with_clock(clock);
        let acct_a = sample_route("cred-shared", "acct-a", "gpt-5.4", "conn-1");
        let acct_b = sample_route("cred-shared", "acct-b", "gpt-5.4", "conn-1");
        let acct_a_other_model = sample_route("cred-shared", "acct-a", "gpt-5.4-mini", "conn-1");

        // Quota exhaustion on acct-a blocks ALL models on acct-a, leaves acct-b
        // and other owners completely healthy!
        let verdict = FailureVerdict {
            class: FailureClass::QuotaExhausted,
            scope: acct_a.credential_scope(),
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: now.load(Ordering::SeqCst) + 3_600_000,
                is_quota_window: true,
            },
            persist_durable: true,
            upstream_code: Some("insufficient_quota".into()),
            reset_at_ms: Some(now.load(Ordering::SeqCst) + 3_600_000),
            quota_snapshot: None,
            detail: "5h window reached".into(),
        };
        auth.record_verdict(
            "t1",
            7,
            &verdict,
            ObservationSource::LiveHttp,
            now.load(Ordering::SeqCst),
        );

        assert!(!auth
            .evaluate_route("t1", 7, &acct_a, 5, now.load(Ordering::SeqCst))
            .is_admissible());
        assert!(!auth
            .evaluate_route("t1", 7, &acct_a_other_model, 5, now.load(Ordering::SeqCst))
            .is_admissible());
        assert_eq!(
            auth.evaluate_route("t1", 7, &acct_b, 5, now.load(Ordering::SeqCst)),
            RouteAvailability::Healthy
        );
        // Different owner or different tenant is fully isolated.
        assert_eq!(
            auth.evaluate_route("t1", 8, &acct_a, 5, now.load(Ordering::SeqCst)),
            RouteAvailability::Healthy
        );
        assert_eq!(
            auth.evaluate_route("t2", 7, &acct_a, 5, now.load(Ordering::SeqCst)),
            RouteAvailability::Healthy
        );
    }

    #[test]
    fn single_flight_half_open_prevents_thundering_herd_and_releases_on_drop() {
        let (now, clock) = make_clock(1_800_000_000_000);
        let auth = SupplyHealthAuthority::with_clock(clock);
        let route = sample_route("cred-1", "acct-1", "gpt-5.4", "conn-1");

        let verdict = FailureVerdict {
            class: FailureClass::RateLimitBurst,
            scope: route.deployment_scope(),
            horizon: OutageHorizon::TransientBackoff,
            persist_durable: false,
            upstream_code: None,
            reset_at_ms: None,
            quota_snapshot: None,
            detail: "429 burst".into(),
        };
        let t0 = now.load(Ordering::SeqCst);
        auth.record_verdict("t1", 7, &verdict, ObservationSource::LiveHttp, t0);

        // Cooling for first ladder step (5_000ms).
        assert!(matches!(
            auth.try_acquire_probe("t1", 7, &route, 5, t0 + 4_999),
            ProbeAcquireResult::Unavailable {
                status: ScopeHealthStatus::Cooling,
                earliest_wake_at_ms: Some(wake),
                ..
            } if wake == t0 + 5_000
        ));

        // After 5s: first caller acquires exclusive probe lease.
        let t1 = t0 + 5_000;
        let lease = match auth.try_acquire_probe("t1", 7, &route, 5, t1) {
            ProbeAcquireResult::Acquired(l) => l,
            other => panic!("expected Acquired, got {other:?}"),
        };

        // Concurrent caller sees HalfOpenProbing (Unavailable) and routes around!
        assert!(matches!(
            auth.try_acquire_probe("t1", 7, &route, 5, t1),
            ProbeAcquireResult::Unavailable {
                status: ScopeHealthStatus::HalfOpenProbing,
                probing_in_flight: true,
                ..
            }
        ));

        // Dropping the lease without commit (e.g. cancelled Turn) releases the lock!
        let gen_before = auth.generation();
        drop(lease);
        assert!(auth.generation() > gen_before);
        let lease2 = match auth.try_acquire_probe("t1", 7, &route, 5, t1) {
            ProbeAcquireResult::Acquired(l) => l,
            other => panic!("expected second Acquired after drop, got {other:?}"),
        };

        // Probe succeeds -> scope becomes Healthy and commits cleanly.
        auth.record_route_success(
            "t1",
            7,
            &route,
            "ep-1",
            "lin-1",
            "lin-1:gpt-5.4",
            true,
            &UpstreamResponseMeta::default(),
            t1 + 100,
        );
        lease2.commit();
        assert_eq!(
            auth.evaluate_route("t1", 7, &route, 5, t1 + 100),
            RouteAvailability::Healthy
        );
    }

    #[test]
    fn until_config_change_auto_heals_when_routing_revision_advances() {
        let (now, clock) = make_clock(1_800_000_000_000);
        let auth = SupplyHealthAuthority::with_clock(clock);
        let route = sample_route("cred-bad", "acct-1", "gpt-5.4", "conn-1");
        let t0 = now.load(Ordering::SeqCst);

        let verdict = FailureVerdict {
            class: FailureClass::AuthInvalid,
            scope: route.credential_scope(),
            horizon: OutageHorizon::UntilConfigChange {
                routing_revision: 5,
            },
            persist_durable: true,
            upstream_code: Some("invalid_api_key".into()),
            reset_at_ms: None,
            quota_snapshot: None,
            detail: "bad api key".into(),
        };
        auth.record_verdict("t1", 7, &verdict, ObservationSource::LiveHttp, t0);

        // Revision 5: unavailable with NeedsAttention.
        assert!(matches!(
            auth.evaluate_route("t1", 7, &route, 5, t0 + 1000),
            RouteAvailability::Unavailable {
                status: ScopeHealthStatus::NeedsAttention,
                earliest_wake_at_ms: None,
                ..
            }
        ));

        // User saves new key -> revision advances to 6 -> immediately healthy!
        let healed = auth.ingest_observation(
            "t1",
            7,
            SupplyObservation::ConfigRevisionAdvanced {
                new_revision: 6,
                observed_at_ms: t0 + 2000,
            },
        );
        assert_eq!(healed, 1);
        assert_eq!(
            auth.evaluate_route("t1", 7, &route, 6, t0 + 2000),
            RouteAvailability::Healthy
        );
    }

    #[test]
    fn oauth_plan_quota_and_proactive_header_exhaustion_sync_and_reset_cleanly() {
        let (now, clock) = make_clock(1_800_000_000_000);
        let auth = SupplyHealthAuthority::with_clock(clock);
        let route = sample_route("cred-codex", "acct-a", "gpt-5.4", "conn-1");
        let t0 = now.load(Ordering::SeqCst);
        let reset_at = t0 + 18_000_000;

        // OAuth quota API reports 100% used -> immediately blocks routing!
        auth.ingest_observation(
            "t1",
            7,
            SupplyObservation::OAuthPlanQuota {
                provider_id: "oauth_codex".into(),
                credential_id: "cred-codex".into(),
                account_id: "acct-a".into(),
                used_percent: 100.0,
                resets_at_ms: Some(reset_at),
                has_credits_override: false,
                detail: Some("5h window exhausted".into()),
                observed_at_ms: t0,
            },
        );
        assert!(matches!(
            auth.evaluate_route("t1", 7, &route, 5, t0 + 1000),
            RouteAvailability::Unavailable {
                status: ScopeHealthStatus::Exhausted,
                earliest_wake_at_ms: Some(w),
                ..
            } if w == reset_at
        ));

        // Projects cleanly into routing HealthTable without polluting sibling account.
        let htable = auth.to_routing_health_table("t1", 7, 5, t0 + 1000);
        assert!(htable.target_unavailable(
            &HealthTarget::new("subscription_account", "acct-a", "oauth_codex"),
            ((t0 + 1000) as f64) / 1000.0
        ));
        assert!(!htable.target_unavailable(
            &HealthTarget::new("subscription_account", "acct-b", "oauth_codex"),
            ((t0 + 1000) as f64) / 1000.0
        ));

        // Operator reset via legacy supply ID clears it immediately.
        let cleared = auth.ingest_observation(
            "t1",
            7,
            SupplyObservation::OperatorReset {
                scope: None,
                legacy_supply_id: Some("cred:oauth_codex:cred-codex:acct-a".into()),
                observed_at_ms: t0 + 2000,
            },
        );
        assert_eq!(cleared, 1);
        assert_eq!(
            auth.evaluate_route("t1", 7, &route, 5, t0 + 2000),
            RouteAvailability::Healthy
        );
    }

    #[test]
    fn legacy_v1_hydration_and_v2_ledger_export_preserve_exact_resets() {
        let (now, clock) = make_clock(1_800_000_000_000);
        let auth = SupplyHealthAuthority::with_clock(clock);
        let t0 = now.load(Ordering::SeqCst);
        let future = (t0 + 86_400_000) as i64;

        let applied = auth.hydrate_from_legacy_v1_entries(
            "t1",
            7,
            &[
                LegacyLedgerEntry {
                    supply_id: "cred:bailian:c1:a1".into(),
                    status: "exhausted".into(),
                    failure_class: Some("quota_exhausted".into()),
                    detail: Some("monthly quota exhausted".into()),
                    consecutive_failures: 2,
                    cooled_until_ms: Some(future),
                    last_failure_at_ms: Some(t0 as i64),
                    last_success_at_ms: None,
                    updated_at_ms: t0 as i64,
                },
                LegacyLedgerEntry {
                    supply_id: "opencode:opencode/qwen-free".into(),
                    status: "cooled".into(),
                    failure_class: Some("rate_limited".into()),
                    detail: Some("burst".into()),
                    consecutive_failures: 1,
                    cooled_until_ms: Some((t0 + 600_000) as i64),
                    last_failure_at_ms: Some(t0 as i64),
                    last_success_at_ms: None,
                    updated_at_ms: t0 as i64,
                },
            ],
            t0,
        );
        assert_eq!(applied, 2);

        let ledger = auth.export_durable_ledger_v2("t1", 7, 1, t0 + 1000);
        assert_eq!(ledger.records.len(), 2);
        assert!(ledger
            .records
            .iter()
            .any(|r| r.scope.canonical_id() == "cred:bailian:c1:a1"));
        assert!(ledger
            .records
            .iter()
            .any(|r| r.scope.canonical_id() == "ext:acp:opencode:opencode/qwen-free"));
    }

    #[test]
    fn earliest_known_recovery_returns_minimum_upstream_reset_and_ignores_transient_backoff() {
        let (now, clock) = make_clock(1_900_000_000_000);
        let auth = SupplyHealthAuthority::with_clock(clock);
        let t0 = now.load(Ordering::SeqCst);

        // TransientBackoff alone must NOT produce an authoritative known recovery timestamp.
        auth.ingest_observation(
            "t1",
            9,
            SupplyObservation::Failure {
                scope: SupplyScope::ProviderModel {
                    provider_id: "p1".into(),
                    logical_model_id: "m1".into(),
                },
                class: FailureClass::RateLimitBurst,
                horizon: OutageHorizon::TransientBackoff,
                source: ObservationSource::LiveHttp,
                upstream_code: Some("429".into()),
                detail: Some("burst".into()),
                persist_durable: false,
                observed_at_ms: t0,
            },
        );
        assert_eq!(auth.earliest_known_recovery_ms("t1", 9, t0), None);

        // Two KnownResetAt windows: returns the earliest one.
        let reset_later = t0 + 7_200_000;
        let reset_sooner = t0 + 1_800_000;
        auth.ingest_observation(
            "t1",
            9,
            SupplyObservation::Failure {
                scope: SupplyScope::Credential {
                    provider_id: "codex".into(),
                    credential_id: "c1".into(),
                    account_id: "a1".into(),
                },
                class: FailureClass::QuotaExhausted,
                horizon: OutageHorizon::KnownResetAt {
                    reset_at_ms: reset_later,
                    is_quota_window: true,
                },
                source: ObservationSource::OauthPlanQuotaApi,
                upstream_code: None,
                detail: Some("5h window".into()),
                persist_durable: true,
                observed_at_ms: t0,
            },
        );
        auth.ingest_observation(
            "t1",
            9,
            SupplyObservation::Failure {
                scope: SupplyScope::Credential {
                    provider_id: "claude".into(),
                    credential_id: "c2".into(),
                    account_id: "a2".into(),
                },
                class: FailureClass::QuotaExhausted,
                horizon: OutageHorizon::KnownResetAt {
                    reset_at_ms: reset_sooner,
                    is_quota_window: true,
                },
                source: ObservationSource::LiveHttp,
                upstream_code: Some("429".into()),
                detail: Some("30m reset".into()),
                persist_durable: true,
                observed_at_ms: t0,
            },
        );
        assert_eq!(
            auth.earliest_known_recovery_ms("t1", 9, t0),
            Some(reset_sooner)
        );
        assert_eq!(
            auth.earliest_known_recovery_ms("t1", 9, reset_sooner + 1),
            Some(reset_later)
        );

        // Advancing routing revision updates revision and bumps generation for waiters.
        let gen_before = auth.generation();
        auth.ingest_observation(
            "t1",
            9,
            SupplyObservation::ConfigRevisionAdvanced {
                new_revision: 5,
                observed_at_ms: t0 + 500,
            },
        );
        assert_eq!(auth.routing_revision("t1", 9), 5);
        assert!(auth.generation() > gen_before);
    }
}
