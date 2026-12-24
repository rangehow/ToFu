//! FIFO foreground mutex admission and Condvar release signaling.
//!
//! Foreground waiters serialize in FIFO order through `AuthorityAdmission`, and
//! the head claimant parks on a per-authority `Condvar` signaled immediately
//! whenever any foreground or background holder releases
//! `Mutex<AuthorityDatabase>` — eliminating 1 ms spin-sleep polling while
//! preserving exact request deadlines and connection cancellation.
use std::collections::VecDeque;
use std::io;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
#[cfg(test)]
use std::task::Wake;
#[cfg(test)]
use std::task::Waker;
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crate::authority::AuthorityDatabase;

#[derive(Debug, Default)]
pub(crate) struct AuthorityAdmission {
    waiting: Mutex<VecDeque<Arc<Waiter>>>,
    /// Monotonic counter incremented every time a foreground or background
    /// holder drops `MutexGuard<AuthorityDatabase>`. Checked under lock before
    /// parking on `released` so no unlock notification can be lost between
    /// `database.try_lock()` returning `WouldBlock` and `Condvar::wait_timeout`.
    release_generation: Mutex<u64>,
    released: Condvar,
    /// Monotonic nanoseconds foreground requests waited on this authority
    /// behind an earlier FIFO claimant or on its authority mutex. The
    /// uncontended fast path and replica construction never advance it, and
    /// it lives with this authority's admission so drivers never cross-talk.
    foreground_wait_nanos: AtomicU64,
    /// Number of foreground requests currently measuring a contested wait on
    /// this authority (queued behind another claimant or blocked on the
    /// authority mutex). A lone uncontended holder is not counted.
    contended_waiters: AtomicUsize,
}

pub(crate) struct Permit<'a> {
    admission: &'a AuthorityAdmission,
    waiter: Arc<Waiter>,
}

impl Permit<'_> {
    pub(crate) fn admission(&self) -> &AuthorityAdmission {
        self.admission
    }
}

/// Measures only the contested part of one foreground authority acquisition:
/// queueing behind an earlier FIFO claimant, or blocking on the authority
/// mutex after `try_lock` returned `WouldBlock`. Call [`Self::start`] when the
/// wait actually begins so the uncontended fast path records nothing.
pub(crate) struct ContendedForegroundWait<'a> {
    admission: &'a AuthorityAdmission,
    started: Option<Instant>,
}

impl<'a> ContendedForegroundWait<'a> {
    pub(crate) fn new(admission: &'a AuthorityAdmission) -> Self {
        Self {
            admission,
            started: None,
        }
    }

    pub(crate) fn start(&mut self) {
        if self.started.is_none() {
            self.admission
                .contended_waiters
                .fetch_add(1, Ordering::Relaxed);
            self.started = Some(Instant::now());
        }
    }

    fn record(&mut self) {
        if let Some(started) = self.started.take() {
            self.admission
                .contended_waiters
                .fetch_sub(1, Ordering::Relaxed);
            self.admission
                .note_contended_foreground_wait(started.elapsed());
        }
    }
}

impl Drop for ContendedForegroundWait<'_> {
    fn drop(&mut self) {
        self.record();
    }
}

pub(crate) enum Admission<'a> {
    Entered(Permit<'a>),
    DeadlineElapsed,
    ConnectionClosed,
}

/// Test fixture for one foreground request genuinely queued behind another
/// claimant without parking a second thread: counts as an active contested
/// waiter until dropped.
#[cfg(test)]
pub(crate) struct TestQueuedForeground {
    _queued: QueuedAdmission,
    admission: Arc<AuthorityAdmission>,
}

