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
///
/// Pooled runtimes multiplex concurrent turns over interior-synchronized I/O
/// channels, so lifecycle operations take `&self` and never serialize active
/// turns behind an outer mutex.
pub trait PooledRuntime: Send + Sync + 'static {
    fn is_alive(&self) -> bool;
    fn detach_session(&self, session: &RuntimeSession);
    fn shutdown(&self);
}

struct PoolSlot<R> {
    generation: u64,
    runtime: Arc<R>,
    attached: BTreeMap<String, Option<RuntimeSession>>,
}

#[derive(Clone, Debug)]
pub struct PoolAttachment<R> {
    pub key: PoolKey,
    pub generation: u64,
    pub reused_process: bool,
    pub runtime: Arc<R>,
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
        let dead = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = guard.slots.get_mut(&key) {
                if slot.runtime.is_alive() {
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
            // Remove any dead slot before dropping the lock and spawning its replacement.
            guard.slots.remove(&key)
        };
        if let Some(dead) = dead {
            dead.runtime.shutdown();
        }

        // Spawn outside the pool lock so other owners/instances never stall.
        let fresh = spawn()?;
        let runtime = Arc::new(fresh);

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Check whether a peer won the race while we spawned; if so, attach to
        // the live winner and shut down the redundant process after unlocking.
        if let Some(slot) = guard.slots.get_mut(&key) {
            if slot.runtime.is_alive() {
                slot.attached
                    .entry(conversation_id.to_string())
                    .or_insert(None);
                let attachment = PoolAttachment {
                    key,
                    generation: slot.generation,
                    reused_process: true,
                    runtime: Arc::clone(&slot.runtime),
                };
                drop(guard);
                runtime.shutdown();
                return Ok(attachment);
            }
        }

        guard.next_generation += 1;
        let generation = guard.next_generation;
        let mut attached = BTreeMap::new();
        attached.insert(conversation_id.to_string(), None);
        let replaced = guard.slots.insert(
            key.clone(),
            PoolSlot {
                generation,
                runtime: Arc::clone(&runtime),
                attached,
            },
        );
        drop(guard);
        if let Some(dead) = replaced {
            dead.runtime.shutdown();
        }
        Ok(PoolAttachment {
            key,
            generation,
            reused_process: false,
            runtime,
        })
    }

