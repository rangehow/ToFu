//! Committed live projections retained between Turn event commits.
//!
//! Entry points: `ResidentProjections::{take, apply_committed, peek}` on the
//! shared authority state, `PendingResidency::{forget, publish, clear}` on one
//! `AuthorityTransaction`, and `process_metrics` for `system.metrics`.
//! Depends only on the Turn document key and the complete Turn header.
//!
//! A compact projection head keeps a live Turn as an immutable checkpoint, a
//! bounded patch chain and text pages. Without this owner every structural
//! event decoded that whole history again (~4 MB per event in production).
//! An entry holds the exact public projection one committed transaction
//! produced, its exact encoded size and that commit's complete Turn header.
//! A later event consumes it only when its own transactional read returns the
//! identical header: the in-transaction adjacency proof, extended across
//! commits. Publication happens only after `AuthorityDatabase::commit`
//! succeeded, and `metadata_summary::put_document` (the single Turn document
//! writer) forgets the entry in every other committed write, so a committed
//! header never names another projection. A take removes the entry; a failed
//! or conflicting commit loses it and the next event materializes the durable
//! head. Nothing here is durable or authoritative.
//!
//! Readers peek: a snapshot whose stored header is identical reads the same
//! projection that commit produced, shared without removing it; the next
//! event still takes it, copying it only if a reader holds it at that moment.
//!
//! The lifetime is the live head's own: the terminal event consumes the entry
//! and publishes nothing; a lifecycle write forgets it. There is no count,
//! byte or age bound to tune. Resident memory is the committed live
//! projections whose next event would otherwise decode them again, and is
//! reported in `system.metrics.durability`. A live Turn removed without a Turn
//! document write (a purge of a still-running conversation) keeps its entry
//! until the next event of that key or process exit.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::entity::EntityKey;

static HITS: AtomicU64 = AtomicU64::new(0);
static STALE: AtomicU64 = AtomicU64::new(0);
static ENTRIES: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static READS: AtomicU64 = AtomicU64::new(0);
static EVICTIONS: AtomicU64 = AtomicU64::new(0);

/// Default byte ceiling for resident live Turn projections (evict-only cache;
/// never rejects or caps user work).
pub(crate) const DEFAULT_RESIDENT_PROJECTIONS_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Process totals: reused projections, stale entries dropped, the current
/// resident entries with their exact encoded projection bytes, and reads
/// served from a resident projection.
pub(crate) fn process_metrics() -> (u64, u64, u64, u64, u64) {
    (
        HITS.load(Ordering::Relaxed),
        STALE.load(Ordering::Relaxed),
        ENTRIES.load(Ordering::Relaxed),
        BYTES.load(Ordering::Relaxed),
        READS.load(Ordering::Relaxed),
    )
}

/// Process total of LRU byte-budget evictions from `ResidentProjections`.
#[allow(dead_code)]
pub(crate) fn process_evictions() -> u64 {
    EVICTIONS.load(Ordering::Relaxed)
}

/// The committed public projection of one live head, its exact serialized
/// size and the complete Turn document header that commit stored.
#[derive(Clone)]
pub(crate) struct ResidentProjection {
    pub header: Map<String, Value>,
    pub projection: Map<String, Value>,
    pub projection_bytes: usize,
}

fn revision(header: &Map<String, Value>) -> Option<u64> {
    header.get("projectionRevision").and_then(Value::as_u64)
}

struct ResidentSlot {
    projection: Arc<ResidentProjection>,
    last_access_tick: u64,
}

struct ResidentState {
    entries: BTreeMap<EntityKey, ResidentSlot>,
    resident_bytes: usize,
    max_bytes: usize,
    tick: u64,
}

impl Default for ResidentState {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            resident_bytes: 0,
            max_bytes: DEFAULT_RESIDENT_PROJECTIONS_MAX_BYTES,
            tick: 0,
        }
    }
}

