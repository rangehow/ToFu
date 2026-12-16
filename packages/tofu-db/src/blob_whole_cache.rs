//! Volatile whole-blob certificates owned by BlobReader. Only a complete scoped
//! hash creates an entry. Every reuse follows successful current manifest/chunk
//! reads and exact immutable allocation comparisons; no BlockId-only shortcut.

use super::{VerifiedBlobBytes, VerifiedBlobIdentity};
use crate::block::BlockId;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

pub(crate) const HOT_CACHE_BUDGET_DIVISOR: usize = 64;
// Below one page, hashing is cheaper than admitting dependency metadata.
pub(super) const MINIMUM_LOGICAL_BYTES: u64 = 4096;
const BASE_BYTES: usize = 4096;
const ENTRY_BYTES: usize = 512;

pub(super) struct Certificate {
    manifest: Arc<Vec<u8>>,
    identity: VerifiedBlobIdentity,
    sources: Vec<Arc<Vec<u8>>>,
}
impl Certificate {
    pub(super) fn matches_chunk(&self, index: usize, encoded: &Arc<Vec<u8>>) -> bool {
        self.sources
            .get(index)
            .is_some_and(|source| Arc::ptr_eq(source, encoded))
    }
    pub(super) fn matches_count(&self, count: usize) -> bool {
        self.sources.len() == count
    }
}
struct Entry {
    certificate: Arc<Certificate>,
    charge: usize,
    referenced: AtomicBool,
}
#[derive(Default)]
struct State {
    entries: HashMap<BlockId, Entry>,
    clock: VecDeque<BlockId>,
    capacity: usize,
    payload_bytes: usize,
    evictions: u64,
}
impl State {
    fn accounted(&self) -> usize {
        if self.entries.is_empty() {
            0
        } else {
            BASE_BYTES + self.payload_bytes
        }
    }
    fn clear_records(&mut self) {
        self.entries = HashMap::new();
        self.clock = VecDeque::new();
        self.payload_bytes = 0;
    }
    fn evict_one(&mut self) -> bool {
        while let Some(id) = self.clock.pop_front() {
            let Some(entry) = self.entries.get(&id) else {
                continue;
            };
            if entry.referenced.load(Ordering::Relaxed) {
                entry.referenced.store(false, Ordering::Relaxed);
                self.clock.push_back(id);
            } else if let Some(removed) = self.entries.remove(&id) {
                self.payload_bytes -= removed.charge;
                self.evictions = self.evictions.saturating_add(1);
                return true;
            }
        }
        false
    }
    fn trim(&mut self) {
        while self.accounted() > self.capacity && self.evict_one() {}
        if self.entries.is_empty() {
            self.clear_records();
        }
    }
}
#[derive(Default)]
pub(super) struct WholeBlobCache {
    state: RwLock<State>,
    capacity: AtomicUsize,
    lookups: AtomicU64,
    manifest_matches: AtomicU64,
    reused: AtomicU64,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WholeBlobCacheMetrics {
    pub available: bool,
    pub capacity_bytes: usize,
    pub accounted_bytes: usize,
    pub entries: usize,
    pub recency_entries: usize,
    pub lookups: u64,
    pub manifest_matches: u64,
    pub reused: u64,
    pub evictions: u64,
}
impl WholeBlobCache {
    pub(super) fn configure_capacity(&self, capacity: usize) {
        if let Ok(mut state) = self.state.write() {
            state.capacity = capacity;
            state.trim();
            self.capacity.store(capacity, Ordering::Relaxed);
        }
    }
    /// Removes whole-blob certificates whose manifest block has been proven
    /// dead by GC, releasing both manifest and chunk `Arc<Vec<u8>>` handles.
    pub(super) fn evict_blocks(&self, ids: &[BlockId]) {
        if ids.is_empty() {
            return;
        }
        if let Ok(read) = self.state.read() {
            if read.entries.is_empty() {
                return;
            }
        } else {
            return;
        }
        let Ok(mut state_guard) = self.state.write() else {
            return;
        };
        let state = &mut *state_guard;
        let mut removed_any = false;
        for id in ids {
            if let Some(removed) = state.entries.remove(id) {
                state.payload_bytes = state.payload_bytes.saturating_sub(removed.charge);
                removed_any = true;
            }
        }
        if !removed_any {
            return;
        }
        if state.entries.is_empty() {
            state.clear_records();
        } else {
            if state.clock.len() > state.entries.len().saturating_mul(2) {
                let entries = &state.entries;
                state.clock.retain(|id| entries.contains_key(id));
                if state.clock.capacity() > state.clock.len().saturating_mul(2) {
                    state.clock.shrink_to_fit();
                }
            }
            if state.entries.capacity() > state.entries.len().saturating_mul(4) {
                state.entries.shrink_to_fit();
            }
        }
    }
    pub(super) fn enabled_for(&self, logical: u64) -> bool {
        logical >= MINIMUM_LOGICAL_BYTES
            && self.capacity.load(Ordering::Relaxed) > BASE_BYTES + ENTRY_BYTES
    }
    pub(super) fn dependency_capacity(&self) -> usize {
        self.capacity.load(Ordering::Relaxed)
    }
    pub(super) fn lookup(
        &self,
        id: BlockId,
        manifest: &Arc<Vec<u8>>,
        identity: VerifiedBlobIdentity,
    ) -> Option<Arc<Certificate>> {
        let _access = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_BLOB_WHOLE_PROOF_LOOKUP,
        );
        let state = self.state.read().ok()?;
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let entry = state.entries.get(&id).filter(|entry| {
            Arc::ptr_eq(&entry.certificate.manifest, manifest)
                && entry.certificate.identity == identity
        })?;
        if !entry.referenced.load(Ordering::Relaxed) {
            entry.referenced.store(true, Ordering::Relaxed);
        }
        self.manifest_matches.fetch_add(1, Ordering::Relaxed);
        Some(Arc::clone(&entry.certificate))
    }
    pub(super) fn record_reuse(&self, logical: u64) {
        self.reused.fetch_add(1, Ordering::Relaxed);
        crate::request_profile::work(crate::request_profile::Work::BlobWholeProofReuse, 1);
        crate::request_profile::work(crate::request_profile::Work::BlobWholeProofBytes, logical);
    }
    pub(super) fn remember(
        &self,
        id: BlockId,
        manifest: &Arc<Vec<u8>>,
        sources: Vec<Arc<Vec<u8>>>,
        verified: &VerifiedBlobBytes,
    ) {
        let _store = crate::fsync_stats::StageTimer::diagnostic(
            crate::fsync_stats::STAGE_BLOB_WHOLE_PROOF_STORE,
        );
        // Charge every retained encoded capacity, including repeated sources;
        // Arc/vector/control blocks plus index/clock records fit ENTRY_BYTES.
        let charge = sources
            .iter()
            .try_fold(manifest.capacity(), |n, source| {
                n.checked_add(source.capacity())
            })
            .and_then(|n| {
                n.checked_add(sources.capacity().checked_mul(
                    std::mem::size_of::<Arc<Vec<u8>>>()
                        + std::mem::size_of::<Vec<u8>>()
                        + 2 * std::mem::size_of::<usize>(),
                )?)
            })
            .and_then(|n| n.checked_add(ENTRY_BYTES));
        let Some(charge) = charge else {
            return;
        };
        let Ok(mut guard) = self.state.write() else {
            return;
        };
        let state = &mut *guard;
        let payload_budget = state.capacity.saturating_sub(BASE_BYTES);
        if charge > payload_budget {
            return;
        }
        let certificate = Arc::new(Certificate {
            manifest: Arc::clone(manifest),
            identity: verified.identity(),
            sources,
        });
        if let Some(existing) = state.entries.get_mut(&id) {
            state.payload_bytes -= existing.charge;
            existing.certificate = certificate;
            existing.charge = charge;
            existing.referenced.store(true, Ordering::Relaxed);
            state.payload_bytes += charge;
        } else {
            while !state.entries.is_empty()
                && state.payload_bytes.saturating_add(charge) > payload_budget
            {
                if !state.evict_one() {
                    break;
                }
            }
            state.entries.insert(
                id,
                Entry {
                    certificate,
                    charge,
                    referenced: AtomicBool::new(false),
                },
            );
            state.clock.push_back(id);
            state.payload_bytes += charge;
        }
        state.trim();
    }
    pub(super) fn metrics(&self) -> WholeBlobCacheMetrics {
        let state = self.state.read().ok();
        WholeBlobCacheMetrics {
            available: state.is_some(),
            capacity_bytes: state.as_ref().map_or(0, |s| s.capacity),
            accounted_bytes: state.as_ref().map_or(0, |s| s.accounted()),
            entries: state.as_ref().map_or(0, |s| s.entries.len()),
            recency_entries: state.as_ref().map_or(0, |s| s.clock.len()),
            lookups: if state.is_some() {
                self.lookups.load(Ordering::Relaxed)
            } else {
                0
            },
            manifest_matches: if state.is_some() {
                self.manifest_matches.load(Ordering::Relaxed)
            } else {
                0
            },
            reused: self.reused.load(Ordering::Relaxed),
            evictions: state.as_ref().map_or(0, |s| s.evictions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ChunkBytes;
    use super::*;
    fn verified(byte: u8) -> VerifiedBlobBytes {
        VerifiedBlobBytes {
            bytes: ChunkBytes::Owned(vec![byte; 4096]),
            identity: VerifiedBlobIdentity {
                tenant_id: 7,
                owner_user_id: 11,
                content_hash: [byte; 32],
                logical_bytes: 4096,
            },
        }
    }
    #[test]
    fn whole_blob_cache_accounts_pins_evicts_and_releases_empty_roots() {
        let cache = WholeBlobCache::default();
        cache.configure_capacity(6000);
        let manifest = Arc::new(vec![1; 100]);
        let source = Arc::new(vec![2; 100]);
        let weak = Arc::downgrade(&source);
        let first = BlockId::for_payload(&[1]);
        let second = BlockId::for_payload(&[2]);
        cache.remember(first, &manifest, vec![source.clone()], &verified(1));
        let expected = BASE_BYTES
            + ENTRY_BYTES
            + manifest.capacity()
            + source.capacity()
            + std::mem::size_of::<Arc<Vec<u8>>>()
            + std::mem::size_of::<Vec<u8>>()
            + 2 * std::mem::size_of::<usize>();
        assert_eq!(cache.metrics().accounted_bytes, expected);
        let in_flight = cache
            .lookup(first, &manifest, verified(1).identity())
            .unwrap();
        cache.configure_capacity(expected);
        cache.remember(
            second,
            &manifest,
            vec![Arc::new(vec![3; 100])],
            &verified(2),
        );
        assert_eq!(cache.metrics().entries, 1);
        assert_eq!(cache.metrics().recency_entries, 1);
        assert!(cache
            .lookup(first, &manifest, verified(1).identity())
            .is_none());
        assert!(in_flight.matches_chunk(0, &source));
        drop(source);
        cache.configure_capacity(0);
        assert_eq!(cache.metrics().accounted_bytes, 0);
        assert_eq!(cache.metrics().entries, 0);
        assert_eq!(cache.metrics().recency_entries, 0);
        assert!(weak.upgrade().is_some());
        drop(in_flight);
        assert!(weak.upgrade().is_none());
        cache.configure_capacity(6000);
        cache.remember(
            first,
            &manifest,
            vec![Arc::new(vec![0; 6000])],
            &verified(1),
        );
        assert_eq!(cache.metrics().entries, 0);
    }
    #[test]
    fn whole_blob_cache_exact_manifest_identity_clock_eviction_and_poison_fallback() {
        let cache = WholeBlobCache::default();
        cache.configure_capacity(1024 * 1024);
        let manifest = Arc::new(vec![1; 100]);
        let id = BlockId::for_payload(&manifest);
        let source = Arc::new(vec![2; 100]);
        cache.remember(id, &manifest, vec![source.clone()], &verified(1));
        assert!(cache
            .lookup(
                id,
                &Arc::new(manifest.as_ref().clone()),
                verified(1).identity()
            )
            .is_none());
        assert!(cache
            .lookup(id, &manifest, verified(2).identity())
            .is_none());
        let proof = cache.lookup(id, &manifest, verified(1).identity()).unwrap();
        assert!(!proof.matches_chunk(0, &Arc::new(source.as_ref().clone())));
        assert!(!proof.matches_chunk(1, &source));
        assert!(!proof.matches_count(2));
        cache.configure_capacity(0);
        assert!(cache
            .lookup(id, &manifest, verified(1).identity())
            .is_none());
        assert_eq!(cache.metrics().accounted_bytes, 0);
        assert_eq!(cache.metrics().recency_entries, 0);
        let _ = std::panic::catch_unwind(|| {
            let _guard = cache.state.write().unwrap();
            panic!("optional metadata poison");
        });
        assert!(cache
            .lookup(id, &manifest, verified(1).identity())
            .is_none());
        cache.remember(id, &manifest, vec![source], &verified(1));
        assert!(!cache.metrics().available);
    }
}
