//! Event-driven storage readiness and planned-drain fence for `execution_host`
//! background loops.
//!
//! During a planned storage restart (`tofu-db` or `tofu-sql-authority`
//! restart/reconnect) or host shutdown, background pollers (`worker_job` claim
//! loops, DAG lease pulse threads, dispatch/scheduler sweeps) previously ran
//! tight loops logging hundreds or thousands of redundant
//! `database_unavailable` / `storage.v2 transport closed` errors.
//!
//! `StorageReadinessFence` replaces blind retry-and-log loops with an explicit
//! three-state barrier (`Ready` -> `Reconnecting` -> `Ready`, or terminal
//! `Draining`) backed by a `Condvar` (for OS threads) and a
//! `tokio::sync::watch` channel (for async tasks):
//! - zero sleep polling and zero arbitrary tuning intervals;
//! - at most one transition log per reconnect window across all pollers sharing
//!   the fence;
//! - immediate zero-error exit when a planned drain begins;
//! - immediate wakeup of all suspended pollers as soon as readiness returns.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// Current storage availability state seen by pollers attached to a fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageReadinessState {
    /// Storage authority is reachable; pollers proceed normally.
    Ready,
    /// Storage transport closed or authority is temporarily unavailable.
    /// Pollers suspend on the fence until [`StorageReadinessFence::mark_ready`]
    /// or [`StorageReadinessFence::begin_drain`] is called.
    Reconnecting { reason: String, generation: u64 },
    /// Planned shutdown / drain is underway; background pollers exit quietly.
    Draining { reason: String },
}

/// Decision returned after waiting on the fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceDecision {
    Ready,
    Draining,
}

/// Action returned by [`StorageReadinessFence::report_transient_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientFailureAction {
    /// This call initiated a new reconnect window; emit one structured log line
    /// and suspend until ready or draining.
    LogOnceAndWait { generation: u64 },
    /// Another poller/attempt already recorded this reconnect window; suppress
    /// duplicate logging and suspend until ready or draining.
    WaitSilently { generation: u64 },
    /// The host is in planned drain; exit cleanly without emitting an error log.
    Draining,
}

