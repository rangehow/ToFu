//! Process-lifecycle state owned by this composition.
//!
//! The retained application runs under `tofu-manager` (the Python supervisor),
//! which owns restart commit points, rollback and resident-process replacement.
//! A single-process Rust-only server cannot claim those manager duties yet, so
//! this module owns only the state it can truthfully observe and transition:
//! build → bind → serve → drain → stop. Transitions are monotonic; nothing here
//! sizes a pool, reads a CPU count, or invents a drain deadline.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use tokio::sync::Notify;

/// Monotonic lifecycle state of one server process.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum LifecycleState {
    /// Configuration and the composition graph are being assembled.
    Starting,
    /// The listener is bound and the process is serving native routes.
    Ready,
    /// A shutdown signal arrived; the accept loop is leaving.
    Draining,
    /// The accept loop returned and the process is exiting.
    Stopped,
}

impl LifecycleState {
    const fn code(self) -> u8 {
        match self {
            Self::Starting => 0,
            Self::Ready => 1,
            Self::Draining => 2,
            Self::Stopped => 3,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Ready,
            2 => Self::Draining,
            3 => Self::Stopped,
            _ => Self::Starting,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Draining => "draining",
            Self::Stopped => "stopped",
        }
    }
}

impl std::fmt::Display for LifecycleState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Shared lifecycle state with a wake channel for readiness observers.
pub struct Lifecycle {
    state: AtomicU8,
    changed: Notify,
}

impl Lifecycle {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(LifecycleState::Starting.code()),
            changed: Notify::new(),
        })
    }

    pub fn state(&self) -> LifecycleState {
        LifecycleState::from_code(self.state.load(Ordering::Acquire))
    }

    /// Advance to `next` when it is later than the current state. Returns
    /// `false` for a repeated or backward transition; callers never need to
    /// retry because the observer only cares about monotonic progress.
    pub fn transition(&self, next: LifecycleState) -> bool {
        let mut current = self.state.load(Ordering::Acquire);
        loop {
            if next.code() <= current {
                return false;
            }
            match self.state.compare_exchange_weak(
                current,
                next.code(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.changed.notify_waiters();
                    return true;
                }
                Err(observed) => current = observed,
            }
        }
    }

    /// Wait until at least `target` is reached.
    pub async fn wait_for(&self, target: LifecycleState) {
        loop {
            if self.state() >= target {
                return;
            }
            self.changed.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transitions_are_monotonic_and_wake_waiters() {
        let lifecycle = Lifecycle::new();
        assert_eq!(lifecycle.state(), LifecycleState::Starting);
        let waiter = {
            let lifecycle = Arc::clone(&lifecycle);
            tokio::spawn(async move {
                lifecycle.wait_for(LifecycleState::Ready).await;
                lifecycle.state()
            })
        };
        tokio::task::yield_now().await;
        assert!(lifecycle.transition(LifecycleState::Ready));
        assert!(!lifecycle.transition(LifecycleState::Starting));
        assert!(!lifecycle.transition(LifecycleState::Ready));
        assert_eq!(waiter.await.unwrap(), LifecycleState::Ready);
        assert!(lifecycle.transition(LifecycleState::Draining));
        assert!(lifecycle.transition(LifecycleState::Stopped));
    }
}
