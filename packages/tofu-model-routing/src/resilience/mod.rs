//! Unified supply resilience authority: single failure/observation classifier,
//! owner-scoped L1/L2 health authority with Single-Flight Half-Open probing,
//! and zero-hyperparameter dynamic failover planner.
//!
//! Contract: `contracts/supply_resilience_v1.schema.json`
//! Generated DTOs: `tofu_contracts::generated_supply_resilience`.

pub mod authority;
pub mod classify;
pub mod planner;

pub use authority::{
    DurableScopeObserver, LegacyLedgerEntry, ProbeAcquireResult, ProbeLease, RouteAvailability,
    ScopeAvailability, SupplyHealthAuthority, WaitOutcome,
};
pub use classify::{
    classify_supply_signal, is_context_overflow_detail, is_geo_blocked_detail,
    is_model_unsupported_detail, is_quota_exhausted_any_status,
    is_rate_limit_or_overload_any_status, FailureVerdict, RawFailureSignal, RouteIdentity,
};
pub use planner::{
    plan_next_dispatch, select_larger_context_model, CandidateSlot, DispatchDecision,
    FailoverPolicy, RequestRequirements,
};
pub use tofu_contracts::generated_supply_resilience::{
    FailoverLadder, FailureClass, ObservationSource, OutageHorizon, ScopeHealthRecord,
    ScopeHealthStatus, SupplyHealthLedgerV2, SupplyObservation, SupplyScope, SupplyWaitPayload,
    TriedRouteReceipt, CONTRACT_ID, CONTRACT_VERSION, LEDGER_V2_NAMESPACE, LEDGER_V2_SCHEMA,
};

/// Default single-user tenant partition identifier (TODO(enterprise): replace
/// with explicit authenticated tenant partition at every handler seam).
pub const DEFAULT_TENANT_ID: &str = "default";

/// Shared ToFu failure cooldown ladder (`docs/modules/remote_execution.md`,
/// `packages/tofu-resource-fabric/src/supply.rs`), reused whenever upstream
/// omits an explicit `Retry-After` or reset timestamp. Zero new tuning knobs.
pub const SHARED_BACKOFF_LADDER_MS: [u64; 5] = [5_000, 15_000, 30_000, 60_000, 120_000];

/// Ceiling of [`SHARED_BACKOFF_LADDER_MS`] (120 seconds). Resets beyond this
/// existing contract boundary are persisted durably across restarts.
pub const MAX_BACKOFF_LADDER_MS: u64 = 120_000;

/// Compute the deterministic ladder delay for `consecutive_failures` (1-based).
pub const fn backoff_ladder_delay_ms(consecutive_failures: u32) -> u64 {
    let idx = consecutive_failures.saturating_sub(1) as usize;
    let clamped = if idx >= SHARED_BACKOFF_LADDER_MS.len() {
        SHARED_BACKOFF_LADDER_MS.len() - 1
    } else {
        idx
    };
    SHARED_BACKOFF_LADDER_MS[clamped]
}

/// Deterministic next UTC midnight (unix ms) used only when an upstream reports
/// a resetting quota exhaustion without an explicit reset timestamp.
pub const fn next_utc_midnight_ms(now_ms: u64) -> u64 {
    const DAY_MS: u64 = 86_400_000;
    ((now_ms / DAY_MS) + 1).saturating_mul(DAY_MS)
}
