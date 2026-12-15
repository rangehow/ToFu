//! Pure storage retry and observed-service deadline decisions.
//!
//! Python remains the authority for every table here:
//! - `packages/tofu-storage-client/src`: `TRANSIENT_STORAGE_CODES`,
//!   `DEFAULT_TRANSIENT_DELAYS_S` and the bounded transient-retry loop.
//! - `packages/tofu-storage-client/src`: the bounded service-time window,
//!   its nearest-rank quantile, and `storage_write_deadline`.
//! - The attempt-classification table shared by the storage clients
//!   (`packages/tofu-storage-client/src`, `_native.run_storage_retry_loop` and
//!   `packages/tofu-storage-client/src`): transient code + retryable flag,
//!   command replay only with a pre-dispatch proof, the 50 ms default hint,
//!   the 0.05 s remaining-budget floor, and the busy/availability growth.
//!
//! This module is decision-only: it owns no clock, no sleeping, no RNG and no
//! I/O. Callers supply the attempt index, the remaining aggregate budget and
//! the jitter fraction, which keeps every branch replayable by
//! `packages/tofu-storage-client/tests` and by the crate's own
//! unit tests. It adds no Python binding, backend selector or runtime cutover;
//! Python stays the authority for every table.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

/// `lib.storage.retry.TRANSIENT_STORAGE_CODES`: a classified availability
/// failure that is safe to replay with the identical operation.
pub const TRANSIENT_STORAGE_CODES: [&str; 3] =
    ["database_timeout", "database_busy", "database_unavailable"];

/// `lib.storage.retry.DEFAULT_TRANSIENT_DELAYS_S`: ~7 s of bounded backoff on
/// top of the per-attempt RPC budgets.
pub const DEFAULT_TRANSIENT_DELAYS_S: [f64; 3] = [1.0, 2.0, 4.0];

/// `lib.storage.client._SOCKET_GRACE_S`: the socket outlives the server-side
/// deadline so a classified answer reaches the caller.
pub const SOCKET_GRACE_SECONDS: f64 = 1.0;

/// `lib.storage.client._call`: a hint of zero means "use the default".
pub const DEFAULT_RETRY_AFTER_MS: i64 = 50;

/// `lib.storage.client._call`: a replay is not worth starting with less than
/// this much aggregate budget left.
pub const MIN_REMAINING_RETRY_SECONDS: f64 = 0.05;

/// `lib.storage.v2_client._BUSY_COMMAND_ATTEMPTS`: busy is WAL flow control,
/// not failure, and gets its own attempt bound.
pub const BUSY_COMMAND_ATTEMPTS: u32 = 16;

/// `lib.storage.v2_client._BUSY_COMMAND_BASE_DELAY_S`.
pub const BUSY_COMMAND_BASE_DELAY_SECONDS: f64 = 0.002;

/// `lib.storage.v2_client._BUSY_COMMAND_MAX_DELAY_S`.
pub const BUSY_COMMAND_MAX_DELAY_SECONDS: f64 = 0.250;

/// `lib.storage.v2_client._AVAILABILITY_BACKOFF_BASE_S`.
pub const AVAILABILITY_BACKOFF_BASE_SECONDS: f64 = 0.5;

/// `lib.storage.v2_client._AVAILABILITY_BACKOFF_CAP_S`.
pub const AVAILABILITY_BACKOFF_CAP_SECONDS: f64 = 8.0;

/// `lib.storage.v2_client._LIVE_AUTHORITY_RETRY_BUDGET_S`: the aggregate
/// guardrail on a runtime-bound call that waits out a live authority. The
/// worst observed successful replay took 501.4 s across 40 attempts; 600 s
/// keeps every observed recovery and ends a pathological wait with a typed,
/// retryable timeout instead of pinning the caller forever.
pub const LIVE_AUTHORITY_RETRY_BUDGET_SECONDS: f64 = 600.0;

/// Both growth schedules stop doubling here; the value is an exponent guard,
/// not a policy knob.
pub const MAX_BACKOFF_EXPONENT: u32 = 16;

/// `lib.storage.deadline_policy._WINDOW`: completed calls retained per
/// operation and per kind.
pub const OBSERVATION_WINDOW: usize = 64;