/// Returns `true` when `(code, message)` represents a transient storage
/// unavailable/reconnect error produced during a storage authority restart.
pub fn is_transient_storage_unavailable(code: &str, message: &str) -> bool {
    if code.eq_ignore_ascii_case("database_unavailable") {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("storage.v2 transport closed")
        || lower.contains("storage.v2 authority is unavailable")
        || lower.contains("storage.v2 authority closed")
        || lower.contains("storage client is closed")
        || lower.contains("storage authority is unavailable")
        || lower.contains("database_unavailable")
}

struct Inner {
    state: StorageReadinessState,
    generation: u64,
    transitions: u64,
    window_suppressed: u64,
    total_suppressed: u64,
    probe_in_flight: bool,
}

/// Shared event-driven readiness and drain fence for sync and async background
/// storage pollers.
pub struct StorageReadinessFence {
    inner: Mutex<Inner>,
    cv: Condvar,
    watch_tx: watch::Sender<StorageReadinessState>,
    recovery_monitor_attached: AtomicBool,
}

impl Default for StorageReadinessFence {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageReadinessFence {
    pub fn new() -> Self {
        let (watch_tx, _) = watch::channel(StorageReadinessState::Ready);
        Self {
            inner: Mutex::new(Inner {
                state: StorageReadinessState::Ready,
                generation: 0,
                transitions: 0,
                window_suppressed: 0,
                total_suppressed: 0,
                probe_in_flight: false,
            }),
            cv: Condvar::new(),
            watch_tx,
            recovery_monitor_attached: AtomicBool::new(false),
        }
    }

    /// Subscribe to state transitions (`Ready` / `Reconnecting` / `Draining`).
    pub fn subscribe(&self) -> watch::Receiver<StorageReadinessState> {
        self.watch_tx.subscribe()
    }

    /// Returns `true` when an external recovery monitor is driving `mark_ready`.
    pub fn has_recovery_monitor(&self) -> bool {
        self.recovery_monitor_attached.load(Ordering::Acquire)
    }

    /// Spawn an event-driven async recovery monitor that sleeps with zero CPU
    /// while `Ready`, wakes immediately upon `Reconnecting`, probes storage via
    /// `probe` using the storage client's canonical `availability_delay`
    /// backoff (without sitting behind `wait_until_ready()`), calls
    /// [`Self::mark_ready`] as soon as storage reports ready, and exits
    /// immediately on [`Self::begin_drain`].
    pub fn spawn_recovery_monitor<F>(self: &Arc<Self>, probe: F) -> tokio::task::JoinHandle<()>
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.recovery_monitor_attached
            .store(true, Ordering::Release);
        let fence = Arc::clone(self);
        let probe = Arc::new(probe);
        tokio::spawn(async move {
            let mut rx = fence.subscribe();
            loop {
                let current = rx.borrow_and_update().clone();
                match current {
                    StorageReadinessState::Draining { .. } => return,
                    StorageReadinessState::Ready => {
                        if rx.changed().await.is_err() {
                            return;
                        }
                    }
                    StorageReadinessState::Reconnecting { .. } => {
                        let mut attempt: u32 = 0;
                        loop {
                            if fence.is_draining() {
                                return;
                            }
                            if matches!(fence.state(), StorageReadinessState::Ready) {
                                break;
                            }
                            let probe_fn = Arc::clone(&probe);
                            let ready = tokio::task::spawn_blocking(move || probe_fn())
                                .await
                                .unwrap_or(false);
                            if ready {
                                fence.mark_ready();
                                break;
                            }
                            if fence.is_draining() {
                                return;
                            }
                            let delay =
                                tofu_storage_client::policy::availability_delay(attempt, None);
                            attempt = attempt.saturating_add(1);
                            tokio::select! {
                                biased;
                                changed = rx.changed() => {
                                    if changed.is_err() {
                                        return;
                                    }
                                    match *rx.borrow_and_update() {
                                        StorageReadinessState::Draining { .. } => return,
                                        StorageReadinessState::Ready => break,
                                        StorageReadinessState::Reconnecting { .. } => {}
                                    }
                                }
                                _ = tokio::time::sleep(Duration::from_secs_f64(delay)) => {}
                            }
                        }
                    }
                }
            }
        })
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    pub fn state(&self) -> StorageReadinessState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    pub fn is_draining(&self) -> bool {
        matches!(
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).state,
            StorageReadinessState::Draining { .. }
        )
    }

    /// Cumulative number of redundant transient storage errors suppressed while
    /// suspended or draining.
    pub fn suppressed_error_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_suppressed
    }

    /// Number of `Ready -> Reconnecting` outage windows entered on this fence.
    pub fn transition_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transitions
    }

    /// Classify a storage error and, when transient, transition or coalesce into
    /// the current reconnect/drain window.
    ///
    /// Returns `None` for non-transient errors (e.g. validation, conflict, or
    /// integrity errors) so callers keep normal error handling for real bugs.
    pub fn report_transient_failure(
        &self,
        code: &str,
        message: &str,
    ) -> Option<TransientFailureAction> {
        if !is_transient_storage_unavailable(code, message) {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.state {
            StorageReadinessState::Draining { .. } => {
                guard.total_suppressed = guard.total_suppressed.saturating_add(1);
                Some(TransientFailureAction::Draining)
            }
            StorageReadinessState::Reconnecting { generation, .. } => {
                let generation = *generation;
                guard.probe_in_flight = false;
                guard.window_suppressed = guard.window_suppressed.saturating_add(1);
                guard.total_suppressed = guard.total_suppressed.saturating_add(1);
                self.cv.notify_one();
                Some(TransientFailureAction::WaitSilently { generation })
            }
            StorageReadinessState::Ready => {
                guard.generation = guard.generation.saturating_add(1);
                guard.transitions = guard.transitions.saturating_add(1);
                guard.window_suppressed = 0;
                guard.probe_in_flight = false;
                let generation = guard.generation;
                let next = StorageReadinessState::Reconnecting {
                    reason: message.to_owned(),
                    generation,
                };
                guard.state = next.clone();
                let _ = self.watch_tx.send_replace(next);
                Some(TransientFailureAction::LogOnceAndWait { generation })
            }
        }
    }

    /// Signal that the storage authority is ready again and wake every
    /// suspended sync and async poller.
    ///
    /// Returns the number of redundant failures suppressed during the outage
    /// window that just closed. Has no effect once [`Self::begin_drain`] has
    /// been called.
    pub fn mark_ready(&self) -> u64 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.state {
            StorageReadinessState::Reconnecting { .. } => {
                let suppressed = guard.window_suppressed;
                guard.window_suppressed = 0;
                guard.probe_in_flight = false;
                guard.state = StorageReadinessState::Ready;
                let _ = self.watch_tx.send_replace(StorageReadinessState::Ready);
                self.cv.notify_all();
                suppressed
            }
            StorageReadinessState::Ready | StorageReadinessState::Draining { .. } => 0,
        }
    }

    /// Enter planned shutdown/drain mode and wake every suspended poller so
    /// background loops terminate quietly without logging errors.
    pub fn begin_drain(&self, reason: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.state, StorageReadinessState::Draining { .. }) {
            return;
        }
        let next = StorageReadinessState::Draining {
            reason: reason.into(),
        };
        guard.probe_in_flight = false;
        guard.state = next.clone();
        let _ = self.watch_tx.send_replace(next);
        self.cv.notify_all();
    }

    /// Release the standalone reconnect probe slot when a probe finishes with a
    /// non-transient outcome (never needed if [`Self::mark_ready`] or
    /// [`Self::report_transient_failure`] already cleared it).
    pub fn release_reconnect_probe(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.probe_in_flight {
            guard.probe_in_flight = false;
            self.cv.notify_one();
        }
    }

    /// Block until `Ready` or `Draining`. When no external recovery monitor is
    /// attached (`!has_recovery_monitor()`), elects at most ONE caller per
    /// reconnect window to wake after the storage client's canonical
    /// `availability_delay(attempt, None)` and attempt a recovery probe so
    /// standalone callers never deadlock in `Reconnecting`.
    pub fn wait_until_ready_or_probe(&self, attempt: u32) -> FenceDecision {
        if self.has_recovery_monitor() {
            return self.wait_until_ready();
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match guard.state {
                StorageReadinessState::Ready => return FenceDecision::Ready,
                StorageReadinessState::Draining { .. } => return FenceDecision::Draining,
                StorageReadinessState::Reconnecting { .. } => {
                    if guard.probe_in_flight {
                        guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    let delay = Duration::from_secs_f64(
                        tofu_storage_client::policy::availability_delay(attempt, None),
                    );
                    let deadline = Instant::now() + delay;
                    guard.probe_in_flight = true;
                    loop {
                        match guard.state {
                            StorageReadinessState::Ready => {
                                guard.probe_in_flight = false;
                                return FenceDecision::Ready;
                            }
                            StorageReadinessState::Draining { .. } => {
                                guard.probe_in_flight = false;
                                return FenceDecision::Draining;
                            }
                            StorageReadinessState::Reconnecting { .. } => {}
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            // Caller holds the single `probe_in_flight` slot and
                            // will invoke `mark_ready`, `report_transient_failure`,
                            // or `release_reconnect_probe`.
                            return FenceDecision::Ready;
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        let (next, _) = self
                            .cv
                            .wait_timeout(guard, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next;
                    }
                }
            }
        }
    }

    /// Block the current OS thread until the fence is `Ready` or `Draining`.
    pub fn wait_until_ready(&self) -> FenceDecision {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match guard.state {
                StorageReadinessState::Ready => return FenceDecision::Ready,
                StorageReadinessState::Draining { .. } => return FenceDecision::Draining,
                StorageReadinessState::Reconnecting { .. } => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// Asynchronously suspend the current task until the fence is `Ready` or
    /// `Draining`.
    pub async fn wait_until_ready_async(&self) -> FenceDecision {
        let mut rx = self.watch_tx.subscribe();
        loop {
            let decision = {
                let state = rx.borrow_and_update();
                match *state {
                    StorageReadinessState::Ready => Some(FenceDecision::Ready),
                    StorageReadinessState::Draining { .. } => Some(FenceDecision::Draining),
                    StorageReadinessState::Reconnecting { .. } => None,
                }
            };
            if let Some(decision) = decision {
                return decision;
            }
            if rx.changed().await.is_err() {
                return FenceDecision::Draining;
            }
        }
    }

    /// Run a synchronous storage operation guarded by this fence:
    /// - waits if storage is currently reconnecting;
    /// - returns `Ok(None)` immediately on planned drain;
    /// - suspends quietly on transient storage unavailable errors, invoking
    ///   `on_transition` at most once per reconnect window;
    /// - returns non-transient errors immediately.
    pub fn run_guarded_sync<T, E, Op, Classify, OnTransition>(
        &self,
        mut op: Op,
        mut classify: Classify,
        mut on_transition: OnTransition,
    ) -> Result<Option<T>, E>
    where
        Op: FnMut() -> Result<T, E>,
        Classify: FnMut(&E) -> Option<(&str, &str)>,
        OnTransition: FnMut(&str, u64),
    {
        loop {
            if self.wait_until_ready() == FenceDecision::Draining {
                return Ok(None);
            }
            match op() {
                Ok(value) => {
                    self.mark_ready();
                    return Ok(Some(value));
                }
                Err(error) => {
                    let action = classify(&error)
                        .and_then(|(code, msg)| self.report_transient_failure(code, msg));
                    match action {
                        Some(TransientFailureAction::LogOnceAndWait { generation }) => {
                            if let Some((_, msg)) = classify(&error) {
                                on_transition(msg, generation);
                            }
                        }
                        Some(TransientFailureAction::WaitSilently { .. }) => {}
                        Some(TransientFailureAction::Draining) => return Ok(None),
                        None => return Err(error),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    #[test]
    fn transient_classifier_matches_restart_signatures_and_excludes_logic_errors() {
        assert!(is_transient_storage_unavailable(
            "database_unavailable",
            "storage.v2 authority is unavailable"
        ));
        assert!(is_transient_storage_unavailable(
            "transport_error",
            "storage.v2 transport closed before dispatch"
        ));
        assert!(is_transient_storage_unavailable(
            "",
            "storage client is closed"
        ));
        assert!(!is_transient_storage_unavailable(
            "database_conflict",
            "CAS version mismatch"
        ));
        assert!(!is_transient_storage_unavailable(
            "database_protocol_error",
            "missing required field"
        ));
    }

    #[test]
    fn thousand_concurrent_transient_failures_emit_one_log_and_wake_cleanly_on_ready() {
        let fence = StorageReadinessFence::shared();
        let logged = Arc::new(AtomicUsize::new(0));
        let woken = Arc::new(AtomicUsize::new(0));

        // Simulate 1,000 error observations (matching the 977+ worker_job storm).
        for _ in 0..1_000 {
            match fence.report_transient_failure(
                "database_unavailable",
                "storage.v2 authority is unavailable",
            ) {
                Some(TransientFailureAction::LogOnceAndWait { generation }) => {
                    assert_eq!(generation, 1);
                    logged.fetch_add(1, Ordering::SeqCst);
                }
                Some(TransientFailureAction::WaitSilently { generation }) => {
                    assert_eq!(generation, 1);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
        assert_eq!(logged.load(Ordering::SeqCst), 1);
        assert_eq!(fence.transition_count(), 1);
        assert_eq!(fence.suppressed_error_count(), 999);

        // Park 4 sync worker threads on the fence.
        let mut handles = Vec::new();
        for _ in 0..4 {
            let f = Arc::clone(&fence);
            let w = Arc::clone(&woken);
            handles.push(thread::spawn(move || {
                assert_eq!(f.wait_until_ready(), FenceDecision::Ready);
                w.fetch_add(1, Ordering::SeqCst);
            }));
        }

        // Release all parked pollers with a single readiness notification.
        let suppressed = fence.mark_ready();
        assert_eq!(suppressed, 999);
        assert_eq!(fence.state(), StorageReadinessState::Ready);

        for handle in handles {
            handle.join().expect("waiter thread joined");
        }
        assert_eq!(woken.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn planned_drain_aborts_suspended_pollers_immediately_with_zero_error_logs() {
        let fence = StorageReadinessFence::shared();
        assert_eq!(
            fence.report_transient_failure(
                "database_unavailable",
                "storage.v2 transport closed before dispatch"
            ),
            Some(TransientFailureAction::LogOnceAndWait { generation: 1 })
        );

        let f = Arc::clone(&fence);
        let waiter = thread::spawn(move || f.wait_until_ready());

        fence.begin_drain("planned_storage_restart");
        assert_eq!(waiter.join().unwrap(), FenceDecision::Draining);
        assert!(fence.is_draining());

        // Subsequent transient errors during drain never emit logs.
        for _ in 0..50 {
            assert_eq!(
                fence.report_transient_failure(
                    "database_unavailable",
                    "storage.v2 authority is unavailable"
                ),
                Some(TransientFailureAction::Draining)
            );
        }
        // mark_ready does not reopen a drained fence.
        assert_eq!(fence.mark_ready(), 0);
        assert!(fence.is_draining());
    }

    #[tokio::test]
    async fn async_waiters_suspend_during_reconnect_and_resume_on_ready_or_drain() {
        let fence = StorageReadinessFence::shared();
        let _ = fence.report_transient_failure(
            "database_unavailable",
            "storage.v2 transport closed before dispatch",
        );

        let f1 = Arc::clone(&fence);
        let task = tokio::spawn(async move { f1.wait_until_ready_async().await });
        tokio::task::yield_now().await;
        assert!(!task.is_finished(), "async waiter must stay suspended");

        fence.mark_ready();
        assert_eq!(task.await.unwrap(), FenceDecision::Ready);

        // Now test async wakeup on planned drain.
        let _ = fence.report_transient_failure(
            "database_unavailable",
            "storage.v2 authority is unavailable",
        );
        let f2 = Arc::clone(&fence);
        let drain_task = tokio::spawn(async move { f2.wait_until_ready_async().await });
        tokio::task::yield_now().await;
        assert!(!drain_task.is_finished());

        fence.begin_drain("host_shutdown");
        assert_eq!(drain_task.await.unwrap(), FenceDecision::Draining);
    }

    #[test]
    fn run_guarded_sync_retries_once_ready_and_passes_non_transient_errors_through() {
        let fence = StorageReadinessFence::shared();
        let attempts = Arc::new(AtomicUsize::new(0));
        let transitions = Arc::new(AtomicUsize::new(0));

        let f_ready = Arc::clone(&fence);
        let a_worker = Arc::clone(&attempts);
        let t_worker = Arc::clone(&transitions);
        let f_worker = Arc::clone(&fence);

        let worker = thread::spawn(move || {
            f_worker.run_guarded_sync(
                || {
                    let n = a_worker.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Err((
                            "database_unavailable",
                            "storage.v2 authority is unavailable",
                        ))
                    } else {
                        Ok(42_u64)
                    }
                },
                |err| Some((err.0, err.1)),
                |_msg, _gen| {
                    t_worker.fetch_add(1, Ordering::SeqCst);
                },
            )
        });

        // Wait until the worker enters Reconnecting, then signal Ready.
        while !matches!(f_ready.state(), StorageReadinessState::Reconnecting { .. }) {
            thread::yield_now();
        }
        f_ready.mark_ready();

        assert_eq!(worker.join().unwrap(), Ok(Some(42)));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(transitions.load(Ordering::SeqCst), 1);

        // Non-transient error surfaces immediately without suspending.
        let err = fence.run_guarded_sync(
            || Err::<u64, _>(("database_conflict", "CAS mismatch")),
            |e| Some((e.0, e.1)),
            |_, _| panic!("must not enter reconnect on conflict"),
        );
        assert_eq!(err, Err(("database_conflict", "CAS mismatch")));
    }

    #[tokio::test]
    async fn recovery_monitor_breaks_reconnecting_deadlock_and_exits_on_drain() {
        let fence = StorageReadinessFence::shared();
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let probes_for_monitor = Arc::clone(&probe_calls);
        let monitor = fence.spawn_recovery_monitor(move || {
            let n = probes_for_monitor.fetch_add(1, Ordering::SeqCst);
            // Fail first probe, succeed on second.
            n >= 1
        });
        assert!(fence.has_recovery_monitor());

        let waiter_fence = Arc::clone(&fence);
        let _ = fence.report_transient_failure(
            "database_unavailable",
            "storage.v2 authority is unavailable",
        );
        let decision = tokio::time::timeout(
            Duration::from_secs(5),
            waiter_fence.wait_until_ready_async(),
        )
        .await
        .expect("recovery monitor must unblock Reconnecting without deadlock");
        assert_eq!(decision, FenceDecision::Ready);
        assert!(probe_calls.load(Ordering::SeqCst) >= 2);

        fence.begin_drain("shutdown_test");
        tokio::time::timeout(Duration::from_secs(2), monitor)
            .await
            .expect("recovery monitor must exit immediately on begin_drain")
            .expect("monitor task clean exit");
    }

    #[test]
    fn standalone_wait_until_ready_or_probe_elects_single_probe_without_deadlock() {
        let fence = StorageReadinessFence::shared();
        assert!(!fence.has_recovery_monitor());
        let _ = fence.report_transient_failure(
            "database_unavailable",
            "storage.v2 authority is unavailable",
        );
        let decision = fence.wait_until_ready_or_probe(0);
        assert_eq!(
            decision,
            FenceDecision::Ready,
            "without an attached monitor, wait_until_ready_or_probe must allow a probe"
        );
        fence.mark_ready();
        assert_eq!(fence.state(), StorageReadinessState::Ready);
    }
}
