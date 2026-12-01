//! Explicit cancellation: a shared token the loop and every port observe.
//!
//! A Stop is *accepted* when the token is cancelled; the Turn is *settled*
//! only when the loop commits its terminal (`settlement`). Dropping a future
//! or a thread never ends a tool effect silently: ports check the token and
//! report `ToolRun::Cancelled { entered }` themselves.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

type CancelHook = Box<dyn FnOnce() + Send>;

#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    cancelled: AtomicBool,
    reason: Mutex<Option<String>>,
    next_hook_id: AtomicU64,
    hooks: Mutex<Vec<(u64, CancelHook)>>,
}

/// Unregisters a cancellation callback when the observed I/O finishes normally.
pub struct CancelGuard {
    inner: Arc<Inner>,
    id: Option<u64>,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let mut hooks = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = hooks.iter().position(|(entry_id, _)| *entry_id == id) {
                let _ = hooks.swap_remove(pos);
            }
        }
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation with an abort reason (looked up in
    /// `abort::ABORT_CAUSES` at settlement). The first reason wins.
    /// Returns true when this call accepted the Stop.
    pub fn cancel(&self, reason: &str) -> bool {
        let mut slot = self.inner.reason.lock().unwrap_or_else(|e| e.into_inner());
        if self.inner.cancelled.swap(true, Ordering::SeqCst) {
            return false;
        }
        *slot = Some(reason.to_string());
        drop(slot);
        let callbacks: Vec<CancelHook> = {
            let mut hooks = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
            hooks.drain(..).map(|(_, hook)| hook).collect()
        };
        for hook in callbacks {
            hook();
        }
        true
    }

    /// Register a one-shot wakeup callback invoked immediately if already
    /// cancelled, or synchronously when `cancel()` transitions the token.
    /// Dropping the returned guard unregisters the callback cleanly.
    pub fn on_cancel(&self, hook: impl FnOnce() + Send + 'static) -> CancelGuard {
        let mut hooks = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
        if self.inner.cancelled.load(Ordering::SeqCst) {
            drop(hooks);
            hook();
            return CancelGuard {
                inner: Arc::clone(&self.inner),
                id: None,
            };
        }
        let id = self.inner.next_hook_id.fetch_add(1, Ordering::Relaxed);
        hooks.push((id, Box::new(hook)));
        CancelGuard {
            inner: Arc::clone(&self.inner),
            id: Some(id),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn reason(&self) -> Option<String> {
        self.inner
            .reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_stop_is_accepted_and_its_reason_kept() {
        let token = CancelToken::new();
        assert!(token.cancel("user_stop"));
        assert!(!token.cancel("restart"));
        assert!(token.is_cancelled());
        assert_eq!(token.reason().as_deref(), Some("user_stop"));
    }

    #[test]
    fn cancel_hook_fires_once_and_unregisters_on_drop() {
        let token = CancelToken::new();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_dropped = Arc::new(AtomicBool::new(false));
        let flag1 = Arc::clone(&fired);
        let _guard1 = token.on_cancel(move || flag1.store(true, Ordering::SeqCst));
        let flag2 = Arc::clone(&fired_dropped);
        let guard2 = token.on_cancel(move || flag2.store(true, Ordering::SeqCst));
        drop(guard2);
        assert!(token.cancel("user_stop"));
        assert!(fired.load(Ordering::SeqCst));
        assert!(!fired_dropped.load(Ordering::SeqCst));

        let late = Arc::new(AtomicBool::new(false));
        let late_flag = Arc::clone(&late);
        let _guard3 = token.on_cancel(move || late_flag.store(true, Ordering::SeqCst));
        assert!(late.load(Ordering::SeqCst));
    }
}