/// `lib.storage.deadline_policy._OPERATION_LIMIT`: distinct operations
/// retained.
pub const OBSERVATION_OPERATION_LIMIT: usize = 64;

/// `lib.storage.deadline_policy._OPERATION_MINIMUM_SAMPLES`: below this the
/// pooled window of the same kind is the better estimate.
pub const OPERATION_MINIMUM_SAMPLES: usize = 8;

/// `lib.storage.deadline_policy._SERVICE_FACTOR`: headroom over the observed
/// service tail so one tail event does not refuse the whole congestion
/// episode.
pub const SERVICE_FACTOR: f64 = 4.0;

/// `lib.storage.deadline_policy._DEFAULT_FLOOR_SECONDS`: cold-start budget.
pub const DEFAULT_FLOOR_SECONDS: f64 = 1.0;

/// `lib.storage.deadline_policy._DEFAULT_CEILING_SECONDS`: a writer never
/// buys an unbounded wait.
pub const DEFAULT_CEILING_SECONDS: f64 = 30.0;

/// `lib.storage.deadline_policy._QUANTILE`: the observed tail the budget must
/// cover.
pub const QUANTILE: f64 = 0.99;

/// The kind of storage call that failed; replay safety is per kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptKind {
    Query,
    Command,
    Maintenance,
    Metrics,
    Health,
}

impl AttemptKind {
    /// Reads replay freely; commands and maintenance kinds do not.
    pub fn read_replay_safe(self) -> bool {
        matches!(self, Self::Query | Self::Metrics | Self::Health)
    }

    /// The attempt bound without a liveness witness (`_call`'s `attempts`).
    pub fn attempt_limit(self, read_attempts: u32) -> u32 {
        if self.read_replay_safe() || self == Self::Command {
            read_attempts.max(1)
        } else {
            1
        }
    }
}

/// Whether the failure was produced by the transport or by the authority.
///
/// Only an authority answer can prove a command was not dispatched; a
/// transport failure cannot, so its `request_not_dispatched` bit is ignored
/// even if a malformed carrier sets it (fail closed).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureOrigin {
    Transport,
    Authority,
}

/// The classified facts one failed attempt contributes to the decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttemptFailure<'a> {
    pub origin: FailureOrigin,
    pub code: &'a str,
    pub retryable: bool,
    pub retry_after_ms: Option<i64>,
    pub request_not_dispatched: bool,
}

impl<'a> AttemptFailure<'a> {
    /// A transport-level failure; it never unlocks command replay.
    pub fn transport(code: &'a str, retryable: bool, retry_after_ms: Option<i64>) -> Self {
        Self {
            origin: FailureOrigin::Transport,
            code,
            retryable,
            retry_after_ms,
            request_not_dispatched: false,
        }
    }

    /// A classified authority answer, which may carry a pre-dispatch proof.
    pub fn authority(
        code: &'a str,
        retryable: bool,
        retry_after_ms: Option<i64>,
        request_not_dispatched: bool,
    ) -> Self {
        Self {
            origin: FailureOrigin::Authority,
            code,
            retryable,
            retry_after_ms,
            request_not_dispatched,
        }
    }

    /// The replay proof this failure actually carries.
    pub fn proved_not_dispatched(self) -> bool {
        self.origin == FailureOrigin::Authority && self.request_not_dispatched
    }
}

/// Why the retry table stopped after a failed attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    /// The owner left; no replay and no wait.
    Cancelled,
    /// The code is not a transient storage classification.
    NotTransient,
    /// The failure is transient but this kind may not replay it.
    NotReplaySafe,
    /// The attempt bound is exhausted.
    Exhausted,
    /// The aggregate budget is too small to start another replay.
    RemainingBudget,
}

/// The retry table's answer after one failed attempt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttemptDecision {
    Retry {
        delay_seconds: f64,
        next_attempt: u32,
    },
    Stop(StopReason),
}

/// `lib.storage.retry`'s transient classification: by stable code only, so a
/// wrapper's `retryable` flag cannot widen it.
pub fn is_transient_storage_code(code: &str) -> bool {
    TRANSIENT_STORAGE_CODES.contains(&code)
}