#[cfg(test)]
impl Drop for TestQueuedForeground {
    fn drop(&mut self) {
        self.admission
            .contended_waiters
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl AuthorityAdmission {
    /// Execute a capacity fast path only while no FIFO claimant can be passed.
    /// The queue guard spans the decision; this grants no authority access.
    #[cfg(test)]
    pub(crate) fn when_uncontended<T>(
        &self,
        operation: impl FnOnce() -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        let waiting = self
            .waiting
            .lock()
            .map_err(|_| io::Error::other("authority admission poisoned"))?;
        if !waiting.is_empty() {
            return Ok(None);
        }
        operation()
    }

    #[cfg(test)]
    pub(crate) fn waiting_count(&self) -> usize {
        self.waiting.lock().unwrap().len()
    }

    /// Whether a foreground request is currently waiting on this authority:
    /// queued behind an earlier FIFO claimant or blocked on its authority
    /// mutex. A single uncontended foreground holder is not waiting and does
    /// not count as pressure.
    pub(crate) fn has_waiters(&self) -> bool {
        self.contended_waiters.load(Ordering::Relaxed) > 0
    }

    /// Nanoseconds foreground requests spent genuinely waiting on this
    /// authority: queued in its FIFO behind another claimant or blocked on its
    /// authority mutex. Never the uncontended fast path.
    pub(crate) fn foreground_wait_nanos(&self) -> u64 {
        self.foreground_wait_nanos.load(Ordering::Relaxed)
    }

    /// Records one measured contested foreground wait on this authority and
    /// in the process-wide foreground sampler wait window.
    pub(crate) fn note_contended_foreground_wait(&self, elapsed: Duration) {
        let nanos = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        if nanos == 0 {
            return;
        }
        self.foreground_wait_nanos
            .fetch_add(nanos, Ordering::Relaxed);
        crate::fsync_stats::note_contended_foreground_wait(nanos);
    }

    /// Registers a queued FIFO waiter for a specification that needs a real
    /// admission signal without parking a second thread. Drop the returned
    /// registration to release the position.
    #[cfg(test)]
    pub(crate) fn queue_waiter_for_test(self: &Arc<Self>) -> TestQueuedForeground {
        let queued = self
            .enqueue(Waker::noop().clone())
            .expect("authority admission queue lock is not poisoned in tests");
        self.contended_waiters.fetch_add(1, Ordering::Relaxed);
        TestQueuedForeground {
            _queued: queued,
            admission: Arc::clone(self),
        }
    }

    pub(crate) fn acquire(
        &self,
        deadline: Instant,
        alive: &mut impl FnMut() -> bool,
    ) -> io::Result<Admission<'_>> {
        let waiter = Arc::new(Waiter::Thread(thread::current()));
        let mut contended = ContendedForegroundWait::new(self);
        {
            let mut waiting = self
                .waiting
                .lock()
                .map_err(|_| io::Error::other("authority admission poisoned"))?;
            if !waiting.is_empty() {
                contended.start();
            }
            waiting.push_back(Arc::clone(&waiter));
        }
        let permit = Permit {
            admission: self,
            waiter,
        };
        loop {
            if !alive() {
                return Ok(Admission::ConnectionClosed);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Admission::DeadlineElapsed);
            }
            let first = self
                .waiting
                .lock()
                .map_err(|_| io::Error::other("authority admission poisoned"))?
                .front()
                .is_some_and(|head| Arc::ptr_eq(head, &permit.waiter));
            if first {
                return Ok(Admission::Entered(permit));
            }
            // unpark retains a token even if release raced this park. The
            // slice only checks listener shutdown; no capacity busy-poll.
            thread::park_timeout(remaining.min(Duration::from_millis(25)));
        }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.admission.release(&self.waiter);
    }
}

#[derive(Debug)]
enum Waiter {
    Thread(Thread),
    #[cfg(test)]
    Continuation(Waker),
    #[cfg(test)]
    Immediate,
}
impl Waiter {
    fn notify(&self) {
        match self {
            Self::Thread(thread) => thread.unpark(),
            #[cfg(test)]
            Self::Continuation(wake) => wake.wake_by_ref(),
            #[cfg(test)]
            Self::Immediate => {}
        }
    }
}

/// Unique registration; moving it into a permit preserves its FIFO position.
/// Dropping either a pending or entered registration cancels that claim.
#[cfg(test)]
struct OwnedRegistration {
    admission: Arc<AuthorityAdmission>,
    waiter: Arc<Waiter>,
}
#[cfg(test)]
impl Drop for OwnedRegistration {
    fn drop(&mut self) {
        self.admission.release(&self.waiter);
    }
}
#[cfg(test)]
pub(crate) struct QueuedAdmission {
    registration: OwnedRegistration,
}
#[cfg(test)]
pub(crate) struct OwnedPermit {
    _registration: OwnedRegistration,
}
#[cfg(test)]
impl OwnedPermit {
    pub(crate) fn belongs_to(&self, admission: &AuthorityAdmission) -> bool {
        std::ptr::eq(self._registration.admission.as_ref(), admission)
    }

