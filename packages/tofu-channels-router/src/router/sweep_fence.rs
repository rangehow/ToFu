//! Event-driven storage readiness and planned-drain fence for router scheduler
//! and project dispatch background sweeps.
//!
//! During a planned storage restart (`tofu-db` / `tofu-sql-authority` restart),
//! periodic router scheduler and project dispatch sweeps previously logged
//! dozens or hundreds of redundant `storage.v2 transport closed` /
//! `database_unavailable` errors in a tight loop.
//!
//! [`RouterSweepFence`] enforces three invariants with zero arbitrary tuning
//! constants or sleep polling:
//! 1. **Single transition log**: the first transient storage error transitions
//!    `Ready -> Suspended` and returns [`SweepErrorAction::LogOnceAndSuspend`];
//!    every subsequent sweep failure in the same outage window returns
//!    [`SweepErrorAction::SuppressAndSuspend`] without log spam.
//! 2. **Event-driven resume**: suspended sweep threads park on a `Condvar`
//!    until [`RouterSweepFence::mark_ready`] wakes them immediately when the
//!    storage transport reconnects.
//! 3. **Silent planned drain**: [`RouterSweepFence::enter_planned_drain`] wakes
//!    all parked sweeps with [`SweepGateOutcome::Draining`] so planned
//!    shutdowns emit zero error noise.

use std::sync::{Arc, Condvar, Mutex};

/// Readiness state observed by router background sweeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepFenceState {
    Ready,
    Suspended { reason: String, generation: u64 },
    Draining { reason: String },
}

/// Gate result returned by [`RouterSweepFence::wait_until_ready`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepGateOutcome {
    Ready,
    Draining,
}

/// Disposition for an error returned by a background router/dispatch sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepErrorAction {
    /// First transient storage failure of this reconnect window: emit one
    /// transition log line and suspend until ready or draining.
    LogOnceAndSuspend { generation: u64 },
    /// Duplicate transient failure during an active reconnect window: suppress
    /// logging and remain suspended until ready or draining.
    SuppressAndSuspend { generation: u64 },
    /// Planned drain is active: stop sweeping quietly without logging an error.
    Draining,
    /// Genuine non-transient sweep failure: caller should log/handle normally.
    NonTransient,
}

/// Outcome of executing one sweep step through [`RouterSweepFence::run_guarded_sweep`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardedSweepResult<T, E> {
    Completed(T),
    Draining,
    NonTransientError(E),
}