/// The v1 loop's classified retry check: the `retryable` flag AND a transient
/// code. `deadline_elapsed` arrives non-retryable there, so it is not replayed.
pub fn classic_retry_classified(code: &str, retryable: bool) -> bool {
    retryable && is_transient_storage_code(code)
}

/// The v2 loop's classified retry check: `deadline_elapsed` arrives
/// non-retryable only to gate command replay, and both server variants abort
/// before commit, so a timeout is transient regardless of the wire flag.
pub fn transient_answer(code: &str, retryable: bool) -> bool {
    (retryable || code == "database_timeout") && is_transient_storage_code(code)
}

/// Command replay safety (`v2_client::_call`): a pre-dispatch proof, busy
/// flow control, an authority deadline that aborted pre-commit, a frame-boundary
/// close whose receipt replay is safe, or a classified availability failure.
pub fn command_replay_safe(
    code: &str,
    request_not_dispatched: bool,
    connection_closed: bool,
) -> bool {
    request_not_dispatched
        || code == "database_busy"
        || code == "database_timeout"
        || connection_closed
        || code == "database_unavailable"
}

/// Whether another runtime-bound replay fits inside the live-authority budget.
///
/// The caller checks this before another replay; an attempt already in flight
/// is never interrupted, so an authority that answers inside it still wins.
pub fn live_authority_retry_fits(elapsed_seconds: f64, next_pause_seconds: f64) -> bool {
    let total = elapsed_seconds + next_pause_seconds;
    total.is_finite() && total < LIVE_AUTHORITY_RETRY_BUDGET_SECONDS
}

/// The hard attempt bound a standalone client uses for one replay-safe call.
pub fn attempt_cap(busy_command: bool, read_attempts: u32) -> u32 {
    if busy_command {
        BUSY_COMMAND_ATTEMPTS
    } else {
        read_attempts.max(1)
    }
}

/// The v1 aggregate stop budget: every attempt is allowed the wire deadline
/// plus one socket grace, and the loop stops rather than start a replay that
/// cannot finish.
pub fn classic_stop_budget_seconds(timeout_seconds: f64, attempts: u32) -> f64 {
    (timeout_seconds + SOCKET_GRACE_SECONDS) * f64::from(attempts.max(1))
}

/// The v1 retry delay: the server hint (default 50 ms, non-positive means
/// default) clamped by the remaining budget.
pub fn classic_retry_delay(retry_after_ms: Option<i64>, remaining_seconds: f64) -> f64 {
    let hint_ms = retry_after_ms
        .filter(|hint| *hint > 0)
        .unwrap_or(DEFAULT_RETRY_AFTER_MS);
    (hint_ms as f64 / 1000.0).min(remaining_seconds.max(0.0))
}

/// The v1/v2 shared attempt table after one failed attempt.
///
/// `attempt` is the zero-based attempt that just failed and
/// `remaining_seconds` is the aggregate budget left before another wait.
#[allow(clippy::too_many_arguments)]
pub fn decide_attempt(
    kind: AttemptKind,
    failure: AttemptFailure<'_>,
    attempt: u32,
    attempt_limit: u32,
    remaining_seconds: f64,
    cancelled: bool,
) -> AttemptDecision {
    if cancelled {
        return AttemptDecision::Stop(StopReason::Cancelled);
    }
    if !classic_retry_classified(failure.code, failure.retryable) {
        return AttemptDecision::Stop(StopReason::NotTransient);
    }
    let replay_safe = kind.read_replay_safe()
        || (kind == AttemptKind::Command && failure.proved_not_dispatched());
    if !replay_safe {
        return AttemptDecision::Stop(StopReason::NotReplaySafe);
    }
    if attempt.saturating_add(1) >= attempt_limit.max(1) {
        return AttemptDecision::Stop(StopReason::Exhausted);
    }
    if remaining_seconds.is_nan() || remaining_seconds <= MIN_REMAINING_RETRY_SECONDS {
        return AttemptDecision::Stop(StopReason::RemainingBudget);
    }
    AttemptDecision::Retry {
        delay_seconds: classic_retry_delay(failure.retry_after_ms, remaining_seconds),
        next_attempt: attempt.saturating_add(2),
    }
}