    pub(crate) fn admission(&self) -> &AuthorityAdmission {
        self._registration.admission.as_ref()
    }
}
#[cfg(test)]
pub(crate) enum AdmissionPoll {
    Entered(OwnedPermit),
    Waiting(QueuedAdmission),
}
#[cfg(test)]
impl QueuedAdmission {
    /// Poll once, never park. There is only one owner of a queue position.
    /// The scheduler retains Waiting and resumes it through the registered wake.
    pub(crate) fn try_enter(self) -> io::Result<AdmissionPoll> {
        let first = {
            let waiting = self
                .registration
                .admission
                .waiting
                .lock()
                .map_err(|_| io::Error::other("authority admission poisoned"))?;
            waiting
                .front()
                .is_some_and(|head| Arc::ptr_eq(head, &self.registration.waiter))
        };
        if first {
            Ok(AdmissionPoll::Entered(OwnedPermit {
                _registration: self.registration,
            }))
        } else {
            Ok(AdmissionPoll::Waiting(self))
        }
    }
}
impl AuthorityAdmission {
    /// Register on the same FIFO used by synchronous connections, returning an
    /// immediate permit when the queue is empty without allocating or firing a
    /// continuation wake.
    #[cfg(test)]
    pub(crate) fn try_enter_or_enqueue(
        self: &Arc<Self>,
        make_wake: impl FnOnce() -> Waker,
    ) -> io::Result<AdmissionPoll> {
        let mut waiting = self
            .waiting
            .lock()
            .map_err(|_| io::Error::other("authority admission poisoned"))?;
        if waiting.is_empty() {
            let waiter = Arc::new(Waiter::Immediate);
            waiting.push_back(Arc::clone(&waiter));
            drop(waiting);
            return Ok(AdmissionPoll::Entered(OwnedPermit {
                _registration: OwnedRegistration {
                    admission: Arc::clone(self),
                    waiter,
                },
            }));
        }
        let waiter = Arc::new(Waiter::Continuation(make_wake()));
        waiting.push_back(Arc::clone(&waiter));
        drop(waiting);
        Ok(AdmissionPoll::Waiting(QueuedAdmission {
            registration: OwnedRegistration {
                admission: Arc::clone(self),
                waiter,
            },
        }))
    }

    /// Register on the same FIFO used by synchronous connections. Wake targets
    /// are scheduler signals, never storage/user callbacks; run outside the lock.
    #[cfg(test)]
    pub(crate) fn enqueue(self: &Arc<Self>, wake: Waker) -> io::Result<QueuedAdmission> {
        let waiter = Arc::new(Waiter::Continuation(wake));
        let first = {
            let mut waiting = self
                .waiting
                .lock()
                .map_err(|_| io::Error::other("authority admission poisoned"))?;
            let first = waiting.is_empty();
            waiting.push_back(Arc::clone(&waiter));
            first
        };
        let registration = OwnedRegistration {
            admission: Arc::clone(self),
            waiter,
        };
        if first {
            registration.waiter.notify();
        }
        Ok(QueuedAdmission { registration })
    }
    fn release(&self, waiter: &Arc<Waiter>) {
        let next = {
            let mut waiting = self
                .waiting
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(index) = waiting.iter().position(|entry| Arc::ptr_eq(entry, waiter)) {
                waiting.remove(index);
            }
            waiting.front().cloned()
        };
        if let Some(next) = next {
            next.notify();
        }
        self.notify_authority_released();
    }

    /// Snapshots the current release generation before attempting
    /// `database.try_lock()`, pairing with [`Self::wait_for_release_timeout`]
    /// to prevent lost wakeups.
    pub(crate) fn release_generation(&self) -> u64 {
        *self
            .release_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Signals any waiter parked on the authority mutex that a holder just
    /// unlocked `Mutex<AuthorityDatabase>`.
    pub(crate) fn notify_authority_released(&self) {
        let mut generation = self
            .release_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *generation = generation.wrapping_add(1);
        drop(generation);
        self.released.notify_all();
    }

    /// Parks until either [`Self::notify_authority_released`] advances the
    /// generation past `observed` or `timeout` elapses.
    pub(crate) fn wait_for_release_timeout(
        &self,
        observed: u64,
        timeout: Duration,
    ) -> io::Result<()> {
        if timeout.is_zero() {
            return Ok(());
        }
        let generation = self
            .release_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *generation != observed {
            return Ok(());
        }
        let _ = self.released.wait_timeout(generation, timeout);
        Ok(())
    }
}

/// Owned RAII drop guard that notifies an [`Arc<AuthorityAdmission>`] on drop.
/// Declare AFTER `MutexGuard<AuthorityDatabase>` inside a struct so Rust's
/// declaration-order field drop unlocks the mutex first and then signals.
pub(crate) struct OwnedAuthorityReleaseSignal(Arc<AuthorityAdmission>);

impl OwnedAuthorityReleaseSignal {
    pub(crate) fn new(admission: Arc<AuthorityAdmission>) -> Self {
        Self(admission)
    }
}

impl Drop for OwnedAuthorityReleaseSignal {
    fn drop(&mut self) {
        self.0.notify_authority_released();
    }
}

/// Wrapper around `MutexGuard<AuthorityDatabase>` for background drivers.
/// Field drop order unlocks `guard` FIRST and then signals the authority's
/// `Condvar` so any waiting foreground request wakes immediately.
pub(crate) struct NotifyingAuthorityGuard<'a> {
    guard: MutexGuard<'a, AuthorityDatabase>,
    _notify_after_unlock: OwnedAuthorityReleaseSignal,
}

