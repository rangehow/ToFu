//! Poison-resilient synchronization helpers for internal authority state.

use std::sync::{Condvar, Mutex, MutexGuard, WaitTimeoutResult};
use std::time::Duration;

/// Acquire a mutex guard, recovering the inner value if a prior holder panicked.
#[inline]
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Wait on a condition variable, recovering the guard if the mutex was poisoned.
#[inline]
pub(crate) fn wait_unpoisoned<'a, T>(condvar: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    condvar.wait(guard).unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Wait on a condition variable with a timeout, recovering the guard if poisoned.
#[inline]
pub(crate) fn wait_timeout_unpoisoned<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
    duration: Duration,
) -> (MutexGuard<'a, T>, WaitTimeoutResult) {
    condvar.wait_timeout(guard, duration).unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Wait on a condition variable with a timeout while `condition` holds, recovering if poisoned.
#[inline]
pub(crate) fn wait_timeout_while_unpoisoned<'a, T, F>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
    duration: Duration,
    condition: F,
) -> (MutexGuard<'a, T>, WaitTimeoutResult)
where
    F: FnMut(&mut T) -> bool,
{
    condvar.wait_timeout_while(guard, duration, condition).unwrap_or_else(|poisoned| poisoned.into_inner())
}