/// `lib.storage.retry.call_with_transient_retry`: total attempts for a delay
/// schedule (the first attempt plus one per scheduled wait).
pub fn transient_retry_attempt_limit(delays: &[f64]) -> u32 {
    (delays.len() as u32).saturating_add(1)
}

/// The backoff table: `Some(delay)` means wait then retry, `None` means the
/// budget is exhausted or the owner aborted during the wait, so the last
/// error is re-raised unchanged.
pub fn transient_retry_backoff(
    attempt: u32,
    delays: &[f64],
    aborted_during_wait: bool,
) -> Option<f64> {
    if aborted_during_wait {
        return None;
    }
    delays.get(attempt as usize).copied()
}

/// `v2_client` busy-command growth: 2 ms doubling to 250 ms.
pub fn busy_command_delay(attempt: u32) -> f64 {
    (BUSY_COMMAND_BASE_DELAY_SECONDS * 2f64.powi(attempt.min(MAX_BACKOFF_EXPONENT) as i32))
        .min(BUSY_COMMAND_MAX_DELAY_SECONDS)
}

/// `v2_client` availability growth: the first retry keeps the server hint,
/// then 0.5 s doubling to the 8 s cap.
pub fn availability_delay(attempt: u32, retry_after_ms: Option<u64>) -> f64 {
    if attempt >= 1 {
        (AVAILABILITY_BACKOFF_BASE_SECONDS
            * 2f64.powi(attempt.saturating_sub(1).min(MAX_BACKOFF_EXPONENT) as i32))
        .min(AVAILABILITY_BACKOFF_CAP_SECONDS)
    } else {
        match retry_after_ms {
            Some(hint) if hint > 0 => hint as f64 / 1000.0,
            _ => 0.05,
        }
    }
}

/// The v2 replay pause before jitter. A pre-dispatch busy rejection is not
/// WAL flow control and falls back to the availability schedule.
pub fn replay_delay_seconds(
    attempt: u32,
    busy_command: bool,
    request_not_dispatched: bool,
    retry_after_ms: Option<u64>,
) -> f64 {
    if busy_command && !request_not_dispatched {
        busy_command_delay(attempt)
    } else {
        availability_delay(attempt, retry_after_ms)
    }
}

/// The v2 jitter: up to 25% of the delay, capped at one second.
pub fn jittered_pause(delay_seconds: f64, jitter_fraction: f64) -> f64 {
    delay_seconds + jitter_fraction * (delay_seconds * 0.25).min(1.0)
}

/// `lib.storage.deadline_policy._nearest_rank`: the observed sample at the
/// nearest rank of `quantile`. `None` for an empty window.
pub fn nearest_rank(samples: &[f64], quantile: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut ordered = samples.to_vec();
    ordered.sort_by(f64::total_cmp);
    let rank = (ordered.len() as f64 * quantile).ceil() as usize;
    Some(ordered[rank.clamp(1, ordered.len()) - 1])
}

struct ObservationState {
    window: usize,
    operation_limit: usize,
    operations: HashMap<String, HashMap<String, VecDeque<f64>>>,
    kinds: HashMap<String, VecDeque<f64>>,
    order: VecDeque<(String, String)>,
}

/// `lib.storage.deadline_policy.StorageServiceObservations`: a bounded
/// recent-sample record of completed authority calls.
///
/// Python keeps one module-level instance. Rust callers own the window
/// explicitly (the storage client holds one), so independent clients and
/// tests never share samples.
pub struct StorageServiceObservations {
    state: Mutex<ObservationState>,
}

impl Default for StorageServiceObservations {
    fn default() -> Self {
        Self::with_limits(OBSERVATION_WINDOW, OBSERVATION_OPERATION_LIMIT)
    }
}

