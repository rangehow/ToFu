//! Budgeted decompression/hash certificates bound to the exact current immutable
//! encoded block. Entry: DecodedChunkCache::decode after source reading succeeds.
//! Scope/manifest checks and whole-blob proof ownership stay in BlobReader.

use super::{decode_chunk, ChunkBytes, CHUNK_HEADER_BYTES, CODEC_ZSTD};
use crate::block::BlockId;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

pub(crate) const HOT_CACHE_BUDGET_DIVISOR: usize = 16;
pub(crate) fn whole_cache_budget_divisor() -> usize {
    super::whole_cache::HOT_CACHE_BUDGET_DIVISOR
}
const BASE_BYTES: usize = 4096;
const ENTRY_BYTES: usize = 512;
struct Entry {
    encoded: Arc<Vec<u8>>,
    decoded: Arc<Vec<u8>>,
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
    fn get(&self, id: BlockId, encoded: &Arc<Vec<u8>>, logical: u32) -> Option<Arc<Vec<u8>>> {
        let entry = self.entries.get(&id).filter(|entry| {
            Arc::ptr_eq(&entry.encoded, encoded) && entry.decoded.len() == logical as usize
        })?;
        if !entry.referenced.load(Ordering::Relaxed) {
            entry.referenced.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(&entry.decoded))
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
    fn insert(&mut self, id: BlockId, encoded: &Arc<Vec<u8>>, decoded: &Arc<Vec<u8>>) {
        let Some(charge) = encoded
            .capacity()
            .checked_add(decoded.capacity())
            .and_then(|n| n.checked_add(ENTRY_BYTES))
        else {
            return;
        };
        let payload_budget = self.capacity.saturating_sub(BASE_BYTES);
        if charge > payload_budget {
            return;
        }
        if let Some(existing) = self.entries.get_mut(&id) {
            self.payload_bytes -= existing.charge;
            existing.encoded = Arc::clone(encoded);
            existing.decoded = Arc::clone(decoded);
            existing.charge = charge;
            existing.referenced.store(true, Ordering::Relaxed);
            self.payload_bytes += charge;
        } else {
            while !self.entries.is_empty()
                && self.payload_bytes.saturating_add(charge) > payload_budget
            {
                if !self.evict_one() {
                    break;
                }
            }
            self.entries.insert(
                id,
                Entry {
                    encoded: Arc::clone(encoded),
                    decoded: Arc::clone(decoded),
                    charge,
                    referenced: AtomicBool::new(false),
                },
            );
            self.clock.push_back(id);
            self.payload_bytes += charge;
        }
        self.trim();
    }
}
#[derive(Default)]
pub(crate) struct DecodedChunkCache {
    state: RwLock<State>,
    hits: AtomicU64,
    misses: AtomicU64,
    pub(super) whole: super::whole_cache::WholeBlobCache,
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedChunkCacheMetrics {
    pub whole_blob: super::whole_cache::WholeBlobCacheMetrics,
    pub available: bool,
    pub capacity_bytes: usize,
    pub accounted_bytes: usize,
    pub entries: usize,
    pub recency_entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}
#[derive(Clone)]
pub struct DecodedChunkCacheObserver(Arc<DecodedChunkCache>);
impl DecodedChunkCacheObserver {
    pub fn metrics(&self) -> DecodedChunkCacheMetrics {
        self.0.metrics()
    }
}
impl DecodedChunkCache {
    pub(crate) fn observer(self: &Arc<Self>) -> DecodedChunkCacheObserver {
        DecodedChunkCacheObserver(Arc::clone(self))
    }
    pub(crate) fn configure_capacity(&self, capacity: usize) {
        self.whole.configure_capacity(
            capacity / (super::whole_cache::HOT_CACHE_BUDGET_DIVISOR / HOT_CACHE_BUDGET_DIVISOR),
        );
        if let Ok(mut state) = self.state.write() {
            state.capacity = capacity;
            state.trim();
        }
    }
    /// Removes decoded chunk and whole-blob certificates whose blocks have been
    /// proven dead by GC, dropping strong `Arc<Vec<u8>>` payload handles.
    pub(crate) fn evict_blocks(&self, ids: &[BlockId]) {
        if ids.is_empty() {
            return;
        }
        self.whole.evict_blocks(ids);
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
    pub(crate) fn decode(
        &self,
        id: BlockId,
        encoded: &Arc<Vec<u8>>,
        logical: u32,
    ) -> std::io::Result<ChunkBytes> {
        // Raw chunks gain no decompression reuse; malformed headers still enter
        // the original decoder. Never infer a certificate from a header alone.
        if encoded.len() < CHUNK_HEADER_BYTES || encoded[12] != CODEC_ZSTD {
            return decode_chunk(encoded, logical).map(ChunkBytes::Owned);
        }
        let decoded = {
            let _access = crate::fsync_stats::StageTimer::diagnostic(
                crate::fsync_stats::STAGE_BLOB_CHUNK_CACHE_ACCESS,
            );
            match self.state.read() {
                Ok(state) => {
                    let hit = state.get(id, encoded, logical);
                    if hit.is_some() {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.misses.fetch_add(1, Ordering::Relaxed);
                    }
                    hit
                }
                Err(_) => None,
            }
        };
        if let Some(decoded) = decoded {
            crate::request_profile::work(crate::request_profile::Work::BlobChunkProofReuse, 1);
            crate::request_profile::work(
                crate::request_profile::Work::BlobChunkProofBytes,
                decoded.len() as u64,
            );
            return Ok(ChunkBytes::Shared(decoded));
        }
        // Validation/decompression never holds the optional metadata lock.
        let decoded = decode_chunk(encoded, logical)?;
        let mut state = match self.state.write() {
            Ok(state) => state,
            Err(_) => return Ok(ChunkBytes::Owned(decoded)),
        };
        let fits = encoded
            .capacity()
            .checked_add(decoded.capacity())
            .and_then(|bytes| bytes.checked_add(BASE_BYTES + ENTRY_BYTES))
            .is_some_and(|bytes| bytes <= state.capacity);
        if !fits {
            return Ok(ChunkBytes::Owned(decoded));
        }
        let decoded = Arc::new(decoded);
        state.insert(id, encoded, &decoded);
        Ok(ChunkBytes::Shared(decoded))
    }
    fn metrics(&self) -> DecodedChunkCacheMetrics {
        let state = self.state.read().ok();
        DecodedChunkCacheMetrics {
            whole_blob: self.whole.metrics(),
            available: state.is_some(),
            capacity_bytes: state.as_ref().map_or(0, |s| s.capacity),
            accounted_bytes: state.as_ref().map_or(0, |s| s.accounted()),
            entries: state.as_ref().map_or(0, |s| s.entries.len()),
            recency_entries: state.as_ref().map_or(0, |s| s.clock.len()),
            hits: if state.is_some() {
                self.hits.load(Ordering::Relaxed)
            } else {
                0
            },
            misses: if state.is_some() {
                self.misses.load(Ordering::Relaxed)
            } else {
                0
            },
            evictions: state.as_ref().map_or(0, |s| s.evictions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn encoded(byte: u8) -> Arc<Vec<u8>> {
        Arc::new(super::super::encode_chunk(&vec![byte; 32768]).unwrap())
    }
    #[test]
    fn decoded_chunk_cache_binds_current_immutable_source_and_logical_length() {
        let cache = DecodedChunkCache::default();
        cache.configure_capacity(1024 * 1024);
        let encoded = encoded(b'a');
        let id = BlockId::for_payload(&encoded);
        assert_eq!(
            cache.decode(id, &encoded, 32768).unwrap().as_slice(),
            vec![b'a'; 32768]
        );
        let certificate = cache.decode(id, &encoded, 32768).unwrap();
        assert_eq!(certificate.as_slice(), vec![b'a'; 32768]);
        assert_eq!(cache.metrics().hits, 1);
        let other_allocation = Arc::new(encoded.as_ref().clone());
        cache.decode(id, &other_allocation, 32768).unwrap();
        assert_eq!(cache.metrics().hits, 1);
        assert_eq!(
            cache
                .decode(id, &other_allocation, 32767)
                .err()
                .unwrap()
                .to_string(),
            "blob chunk header or length mismatch"
        );
        let mut corrupted = other_allocation.as_ref().clone();
        corrupted[24] ^= 1;
        assert_eq!(
            cache
                .decode(id, &Arc::new(corrupted), 32768)
                .err()
                .unwrap()
                .to_string(),
            "blob chunk logical hash mismatch"
        );
        assert_eq!(certificate.as_slice(), vec![b'a'; 32768]);
    }
    #[test]
    fn decoded_chunk_cache_bounds_payload_capacity_recency_and_releases_all_pins() {
        let cache = DecodedChunkCache::default();
        let a = encoded(b'a');
        let b = encoded(b'b');
        let ai = BlockId::for_payload(&a);
        let bi = BlockId::for_payload(&b);
        cache.configure_capacity(BASE_BYTES + ENTRY_BYTES + a.capacity() + 32768);
        let decoded = cache.decode(ai, &a, 32768).unwrap();
        let decoded = match decoded {
            ChunkBytes::Shared(p) => p,
            _ => panic!("not admitted"),
        };
        let weak = Arc::downgrade(&decoded);
        drop(decoded);
        for _ in 0..10000 {
            cache.decode(ai, &a, 32768).unwrap();
        }
        assert_eq!(cache.metrics().recency_entries, 1);
        assert_eq!(cache.metrics().entries, 1);
        cache.decode(bi, &b, 32768).unwrap();
        assert!(weak.upgrade().is_none());
        assert!(cache.metrics().accounted_bytes <= cache.metrics().capacity_bytes);
        cache.decode(ai, &a, 32768).unwrap();
        assert_eq!(cache.metrics().entries, 1);
        cache.configure_capacity(0);
        assert_eq!(
            (
                cache.metrics().entries,
                cache.metrics().recency_entries,
                cache.metrics().accounted_bytes
            ),
            (0, 0, 0)
        );
        cache.decode(ai, &a, 32768).unwrap();
        assert_eq!(cache.metrics().accounted_bytes, 0);
    }
    #[test]
    fn decoded_chunk_cache_poison_falls_back_and_never_admits_invalid_chunks() {
        let cache = DecodedChunkCache::default();
        cache.configure_capacity(1024 * 1024);
        let encoded = encoded(b'a');
        let id = BlockId::for_payload(&encoded);
        cache.decode(id, &encoded, 32768).unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _state = cache.state.write().unwrap();
            panic!("fixture poison")
        });
        assert!(!cache.metrics().available);
        assert_eq!(
            cache.decode(id, &encoded, 32768).unwrap().as_slice(),
            vec![b'a'; 32768]
        );
        assert!(cache.decode(id, &encoded, 1).is_err());
    }
}