impl Deref for NotifyingAuthorityGuard<'_> {
    type Target = AuthorityDatabase;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for NotifyingAuthorityGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

pub(crate) fn lock_authority_notifying(
    database: &Mutex<AuthorityDatabase>,
) -> io::Result<NotifyingAuthorityGuard<'_>> {
    let guard = database
        .lock()
        .map_err(|_| io::Error::other("authority mutex poisoned"))?;
    let admission = guard.authority_admission();
    Ok(NotifyingAuthorityGuard {
        guard,
        _notify_after_unlock: OwnedAuthorityReleaseSignal::new(admission),
    })
}

pub(crate) fn try_lock_authority_notifying(
    database: &Mutex<AuthorityDatabase>,
) -> Result<NotifyingAuthorityGuard<'_>, TryLockError<MutexGuard<'_, AuthorityDatabase>>> {
    let guard = database.try_lock()?;
    let admission = guard.authority_admission();
    Ok(NotifyingAuthorityGuard {
        guard,
        _notify_after_unlock: OwnedAuthorityReleaseSignal::new(admission),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn capacity_fast_path_cannot_pass_an_existing_fifo_claimant() {
        let gate = AuthorityAdmission::default();
        let Admission::Entered(first) = gate
            .acquire(Instant::now() + Duration::from_secs(1), &mut || true)
            .unwrap()
        else {
            panic!("first claimant must enter")
        };
        let blocked = gate
            .when_uncontended(|| -> io::Result<Option<usize>> {
                panic!("capacity cannot be taken ahead of the FIFO claimant")
            })
            .unwrap();
        assert_eq!(blocked, None);
        drop(first);
        assert_eq!(gate.when_uncontended(|| Ok(Some(7))).unwrap(), Some(7));
    }

    #[test]
    fn timed_out_waiter_does_not_strand_successors() {
        let gate = Arc::new(AuthorityAdmission::default());
        let Admission::Entered(first) = gate
            .acquire(Instant::now() + Duration::from_secs(5), &mut || true)
            .unwrap()
        else {
            panic!()
        };
        let other = Arc::clone(&gate);
        let timed = thread::spawn(move || {
            assert!(matches!(
                other
                    .acquire(Instant::now() + Duration::from_millis(10), &mut || true)
                    .unwrap(),
                Admission::DeadlineElapsed
            ));
        });
        timed.join().unwrap();
        let (tx, rx) = mpsc::channel();
        let other = Arc::clone(&gate);
        let next = thread::spawn(move || {
            let Admission::Entered(_permit) = other
                .acquire(Instant::now() + Duration::from_secs(2), &mut || true)
                .unwrap()
            else {
                panic!()
            };
            tx.send(()).unwrap();
        });
        drop(first);
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
        next.join().unwrap();
        assert!(gate.waiting.lock().unwrap().is_empty());
    }

    #[test]
    fn cancelled_waiter_releases_its_position() {
        let gate = AuthorityAdmission::default();
        assert!(matches!(
            gate.acquire(Instant::now() + Duration::from_secs(60), &mut || false)
                .unwrap(),
            Admission::ConnectionClosed
        ));
        assert!(gate.waiting.lock().unwrap().is_empty());
    }
    struct ReentrantWake {
        gate: Arc<AuthorityAdmission>,
        wakes: std::sync::atomic::AtomicUsize,
    }
    impl Wake for ReentrantWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let _count = self.gate.waiting_count(); // proves wake runs outside queue lock
            self.wakes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn queued_claims_move_across_threads_and_share_fifo_with_synchronous_waiters() {
        let gate = Arc::new(AuthorityAdmission::default());
        let Admission::Entered(first) = gate
            .acquire(Instant::now() + Duration::from_secs(1), &mut || true)
            .unwrap()
        else {
            panic!()
        };
        let wake = Arc::new(ReentrantWake {
            gate: Arc::clone(&gate),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let queued = gate.enqueue(Waker::from(Arc::clone(&wake))).unwrap();
        let AdmissionPoll::Waiting(queued) = queued.try_enter().unwrap() else {
            panic!("queued claimant cannot bypass synchronous head")
        };
        assert_eq!(gate.waiting_count(), 2);
        drop(first);
        let AdmissionPoll::Entered(permit) =
            std::thread::spawn(move || queued.try_enter().unwrap())
                .join()
                .unwrap()
        else {
            panic!("released head must admit queued successor")
        };
        let second = gate.enqueue(Waker::from(Arc::clone(&wake))).unwrap();
        let AdmissionPoll::Waiting(second) = second.try_enter().unwrap() else {
            panic!()
        };
        std::thread::spawn(move || drop(permit)).join().unwrap();
        let AdmissionPoll::Entered(second) = second.try_enter().unwrap() else {
            panic!()
        };
        drop(second);
        assert_eq!(gate.waiting_count(), 0);
        assert!(wake.wakes.load(std::sync::atomic::Ordering::Relaxed) >= 2);
    }

    #[test]
    fn cancelling_queued_head_and_middle_never_strands_a_successor() {
        let gate = Arc::new(AuthorityAdmission::default());
        let wake = Arc::new(ReentrantWake {
            gate: Arc::clone(&gate),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let head = gate.enqueue(Waker::from(Arc::clone(&wake))).unwrap();
        let middle = gate.enqueue(Waker::from(Arc::clone(&wake))).unwrap();
        let tail = gate.enqueue(Waker::from(Arc::clone(&wake))).unwrap();
        drop(middle);
        drop(head);
        let AdmissionPoll::Entered(tail) = tail.try_enter().unwrap() else {
            panic!()
        };
        assert_eq!(gate.waiting_count(), 1);
        drop(tail);
        assert_eq!(gate.waiting_count(), 0);
    }

    #[test]
    fn try_enter_or_enqueue_avoids_waker_when_uncontended_and_preserves_fifo_when_contended() {
        let gate = Arc::new(AuthorityAdmission::default());
        let waker_builds = std::sync::atomic::AtomicUsize::new(0);
        let wake = Arc::new(ReentrantWake {
            gate: Arc::clone(&gate),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let AdmissionPoll::Entered(first) = gate
            .try_enter_or_enqueue(|| {
                waker_builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Waker::from(Arc::clone(&wake))
            })
            .unwrap()
        else {
            panic!("empty gate must enter inline without queuing")
        };
        assert_eq!(waker_builds.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(gate.waiting_count(), 1);

        let AdmissionPoll::Waiting(second) = gate
            .try_enter_or_enqueue(|| {
                waker_builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Waker::from(Arc::clone(&wake))
            })
            .unwrap()
        else {
            panic!("contended gate must enqueue waiter")
        };
        assert_eq!(waker_builds.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(gate.waiting_count(), 2);

        drop(first);
        let AdmissionPoll::Entered(second) = second.try_enter().unwrap() else {
            panic!("releasing first permit must hand turn to queued waiter")
        };
        drop(second);
        assert_eq!(gate.waiting_count(), 0);
    }

    #[test]
    fn release_condvar_wakes_waiter_immediately_without_lost_wakeups() {
        let gate = Arc::new(AuthorityAdmission::default());

        // Case 1: release happens BEFORE wait_for_release_timeout -> returns
        // immediately instead of sleeping for the timeout duration.
        let observed = gate.release_generation();
        gate.notify_authority_released();
        let before = Instant::now();
        gate.wait_for_release_timeout(observed, Duration::from_secs(5))
            .unwrap();
        assert!(
            before.elapsed() < Duration::from_millis(250),
            "generation mismatch must prevent lost wakeups"
        );

        // Case 2: release happens on another thread while parked on the Condvar
        // -> wakes promptly rather than waiting for the 5-second timeout.
        let observed = gate.release_generation();
        let (started_tx, started_rx) = mpsc::channel();
        let waiter_gate = Arc::clone(&gate);
        let waiter = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let start = Instant::now();
            waiter_gate
                .wait_for_release_timeout(observed, Duration::from_secs(5))
                .unwrap();
            start.elapsed()
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        thread::sleep(Duration::from_millis(15));
        gate.notify_authority_released();
        let elapsed = waiter.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(1),
            "condvar signal must wake parked waiter promptly, elapsed={elapsed:?}"
        );
    }
}
