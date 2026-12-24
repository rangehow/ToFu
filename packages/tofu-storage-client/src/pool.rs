//! Demand-created exclusive sessions with bounded idle reuse
//! (`packages/tofu-storage-client/src`).
//!
//! The size bounds retained idle sockets only, never admission: every caller
//! immediately claims an idle session or creates one under its own attempt
//! deadline. An idle session is reused only inside the freshness cap and
//! after its liveness probe; a broken session is never reused. Nothing here
//! is sized from the host (no CPU- or memory-derived width).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::cancel::Cancellation;
use crate::error::{StorageError, StorageResult};
use crate::session::{SessionTransport, TransportResult};

#[derive(Default)]
struct PoolState {
    idle: Vec<(Box<dyn SessionTransport>, Instant)>,
    size: usize,
    live: usize,
    retiring: usize,
    completed: u64,
    closed: bool,
}

/// Counters of `SessionPool.resource_snapshot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolSnapshot {
    pub capacity: usize,
    pub used: usize,
    pub idle: usize,
    pub retiring: usize,
    pub completed: u64,
}

pub struct SessionPool {
    state: Mutex<PoolState>,
    closed: AtomicBool,
    idle_cap: Duration,
}

/// How an acquired session left the factory, distinguishing pre-dispatch
/// pool fences from transport failures while opening a new session.
pub enum Acquire {
    Session(Box<dyn SessionTransport>),
    Transport(crate::session::TransportError),
}