impl ResidentState {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    fn evict_to_budget(&mut self) {
        while self.resident_bytes > self.max_bytes && !self.entries.is_empty() {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, slot)| slot.last_access_tick)
                .map(|(k, _)| k.clone());
            let Some(key) = oldest_key else {
                break;
            };
            if let Some(slot) = self.entries.remove(&key) {
                self.resident_bytes = self
                    .resident_bytes
                    .saturating_sub(slot.projection.projection_bytes);
                ResidentProjections::released(&slot.projection);
                EVICTIONS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct ResidentProjections {
    state: Mutex<ResidentState>,
}

impl ResidentProjections {
    #[cfg(test)]
    pub(crate) fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(ResidentState {
                max_bytes,
                ..ResidentState::default()
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ResidentState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Resize the evict-only byte budget; immediately evicts LRU entries if
    /// current residency exceeds the new ceiling.
    pub(crate) fn set_max_bytes(&self, max_bytes: usize) {
        let mut state = self.state();
        state.max_bytes = max_bytes;
        state.evict_to_budget();
    }

    /// Drop any resident entries whose raw key starts with `prefix` (e.g., on
    /// conversation delete/purge so dead conversations never retain heap).
    #[allow(dead_code)]
    pub(crate) fn forget_prefix(&self, tenant_id: u64, owner_user_id: u64, key_prefix: &[u8]) {
        let mut state = self.state();
        let to_remove: Vec<EntityKey> = state
            .entries
            .keys()
            .filter(|k| {
                k.tenant_id() == tenant_id
                    && k.owner_user_id() == owner_user_id
                    && k.key_bytes().starts_with(key_prefix)
            })
            .cloned()
            .collect();
        for key in to_remove {
            if let Some(slot) = state.entries.remove(&key) {
                state.resident_bytes = state
                    .resident_bytes
                    .saturating_sub(slot.projection.projection_bytes);
                Self::released(&slot.projection);
            }
        }
    }

    fn released(entry: &ResidentProjection) {
        ENTRIES.fetch_sub(1, Ordering::Relaxed);
        BYTES.fetch_sub(entry.projection_bytes as u64, Ordering::Relaxed);
    }

    /// The entry for exactly this header, consumed. An entry for an older or
    /// unknown revision is stale and dropped; one newer than a lagging
    /// snapshot stays for the reader that will see it.
    pub(crate) fn take(
        &self,
        key: &EntityKey,
        header: &Map<String, Value>,
    ) -> Option<ResidentProjection> {
        let entry = {
            let mut state = self.state();
            let slot = state.entries.remove(key)?;
            let entry = slot.projection;
            if entry.header != *header {
                if revision(&entry.header)
                    .zip(revision(header))
                    .is_some_and(|(entry, read)| entry > read)
                {
                    state.entries.insert(
                        key.clone(),
                        ResidentSlot {
                            projection: entry,
                            last_access_tick: slot.last_access_tick,
                        },
                    );
                } else {
                    state.resident_bytes =
                        state.resident_bytes.saturating_sub(entry.projection_bytes);
                    Self::released(&entry);
                    STALE.fetch_add(1, Ordering::Relaxed);
                }
                return None;
            }
            state.resident_bytes = state.resident_bytes.saturating_sub(entry.projection_bytes);
            Self::released(&entry);
            HITS.fetch_add(1, Ordering::Relaxed);
            entry
        };
        // A reader still holding this projection keeps its share; the event
        // then mutates its own copy, made outside the lock.
        Some(Arc::try_unwrap(entry).unwrap_or_else(|shared| ResidentProjection::clone(&shared)))
    }

    /// What `read` makes of the committed projection for exactly this header,
    /// which stays shared and left for the next event. A snapshot whose stored
    /// Turn header is identical reads the projection that commit produced; any
    /// other header reads nothing. `read` runs outside the lock and may decline.
    pub(crate) fn peek<T>(
        &self,
        key: &EntityKey,
        header: &Map<String, Value>,
        read: impl FnOnce(&ResidentProjection) -> Option<T>,
    ) -> Option<T> {
        let entry = {
            let mut state = self.state();
            let tick = state.next_tick();
            let slot = state.entries.get_mut(key)?;
            slot.last_access_tick = tick;
            Arc::clone(&slot.projection)
        };
        if entry.header != *header {
            return None;
        }
        let value = read(&entry)?;
        READS.fetch_add(1, Ordering::Relaxed);
        Some(value)
    }

    /// Apply one committed transaction's residency changes. Called only after
    /// its commit succeeded; a rolled back transaction drops them unapplied.
    pub(crate) fn apply_committed(&self, pending: PendingResidency) {
        if pending.forget.is_empty() && pending.publish.is_empty() {
            return;
        }
        let mut state = self.state();
        for key in &pending.forget {
            if let Some(slot) = state.entries.remove(key) {
                state.resident_bytes = state
                    .resident_bytes
                    .saturating_sub(slot.projection.projection_bytes);
                Self::released(&slot.projection);
            }
        }
        for (key, entry) in pending.publish {
            if state.max_bytes == 0 || entry.projection_bytes > state.max_bytes {
                continue;
            }
            if let Some(prev) = state.entries.remove(&key) {
                state.resident_bytes = state
                    .resident_bytes
                    .saturating_sub(prev.projection.projection_bytes);
                Self::released(&prev.projection);
            }
            let tick = state.next_tick();
            state.resident_bytes = state.resident_bytes.saturating_add(entry.projection_bytes);
            ENTRIES.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(entry.projection_bytes as u64, Ordering::Relaxed);
            state.entries.insert(
                key,
                ResidentSlot {
                    projection: Arc::new(entry),
                    last_access_tick: tick,
                },
            );
        }
        state.evict_to_budget();
    }

    #[cfg(test)]
    pub(crate) fn resident_keys(&self) -> usize {
        self.state().entries.len()
    }

    #[cfg(test)]
    pub(crate) fn resident_bytes(&self) -> usize {
        self.state().resident_bytes
    }

    #[cfg(test)]
    pub(crate) fn forget_all(&self) {
        let mut state = self.state();
        for slot in state.entries.values() {
            Self::released(&slot.projection);
        }
        state.entries.clear();
        state.resident_bytes = 0;
    }
}

impl Drop for ResidentProjections {
    fn drop(&mut self) {
        let state = self.state();
        for slot in state.entries.values() {
            Self::released(&slot.projection);
        }
    }
}

/// Residency changes one transaction applies if, and only if, it commits.
#[derive(Default)]
pub(crate) struct PendingResidency {
    forget: BTreeSet<EntityKey>,
    publish: BTreeMap<EntityKey, ResidentProjection>,
}

impl PendingResidency {
    /// A Turn document write that does not carry its successor projection.
    pub(crate) fn forget(&mut self, key: &EntityKey) {
        self.publish.remove(key);
        self.forget.insert(key.clone());
    }

    /// The exact projection this transaction's own Turn write produced.
    pub(crate) fn publish(&mut self, key: EntityKey, entry: ResidentProjection) {
        self.forget.insert(key.clone());
        self.publish.insert(key, entry);
    }

    /// Drop every publication; its forget remains. A later step of the same
    /// transaction may have changed head state the projection depends on.
    pub(crate) fn clear(&mut self) {
        self.publish.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(name: &str) -> EntityKey {
        EntityKey::new(7, 11, "turn", name.as_bytes()).unwrap()
    }

    fn entry(revision: u64) -> ResidentProjection {
        ResidentProjection {
            header: json!({"projectionRevision": revision})
                .as_object()
                .unwrap()
                .clone(),
            projection: json!({"content": format!("r{revision}")})
                .as_object()
                .unwrap()
                .clone(),
            projection_bytes: 16,
        }
    }

    fn committed(resident: &ResidentProjections, name: &str, revision: u64) {
        let mut pending = PendingResidency::default();
        pending.publish(key(name), entry(revision));
        resident.apply_committed(pending);
    }

    #[test]
    fn only_a_committed_publication_with_the_identical_header_is_taken_once() {
        let resident = ResidentProjections::default();
        let mut pending = PendingResidency::default();
        pending.publish(key("a"), entry(1));
        drop(pending); // A rolled back transaction publishes nothing.
        assert!(resident.take(&key("a"), &entry(1).header).is_none());

        committed(&resident, "a", 2);
        assert!(
            resident.take(&key("a"), &entry(1).header).is_none(),
            "a lagging snapshot"
        );
        assert_eq!(
            resident.resident_keys(),
            1,
            "the newer entry stays for its reader"
        );
        assert!(
            resident.take(&key("a"), &entry(3).header).is_none(),
            "a newer committed header"
        );
        assert_eq!(
            resident.resident_keys(),
            0,
            "an older entry is stale and dropped"
        );

        committed(&resident, "a", 4);
        assert_eq!(
            resident
                .take(&key("a"), &entry(4).header)
                .unwrap()
                .projection["content"],
            "r4"
        );
        assert!(
            resident.take(&key("a"), &entry(4).header).is_none(),
            "a take consumes the entry"
        );
    }

    #[test]
    fn readers_peek_only_the_identical_header_and_leave_the_entry_for_the_next_event() {
        let resident = ResidentProjections::default();
        let content = |entry: &ResidentProjection| Some(entry.projection["content"].clone());
        assert!(resident
            .peek(&key("a"), &entry(1).header, content)
            .is_none());
        committed(&resident, "a", 2);
        assert!(
            resident
                .peek(&key("a"), &entry(1).header, content)
                .is_none(),
            "a lagging snapshot"
        );
        assert!(
            resident
                .peek(&key("a"), &entry(3).header, content)
                .is_none(),
            "a newer snapshot"
        );
        assert!(
            resident
                .peek(&key("a"), &entry(2).header, |_| None::<()>)
                .is_none(),
            "a declined read"
        );
        assert_eq!(resident.resident_keys(), 1, "a peek never drops an entry");
        assert_eq!(
            resident.peek(&key("a"), &entry(2).header, content).unwrap(),
            "r2"
        );
        // The next event takes its own copy while a reader still holds one.
        let shared = resident
            .state()
            .entries
            .get(&key("a"))
            .map(|slot| Arc::clone(&slot.projection))
            .unwrap();
        let taken = resident.take(&key("a"), &entry(2).header).unwrap();
        assert_eq!(taken.projection, shared.projection);
        assert_eq!(resident.resident_keys(), 0);
        assert!(
            resident
                .peek(&key("a"), &entry(2).header, content)
                .is_none(),
            "a taken entry is gone"
        );
        drop(shared);
        committed(&resident, "a", 3);
        assert!(resident
            .peek(&key("a"), &entry(3).header, content)
            .is_some());
        assert_eq!(
            resident
                .take(&key("a"), &entry(3).header)
                .unwrap()
                .projection["content"],
            "r3"
        );
    }

    #[test]
    fn a_later_turn_write_or_cleared_step_forgets_the_committed_entry() {
        let resident = ResidentProjections::default();
        committed(&resident, "a", 1);
        committed(&resident, "b", 1);
        let mut pending = PendingResidency::default();
        pending.publish(key("a"), entry(2));
        pending.forget(&key("a")); // the same transaction wrote the Turn again
        pending.publish(key("b"), entry(2));
        pending.clear(); // an intervening non-event step
        resident.apply_committed(pending);
        assert_eq!(resident.resident_keys(), 0);
    }

    #[test]
    fn lru_evicts_oldest_entries_when_byte_budget_exceeded() {
        // Each test entry reports projection_bytes = 16; budget = 32 holds at most 2.
        let resident = ResidentProjections::with_max_bytes(32);
        committed(&resident, "a", 1);
        committed(&resident, "b", 1);
        assert_eq!(resident.resident_keys(), 2);
        assert_eq!(resident.resident_bytes(), 32);

        // Touch `a` via peek so `b` becomes the least recently used entry.
        let touched = resident.peek(&key("a"), &entry(1).header, |e| {
            e.projection
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        assert_eq!(touched.as_deref(), Some("r1"));

        // Admitting `c` must evict `b` (oldest) while keeping `a` and `c`.
        committed(&resident, "c", 1);
        assert_eq!(resident.resident_keys(), 2);
        assert_eq!(resident.resident_bytes(), 32);
        assert!(resident
            .peek(&key("b"), &entry(1).header, |_| Some(()))
            .is_none());
        assert!(resident
            .peek(&key("a"), &entry(1).header, |_| Some(()))
            .is_some());
        assert!(resident
            .peek(&key("c"), &entry(1).header, |_| Some(()))
            .is_some());
        assert!(process_evictions() >= 1);
    }

    #[test]
    fn forget_prefix_releases_purged_conversation_immediately() {
        let resident = ResidentProjections::default();
        committed(&resident, "conv-dead/turn-1", 1);
        committed(&resident, "conv-dead/turn-2", 1);
        committed(&resident, "conv-live/turn-1", 1);
        assert_eq!(resident.resident_keys(), 3);

        resident.forget_prefix(7, 11, b"conv-dead/");
        assert_eq!(resident.resident_keys(), 1);
        assert!(resident
            .peek(&key("conv-live/turn-1"), &entry(1).header, |_| Some(()))
            .is_some());
    }
}