impl StorageServiceObservations {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(window: usize, operation_limit: usize) -> Self {
        Self {
            state: Mutex::new(ObservationState {
                window: window.max(1),
                operation_limit: operation_limit.max(1),
                operations: HashMap::new(),
                kinds: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ObservationState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Record one completed call. Refusals and errors are not service time:
    /// their duration is censored by the caller's own budget.
    pub fn observe(&self, kind: &str, operation: &str, seconds: f64) {
        if seconds.is_nan() || seconds <= 0.0 {
            return;
        }
        let kind = if kind.is_empty() { "command" } else { kind };
        let operation = if operation.is_empty() {
            "unknown"
        } else {
            operation
        };
        let mut state = self.lock();
        let is_new = !state
            .operations
            .get(kind)
            .is_some_and(|operations| operations.contains_key(operation));
        if is_new {
            state
                .operations
                .entry(kind.to_owned())
                .or_default()
                .insert(operation.to_owned(), VecDeque::new());
            state
                .order
                .push_back((kind.to_owned(), operation.to_owned()));
            while state.order.len() > state.operation_limit {
                if let Some((old_kind, old_operation)) = state.order.pop_front() {
                    if let Some(operations) = state.operations.get_mut(&old_kind) {
                        operations.remove(&old_operation);
                        if operations.is_empty() {
                            state.operations.remove(&old_kind);
                        }
                    }
                }
            }
        }
        let window = state.window;
        if let Some(samples) = state
            .operations
            .get_mut(kind)
            .and_then(|operations| operations.get_mut(operation))
        {
            push_bounded(samples, seconds, window);
        }
        push_bounded(
            state.kinds.entry(kind.to_owned()).or_default(),
            seconds,
            window,
        );
    }

    /// The observed service time for one operation, or `None` when neither
    /// its own window nor its kind's pooled window holds enough samples.
    pub fn estimate(&self, kind: &str, operation: &str) -> Option<f64> {
        let state = self.lock();
        let own: Vec<f64> = state
            .operations
            .get(kind)
            .and_then(|operations| operations.get(operation))
            .map(|samples| samples.iter().copied().collect())
            .unwrap_or_default();
        let pooled: Vec<f64> = state
            .kinds
            .get(kind)
            .map(|samples| samples.iter().copied().collect())
            .unwrap_or_default();
        drop(state);
        if own.len() >= OPERATION_MINIMUM_SAMPLES {
            return nearest_rank(&own, QUANTILE);
        }
        if pooled.len() >= OPERATION_MINIMUM_SAMPLES {
            return nearest_rank(&pooled, QUANTILE);
        }
        None
    }

    /// Drop every recorded sample.
    pub fn reset(&self) {
        let mut state = self.lock();
        state.operations.clear();
        state.kinds.clear();
        state.order.clear();
    }
}

fn push_bounded(samples: &mut VecDeque<f64>, value: f64, window: usize) {
    while samples.len() >= window {
        samples.pop_front();
    }
    samples.push_back(value);
}

/// Compose one storage stage's deadline from the observed service estimate,
/// scaled by [`SERVICE_FACTOR`] and clamped into the caller's floor/ceiling.
///
/// This is the body of `deadline_policy.storage_write_deadline`: a cold
/// operation answers the floor, and a caller that already owns a larger budget
/// keeps it.
pub fn compose_stage_deadline(
    estimate_seconds: Option<f64>,
    floor_seconds: Option<f64>,
    ceiling_seconds: Option<f64>,
) -> f64 {
    let floor = floor_seconds.map_or(DEFAULT_FLOOR_SECONDS, |value| value.max(0.001));
    let ceiling = ceiling_seconds.map_or(DEFAULT_CEILING_SECONDS, |value| value.max(floor));
    estimate_seconds.map_or(floor, |estimate| {
        floor.max(ceiling.min(estimate * SERVICE_FACTOR))
    })
}

/// `deadline_policy.storage_write_deadline` over an observation window.
pub fn storage_write_deadline(
    observations: &StorageServiceObservations,
    operation: &str,
    kind: &str,
    floor_seconds: Option<f64>,
    ceiling_seconds: Option<f64>,
) -> f64 {
    compose_stage_deadline(
        observations.estimate(kind, operation),
        floor_seconds,
        ceiling_seconds,
    )
}

/// Compose one stage's budget from its own limit and the caller's remaining
/// deadline (`checkpoint_control`, the commit watches): the stage gets the
/// smaller of the two, and `None` means the stage must not start.
pub fn compose_stage_budget(stage_limit_seconds: f64, remaining_seconds: f64) -> Option<f64> {
    if stage_limit_seconds > 0.0 && remaining_seconds > 0.0 {
        Some(stage_limit_seconds.min(remaining_seconds))
    } else {
        None
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