/// Returns `true` if a sweep failure matches a planned storage restart /
/// transport reconnect signature.
pub fn is_storage_restart_error(code: Option<&str>, message: &str) -> bool {
    if code.is_some_and(|c| c.eq_ignore_ascii_case("database_unavailable")) {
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
    state: SweepFenceState,
    generation: u64,
    transitions: u64,
    window_suppressed: u64,
    total_suppressed: u64,
}

/// Shared readiness/drain event fence for router scheduler, watchdog, and
/// project dispatch sweeps.
pub struct RouterSweepFence {
    inner: Mutex<Inner>,
    cv: Condvar,
}

impl Default for RouterSweepFence {
    fn default() -> Self {
        Self::new()
    }
}

impl RouterSweepFence {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: SweepFenceState::Ready,
                generation: 0,
                transitions: 0,
                window_suppressed: 0,
                total_suppressed: 0,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    pub fn state(&self) -> SweepFenceState {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    pub fn is_draining(&self) -> bool {
        matches!(
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).state,
            SweepFenceState::Draining { .. }
        )
    }

    /// Number of redundant storage-restart sweep failures suppressed across
    /// reconnect/drain windows.
    pub fn suppressed_error_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_suppressed
    }

    /// Number of `Ready -> Suspended` outage windows entered.
    pub fn transition_count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transitions
    }

    /// Record a sweep failure and decide whether to emit one transition log,
    /// suppress silently, exit on drain, or surface as non-transient.
    pub fn observe_sweep_error(&self, code: Option<&str>, message: &str) -> SweepErrorAction {
        if !is_storage_restart_error(code, message) {
            return SweepErrorAction::NonTransient;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.state {
            SweepFenceState::Draining { .. } => {
                guard.total_suppressed = guard.total_suppressed.saturating_add(1);
                SweepErrorAction::Draining
            }
            SweepFenceState::Suspended { generation, .. } => {
                let generation = *generation;
                guard.window_suppressed = guard.window_suppressed.saturating_add(1);
                guard.total_suppressed = guard.total_suppressed.saturating_add(1);
                SweepErrorAction::SuppressAndSuspend { generation }
            }
            SweepFenceState::Ready => {
                guard.generation = guard.generation.saturating_add(1);
                guard.transitions = guard.transitions.saturating_add(1);
                guard.window_suppressed = 0;
                let generation = guard.generation;
                guard.state = SweepFenceState::Suspended {
                    reason: message.to_owned(),
                    generation,
                };
                SweepErrorAction::LogOnceAndSuspend { generation }
            }
        }
    }

    /// Mark storage ready again and wake all suspended sweep workers.
    ///
    /// Returns the count of duplicate errors suppressed during the outage
    /// window. Does not override a terminal planned drain.
    pub fn mark_ready(&self) -> u64 {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.state {
            SweepFenceState::Suspended { .. } => {
                let suppressed = guard.window_suppressed;
                guard.window_suppressed = 0;
                guard.state = SweepFenceState::Ready;
                self.cv.notify_all();
                suppressed
            }
            SweepFenceState::Ready | SweepFenceState::Draining { .. } => 0,
        }
    }

    /// Begin a planned shutdown/drain and wake every suspended sweep worker.
    pub fn enter_planned_drain(&self, reason: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(guard.state, SweepFenceState::Draining { .. }) {
            return;
        }
        guard.state = SweepFenceState::Draining {
            reason: reason.into(),
        };
        self.cv.notify_all();
    }

    /// Park the calling thread while `Suspended` and return immediately once
    /// `Ready` or `Draining`.
    pub fn wait_until_ready(&self) -> SweepGateOutcome {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match guard.state {
                SweepFenceState::Ready => return SweepGateOutcome::Ready,
                SweepFenceState::Draining { .. } => return SweepGateOutcome::Draining,
                SweepFenceState::Suspended { .. } => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// Execute one sweep cycle under the fence:
    /// - waits quietly if storage is currently restarting;
    /// - exits with [`GuardedSweepResult::Draining`] on planned shutdown;
    /// - coalesces transient transport-closed / `database_unavailable` failures
    ///   into a single `on_suspend` notification and waits for `mark_ready()`;
    /// - passes non-transient errors straight back to the caller.
    pub fn run_guarded_sweep<T, E, Sweep, Extract, OnSuspend>(
        &self,
        mut sweep: Sweep,
        mut extract_error: Extract,
        mut on_suspend: OnSuspend,
    ) -> GuardedSweepResult<T, E>
    where
        Sweep: FnMut() -> Result<T, E>,
        Extract: FnMut(&E) -> (Option<&str>, &str),
        OnSuspend: FnMut(&str, u64),
    {
        loop {
            if self.wait_until_ready() == SweepGateOutcome::Draining {
                return GuardedSweepResult::Draining;
            }
            match sweep() {
                Ok(value) => {
                    self.mark_ready();
                    return GuardedSweepResult::Completed(value);
                }
                Err(error) => {
                    let (code, msg) = extract_error(&error);
                    match self.observe_sweep_error(code, msg) {
                        SweepErrorAction::LogOnceAndSuspend { generation } => {
                            on_suspend(msg, generation);
                        }
                        SweepErrorAction::SuppressAndSuspend { .. } => {}
                        SweepErrorAction::Draining => return GuardedSweepResult::Draining,
                        SweepErrorAction::NonTransient => {
                            return GuardedSweepResult::NonTransientError(error);
                        }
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
    fn router_and_dispatch_sweep_storm_coalesces_to_single_log_and_resumes_on_ready() {
        let fence = RouterSweepFence::shared();
        let mut emitted_logs = 0usize;

        // Reproduce 68 router scheduler + 68 project dispatch transport-closed failures.
        for i in 0..136 {
            let msg = if i % 2 == 0 {
                "router scheduler sweep failed: storage.v2 transport closed before dispatch"
            } else {
                "project dispatch sweep failed: storage.v2 transport closed before dispatch"
            };
            match fence.observe_sweep_error(None, msg) {
                SweepErrorAction::LogOnceAndSuspend { generation } => {
                    assert_eq!(generation, 1);
                    emitted_logs += 1;
                }
                SweepErrorAction::SuppressAndSuspend { generation } => {
                    assert_eq!(generation, 1);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        assert_eq!(
            emitted_logs, 1,
            "entire restart window must log at most once"
        );
        assert_eq!(fence.transition_count(), 1);
        assert_eq!(fence.suppressed_error_count(), 135);

        let resumed = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&fence);
        let r1 = Arc::clone(&resumed);
        let t_router = thread::spawn(move || {
            assert_eq!(f1.wait_until_ready(), SweepGateOutcome::Ready);
            r1.fetch_add(1, Ordering::SeqCst);
        });
        let f2 = Arc::clone(&fence);
        let r2 = Arc::clone(&resumed);
        let t_dispatch = thread::spawn(move || {
            assert_eq!(f2.wait_until_ready(), SweepGateOutcome::Ready);
            r2.fetch_add(1, Ordering::SeqCst);
        });

        assert_eq!(fence.mark_ready(), 135);
        t_router.join().unwrap();
        t_dispatch.join().unwrap();
        assert_eq!(resumed.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn planned_drain_unblocks_waiting_sweeps_quietly_without_error_logs() {
        let fence = RouterSweepFence::shared();
        let suspend_logs = Arc::new(AtomicUsize::new(0));

        let f_sweep = Arc::clone(&fence);
        let logs_worker = Arc::clone(&suspend_logs);
        let worker = thread::spawn(move || {
            f_sweep.run_guarded_sweep(
                || -> Result<(), (&'static str, &'static str)> {
                    Err((
                        "database_unavailable",
                        "storage.v2 transport closed before dispatch",
                    ))
                },
                |e| (Some(e.0), e.1),
                |_msg, _gen| {
                    logs_worker.fetch_add(1, Ordering::SeqCst);
                },
            )
        });

        while !matches!(fence.state(), SweepFenceState::Suspended { .. }) {
            thread::yield_now();
        }
        fence.enter_planned_drain("planned_storage_restart");

        assert_eq!(worker.join().unwrap(), GuardedSweepResult::Draining);
        assert_eq!(suspend_logs.load(Ordering::SeqCst), 1);

        // Once draining, any further sweep attempt returns Draining with zero calls.
        let calls = AtomicUsize::new(0);
        let res = fence.run_guarded_sweep(
            || -> Result<(), (&'static str, &'static str)> {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |e| (Some(e.0), e.1),
            |_, _| panic!("must not log during drain"),
        );
        assert_eq!(res, GuardedSweepResult::Draining);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn non_transient_sweep_errors_bypass_suspension() {
        let fence = RouterSweepFence::shared();
        let res = fence.run_guarded_sweep(
            || -> Result<(), (&'static str, &'static str)> {
                Err(("database_integrity", "corrupt schedule payload"))
            },
            |e| (Some(e.0), e.1),
            |_, _| panic!("non-transient error must not suspend sweeps"),
        );
        assert_eq!(
            res,
            GuardedSweepResult::NonTransientError((
                "database_integrity",
                "corrupt schedule payload"
            ))
        );
        assert_eq!(fence.state(), SweepFenceState::Ready);
        assert_eq!(fence.suppressed_error_count(), 0);
    }
}
