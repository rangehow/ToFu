//! Scoped `(owner_id, conversation_id)` wakeup registry for
//! `/api/v4/conversations/watch-events` SSE streams with latched generation
//! counters so commits for one owner/conversation never trigger cross-owner
//! snapshot storms and wakes arriving during snapshot construction are never lost.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio::sync::Notify;

static NEXT_WATCH_STREAM_ID: AtomicU64 = AtomicU64::new(1);

struct WatchStreamSlot {
    owner_id: i64,
    /// `None` means wildcard (watches all conversations for `owner_id`).
    filter_conv_ids: Option<HashSet<String>>,
    /// True when the owning `NativeRoutes` has a `ConversationWakeBroker`
    /// attached (so `notify_conv_changed` already routes exact scoped wakes
    /// via `wake_watch_streams_for_scopes`, and legacy unscoped
    /// `wake_all_watch_streams()` can skip this stream).
    has_scoped_broker: bool,
    generation: AtomicU64,
    notify: Notify,
}

impl WatchStreamSlot {
    fn matches_conv(&self, conv_id: &str) -> bool {
        match &self.filter_conv_ids {
            None => true,
            Some(set) => conv_id.is_empty() || set.contains(conv_id),
        }
    }

    fn signal(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.notify.notify_one();
    }
}

#[derive(Default)]
struct WatchRegistry {
    by_owner: HashMap<i64, HashMap<u64, Weak<WatchStreamSlot>>>,
}

fn watch_registry() -> &'static Mutex<WatchRegistry> {
    static REGISTRY: OnceLock<Mutex<WatchRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(WatchRegistry::default()))
}

pub(crate) struct WatchStreamGuard {
    owner_id: i64,
    id: u64,
    slot: Arc<WatchStreamSlot>,
}

impl WatchStreamGuard {
    pub(crate) fn register(owner_id: i64, conv_ids: &[String], has_scoped_broker: bool) -> Self {
        let id = NEXT_WATCH_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let filter_conv_ids = if conv_ids.is_empty() {
            None
        } else {
            Some(conv_ids.iter().cloned().collect())
        };
        let slot = Arc::new(WatchStreamSlot {
            owner_id,
            filter_conv_ids,
            has_scoped_broker,
            generation: AtomicU64::new(0),
            notify: Notify::new(),
        });
        let mut reg = watch_registry().lock().unwrap_or_else(|p| p.into_inner());
        reg.by_owner
            .entry(owner_id)
            .or_default()
            .insert(id, Arc::downgrade(&slot));
        Self { owner_id, id, slot }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.slot.generation.load(Ordering::Acquire)
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.slot.notify.notified()
    }
}

impl Drop for WatchStreamGuard {
    fn drop(&mut self) {
        let mut reg = watch_registry().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(owner_map) = reg.by_owner.get_mut(&self.owner_id) {
            owner_map.remove(&self.id);
            if owner_map.is_empty() {
                reg.by_owner.remove(&self.owner_id);
            }
        }
    }
}

/// Wake only watch streams whose `(owner_id, conv_id)` matches `scopes`.
/// Passing `None` represents a global authority invalidation and wakes all
/// registered watch streams across owners.
pub(crate) fn wake_watch_streams_for_scopes(scopes: Option<&[(i64, String)]>) {
    let to_wake: Vec<Arc<WatchStreamSlot>> = {
        let mut reg = watch_registry().lock().unwrap_or_else(|p| p.into_inner());
        if reg.by_owner.is_empty() {
            return;
        }
        let mut matched: Vec<Arc<WatchStreamSlot>> = Vec::new();
        let mut seen_ids: HashSet<u64> = HashSet::new();
        match scopes {
            None => {
                reg.by_owner.retain(|_, owner_map| {
                    owner_map.retain(|&id, weak| match weak.upgrade() {
                        Some(slot) => {
                            if seen_ids.insert(id) {
                                matched.push(slot);
                            }
                            true
                        }
                        None => false,
                    });
                    !owner_map.is_empty()
                });
            }
            Some(scopes) => {
                for (owner_id, conv_id) in scopes {
                    let remove_owner = match reg.by_owner.get_mut(owner_id) {
                        Some(owner_map) => {
                            owner_map.retain(|&id, weak| match weak.upgrade() {
                                Some(slot) => {
                                    if slot.owner_id == *owner_id
                                        && slot.matches_conv(conv_id)
                                        && seen_ids.insert(id)
                                    {
                                        matched.push(slot);
                                    }
                                    true
                                }
                                None => false,
                            });
                            owner_map.is_empty()
                        }
                        None => false,
                    };
                    if remove_owner {
                        reg.by_owner.remove(owner_id);
                    }
                }
            }
        }
        matched
    };
    for slot in to_wake {
        slot.signal();
    }
}

/// Backward-compatible fallback hook invoked by `liveness::notify_conv_changed`.
/// Streams whose `NativeRoutes` has a `ConversationWakeBroker` attached already
/// receive exact `(owner_id, conv_id)` wakes via `wake_watch_streams_for_scopes`;
/// only brokerless streams (e.g. isolated unit tests) wake here.
pub(crate) fn wake_all_watch_streams() {
    let to_wake: Vec<Arc<WatchStreamSlot>> = {
        let mut reg = watch_registry().lock().unwrap_or_else(|p| p.into_inner());
        if reg.by_owner.is_empty() {
            return;
        }
        let mut matched = Vec::new();
        reg.by_owner.retain(|_, owner_map| {
            owner_map.retain(|_, weak| match weak.upgrade() {
                Some(slot) => {
                    if !slot.has_scoped_broker {
                        matched.push(slot);
                    }
                    true
                }
                None => false,
            });
            !owner_map.is_empty()
        });
        matched
    };
    for slot in to_wake {
        slot.signal();
    }
}
