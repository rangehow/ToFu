//! Bounded freshness-aware LRU cache for parsed memory frontmatter.
//!
//! Pure-Rust owner replacing `lib/memory/storage/_metadata_cache.py` internals.

use std::collections::{HashMap, VecDeque};

use serde_json::{json, Map, Value};

use crate::frontmatter::py_json_dumps;

pub type MemoryFileFingerprint = [i64; 5];
pub const MEMORY_METADATA_FINGERPRINT_SETTLE_NS: i64 = 2_100_000_000;

struct CacheEntry {
    fingerprint: MemoryFileFingerprint,
    metadata: Map<String, Value>,
    weight: usize,
}

#[derive(Default)]
struct CacheMetrics {
    hits: usize,
    misses: usize,
    evictions: usize,
    stale: usize,
    unstable: usize,
    oversized: usize,
    unfreezable: usize,
}

/// Bounded LRU keyed by canonical file identity and exact 5-tuple stat fingerprint.
pub struct MemoryMetadataCache {
    max_entries: usize,
    max_bytes: usize,
    fingerprint_settle_ns: i64,
    entries: HashMap<String, CacheEntry>,
    order: VecDeque<String>,
    retained_bytes: usize,
    metrics: CacheMetrics,
}

impl MemoryMetadataCache {
    pub fn new(max_entries: usize, max_bytes: usize, fingerprint_settle_ns: i64) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            fingerprint_settle_ns: fingerprint_settle_ns.max(0),
            entries: HashMap::new(),
            order: VecDeque::new(),
            retained_bytes: 0,
            metrics: CacheMetrics::default(),
        }
    }

    pub fn weight(identity: &str, metadata: &Map<String, Value>) -> usize {
        let encoded = py_json_dumps(&Value::Object(metadata.clone()), true, true);
        256 + identity.len() * 2 + encoded.len().max(2) * 4
    }

    fn remove_key(&mut self, identity: &str) -> Option<CacheEntry> {
        let removed = self.entries.remove(identity)?;
        self.retained_bytes = self.retained_bytes.saturating_sub(removed.weight);
        if let Some(pos) = self.order.iter().position(|k| k == identity) {
            self.order.remove(pos);
        }
        Some(removed)
    }

    fn touch(&mut self, identity: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == identity) {
            self.order.remove(pos);
        }
        self.order.push_back(identity.to_string());
    }

    pub fn lookup(
        &mut self,
        identity: &str,
        fingerprint: MemoryFileFingerprint,
        now_ns: i64,
    ) -> Option<Map<String, Value>> {
        let Some(entry) = self.entries.get(identity) else {
            self.metrics.misses += 1;
            return None;
        };
        if entry.fingerprint != fingerprint {
            self.remove_key(identity);
            self.metrics.stale += 1;
            self.metrics.misses += 1;
            return None;
        }
        let newest_revision_ns = fingerprint[3].max(fingerprint[4]);
        if self.fingerprint_settle_ns > 0
            && newest_revision_ns >= now_ns.saturating_sub(self.fingerprint_settle_ns)
        {
            self.metrics.unstable += 1;
            self.metrics.misses += 1;
            return None;
        }
        let meta = entry.metadata.clone();
        self.touch(identity);
        self.metrics.hits += 1;
        Some(meta)
    }

    pub fn peek_metadata(&self, identity: &str) -> Option<&Map<String, Value>> {
        self.entries.get(identity).map(|e| &e.metadata)
    }

    pub fn store_with_evictions(
        &mut self,
        identity: &str,
        fingerprint: MemoryFileFingerprint,
        metadata: Map<String, Value>,
        read_started_ns: Option<i64>,
    ) -> (bool, Vec<String>) {
        let mut evicted_keys = Vec::new();
        if let Some(started) = read_started_ns {
            let newest = fingerprint[3].max(fingerprint[4]);
            if self.fingerprint_settle_ns > 0
                && started.saturating_sub(newest) < self.fingerprint_settle_ns
            {
                if self.remove_key(identity).is_some() {
                    evicted_keys.push(identity.to_string());
                }
                self.metrics.unstable += 1;
                return (false, evicted_keys);
            }
        }
        let weight = Self::weight(identity, &metadata);
        if self.remove_key(identity).is_some() {
            evicted_keys.push(identity.to_string());
        }
        if weight > self.max_bytes {
            self.metrics.oversized += 1;
            return (false, evicted_keys);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.retained_bytes + weight > self.max_bytes)
        {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(evicted) = self.entries.remove(&oldest) {
                    self.retained_bytes = self.retained_bytes.saturating_sub(evicted.weight);
                    self.metrics.evictions += 1;
                    evicted_keys.push(oldest);
                }
            } else {
                break;
            }
        }
        self.entries.insert(
            identity.to_string(),
            CacheEntry {
                fingerprint,
                metadata,
                weight,
            },
        );
        self.order.push_back(identity.to_string());
        self.retained_bytes += weight;
        (true, evicted_keys)
    }

    pub fn store(
        &mut self,
        identity: &str,
        fingerprint: MemoryFileFingerprint,
        metadata: Map<String, Value>,
        read_started_ns: Option<i64>,
    ) -> bool {
        self.store_with_evictions(identity, fingerprint, metadata, read_started_ns)
            .0
    }

    pub fn record_unfreezable(&mut self) {
        self.metrics.unfreezable += 1;
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.retained_bytes = 0;
        self.metrics = CacheMetrics::default();
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "entries": self.entries.len(),
            "retainedBytes": self.retained_bytes,
            "maxEntries": self.max_entries,
            "maxBytes": self.max_bytes,
            "hits": self.metrics.hits,
            "misses": self.metrics.misses,
            "evictions": self.metrics.evictions,
            "stale": self.metrics.stale,
            "unstable": self.metrics.unstable,
            "oversized": self.metrics.oversized,
            "unfreezable": self.metrics.unfreezable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_settle_window_and_lru_eviction() {
        let mut cache = MemoryMetadataCache::new(2, 65_536, MEMORY_METADATA_FINGERPRINT_SETTLE_NS);
        let fp = [1, 2, 100, 10, 10];
        let mut m1 = Map::new();
        m1.insert("name".into(), json!("one"));
        // Inside settle window -> refused
        assert!(!cache.store("/a.md", fp, m1.clone(), Some(100)));
        // Past settle window -> accepted
        assert!(cache.store("/a.md", fp, m1.clone(), Some(10_000_000_000)));
        assert_eq!(
            cache.lookup("/a.md", fp, 10_000_000_000).unwrap()["name"],
            json!("one")
        );
        // Stale fingerprint -> miss + evicted
        assert!(cache
            .lookup("/a.md", [1, 2, 101, 10, 10], 10_000_000_000)
            .is_none());
        assert_eq!(cache.snapshot()["stale"], json!(1));
    }
}