impl SessionPool {
    pub fn new(size: usize, idle_cap: Duration) -> Self {
        assert!(size >= 1, "idle session target must be positive");
        Self {
            state: Mutex::new(PoolState {
                size,
                ..PoolState::default()
            }),
            closed: AtomicBool::new(false),
            idle_cap,
        }
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn closed_error() -> StorageError {
        StorageError::retryable("database_unavailable", "storage client is closed", 100)
            .not_dispatched()
    }

    fn budget_error() -> StorageError {
        StorageError::retryable("database_timeout", "storage connection budget elapsed", 25)
            .not_dispatched()
    }

    fn retire(&self, mut session: Box<dyn SessionTransport>) {
        session.close();
        drop(session);
        let mut state = self.lock();
        state.live -= 1;
        state.retiring -= 1;
    }

    fn discard_reserved(&self, session: Option<Box<dyn SessionTransport>>) {
        let mut state = self.lock();
        match session {
            Some(session) => {
                state.retiring += 1;
                drop(state);
                self.retire(session);
            }
            None => state.live -= 1,
        }
    }

    #[cfg(test)]
    pub(crate) fn acquire(
        &self,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
        factory: impl Fn(Duration, Option<&Cancellation>) -> TransportResult<Box<dyn SessionTransport>>,
    ) -> StorageResult<Acquire> {
        self.acquire_at(Instant::now(), timeout, cancellation, factory)
            .map(|(acquire, _)| acquire)
    }

    /// Claim immediately, then validate the exclusive socket unlocked.
    /// Shares the caller's `now` clock sample and returns the post-checkout
    /// clock sample so [`crate::StorageV2Client::exchange`] avoids redundant
    /// `Instant::now()` calls and consolidates pool locking to one lock on
    /// checkout and one lock on release.
    pub(crate) fn acquire_at(
        &self,
        now: Instant,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
        factory: impl Fn(Duration, Option<&Cancellation>) -> TransportResult<Box<dyn SessionTransport>>,
    ) -> StorageResult<(Acquire, Instant)> {
        let deadline = now + timeout.max(Duration::from_millis(1));
        let mut attempt_now = now;
        let mut first = true;
        loop {
            if !first {
                attempt_now = Instant::now();
            }
            first = false;
            let mut stale: Vec<Box<dyn SessionTransport>> = Vec::new();
            let claimed = {
                let mut state = self.lock();
                if state.closed {
                    return Err(Self::closed_error());
                }
                let mut fresh = None;
                while let Some((session, released_at)) = state.idle.pop() {
                    if attempt_now.saturating_duration_since(released_at) <= self.idle_cap {
                        fresh = Some(session);
                        break;
                    }
                    state.retiring += 1;
                    stale.push(session);
                }
                if fresh.is_none() {
                    state.live += 1;
                }
                fresh
            };
            for session in stale {
                self.retire(session);
            }
            let (session, reusable, checked_at) = match claimed {
                None => {
                    let remaining = deadline.saturating_duration_since(attempt_now);
                    if remaining.is_zero() {
                        self.discard_reserved(None);
                        return Err(Self::budget_error());
                    }
                    match factory(remaining, cancellation) {
                        Ok(session) => (session, true, Instant::now()),
                        Err(error) => {
                            self.discard_reserved(None);
                            return Ok((Acquire::Transport(error), Instant::now()));
                        }
                    }
                }
                Some(mut session) => {
                    let reusable = session.probe_liveness();
                    (session, reusable, Instant::now())
                }
            };
            let fence = if self.closed.load(Ordering::Acquire) {
                Some(Self::closed_error())
            } else if checked_at >= deadline {
                Some(Self::budget_error())
            } else {
                None
            };
            if let Some(error) = fence {
                self.discard_reserved(Some(session));
                return Err(error);
            }
            if reusable {
                return Ok((Acquire::Session(session), checked_at));
            }
            self.discard_reserved(Some(session));
        }
    }

    pub fn release(&self, session: Box<dyn SessionTransport>, broken: bool) {
        let mut state = self.lock();
        state.completed += 1;
        let retire = broken || state.closed || state.idle.len() >= state.size;
        if retire {
            state.retiring += 1;
            drop(state);
            self.retire(session);
        } else {
            state.idle.push((session, Instant::now()));
        }
    }

    /// Resize only idle retention; socket teardown runs outside the lock.
    pub fn resize(&self, size: usize) {
        if size < 1 {
            return;
        }
        let retired: Vec<Box<dyn SessionTransport>> = {
            let mut state = self.lock();
            state.size = size;
            let mut retired = Vec::new();
            while state.idle.len() > size {
                let Some((session, _)) = state.idle.pop() else {
                    break;
                };
                state.retiring += 1;
                retired.push(session);
            }
            retired
        };
        for session in retired {
            self.retire(session);
        }
    }

    pub fn close(&self) {
        let idle = {
            let mut state = self.lock();
            state.closed = true;
            self.closed.store(true, Ordering::Release);
            let idle = std::mem::take(&mut state.idle);
            state.retiring += idle.len();
            idle
        };
        for (session, _) in idle {
            self.retire(session);
        }
    }

    pub fn snapshot(&self) -> PoolSnapshot {
        let state = self.lock();
        PoolSnapshot {
            capacity: state.size,
            used: state.live - state.idle.len(),
            idle: state.idle.len(),
            retiring: state.retiring,
            completed: state.completed,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use serde_json::{Map, Value};

    use crate::cancel::InterruptSocket;
    use crate::session::{TransportError, WireResponse};

    use super::*;

    struct FakeSession {
        id: usize,
        alive: Arc<AtomicBool>,
        closed_counter: Arc<AtomicUsize>,
    }

    impl SessionTransport for FakeSession {
        fn set_timeout(&mut self, _timeout: Duration) -> TransportResult<()> {
            Ok(())
        }

        fn request(
            &mut self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
            _deadline_unix_ms: u64,
        ) -> TransportResult<WireResponse> {
            Ok(WireResponse {
                status: 0,
                payload: self.id.to_string().into_bytes(),
                error_code: None,
                error_message: None,
                retryable: false,
                payload_value: None,
            })
        }

        fn request_many(
            &mut self,
            _requests: &[(String, Map<String, Value>)],
            _deadline_unix_ms: u64,
        ) -> TransportResult<Vec<Option<WireResponse>>> {
            Ok(Vec::new())
        }

        fn interrupt_handle(&mut self) -> Option<InterruptSocket> {
            None
        }

        fn probe_liveness(&mut self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        fn close(&mut self) {
            self.closed_counter.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn session_id(session: &mut dyn SessionTransport) -> usize {
        let resp = session.request("op", &Map::new(), None, 1).unwrap();
        std::str::from_utf8(&resp.payload).unwrap().parse().unwrap()
    }

    #[test]
    fn acquire_reuses_healthy_idle_session_and_evicts_broken_or_unlive_ones() {
        let pool = SessionPool::new(2, Duration::from_secs(60));
        let created = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let alive1 = Arc::new(AtomicBool::new(true));

        let make = |alive: Arc<AtomicBool>| {
            let created = Arc::clone(&created);
            let closed = Arc::clone(&closed);
            move |_remaining: Duration,
                  _cancel: Option<&Cancellation>|
                  -> TransportResult<Box<dyn SessionTransport>> {
                let id = created.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Box::new(FakeSession {
                    id,
                    alive: Arc::clone(&alive),
                    closed_counter: Arc::clone(&closed),
                }))
            }
        };

        // 1. Cold acquire creates session #1; release puts it in idle.
        let Acquire::Session(mut s1) = pool
            .acquire(Duration::from_secs(1), None, make(Arc::clone(&alive1)))
            .unwrap()
        else {
            panic!("expected session");
        };
        assert_eq!(session_id(s1.as_mut()), 1);
        assert_eq!(
            pool.snapshot(),
            PoolSnapshot {
                capacity: 2,
                used: 1,
                idle: 0,
                retiring: 0,
                completed: 0,
            }
        );
        pool.release(s1, false);
        assert_eq!(
            pool.snapshot(),
            PoolSnapshot {
                capacity: 2,
                used: 0,
                idle: 1,
                retiring: 0,
                completed: 1,
            }
        );

        // 2. Second acquire reuses session #1 without calling factory.
        let Acquire::Session(mut reused) = pool
            .acquire(Duration::from_secs(1), None, make(Arc::clone(&alive1)))
            .unwrap()
        else {
            panic!("expected reused session");
        };
        assert_eq!(session_id(reused.as_mut()), 1);
        assert_eq!(created.load(Ordering::SeqCst), 1);

        // 3. Releasing with broken=true retires and closes immediately.
        pool.release(reused, true);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(pool.snapshot().idle, 0);
        assert_eq!(pool.snapshot().completed, 2);

        // 4. An idle session that fails probe_liveness is evicted and replaced.
        let dead_flag = Arc::new(AtomicBool::new(true));
        let Acquire::Session(s2) = pool
            .acquire(Duration::from_secs(1), None, make(Arc::clone(&dead_flag)))
            .unwrap()
        else {
            panic!("expected session 2");
        };
        pool.release(s2, false);
        dead_flag.store(false, Ordering::SeqCst);

        let alive_next = Arc::new(AtomicBool::new(true));
        let Acquire::Session(mut s3) = pool
            .acquire(Duration::from_secs(1), None, make(Arc::clone(&alive_next)))
            .unwrap()
        else {
            panic!("expected replacement session 3");
        };
        assert_eq!(session_id(s3.as_mut()), 3);
        assert_eq!(
            closed.load(Ordering::SeqCst),
            2,
            "unlive session #2 must be closed"
        );
        pool.release(s3, false);
    }

    #[test]
    fn stale_idle_sessions_beyond_idle_cap_are_evicted_without_sleeping() {
        // Duration::ZERO idle_cap expires immediately on any non-zero Instant::elapsed().
        let pool = SessionPool::new(2, Duration::ZERO);
        let created = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));

        let factory =
            |_: Duration, _: Option<&Cancellation>| -> TransportResult<Box<dyn SessionTransport>> {
                let id = created.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Box::new(FakeSession {
                    id,
                    alive: Arc::clone(&alive),
                    closed_counter: Arc::clone(&closed),
                }))
            };

        let Acquire::Session(s1) = pool.acquire(Duration::from_secs(1), None, factory).unwrap()
        else {
            panic!("expected session");
        };
        pool.release(s1, false);
        // Ensure elapsed > 0 deterministically without sleeping (spin until monotonic clock advances).
        let mark = Instant::now();
        while mark.elapsed().is_zero() {
            std::hint::spin_loop();
        }
        let Acquire::Session(mut s2) = pool.acquire(Duration::from_secs(1), None, factory).unwrap()
        else {
            panic!("expected fresh session");
        };
        assert_eq!(session_id(s2.as_mut()), 2);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        pool.release(s2, false);
    }

    #[test]
    fn resize_and_close_drain_idle_and_fence_subsequent_acquires() {
        let pool = SessionPool::new(3, Duration::from_secs(60));
        let created = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));

        let factory =
            |_: Duration, _: Option<&Cancellation>| -> TransportResult<Box<dyn SessionTransport>> {
                let id = created.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(Box::new(FakeSession {
                    id,
                    alive: Arc::clone(&alive),
                    closed_counter: Arc::clone(&closed),
                }))
            };

        // Acquire 3 concurrently, then release all 3 into idle.
        let mut held = Vec::new();
        for _ in 0..3 {
            let Acquire::Session(s) = pool.acquire(Duration::from_secs(1), None, factory).unwrap()
            else {
                panic!("expected session");
            };
            held.push(s);
        }
        for s in held {
            pool.release(s, false);
        }
        assert_eq!(pool.snapshot().idle, 3);

        // resize(0) is a no-op; resize(1) evicts and closes 2 idle sessions.
        pool.resize(0);
        assert_eq!(pool.snapshot().capacity, 3);
        pool.resize(1);
        assert_eq!(pool.snapshot().capacity, 1);
        assert_eq!(pool.snapshot().idle, 1);
        assert_eq!(closed.load(Ordering::SeqCst), 2);

        // Acquiring while closed fails pre-dispatch, and close() drains remaining idle.
        assert!(!pool.is_closed());
        pool.close();
        assert!(pool.is_closed());
        assert_eq!(closed.load(Ordering::SeqCst), 3);
        assert_eq!(pool.snapshot().idle, 0);

        let err = match pool.acquire(Duration::from_secs(1), None, factory) {
            Err(err) => err,
            Ok(_) => panic!("closed pool must reject acquire"),
        };
        assert_eq!(err.code, "database_unavailable");
        assert_eq!(err.message, "storage client is closed");
        assert!(err.retryable);
        assert!(err.request_not_dispatched);
    }

