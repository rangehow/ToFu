//! Owner-scoped multiplexed session pool for shared external CLI daemons.
//!
//! Protocols such as `codex app-server` multiplex many conversations over one
//! resident stdio process (`thread/start`, `thread/resume`, `thread/unsubscribe`).
//! Pooling by `(owner_id, runtime_instance_id, environment_id)` avoids spawning
//! a duplicate daemon per conversation while strictly isolating distinct users
//! and distinct provider accounts. No hardware-derived concurrency ceiling is
//! applied; retirement or last-conversation detach closes the daemon cleanly.

use crate::contracts::{RuntimeError, RuntimeSession};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PoolKey {
    pub owner_id: String,
    pub runtime_instance_id: String,
    pub environment_id: String,
}

impl PoolKey {
    pub fn new(
        owner_id: impl Into<String>,
        runtime_instance_id: impl Into<String>,
        environment_id: impl Into<String>,
    ) -> Result<Self, RuntimeError> {
        let owner_id = owner_id.into();
        let runtime_instance_id = runtime_instance_id.into();
        let environment_id = environment_id.into();
        if owner_id.trim().is_empty() || runtime_instance_id.trim().is_empty() {
            return Err(RuntimeError::invalid(
                "pool key requires non-empty owner_id and runtime_instance_id",
            ));
        }
        Ok(Self {
            owner_id,
            runtime_instance_id,
            environment_id: if environment_id.trim().is_empty() {
                "local".to_string()
            } else {
                environment_id
            },
        })
    }
}

/// Lifecycle contract implemented by any shared CLI daemon managed by the pool.
pub trait PooledRuntime: Send + 'static {
    fn is_alive(&self) -> bool;
    fn detach_session(&mut self, session: &RuntimeSession);
    fn shutdown(&mut self);
}

struct PoolSlot<R> {
    generation: u64,
    runtime: Arc<Mutex<R>>,
    attached: BTreeMap<String, Option<RuntimeSession>>,
}

#[derive(Clone, Debug)]
pub struct PoolAttachment<R> {
    pub key: PoolKey,
    pub generation: u64,
    pub reused_process: bool,
    pub runtime: Arc<Mutex<R>>,
}

pub struct RuntimeSessionPool<R: PooledRuntime> {
    state: Mutex<PoolState<R>>,
}

struct PoolState<R> {
    next_generation: u64,
    slots: BTreeMap<PoolKey, PoolSlot<R>>,
}

impl<R: PooledRuntime> Default for RuntimeSessionPool<R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R: PooledRuntime> RuntimeSessionPool<R> {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PoolState {
                next_generation: 0,
                slots: BTreeMap::new(),
            }),
        }
    }

    /// Attach `conversation_id` to the shared daemon for `key`, spawning one
    /// via `spawn` only when no live daemon exists for that exact owner/instance.
    pub fn attach<F>(
        &self,
        key: PoolKey,
        conversation_id: &str,
        spawn: F,
    ) -> Result<PoolAttachment<R>, RuntimeError>
    where
        F: FnOnce() -> Result<R, RuntimeError>,
    {
        if conversation_id.trim().is_empty() {
            return Err(RuntimeError::invalid("conversation_id is required"));
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let existing_alive = guard
            .slots
            .get(&key)
            .is_some_and(|slot| slot.runtime.lock().map(|rt| rt.is_alive()).unwrap_or(false));

        if existing_alive {
            let slot = guard.slots.get_mut(&key).expect("checked live slot");
            slot.attached
                .entry(conversation_id.to_string())
                .or_insert(None);
            return Ok(PoolAttachment {
                key,
                generation: slot.generation,
                reused_process: true,
                runtime: Arc::clone(&slot.runtime),
            });
        }

        // Remove any dead slot before spawning its replacement.
        if let Some(dead) = guard.slots.remove(&key) {
            if let Ok(mut rt) = dead.runtime.lock() {
                rt.shutdown();
            }
        }
        drop(guard);

        // Spawn outside the pool lock so other owners/instances never stall.
        let fresh = spawn()?;
        let runtime = Arc::new(Mutex::new(fresh));

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Check whether a peer won the race while we spawned; if so, shut down
        // the redundant process and attach to the live winner.
        if let Some(slot) = guard.slots.get_mut(&key) {
            if slot.runtime.lock().map(|rt| rt.is_alive()).unwrap_or(false) {
                if let Ok(mut redundant) = runtime.lock() {
                    redundant.shutdown();
                }
                slot.attached
                    .entry(conversation_id.to_string())
                    .or_insert(None);
                return Ok(PoolAttachment {
                    key,
                    generation: slot.generation,
                    reused_process: true,
                    runtime: Arc::clone(&slot.runtime),
                });
            }
        }

        guard.next_generation += 1;
        let generation = guard.next_generation;
        let mut attached = BTreeMap::new();
        attached.insert(conversation_id.to_string(), None);
        guard.slots.insert(
            key.clone(),
            PoolSlot {
                generation,
                runtime: Arc::clone(&runtime),
                attached,
            },
        );
        Ok(PoolAttachment {
            key,
            generation,
            reused_process: false,
            runtime,
        })
    }

    /// Record the native `RuntimeSession` opened for an attached conversation so
    /// a later `detach` can issue `thread/unsubscribe` cleanly.
    pub fn bind_session(&self, key: &PoolKey, conversation_id: &str, session: RuntimeSession) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.get_mut(key) {
            slot.attached
                .insert(conversation_id.to_string(), Some(session));
        }
    }

    /// Detach one conversation from a pooled daemon. Invokes `detach_session`
    /// without disturbing sibling conversations; shuts down the daemon once its
    /// last conversation leaves. Returns true when the daemon itself closed.
    pub fn detach(&self, key: &PoolKey, conversation_id: &str) -> bool {
        let (runtime, detached_session, shutdown_daemon) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = guard.slots.get_mut(key) else {
                return false;
            };
            let session = slot.attached.remove(conversation_id).flatten();
            let empty = slot.attached.is_empty();
            let runtime = Arc::clone(&slot.runtime);
            if empty {
                guard.slots.remove(key);
            }
            (runtime, session, empty)
        };
        if let Ok(mut rt) = runtime.lock() {
            if let Some(session) = detached_session {
                rt.detach_session(&session);
            }
            if shutdown_daemon {
                rt.shutdown();
            }
        }
        shutdown_daemon
    }

    /// Retire every pooled daemon belonging to `(owner_id, runtime_instance_id)`
    /// across environments (e.g. after settings or credential changes).
    pub fn retire_instance(&self, owner_id: &str, runtime_instance_id: &str) -> usize {
        let removed: Vec<PoolSlot<R>> = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<PoolKey> = guard
                .slots
                .keys()
                .filter(|k| k.owner_id == owner_id && k.runtime_instance_id == runtime_instance_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.slots.remove(&k))
                .collect()
        };
        let count = removed.len();
        for slot in removed {
            if let Ok(mut rt) = slot.runtime.lock() {
                for session in slot.attached.values().flatten() {
                    rt.detach_session(session);
                }
                rt.shutdown();
            }
        }
        count
    }

    pub fn attached_conversations(&self, key: &PoolKey) -> BTreeSet<String> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .slots
            .get(key)
            .map(|slot| slot.attached.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn live_daemon_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .len()
    }
}