    /// Record the native `RuntimeSession` opened for an attached conversation so
    /// a later `detach` can issue `thread/unsubscribe` cleanly.
    ///
    /// Only updates an already-attached entry so a racing or stale call after
    /// `detach` can never re-insert a detached conversation and leak the daemon.
    pub fn bind_session(&self, key: &PoolKey, conversation_id: &str, session: RuntimeSession) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.get_mut(key) {
            if let Some(entry) = slot.attached.get_mut(conversation_id) {
                *entry = Some(session);
            }
        }
    }

    /// Record the native `RuntimeSession` only when the live slot still matches
    /// `expected_generation` and `conversation_id` remains attached. Returns
    /// `true` when the binding was applied and `false` if stale or detached.
    pub fn bind_session_for_generation(
        &self,
        key: &PoolKey,
        expected_generation: u64,
        conversation_id: &str,
        session: RuntimeSession,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.slots.get_mut(key) {
            if slot.generation == expected_generation {
                if let Some(entry) = slot.attached.get_mut(conversation_id) {
                    *entry = Some(session);
                    return true;
                }
            }
        }
        false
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
        if let Some(session) = detached_session {
            runtime.detach_session(&session);
        }
        if shutdown_daemon {
            runtime.shutdown();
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
            for session in slot.attached.values().flatten() {
                slot.runtime.detach_session(session);
            }
            slot.runtime.shutdown();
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

    fn detach_session(&self, session: &RuntimeSession) {
        let _ = self.close_session(session);
    }

    fn shutdown(&self) {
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
        fn detach_session(&self, session: &RuntimeSession) {
            self.detached
                .lock()
                .unwrap()
                .push(session.external_session_id.clone());
        }
        fn shutdown(&self) {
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

    struct BlockingShutdownDaemon {
        alive: Arc<AtomicBool>,
        shutdown_entered: Option<Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>>,
        shutdown_release: Option<Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>>,
        shutdowns: Arc<AtomicUsize>,
    }

    impl BlockingShutdownDaemon {
        fn fast(alive: bool, shutdowns: Arc<AtomicUsize>) -> Self {
            Self {
                alive: Arc::new(AtomicBool::new(alive)),
                shutdown_entered: None,
                shutdown_release: None,
                shutdowns,
            }
        }

        fn blocking(
            alive: bool,
            shutdowns: Arc<AtomicUsize>,
        ) -> (
            Self,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            (
                Self {
                    alive: Arc::new(AtomicBool::new(alive)),
                    shutdown_entered: Some(Arc::new(Mutex::new(Some(entered_tx)))),
                    shutdown_release: Some(Arc::new(Mutex::new(Some(release_rx)))),
                    shutdowns,
                },
                entered_rx,
                release_tx,
            )
        }
    }

    impl PooledRuntime for BlockingShutdownDaemon {
        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        fn detach_session(&self, _session: &RuntimeSession) {}

        fn shutdown(&self) {
            self.alive.store(false, Ordering::SeqCst);
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            if let Some(entered) = &self.shutdown_entered {
                if let Some(tx) = entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
            if let Some(release) = &self.shutdown_release {
                if let Some(rx) = release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
        }
    }

    #[test]
    fn attach_releases_pool_lock_during_dead_slot_shutdown() {
        use std::sync::mpsc;
        use std::time::Duration;

        let pool = Arc::new(RuntimeSessionPool::<BlockingShutdownDaemon>::new());
        let key_a = PoolKey::new("owner-a", "codex", "local").unwrap();
        let key_b = PoolKey::new("owner-b", "codex", "local").unwrap();
        let shutdowns = Arc::new(AtomicUsize::new(0));

        let (initial, entered_rx, release_tx) =
            BlockingShutdownDaemon::blocking(true, Arc::clone(&shutdowns));
        let initial_alive = Arc::clone(&initial.alive);
        pool.attach(key_a.clone(), "conv-1", move || Ok(initial))
            .unwrap();
        // Mark the slot dead so the next attach for key_a replaces it.
        initial_alive.store(false, Ordering::SeqCst);

        let pool_a = Arc::clone(&pool);
        let key_a_thread = key_a.clone();
        let shutdowns_a = Arc::clone(&shutdowns);
        let replacer = std::thread::spawn(move || {
            pool_a
                .attach(key_a_thread, "conv-2", move || {
                    Ok(BlockingShutdownDaemon::fast(true, shutdowns_a))
                })
                .unwrap()
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("dead-slot shutdown should start");

        let pool_b = Arc::clone(&pool);
        let shutdowns_b = Arc::clone(&shutdowns);
        let (other_done_tx, other_done_rx) = mpsc::channel();
        let other = std::thread::spawn(move || {
            let res = pool_b.attach(key_b, "conv-other", move || {
                Ok(BlockingShutdownDaemon::fast(true, shutdowns_b))
            });
            let _ = other_done_tx.send(res.is_ok());
        });

        let concurrent_ok = other_done_rx.recv_timeout(Duration::from_millis(500));
        let _ = release_tx.send(());
        let attached_a = replacer.join().unwrap();
        other.join().unwrap();

        assert_eq!(
            concurrent_ok,
            Ok(true),
            "attach on unrelated PoolKey must not block while dead slot shuts down"
        );
        assert!(!attached_a.reused_process);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn attach_releases_pool_lock_during_race_loser_shutdown() {
        use std::sync::mpsc;
        use std::time::Duration;

        let pool = Arc::new(RuntimeSessionPool::<BlockingShutdownDaemon>::new());
        let key_a = PoolKey::new("owner-a", "codex", "local").unwrap();
        let key_b = PoolKey::new("owner-b", "codex", "local").unwrap();
        let shutdowns = Arc::new(AtomicUsize::new(0));

        let (spawn_started_tx, spawn_started_rx) = mpsc::channel();
        let (allow_finish_tx, allow_finish_rx) = mpsc::channel();
        let (loser, entered_rx, release_tx) =
            BlockingShutdownDaemon::blocking(true, Arc::clone(&shutdowns));

        let pool_loser = Arc::clone(&pool);
        let key_loser = key_a.clone();
        let loser_thread = std::thread::spawn(move || {
            pool_loser
                .attach(key_loser, "conv-loser", move || {
                    let _ = spawn_started_tx.send(());
                    let _ = allow_finish_rx.recv_timeout(Duration::from_secs(5));
                    Ok(loser)
                })
                .unwrap()
        });

        spawn_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("loser spawn should begin");

        // Winner attaches while loser is spawning outside the pool lock.
        let shutdowns_w = Arc::clone(&shutdowns);
        let winner = pool
            .attach(key_a, "conv-winner", move || {
                Ok(BlockingShutdownDaemon::fast(true, shutdowns_w))
            })
            .unwrap();
        assert!(!winner.reused_process);

        let _ = allow_finish_tx.send(());
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("race-loser shutdown should start");

        let pool_b = Arc::clone(&pool);
        let shutdowns_b = Arc::clone(&shutdowns);
        let (other_done_tx, other_done_rx) = mpsc::channel();
        let other = std::thread::spawn(move || {
            let res = pool_b.attach(key_b, "conv-other", move || {
                Ok(BlockingShutdownDaemon::fast(true, shutdowns_b))
            });
            let _ = other_done_tx.send(res.is_ok());
        });

        let concurrent_ok = other_done_rx.recv_timeout(Duration::from_millis(500));
        let _ = release_tx.send(());
        let loser_attachment = loser_thread.join().unwrap();
        other.join().unwrap();

        assert_eq!(
            concurrent_ok,
            Ok(true),
            "attach on unrelated PoolKey must not block while race loser shuts down"
        );
        assert!(loser_attachment.reused_process);
        assert_eq!(loser_attachment.generation, winner.generation);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn bind_session_ignores_detached_conversation_and_stale_generation() {
        let pool = RuntimeSessionPool::<FakeDaemon>::new();
        let detached = Arc::new(Mutex::new(Vec::new()));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let make = || {
            Ok(FakeDaemon {
                alive: Arc::new(AtomicBool::new(true)),
                detached: Arc::clone(&detached),
                shutdowns: Arc::clone(&shutdowns),
            })
        };
        let make_session = |conv: &str, ext: &str| RuntimeSession {
            runtime_instance_id: "codex-a".to_string(),
            external_session_id: ext.to_string(),
            conversation_id: conv.to_string(),
            environment_id: "local".to_string(),
            workspace_id: "/repo".to_string(),
            generation: 1,
            metadata: BTreeMap::new(),
        };

        let key = PoolKey::new("owner-1", "codex-a", "local").unwrap();
        let att1 = pool.attach(key.clone(), "conv-1", make).unwrap();
        let _att2 = pool.attach(key.clone(), "conv-2", make).unwrap();

        // Detach conv-1 while conv-2 keeps the daemon alive.
        assert!(!pool.detach(&key, "conv-1"));

        // Late bind_session / bind_session_for_generation for detached conv-1 must NOT re-attach it.
        pool.bind_session(&key, "conv-1", make_session("conv-1", "thr-stale"));
        assert!(!pool.bind_session_for_generation(
            &key,
            att1.generation,
            "conv-1",
            make_session("conv-1", "thr-stale"),
        ));
        assert!(!pool.attached_conversations(&key).contains("conv-1"));

        // Detaching conv-2 must shut down the daemon cleanly (zero leaked daemon).
        assert!(pool.detach(&key, "conv-2"));
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(pool.live_daemon_count(), 0);

        // New generation attaches conv-1; stale generation bind must be rejected.
        let att3 = pool.attach(key.clone(), "conv-1", make).unwrap();
        assert!(att3.generation > att1.generation);
        assert!(pool.bind_session_for_generation(
            &key,
            att3.generation,
            "conv-1",
            make_session("conv-1", "thr-gen2"),
        ));
        assert!(!pool.bind_session_for_generation(
            &key,
            att1.generation,
            "conv-1",
            make_session("conv-1", "thr-gen1-stale"),
        ));
        assert!(pool.detach(&key, "conv-1"));
        assert_eq!(*detached.lock().unwrap(), vec!["thr-gen2".to_string()]);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
    }
}