    #[test]
    fn close_during_factory_and_transport_error_leave_accounting_clean() {
        let pool = Arc::new(SessionPool::new(1, Duration::from_secs(60)));
        let closed = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));

        // 1. Factory transport error returns Acquire::Transport and decrements live to 0.
        match pool
            .acquire(Duration::from_secs(1), None, |_, _| {
                Err(TransportError::ConnectionClosed)
            })
            .unwrap()
        {
            Acquire::Transport(TransportError::ConnectionClosed) => {}
            _ => panic!("expected ConnectionClosed transport error"),
        }
        assert_eq!(pool.snapshot().used, 0);

        // 2. Closing the pool while factory is executing retires the created session via fence.
        let pool_for_factory = Arc::clone(&pool);
        let closed_for_factory = Arc::clone(&closed);
        let err = match pool.acquire(Duration::from_secs(1), None, move |_, _| {
            pool_for_factory.close();
            Ok(Box::new(FakeSession {
                id: 99,
                alive: Arc::clone(&alive),
                closed_counter: Arc::clone(&closed_for_factory),
            }))
        }) {
            Err(err) => err,
            Ok(_) => panic!("post-factory close fence must reject session"),
        };
        assert_eq!(err.code, "database_unavailable");
        assert!(err.request_not_dispatched);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(pool.snapshot().used, 0);
        assert_eq!(pool.snapshot().retiring, 0);
    }

    #[test]
    fn concurrent_callers_exceed_idle_cap_without_blocking_and_retire_overflow() {
        let pool = Arc::new(SessionPool::new(1, Duration::from_secs(60)));
        let created = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let barrier = Arc::new(Barrier::new(4));

        let mut threads = Vec::new();
        for _ in 0..4 {
            let pool = Arc::clone(&pool);
            let created = Arc::clone(&created);
            let closed = Arc::clone(&closed);
            let alive = Arc::clone(&alive);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                let Acquire::Session(session) = pool
                    .acquire(Duration::from_secs(5), None, |_, _| {
                        let id = created.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(Box::new(FakeSession {
                            id,
                            alive: Arc::clone(&alive),
                            closed_counter: Arc::clone(&closed),
                        }))
                    })
                    .unwrap()
                else {
                    panic!("expected session");
                };
                // All 4 callers hold exclusive sessions simultaneously despite idle capacity=1.
                barrier.wait();
                pool.release(session, false);
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(created.load(Ordering::SeqCst), 4);
        // Only 1 retained idle, 3 retired and closed.
        assert_eq!(closed.load(Ordering::SeqCst), 3);
        assert_eq!(
            pool.snapshot(),
            PoolSnapshot {
                capacity: 1,
                used: 0,
                idle: 1,
                retiring: 0,
                completed: 4,
            }
        );
    }
}