impl PooledRuntime for crate::codex::CodexRuntime {
    fn is_alive(&self) -> bool {
        self.is_process_running()
    }

    fn detach_session(&mut self, session: &RuntimeSession) {
        let _ = self.close_session(session);
    }

    fn shutdown(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeDaemon {
        alive: Arc<AtomicBool>,
        detached: Arc<Mutex<Vec<String>>>,
        shutdowns: Arc<AtomicUsize>,
    }

    impl PooledRuntime for FakeDaemon {
        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
        fn detach_session(&mut self, session: &RuntimeSession) {
            self.detached
                .lock()
                .unwrap()
                .push(session.external_session_id.clone());
        }
        fn shutdown(&mut self) {
            self.alive.store(false, Ordering::SeqCst);
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn multiplexes_same_owner_instance_and_isolates_distinct_owners() {
        let pool = RuntimeSessionPool::<FakeDaemon>::new();
        let spawned = Arc::new(AtomicUsize::new(0));
        let detached = Arc::new(Mutex::new(Vec::new()));
        let shutdowns = Arc::new(AtomicUsize::new(0));

        let make = || {
            spawned.fetch_add(1, Ordering::SeqCst);
            Ok(FakeDaemon {
                alive: Arc::new(AtomicBool::new(true)),
                detached: Arc::clone(&detached),
                shutdowns: Arc::clone(&shutdowns),
            })
        };

        let key_a = PoolKey::new("owner-1", "codex-a", "local").unwrap();
        let a1 = pool.attach(key_a.clone(), "conv-1", make).unwrap();
        let a2 = pool.attach(key_a.clone(), "conv-2", make).unwrap();
        assert!(!a1.reused_process);
        assert!(a2.reused_process);
        assert_eq!(a1.generation, a2.generation);
        assert_eq!(spawned.load(Ordering::SeqCst), 1);

        // Distinct owner never shares owner-1's daemon.
        let key_b = PoolKey::new("owner-2", "codex-a", "local").unwrap();
        let b1 = pool.attach(key_b.clone(), "conv-9", make).unwrap();
        assert!(!b1.reused_process);
        assert_eq!(spawned.load(Ordering::SeqCst), 2);
        assert_eq!(pool.live_daemon_count(), 2);

        pool.bind_session(
            &key_a,
            "conv-1",
            RuntimeSession {
                runtime_instance_id: "codex-a".to_string(),
                external_session_id: "thr-1".to_string(),
                conversation_id: "conv-1".to_string(),
                environment_id: "local".to_string(),
                workspace_id: "/repo".to_string(),
                generation: 1,
                metadata: BTreeMap::new(),
            },
        );

        // Detaching conv-1 unsubscribes thr-1 but keeps the shared daemon alive for conv-2.
        assert!(!pool.detach(&key_a, "conv-1"));
        assert_eq!(*detached.lock().unwrap(), vec!["thr-1".to_string()]);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 0);

        // Detaching conv-2 shuts down owner-1's daemon; owner-2 remains live.
        assert!(pool.detach(&key_a, "conv-2"));
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(pool.live_daemon_count(), 1);

        // Retiring owner-2's instance closes it cleanly.
        assert_eq!(pool.retire_instance("owner-2", "codex-a"), 1);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
        assert_eq!(pool.live_daemon_count(), 0);
    }
}
