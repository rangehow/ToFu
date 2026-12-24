//! COW-root-keyed accelerated in-memory read cache for [`crate::HybridIndex`],
//! [`crate::VectorIndex`], and [`crate::Bm25Index`].
//!
//! # Responsibility
//!
//! Eliminates per-query KV tree traversals, JSON `DocMeta` parsing, and HNSW neighbor/vector
//! deserialization by compiling immutable, cache-line-friendly contiguous memory snapshots
//! ([`LoadedBranchIndex`]) keyed strictly by `(IndexScope, root_fingerprint: [u8; 32])`.
//!
//! # Exactness & Zero-Staleness Invariant
//!
//! In a Copy-on-Write (COW) B+Tree storage engine (such as `tofu-engine`), every committed
//! branch state is uniquely identified by its immutable cryptographic root `BlockId` (`[u8; 32]`).
//! Two reads with the same `(IndexScope, root_fingerprint)` observe bit-for-bit identical BM25
//! postings and HNSW graphs, while ANY mutation on a branch produces a brand-new `root_fingerprint`,
//! delivering **O(1) automatic invalidation** with **zero stale reads** and **zero cross-branch
//! leakage**.
//!
//! # Concurrency & Memory Layout
//!
//! - **Lock-free concurrent cache hits**: [`HybridReadCache`] protects its map with a standard
//!   [`RwLock`] and tracks LRU recency via per-entry [`AtomicU64`] timestamps, so cache hits
//!   acquire ONLY a shared read lock and never serialize concurrent readers.
//! - **Contiguous vector slabs**: uniform `Sq8` snapshots pack all quantized codes into one flat
//!   `Vec<u8>` (`num_nodes * dim` bytes) plus flat 12-byte affine parameter structs; uniform `Fp32`
//!   snapshots pack all floats into one flat `Vec<f32>`; mixed corpora decode seamlessly in a
//!   unified fallback slab.
//! - **CSR HNSW adjacency + bitset `visited`**: base-layer (`lc == 0`) adjacency lists live in two
//!   flat `Vec<u32>` CSR arrays indexed by dense node slot `0..num_nodes`, and HNSW traversal uses
//!   a compact `Vec<u64>` visited bitset instead of a `HashSet<u64>`.
//! - **100% exact equivalence**: every scoring equation, IEEE-754 summation order, HNSW heap
//!   tie-break, and RRF/temporal ranking matches the uncached KV execution path bit-for-bit.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};

use serde_json::Value;

use crate::bm25::{
    decode_doc_meta_header, decode_posting, decode_u64_le, unique_query_terms, Bm25Index,
    CorpusStats, SearchFilter, SearchHit, BM25_B, BM25_K1,
};
use crate::hybrid::{apply_temporal_boost, HybridHit, HybridIndex, HybridQuery};
use crate::kv::KvRead;
use crate::vector::{
    decode_fp32_slice_into, decode_neighbors_into, effective_ef_search, metric_distance,
    parse_raw_vvec_header, sq8_distance, stored_distance, sum_u8, to_vector_hit, validate_vector,
    DecodedRawVvec, DistanceMetric, QueryVector, Sq8Params, StoredVector, VectorHit, VectorIndex,
    VectorIndexMeta, EXACT_SCAN_THRESHOLD,
};
use crate::{IndexError, IndexScope};

/// Default maximum number of immutable `(IndexScope, root_fingerprint)` snapshots retained by
/// [`HybridReadCache`] before LRU eviction.
pub const DEFAULT_CACHE_CAPACITY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    scope: IndexScope,
    root_fingerprint: [u8; 32],
}

#[derive(Debug)]
struct CacheEntry {
    snapshot: Arc<LoadedBranchIndex>,
    last_access: AtomicU64,
}

/// Thread-safe, bounded LRU cache of compiled immutable [`LoadedBranchIndex`] snapshots keyed by
/// `(IndexScope, root_fingerprint: [u8; 32])`.
#[derive(Debug)]
pub struct HybridReadCache {
    max_entries: usize,
    clock: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    entries: RwLock<HashMap<CacheKey, CacheEntry>>,
}

impl Default for HybridReadCache {
    fn default() -> Self {
        Self::new()
    }
}

impl HybridReadCache {
    /// Creates a read cache with [`DEFAULT_CACHE_CAPACITY`] snapshot slots.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }

    /// Creates a read cache retaining at most `max_entries` compiled branch snapshots.
    ///
    /// Passing `0` disables caching cleanly (every query loads a fresh snapshot without storing it).
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            max_entries,
            clock: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            entries: RwLock::new(HashMap::with_capacity(max_entries.min(256))),
        }
    }

    /// Returns the configured maximum number of cached snapshots.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.max_entries
    }

    /// Returns the number of currently cached `(IndexScope, root_fingerprint)` snapshots.
    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Returns `true` if no snapshots are currently cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the cumulative number of cache hits since creation.
    #[inline]
    pub fn hits(&self) -> u64 {
        self.hits.load(AtomicOrdering::Relaxed)
    }

    /// Returns the cumulative number of cache misses since creation.
    #[inline]
    pub fn misses(&self) -> u64 {
        self.misses.load(AtomicOrdering::Relaxed)
    }

    /// Returns `true` if a compiled snapshot is currently cached for `(scope, root_fingerprint)`.
    pub fn contains(&self, scope: &IndexScope, root_fingerprint: [u8; 32]) -> bool {
        let key = CacheKey {
            scope: scope.clone(),
            root_fingerprint,
        };
        self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }

    /// Explicitly evicts the cached snapshot for `(scope, root_fingerprint)`, if present.
    pub fn invalidate(&self, scope: &IndexScope, root_fingerprint: [u8; 32]) -> bool {
        let key = CacheKey {
            scope: scope.clone(),
            root_fingerprint,
        };
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
            .is_some()
    }

    /// Drops all cached snapshots without resetting cumulative hit/miss counters.
    pub fn clear(&self) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn get_snapshot(&self, key: &CacheKey) -> Option<Arc<LoadedBranchIndex>> {
        if self.max_entries == 0 {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(key) {
            let tick = self.clock.fetch_add(1, AtomicOrdering::Relaxed) + 1;
            entry.last_access.store(tick, AtomicOrdering::Relaxed);
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Some(Arc::clone(&entry.snapshot));
        }
        None
    }

    /// Returns the shared snapshot for `key`, atomically reserving a fresh
    /// branch under the write lock on first sight. Concurrent first-callers
    /// therefore share one `LoadedBranchIndex` (and its single-flight
    /// sub-index loads) instead of each building a private branch, loading
    /// the full corpus, and discarding all but one copy at insert time.
    /// Hit/miss accounting matches the previous get-then-insert flow: a
    /// caller that finds an existing entry (fast path or after waiting on
    /// the write lock) is a hit; the reserving caller is the single miss.
    /// With capacity 0 every call gets a fresh, unstored branch.
    fn get_or_create_snapshot(&self, key: &CacheKey) -> Arc<LoadedBranchIndex> {
        if self.max_entries == 0 {
            self.misses.fetch_add(1, AtomicOrdering::Relaxed);
            return Arc::new(LoadedBranchIndex::new());
        }
        if let Some(existing) = self.get_snapshot(key) {
            return existing;
        }
        let tick = self.clock.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(key) {
            existing.last_access.store(tick, AtomicOrdering::Relaxed);
            self.hits.fetch_add(1, AtomicOrdering::Relaxed);
            return Arc::clone(&existing.snapshot);
        }
        self.misses.fetch_add(1, AtomicOrdering::Relaxed);
        while guard.len() >= self.max_entries {
            let lru_key = guard
                .iter()
                .min_by_key(|(_, entry)| entry.last_access.load(AtomicOrdering::Relaxed))
                .map(|(k, _)| k.clone());
            match lru_key {
                Some(k) => {
                    guard.remove(&k);
                }
                None => break,
            }
        }
        let snapshot = Arc::new(LoadedBranchIndex::new());
        guard.insert(
            key.clone(),
            CacheEntry {
                snapshot: Arc::clone(&snapshot),
                last_access: AtomicU64::new(tick),
            },
        );
        snapshot
    }

    /// Executes a cached BM25 search backed by `self`.
    pub(crate) fn search_bm25<K: KvRead + ?Sized>(
        &self,
        index: &Bm25Index,
        kv: &K,
        root_fingerprint: [u8; 32],
        query: &str,
        filter: &SearchFilter,
        limit: usize,
    ) -> Result<Vec<SearchHit>, IndexError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let query_terms = unique_query_terms(query);
        if query_terms.is_empty() {
            return Ok(Vec::new());
        }

        let key = CacheKey {
            scope: index.scope().clone(),
            root_fingerprint,
        };
        let snapshot = self.get_or_create_snapshot(&key);

        let bm25_snap = snapshot.get_or_load_bm25(index, kv)?;

        let ranked = bm25_snap.search_ranked_terms(&query_terms, filter, limit);
        let mut hits = Vec::with_capacity(ranked.len());
        for hit in ranked {
            let doc = &bm25_snap.table.docs[hit.doc_idx as usize];
            hits.push(SearchHit {
                doc_id: doc.doc_id.clone(),
                score: hit.score,
                matched_terms: materialize_cached_terms(
                    &query_terms,
                    hit.term_mask,
                    hit.extra_terms,
                ),
                metadata: doc.metadata.clone(),
                namespace: doc.namespace.clone(),
                created_at_ms: doc.created_at_ms,
            });
        }
        Ok(hits)
    }

    /// Executes a cached vector ANN / exact search backed by `self`.
    pub(crate) fn search_vectors<K: KvRead + ?Sized>(
        &self,
        index: &VectorIndex,
        kv: &K,
        root_fingerprint: [u8; 32],
        query: &[f32],
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        validate_vector(query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let key = CacheKey {
            scope: index.scope().clone(),
            root_fingerprint,
        };
        let snapshot = self.get_or_create_snapshot(&key);

        let meta = snapshot.vector_query_meta(index, kv, query)?;
        let vec_snap = snapshot.get_or_load_vector(index, kv, meta)?;

        let Some(meta) = vec_snap.meta else {
            return Ok(Vec::new());
        };
        let slots = vec_snap.search_slots(query, limit);
        Ok(slots
            .into_iter()
            .map(|(slot, dist)| {
                to_vector_hit(vec_snap.doc_ids[slot as usize].clone(), meta.metric, dist)
            })
            .collect())
    }

    /// Executes a cached hybrid (BM25 + HNSW + RRF + filter + temporal boost) search backed by `self`.
    pub(crate) fn search_hybrid<K: KvRead + ?Sized>(
        &self,
        index: &HybridIndex,
        kv: &K,
        root_fingerprint: [u8; 32],
        query: &HybridQuery,
    ) -> Result<Vec<HybridHit>, IndexError> {
        if !query.rrf_k.is_finite() || query.rrf_k <= 0.0 {
            return Err(IndexError::InvalidArgument(format!(
                "rrf_k must be finite and > 0.0, got {}",
                query.rrf_k
            )));
        }
        if let Some(tb) = query.temporal_boost {
            if !tb.weight.is_finite() || tb.weight < 0.0 {
                return Err(IndexError::InvalidArgument(format!(
                    "temporal_boost.weight must be finite and >= 0.0, got {}",
                    tb.weight
                )));
            }
        }
        if query.limit == 0 {
            return Ok(Vec::new());
        }

        let text_query = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let vec_query = query.embedding.as_deref();

        if text_query.is_none() && vec_query.is_none() {
            return Ok(Vec::new());
        }
        if let Some(emb) = vec_query {
            validate_vector(emb)?;
        }

        let filter = SearchFilter {
            namespace: query.namespace.clone(),
            metadata_eq: query.metadata_eq.clone(),
        };
        let is_dual = text_query.is_some() && vec_query.is_some();
        let candidate_limit = if is_dual {
            query.limit.saturating_mul(4).max(64)
        } else {
            query.limit
        };
        let k = f64::from(query.rrf_k);

        let key = CacheKey {
            scope: index.scope().clone(),
            root_fingerprint,
        };
        let snapshot = self.get_or_create_snapshot(&key);

        // A caller may retry incompatible embeddings as text-only. Check the
        // stored shape before either leg scans the corpus or computes ranks.
        let vector_meta = match vec_query {
            Some(emb) => snapshot.vector_query_meta(index.vector(), kv, emb)?,
            None => None,
        };

        // 1. Both legs need the same document table for filters, timestamps and hit details.
        // Only a query with text terms needs the inverted index.
        let query_terms = match text_query {
            Some(text) => unique_query_terms(text),
            None => Vec::new(),
        };
        let (table, bm25_ranked) = if query_terms.is_empty() {
            (
                snapshot.get_or_load_documents(index.bm25(), kv)?,
                Vec::new(),
            )
        } else {
            let bm25 = snapshot.get_or_load_bm25(index.bm25(), kv)?;
            let ranked = bm25.search_ranked_terms(&query_terms, &filter, candidate_limit);
            (Arc::clone(&bm25.table), ranked)
        };

        // 2. Vector retrieval leg.
        let vec_snap_opt = match vec_query {
            Some(_) => Some(snapshot.get_or_load_vector(index.vector(), kv, vector_meta)?),
            None => None,
        };

        let vec_to_bm25_opt = vec_snap_opt
            .as_ref()
            .map(|vs| snapshot.get_or_build_vec_to_bm25(&table, vs));

        let vec_ranked = match (vec_query, &vec_snap_opt, &vec_to_bm25_opt) {
            (Some(emb), Some(vec_snap), Some(vec_to_bm25)) => {
                if filter.is_empty() {
                    vec_snap.search_slots(emb, candidate_limit)
                } else {
                    vec_snap.search_slots_filtered(emb, candidate_limit, |slot| {
                        match vec_to_bm25[slot as usize] {
                            Some(doc_idx) => {
                                let doc = &table.docs[doc_idx as usize];
                                filter.matches(&doc.namespace, &doc.metadata)
                            }
                            None => false,
                        }
                    })
                }
            }
            _ => Vec::new(),
        };

        // 3. Reciprocal Rank Fusion + optional temporal recency boost.
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        enum MergeKey {
            Bm25Doc(u32),
            VecOnly(u32),
        }

        struct Accumulator {
            bm25_doc_idx: Option<u32>,
            vec_slot: Option<u32>,
            bm25_score: Option<f64>,
            bm25_rank: Option<usize>,
            vector_score: Option<f32>,
            vector_distance: Option<f32>,
            vector_rank: Option<usize>,
            term_mask: u64,
            extra_terms: Vec<usize>,
        }

        let mut merged: HashMap<MergeKey, Accumulator> =
            HashMap::with_capacity(bm25_ranked.len() + vec_ranked.len());

        for (idx, bhit) in bm25_ranked.into_iter().enumerate() {
            merged.insert(
                MergeKey::Bm25Doc(bhit.doc_idx),
                Accumulator {
                    bm25_doc_idx: Some(bhit.doc_idx),
                    vec_slot: None,
                    bm25_score: Some(bhit.score),
                    bm25_rank: Some(idx + 1),
                    vector_score: None,
                    vector_distance: None,
                    vector_rank: None,
                    term_mask: bhit.term_mask,
                    extra_terms: bhit.extra_terms,
                },
            );
        }

        if let (Some(vec_snap), Some(vec_to_bm25)) = (&vec_snap_opt, &vec_to_bm25_opt) {
            if let Some(meta) = vec_snap.meta {
                for (idx, (slot, internal_dist)) in vec_ranked.into_iter().enumerate() {
                    let rank = idx + 1;
                    let vhit = to_vector_hit(String::new(), meta.metric, internal_dist);
                    let mkey = match vec_to_bm25[slot as usize] {
                        Some(doc_idx) => MergeKey::Bm25Doc(doc_idx),
                        None => MergeKey::VecOnly(slot),
                    };
                    if let Some(acc) = merged.get_mut(&mkey) {
                        acc.vec_slot = Some(slot);
                        acc.vector_score = Some(vhit.score);
                        acc.vector_distance = Some(vhit.distance);
                        acc.vector_rank = Some(rank);
                    } else {
                        let bm25_doc_idx = match mkey {
                            MergeKey::Bm25Doc(d) => Some(d),
                            MergeKey::VecOnly(_) => None,
                        };
                        merged.insert(
                            mkey,
                            Accumulator {
                                bm25_doc_idx,
                                vec_slot: Some(slot),
                                bm25_score: None,
                                bm25_rank: None,
                                vector_score: Some(vhit.score),
                                vector_distance: Some(vhit.distance),
                                vector_rank: Some(rank),
                                term_mask: 0,
                                extra_terms: Vec::new(),
                            },
                        );
                    }
                }
            }
        }

        let mut ranked: Vec<(&str, f64, f64, Accumulator)> = Vec::with_capacity(merged.len());
        for (_, acc) in merged {
            let mut rrf_score = 0.0_f64;
            if let Some(r) = acc.bm25_rank {
                rrf_score += 1.0 / (k + r as f64);
            }
            if let Some(r) = acc.vector_rank {
                rrf_score += 1.0 / (k + r as f64);
            }

            let (doc_id_str, created_at_ms): (&str, u64) = match acc.bm25_doc_idx {
                Some(doc_idx) => {
                    let doc = &table.docs[doc_idx as usize];
                    (doc.doc_id.as_str(), doc.created_at_ms)
                }
                None => {
                    let slot = acc.vec_slot.unwrap_or(0) as usize;
                    let doc_id = vec_snap_opt
                        .as_ref()
                        .and_then(|vs| vs.doc_ids.get(slot))
                        .map(String::as_str)
                        .unwrap_or("");
                    (doc_id, 0)
                }
            };

            let score = match query.temporal_boost {
                None => rrf_score,
                Some(tb) => apply_temporal_boost(rrf_score, created_at_ms, tb),
            };

            ranked.push((doc_id_str, score, rrf_score, acc));
        }

        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.0.cmp(b.0))
        });
        ranked.truncate(query.limit);

        let mut hits = Vec::with_capacity(ranked.len());
        for (doc_id_str, score, rrf_score, acc) in ranked {
            let (namespace, metadata, created_at_ms) = match acc.bm25_doc_idx {
                Some(doc_idx) => {
                    let doc = &table.docs[doc_idx as usize];
                    (
                        doc.namespace.clone(),
                        doc.metadata.clone(),
                        doc.created_at_ms,
                    )
                }
                None => (String::new(), Value::Null, 0),
            };
            hits.push(HybridHit {
                doc_id: doc_id_str.to_string(),
                score,
                rrf_score,
                bm25_score: acc.bm25_score,
                bm25_rank: acc.bm25_rank,
                vector_score: acc.vector_score,
                vector_distance: acc.vector_distance,
                vector_rank: acc.vector_rank,
                matched_terms: materialize_cached_terms(
                    &query_terms,
                    acc.term_mask,
                    acc.extra_terms,
                ),
                namespace,
                metadata,
                created_at_ms,
            });
        }

        Ok(hits)
    }
}

/// Immutable compiled in-memory index snapshot for one `(IndexScope, root_fingerprint)` pair.
///
/// The document table, BM25 postings, vectors and cross-index mapping load on first demand.
/// Text-only queries never scan vector blobs and vector-only queries never scan BM25 postings.
#[derive(Debug)]
pub struct LoadedBranchIndex {
    documents: RwLock<Option<Arc<DocumentTable>>>,
    bm25: RwLock<Option<Arc<LoadedBm25>>>,
    // Outer None means unread. An absent vmeta is also a valid snapshot result.
    vector_meta: RwLock<Option<Option<VectorIndexMeta>>>,
    vector: RwLock<Option<Arc<LoadedVector>>>,
    vec_to_bm25: RwLock<Option<Arc<Vec<Option<u32>>>>>,
}

impl LoadedBranchIndex {
    fn new() -> Self {
        Self {
            documents: RwLock::new(None),
            bm25: RwLock::new(None),
            vector_meta: RwLock::new(None),
            vector: RwLock::new(None),
            vec_to_bm25: RwLock::new(None),
        }
    }

    /// Returns `true` if the BM25 sub-index has been compiled into this snapshot.
    pub fn has_bm25(&self) -> bool {
        self.bm25
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Returns `true` if the HNSW vector sub-index has been compiled into this snapshot.
    pub fn has_vector(&self) -> bool {
        self.vector
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Returns the loaded BM25 document count, if BM25 has been materialized.
    pub fn bm25_doc_count(&self) -> Option<u64> {
        self.bm25
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|b| b.table.stats.doc_count)
    }

    /// Returns the loaded vector count, if the vector sub-index has been materialized.
    pub fn vector_count(&self) -> Option<u64> {
        self.vector
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|v| v.meta.map(|m| m.count))
    }

    fn get_or_load_documents<K: KvRead + ?Sized>(
        &self,
        index: &Bm25Index,
        kv: &K,
    ) -> Result<Arc<DocumentTable>, IndexError> {
        load_once(&self.documents, || {
            DocumentTable::load(index, kv).map(Arc::new)
        })
    }

    fn get_or_load_bm25<K: KvRead + ?Sized>(
        &self,
        index: &Bm25Index,
        kv: &K,
    ) -> Result<Arc<LoadedBm25>, IndexError> {
        load_once(&self.bm25, || {
            let table = self.get_or_load_documents(index, kv)?;
            LoadedBm25::load(index, kv, table).map(Arc::new)
        })
    }

    fn vector_query_meta<K: KvRead + ?Sized>(
        &self,
        index: &VectorIndex,
        kv: &K,
        query: &[f32],
    ) -> Result<Option<VectorIndexMeta>, IndexError> {
        let meta = load_once(&self.vector_meta, || index.metadata(kv))?;
        if let Some(meta) = meta {
            meta.validate_query(index.metric(), query)?;
        }
        Ok(meta)
    }

    fn get_or_load_vector<K: KvRead + ?Sized>(
        &self,
        index: &VectorIndex,
        kv: &K,
        meta: Option<VectorIndexMeta>,
    ) -> Result<Arc<LoadedVector>, IndexError> {
        load_once(&self.vector, || {
            LoadedVector::load(index, kv, meta).map(Arc::new)
        })
    }

    fn get_or_build_vec_to_bm25(
        &self,
        table: &DocumentTable,
        vec: &LoadedVector,
    ) -> Arc<Vec<Option<u32>>> {
        if let Some(existing) = self
            .vec_to_bm25
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return Arc::clone(existing);
        }
        // Single-flight: build under the write lock so concurrent callers
        // share one map instead of each building and discarding copies.
        let mut guard = self.vec_to_bm25.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        let mut map = Vec::with_capacity(vec.doc_ids.len());
        if table.docs.is_empty() {
            map.resize(vec.doc_ids.len(), None);
        } else {
            for doc_id in &vec.doc_ids {
                let idx = table
                    .docs
                    .binary_search_by(|d| d.doc_id.as_str().cmp(doc_id.as_str()))
                    .ok()
                    .and_then(|i| u32::try_from(i).ok());
                map.push(idx);
            }
        }
        let built = Arc::new(map);
        *guard = Some(Arc::clone(&built));
        built
    }
}

// First callers share a single load. Publish only complete components so a failed scan
// can be retried. Only BM25 acquires a second lock, always BM25 then documents.
fn load_once<T: Clone>(
    slot: &RwLock<Option<T>>,
    load: impl FnOnce() -> Result<T, IndexError>,
) -> Result<T, IndexError> {
    if let Some(existing) = slot.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Ok(existing.clone());
    }
    let mut guard = slot.write().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }
    let loaded = load()?;
    *guard = Some(loaded.clone());
    Ok(loaded)
}

// ============================================================================
// LoadedBm25: Compact CSR Inverted Index + Sorted Doc Table
// ============================================================================

#[derive(Debug)]
struct LoadedDoc {
    doc_id: String,
    token_len: u32,
    namespace: String,
    metadata: Value,
    created_at_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct CompactPosting {
    doc_idx: u32,
    tf: u32,
    doc_len: u32,
}

#[derive(Debug, Clone, Copy)]
struct TermEntry {
    df: u64,
    offset: u32,
    len: u32,
}

struct Bm25RankedDoc {
    doc_idx: u32,
    score: f64,
    term_mask: u64,
    extra_terms: Vec<usize>,
}

fn materialize_cached_terms(
    query_terms: &[String],
    mut term_mask: u64,
    extra_terms: Vec<usize>,
) -> Vec<String> {
    if !extra_terms.is_empty() {
        return extra_terms
            .into_iter()
            .map(|idx| query_terms[idx].clone())
            .collect();
    }
    if term_mask == 0 {
        return Vec::new();
    }
    let mut matched = Vec::with_capacity(term_mask.count_ones() as usize);
    while term_mask != 0 {
        let idx = term_mask.trailing_zeros() as usize;
        matched.push(query_terms[idx].clone());
        term_mask &= term_mask - 1;
    }
    matched
}

#[derive(Debug)]
struct DocumentTable {
    stats: CorpusStats,
    /// Strictly sorted ascending by `doc_id` so `doc_idx` order equals `doc_id` order.
    docs: Vec<LoadedDoc>,
}

impl DocumentTable {
    fn load<K: KvRead + ?Sized>(index: &Bm25Index, kv: &K) -> Result<Self, IndexError> {
        let stats = match kv.get(&index.meta_key())? {
            None => CorpusStats::default(),
            Some(bytes) => CorpusStats::decode(&bytes)?,
        };
        if stats.doc_count == 0 {
            return Ok(Self {
                stats,
                docs: Vec::new(),
            });
        }

        // Stream the DocMeta headers without materializing the per-document term lists.
        let doc_prefix = index.doc_prefix();
        // Compact postings address documents by u32. A corrupt header must
        // neither exceed that representation nor size the allocation.
        if stats.doc_count > u64::from(u32::MAX) {
            return Err(IndexError::Codec(
                "BM25 document count exceeds u32::MAX".to_string(),
            ));
        }
        let mut docs = Vec::new();
        kv.scan_prefix_each(&doc_prefix, &mut |key, val| {
            let doc_id_bytes = &key[doc_prefix.len()..];
            let doc_id_key = std::str::from_utf8(doc_id_bytes)
                .map_err(|e| IndexError::Codec(format!("non-UTF8 doc_id in doc key: {e}")))?;
            let meta = decode_doc_meta_header(doc_id_key, val)?;
            docs.push(LoadedDoc {
                doc_id: meta.doc_id,
                token_len: meta.token_len,
                namespace: meta.namespace,
                metadata: meta.metadata,
                created_at_ms: meta.created_at_ms,
            });
            Ok(())
        })?;
        // Guarantee ascending `doc_id` order even if a custom KvRead violates sort invariant.
        docs.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
        if docs.len() > u32::MAX as usize {
            return Err(IndexError::Codec(
                "BM25 document count exceeds u32::MAX".to_string(),
            ));
        }

        Ok(Self { stats, docs })
    }
}

#[derive(Debug)]
struct LoadedBm25 {
    table: Arc<DocumentTable>,
    /// Precomputed exact BM25 length normalization factor `k1 * (1 - b + b * (dl / avgdl))` per doc.
    doc_length_norms: Vec<f64>,
    terms: HashMap<String, TermEntry>,
    postings: Vec<CompactPosting>,
}

impl LoadedBm25 {
    fn load<K: KvRead + ?Sized>(
        index: &Bm25Index,
        kv: &K,
        table: Arc<DocumentTable>,
    ) -> Result<Self, IndexError> {
        let DocumentTable { stats, docs } = table.as_ref();
        if stats.doc_count == 0 {
            return Ok(Self {
                table,
                doc_length_norms: Vec::new(),
                terms: HashMap::new(),
                postings: Vec::new(),
            });
        }
        let n = stats.doc_count as f64;
        let avgdl = if stats.total_tokens == 0 {
            1.0
        } else {
            stats.total_tokens as f64 / n
        };
        let mut doc_length_norms: Vec<f64> = Vec::with_capacity(docs.len());
        let mut doc_id_to_idx: HashMap<&str, u32> = HashMap::with_capacity(docs.len());
        for (idx, doc) in docs.iter().enumerate() {
            doc_id_to_idx.insert(doc.doc_id.as_str(), idx as u32);
            let dl = f64::from(doc.token_len);
            doc_length_norms.push(BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl)));
        }

        // Load exact document frequencies (`df/<term>`), streamed.
        let df_prefix = index.df_prefix();
        let mut df_map: HashMap<String, u64> = HashMap::new();
        kv.scan_prefix_each(&df_prefix, &mut |key, val| {
            let term_bytes = &key[df_prefix.len()..];
            let term = std::str::from_utf8(term_bytes)
                .map_err(|e| IndexError::Codec(format!("non-UTF8 term in df key: {e}")))?;
            let df = decode_u64_le(val, "df")?;
            if df > 0 {
                df_map.insert(term.to_string(), df);
            }
            Ok(())
        })?;

        // Single streaming pass over `post/<term>\0<doc_id>` building flat CSR postings.
        let post_prefix = index.post_all_prefix();
        let mut terms: HashMap<String, TermEntry> = HashMap::with_capacity(df_map.len());
        let mut postings: Vec<CompactPosting> = Vec::new();

        let mut current_term: Option<String> = None;
        let mut current_df: u64 = 0;
        let mut current_offset: u32 = 0;

        kv.scan_prefix_each(&post_prefix, &mut |key, val| {
            let suffix = &key[post_prefix.len()..];
            let Some(nul_pos) = suffix.iter().position(|&b| b == 0) else {
                return Err(IndexError::Codec(
                    "malformed posting key missing NUL separator".to_string(),
                ));
            };
            let term = std::str::from_utf8(&suffix[..nul_pos])
                .map_err(|e| IndexError::Codec(format!("non-UTF8 term in posting key: {e}")))?;
            let doc_id = std::str::from_utf8(&suffix[nul_pos + 1..])
                .map_err(|e| IndexError::Codec(format!("non-UTF8 doc_id in posting key: {e}")))?;

            let same_term = current_term.as_deref() == Some(term);
            if !same_term {
                if let Some(prev_term) = current_term.take() {
                    let len = (postings.len() as u32).saturating_sub(current_offset);
                    if len > 0 {
                        terms.insert(
                            prev_term,
                            TermEntry {
                                df: current_df,
                                offset: current_offset,
                                len,
                            },
                        );
                    }
                }
                if let Some(&df) = df_map.get(term) {
                    current_term = Some(term.to_string());
                    current_df = df;
                    current_offset = u32::try_from(postings.len()).map_err(|_| {
                        IndexError::Codec("BM25 posting count exceeds u32::MAX".to_string())
                    })?;
                } else {
                    current_df = 0;
                    return Ok(());
                }
            }
            if current_df == 0 {
                return Ok(());
            }

            let (tf, doc_len_opt) = decode_posting(val)?;
            if tf == 0 {
                return Ok(());
            }
            let Some(&doc_idx) = doc_id_to_idx.get(doc_id) else {
                return Err(IndexError::Codec(format!(
                    "dangling posting references missing DocMeta '{doc_id}'"
                )));
            };
            let doc_len = doc_len_opt.unwrap_or(docs[doc_idx as usize].token_len);
            postings.push(CompactPosting {
                doc_idx,
                tf,
                doc_len,
            });
            Ok(())
        })?;

        if let Some(prev_term) = current_term.take() {
            let len = (postings.len() as u32).saturating_sub(current_offset);
            if len > 0 {
                terms.insert(
                    prev_term,
                    TermEntry {
                        df: current_df,
                        offset: current_offset,
                        len,
                    },
                );
            }
        }

        Ok(Self {
            table,
            doc_length_norms,
            terms,
            postings,
        })
    }

    #[inline]
    fn length_norm_for(&self, doc_idx: usize, posting_doc_len: u32, avgdl: f64) -> f64 {
        if self.table.docs[doc_idx].token_len == posting_doc_len {
            self.doc_length_norms[doc_idx]
        } else {
            let dl = f64::from(posting_doc_len);
            BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl))
        }
    }

    fn search_ranked_terms(
        &self,
        query_terms: &[String],
        filter: &SearchFilter,
        limit: usize,
    ) -> Vec<Bm25RankedDoc> {
        let has_filter = !filter.is_empty();
        self.rank_postings(query_terms, limit, |doc| {
            !has_filter || filter.matches(&doc.namespace, &doc.metadata)
        })
    }

    fn rank_postings(
        &self,
        query_terms: &[String],
        limit: usize,
        mut matches: impl FnMut(&LoadedDoc) -> bool,
    ) -> Vec<Bm25RankedDoc> {
        let DocumentTable { stats, docs } = self.table.as_ref();
        if limit == 0 || query_terms.is_empty() || stats.doc_count == 0 {
            return Vec::new();
        }

        let n = stats.doc_count as f64;
        let avgdl = if stats.total_tokens == 0 {
            1.0
        } else {
            stats.total_tokens as f64 / n
        };

        // Collect active `(term_idx, idf, postings_slice)` entries.
        let mut active_terms: Vec<(usize, f64, &[CompactPosting])> =
            Vec::with_capacity(query_terms.len());
        let mut total_postings = 0usize;
        for (term_idx, term) in query_terms.iter().enumerate() {
            let Some(entry) = self.terms.get(term.as_str()) else {
                continue;
            };
            if entry.df == 0 || entry.len == 0 {
                continue;
            }
            let df_f = entry.df as f64;
            let ratio = ((n - df_f + 0.5) / (df_f + 0.5)).max(0.0);
            let idf = (1.0 + ratio).ln();
            let start = entry.offset as usize;
            let end = start + entry.len as usize;
            let slice = &self.postings[start..end];
            total_postings += slice.len();
            active_terms.push((term_idx, idf, slice));
        }

        if active_terms.is_empty() {
            return Vec::new();
        }

        // Fast path for single-term queries: postings are already unique per `doc_idx`!
        if active_terms.len() == 1 {
            let (term_idx, idf, slice) = active_terms[0];
            let mut scored: Vec<(f64, u32)> = Vec::with_capacity(slice.len());
            for p in slice {
                if p.doc_len == 0 {
                    continue;
                }
                let doc_i = p.doc_idx as usize;
                if !matches(&docs[doc_i]) {
                    continue;
                }
                let length_norm = self.length_norm_for(doc_i, p.doc_len, avgdl);
                let tf_f = f64::from(p.tf);
                let score = idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + length_norm);
                if score > 0.0 {
                    scored.push((score, p.doc_idx));
                }
            }
            if scored.len() > limit {
                scored.select_nth_unstable_by(limit, |a, b| {
                    b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1))
                });
                scored.truncate(limit);
            }
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

            return scored
                .into_iter()
                .map(|(score, doc_idx)| Bm25RankedDoc {
                    doc_idx,
                    score,
                    term_mask: if term_idx < 64 { 1u64 << term_idx } else { 0 },
                    extra_terms: if term_idx < 64 {
                        Vec::new()
                    } else {
                        vec![term_idx]
                    },
                })
                .collect();
        }

        // A document can match many terms. Its first posting records either a
        // rejection or the next accumulator slot, which that posting then fills.
        // DocumentTable admits at most u32::MAX docs, so REJECTED is never a position.
        const REJECTED: u32 = u32::MAX;
        let mut first_position = |doc_idx: u32, next: usize| {
            if matches(&docs[doc_idx as usize]) {
                next as u32
            } else {
                REJECTED
            }
        };

        // Zero-per-doc-allocation fast path for queries with <= 64 unique terms (99.99%+ of queries):
        // tracks matched terms in a compact `u64` bitmask and uses a flat dense table whenever
        // postings density beats hashing.
        if query_terms.len() <= 64 {
            #[derive(Clone, Copy)]
            struct FastAccum {
                doc_idx: u32,
                length_norm: f64,
                score: f64,
                term_mask: u64,
            }

            let mut accums: Vec<FastAccum> = Vec::with_capacity(total_postings.min(docs.len()));

            // Dense slots need a second sentinel. At the full u32 document count
            // the sparse map can still represent unseen documents by absence.
            const UNSEEN: u32 = REJECTED - 1;
            if total_postings.saturating_mul(4) >= docs.len() && docs.len() <= UNSEEN as usize {
                let mut doc_to_pos = vec![UNSEEN; docs.len()];
                for (term_idx, idf, slice) in active_terms {
                    let bit = 1u64 << term_idx;
                    for p in slice {
                        if p.doc_len == 0 {
                            continue;
                        }
                        let doc_i = p.doc_idx as usize;
                        let pos = &mut doc_to_pos[doc_i];
                        if *pos == UNSEEN {
                            *pos = first_position(p.doc_idx, accums.len());
                        }
                        if *pos == REJECTED {
                            continue;
                        }
                        if let Some(acc) = accums.get_mut(*pos as usize) {
                            let tf_f = f64::from(p.tf);
                            acc.score += idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + acc.length_norm);
                            acc.term_mask |= bit;
                        } else {
                            let length_norm = self.length_norm_for(doc_i, p.doc_len, avgdl);
                            let tf_f = f64::from(p.tf);
                            let score = idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + length_norm);
                            accums.push(FastAccum {
                                doc_idx: p.doc_idx,
                                length_norm,
                                score,
                                term_mask: bit,
                            });
                        }
                    }
                }
            } else {
                let mut doc_to_pos: HashMap<u32, u32> =
                    HashMap::with_capacity(total_postings.min(docs.len()));
                for (term_idx, idf, slice) in active_terms {
                    let bit = 1u64 << term_idx;
                    for p in slice {
                        if p.doc_len == 0 {
                            continue;
                        }
                        let pos = *doc_to_pos
                            .entry(p.doc_idx)
                            .or_insert_with(|| first_position(p.doc_idx, accums.len()));
                        if pos == REJECTED {
                            continue;
                        }
                        if let Some(acc) = accums.get_mut(pos as usize) {
                            let tf_f = f64::from(p.tf);
                            acc.score += idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + acc.length_norm);
                            acc.term_mask |= bit;
                        } else {
                            let doc_i = p.doc_idx as usize;
                            let length_norm = self.length_norm_for(doc_i, p.doc_len, avgdl);
                            let tf_f = f64::from(p.tf);
                            let score = idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + length_norm);
                            accums.push(FastAccum {
                                doc_idx: p.doc_idx,
                                length_norm,
                                score,
                                term_mask: bit,
                            });
                        }
                    }
                }
            }

            accums.retain(|a| a.score > 0.0);
            if accums.len() > limit {
                accums.select_nth_unstable_by(limit, |a, b| {
                    b.score
                        .total_cmp(&a.score)
                        .then_with(|| a.doc_idx.cmp(&b.doc_idx))
                });
                accums.truncate(limit);
            }
            accums.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.doc_idx.cmp(&b.doc_idx))
            });

            return accums
                .into_iter()
                .map(|acc| Bm25RankedDoc {
                    doc_idx: acc.doc_idx,
                    score: acc.score,
                    term_mask: acc.term_mask,
                    extra_terms: Vec::new(),
                })
                .collect();
        }

        // General path for arbitrarily long queries (> 64 unique terms): zero query-length cap.
        struct DocAccum {
            doc_idx: u32,
            length_norm: f64,
            score: f64,
            term_indices: Vec<usize>,
        }

        let mut accums: Vec<DocAccum> = Vec::with_capacity(total_postings.min(docs.len()));
        let mut doc_to_pos: HashMap<u32, u32> =
            HashMap::with_capacity(total_postings.min(docs.len()));

        for (term_idx, idf, slice) in active_terms {
            for p in slice {
                if p.doc_len == 0 {
                    continue;
                }
                let pos = *doc_to_pos
                    .entry(p.doc_idx)
                    .or_insert_with(|| first_position(p.doc_idx, accums.len()));
                if pos == REJECTED {
                    continue;
                }
                if let Some(acc) = accums.get_mut(pos as usize) {
                    let tf_f = f64::from(p.tf);
                    acc.score += idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + acc.length_norm);
                    acc.term_indices.push(term_idx);
                } else {
                    let doc_i = p.doc_idx as usize;
                    let length_norm = self.length_norm_for(doc_i, p.doc_len, avgdl);
                    let tf_f = f64::from(p.tf);
                    let score = idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + length_norm);
                    let mut term_indices = Vec::with_capacity(4);
                    term_indices.push(term_idx);
                    accums.push(DocAccum {
                        doc_idx: p.doc_idx,
                        length_norm,
                        score,
                        term_indices,
                    });
                }
            }
        }

        accums.retain(|a| a.score > 0.0);
        if accums.len() > limit {
            accums.select_nth_unstable_by(limit, |a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.doc_idx.cmp(&b.doc_idx))
            });
            accums.truncate(limit);
        }
        accums.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.doc_idx.cmp(&b.doc_idx))
        });

        accums
            .into_iter()
            .map(|acc| Bm25RankedDoc {
                doc_idx: acc.doc_idx,
                score: acc.score,
                term_mask: 0,
                extra_terms: acc.term_indices,
            })
            .collect()
    }
}

// ============================================================================
// LoadedVector: Contiguous Vector Slab + Flat CSR HNSW Graph + Bitset Visited
// ============================================================================

#[derive(Debug)]
enum VectorSlab {
    Empty,
    Fp32 {
        norms: Vec<f32>,
        data: Vec<f32>,
    },
    Sq8 {
        params: Vec<Sq8Params>,
        codes: Vec<u8>,
    },
    Mixed {
        vectors: Vec<Option<StoredVector>>,
    },
}

/// Streams raw `vvec` records directly into a flat [`VectorSlab::Sq8`] or [`VectorSlab::Fp32`]
/// without allocating an intermediate `Vec<Option<StoredVector>>` or per-vector heap buffers,
/// falling back seamlessly to [`VectorSlab::Mixed`] only on heterogeneous/sparse/out-of-order data.
enum VectorSlabBuilder {
    Uninitialized,
    Sq8 {
        params: Vec<Sq8Params>,
        codes: Vec<u8>,
        next_slot: usize,
    },
    Fp32 {
        norms: Vec<f32>,
        data: Vec<f32>,
        next_slot: usize,
    },
    Mixed {
        vectors: Vec<Option<StoredVector>>,
    },
}

impl VectorSlabBuilder {
    fn into_mixed(self, num_nodes: usize, dim: usize) -> Vec<Option<StoredVector>> {
        match self {
            Self::Mixed { vectors } => vectors,
            Self::Uninitialized => vec![None; num_nodes],
            Self::Sq8 {
                params,
                codes,
                next_slot,
            } => {
                let mut vectors = vec![None; num_nodes];
                for i in 0..next_slot {
                    let slice = &codes[i * dim..(i + 1) * dim];
                    vectors[i] = Some(StoredVector::Sq8 {
                        params: params[i],
                        code_sum: sum_u8(slice),
                        codes: slice.to_vec(),
                    });
                }
                vectors
            }
            Self::Fp32 {
                norms,
                data,
                next_slot,
            } => {
                let mut vectors = vec![None; num_nodes];
                for i in 0..next_slot {
                    vectors[i] = Some(StoredVector::Fp32 {
                        norm: norms[i],
                        values: data[i * dim..(i + 1) * dim].to_vec(),
                    });
                }
                vectors
            }
        }
    }

    fn push_raw(
        &mut self,
        slot: usize,
        raw: &[u8],
        num_nodes: usize,
        dim: usize,
    ) -> Result<(), IndexError> {
        let decoded = parse_raw_vvec_header(raw, dim)?;
        match (self, decoded) {
            (this @ Self::Uninitialized, DecodedRawVvec::Sq8 { params, codes }) if slot == 0 => {
                let mut params_vec = Vec::with_capacity(num_nodes);
                let mut codes_vec = Vec::with_capacity(num_nodes.saturating_mul(dim));
                params_vec.push(params);
                codes_vec.extend_from_slice(codes);
                *this = Self::Sq8 {
                    params: params_vec,
                    codes: codes_vec,
                    next_slot: 1,
                };
                Ok(())
            }
            (this @ Self::Uninitialized, DecodedRawVvec::Fp32 { norm, raw_f32 }) if slot == 0 => {
                let mut norms_vec = Vec::with_capacity(num_nodes);
                let mut data_vec = Vec::with_capacity(num_nodes.saturating_mul(dim));
                decode_fp32_slice_into(raw_f32, &mut data_vec)?;
                norms_vec.push(norm);
                *this = Self::Fp32 {
                    norms: norms_vec,
                    data: data_vec,
                    next_slot: 1,
                };
                Ok(())
            }
            (
                Self::Sq8 {
                    params,
                    codes,
                    next_slot,
                },
                DecodedRawVvec::Sq8 {
                    params: p,
                    codes: c,
                },
            ) if slot == *next_slot => {
                params.push(p);
                codes.extend_from_slice(c);
                *next_slot += 1;
                Ok(())
            }
            (
                Self::Fp32 {
                    norms,
                    data,
                    next_slot,
                },
                DecodedRawVvec::Fp32 { norm, raw_f32 },
            ) if slot == *next_slot => {
                let prev_len = data.len();
                if let Err(err) = decode_fp32_slice_into(raw_f32, data) {
                    data.truncate(prev_len);
                    return Err(err);
                }
                norms.push(norm);
                *next_slot += 1;
                Ok(())
            }
            (this, other) => {
                let stored = match other {
                    DecodedRawVvec::Sq8 { params, codes } => StoredVector::Sq8 {
                        params,
                        code_sum: sum_u8(codes),
                        codes: codes.to_vec(),
                    },
                    DecodedRawVvec::Fp32 { norm, raw_f32 } => {
                        let mut values = Vec::with_capacity(dim);
                        decode_fp32_slice_into(raw_f32, &mut values)?;
                        StoredVector::Fp32 { norm, values }
                    }
                    DecodedRawVvec::Sq8WithFp32 { params, raw_f32 } => {
                        let mut values = Vec::with_capacity(dim);
                        decode_fp32_slice_into(raw_f32, &mut values)?;
                        StoredVector::Sq8WithFp32 { params, values }
                    }
                };
                let mut vectors =
                    std::mem::replace(this, Self::Uninitialized).into_mixed(num_nodes, dim);
                vectors[slot] = Some(stored);
                *this = Self::Mixed { vectors };
                Ok(())
            }
        }
    }

    fn finish(self, num_nodes: usize, dim: usize) -> VectorSlab {
        if num_nodes == 0 {
            return VectorSlab::Empty;
        }
        match self {
            Self::Sq8 {
                params,
                codes,
                next_slot,
            } if next_slot == num_nodes => VectorSlab::Sq8 { params, codes },
            Self::Fp32 {
                norms,
                data,
                next_slot,
            } if next_slot == num_nodes => VectorSlab::Fp32 { norms, data },
            Self::Mixed { vectors } => VectorSlab::Mixed { vectors },
            other => VectorSlab::Mixed {
                vectors: other.into_mixed(num_nodes, dim),
            },
        }
    }
}

#[derive(Debug, Default)]
struct UpperLayerCsr {
    /// Sorted ascending by `node_slot`: `(node_slot, offset, len)`.
    nodes: Vec<(u32, u32, u32)>,
    neighbors: Vec<u32>,
}

#[derive(Debug)]
struct LoadedVector {
    meta: Option<VectorIndexMeta>,
    dim: usize,
    doc_ids: Vec<String>,
    slab: VectorSlab,
    entry_slot: Option<u32>,
    l0_offsets: Vec<u32>,
    l0_neighbors: Vec<u32>,
    upper_layers: Vec<UpperLayerCsr>,
}

impl LoadedVector {
    fn load<K: KvRead + ?Sized>(
        index: &VectorIndex,
        kv: &K,
        meta: Option<VectorIndexMeta>,
    ) -> Result<Self, IndexError> {
        let Some(meta) = meta else {
            return Ok(Self::empty(None));
        };
        if meta.count == 0 {
            return Ok(Self::empty(Some(meta)));
        }
        let dim = meta.dim as usize;

        // 1. Scan `vdoc/<u64_be>` -> strictly ascending `internal_ids` + `doc_ids`, streamed.
        let vdoc_prefix = index.vdoc_prefix();
        let mut internal_ids: Vec<u64> = Vec::new();
        let mut doc_ids: Vec<String> = Vec::new();
        kv.scan_prefix_each(&vdoc_prefix, &mut |key, val| {
            if key.len() != vdoc_prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vdoc key length while loading cache snapshot".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[vdoc_prefix.len()..]);
            let id = u64::from_be_bytes(id_bytes);
            let doc_id = String::from_utf8(val.to_vec())
                .map_err(|e| IndexError::Codec(format!("non-UTF8 vdoc for id {id}: {e}")))?;
            internal_ids.push(id);
            doc_ids.push(doc_id);
            Ok(())
        })?;
        if internal_ids.len() > u32::MAX as usize {
            return Err(IndexError::Codec(
                "vector node count exceeds u32::MAX".to_string(),
            ));
        }
        let num_nodes = internal_ids.len();

        // 2. Scan `vvec/<u64_be>` and stream directly into a contiguous `VectorSlab`
        // (Sq8 / Fp32 / Mixed) without materializing an intermediate `Vec<Option<StoredVector>>`.
        let vvec_prefix = index.vvec_prefix();
        let mut slab_builder = VectorSlabBuilder::Uninitialized;

        kv.scan_prefix_each(&vvec_prefix, &mut |key, val| {
            if key.len() != vvec_prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vvec key length while loading cache snapshot".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[vvec_prefix.len()..]);
            let id = u64::from_be_bytes(id_bytes);
            let Some(slot) = resolve_slot(&internal_ids, id) else {
                return Err(IndexError::Codec(format!(
                    "missing vdoc entry for internal vector id {id}"
                )));
            };
            slab_builder.push_raw(slot as usize, val, num_nodes, dim)
        })?;

        let slab = slab_builder.finish(num_nodes, dim);

        let entry_slot = meta
            .entry_point
            .and_then(|ep| resolve_slot(&internal_ids, ep));

        // 3. Load CSR HNSW adjacency lists only when HNSW traversal is active (> EXACT_SCAN_THRESHOLD).
        let (l0_offsets, l0_neighbors, upper_layers) = if meta.count > EXACT_SCAN_THRESHOLD {
            let vnode_prefix = index.vnode_prefix();
            let mut l0_lists: Vec<Vec<u32>> = vec![Vec::new(); num_nodes];
            let mut upper: Vec<UpperLayerCsr> = (0..meta.max_level as usize)
                .map(|_| UpperLayerCsr::default())
                .collect();
            let mut raw_nb: Vec<u64> = Vec::with_capacity(64);
            let mut total_l0_edges = 0usize;

            kv.scan_prefix_each(&vnode_prefix, &mut |key, val| {
                if key.len() != vnode_prefix.len() + 10 || key[vnode_prefix.len() + 8] != b'/' {
                    return Err(IndexError::Codec(
                        "malformed vnode key length while loading cache snapshot".to_string(),
                    ));
                }
                let mut id_bytes = [0u8; 8];
                id_bytes.copy_from_slice(&key[vnode_prefix.len()..vnode_prefix.len() + 8]);
                let id = u64::from_be_bytes(id_bytes);
                let level = key[vnode_prefix.len() + 9];
                let Some(slot) = resolve_slot(&internal_ids, id) else {
                    return Ok(());
                };
                decode_neighbors_into(val, &mut raw_nb)?;

                if level == 0 {
                    let list = &mut l0_lists[slot as usize];
                    list.reserve(raw_nb.len());
                    for &nb_id in &raw_nb {
                        if let Some(nb_slot) = resolve_slot(&internal_ids, nb_id) {
                            list.push(nb_slot);
                        }
                    }
                    total_l0_edges += list.len();
                } else {
                    let upper_idx = (level - 1) as usize;
                    if upper_idx >= upper.len() {
                        upper.resize_with(upper_idx + 1, UpperLayerCsr::default);
                    }
                    let layer = &mut upper[upper_idx];
                    let off = u32::try_from(layer.neighbors.len()).map_err(|_| {
                        IndexError::Codec(
                            "HNSW upper-layer edge count exceeds u32::MAX".to_string(),
                        )
                    })?;
                    for &nb_id in &raw_nb {
                        if let Some(nb_slot) = resolve_slot(&internal_ids, nb_id) {
                            layer.neighbors.push(nb_slot);
                        }
                    }
                    let end = u32::try_from(layer.neighbors.len()).map_err(|_| {
                        IndexError::Codec(
                            "HNSW upper-layer edge count exceeds u32::MAX".to_string(),
                        )
                    })?;
                    let len = end.saturating_sub(off);
                    layer.nodes.push((slot, off, len));
                }
                Ok(())
            })?;

            let mut l0_offsets = Vec::with_capacity(num_nodes + 1);
            let mut l0_neighbors = Vec::with_capacity(total_l0_edges);
            l0_offsets.push(0u32);
            for list in l0_lists {
                l0_neighbors.extend_from_slice(&list);
                let off = u32::try_from(l0_neighbors.len()).map_err(|_| {
                    IndexError::Codec("HNSW layer-0 edge count exceeds u32::MAX".to_string())
                })?;
                l0_offsets.push(off);
            }

            for layer in &mut upper {
                layer.nodes.sort_by_key(|&(slot, _, _)| slot);
            }

            (l0_offsets, l0_neighbors, upper)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        Ok(Self {
            meta: Some(meta),
            dim,
            doc_ids,
            slab,
            entry_slot,
            l0_offsets,
            l0_neighbors,
            upper_layers,
        })
    }

    fn empty(meta: Option<VectorIndexMeta>) -> Self {
        Self {
            meta,
            dim: meta.map(|m| m.dim as usize).unwrap_or(0),
            doc_ids: Vec::new(),
            slab: VectorSlab::Empty,
            entry_slot: None,
            l0_offsets: Vec::new(),
            l0_neighbors: Vec::new(),
            upper_layers: Vec::new(),
        }
    }

    #[inline]
    fn num_nodes(&self) -> usize {
        self.doc_ids.len()
    }

    #[inline]
    fn distance_to_slot(
        &self,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        slot: u32,
    ) -> Option<f32> {
        let idx = slot as usize;
        match &self.slab {
            VectorSlab::Empty => None,
            VectorSlab::Sq8 { params, codes } => {
                let start = idx * self.dim;
                Some(sq8_distance(
                    metric,
                    qv,
                    params[idx],
                    &codes[start..start + self.dim],
                ))
            }
            VectorSlab::Fp32 { norms, data } => {
                let start = idx * self.dim;
                Some(metric_distance(
                    metric,
                    qv.values,
                    qv.norm,
                    &data[start..start + self.dim],
                    norms[idx],
                ))
            }
            VectorSlab::Mixed { vectors } => vectors[idx]
                .as_ref()
                .map(|v| stored_distance(metric, qv, v)),
        }
    }

    #[inline]
    fn layer_neighbors(&self, slot: u32, level: u8) -> &[u32] {
        if level == 0 {
            let idx = slot as usize;
            if idx + 1 >= self.l0_offsets.len() {
                return &[];
            }
            let start = self.l0_offsets[idx] as usize;
            let end = self.l0_offsets[idx + 1] as usize;
            &self.l0_neighbors[start..end]
        } else {
            let upper_idx = (level - 1) as usize;
            let Some(layer) = self.upper_layers.get(upper_idx) else {
                return &[];
            };
            match layer.nodes.binary_search_by_key(&slot, |&(s, _, _)| s) {
                Ok(pos) => {
                    let (_, off, len) = layer.nodes[pos];
                    let start = off as usize;
                    let end = start + (len as usize);
                    &layer.neighbors[start..end]
                }
                Err(_) => &[],
            }
        }
    }

    fn search_slots(&self, query: &[f32], limit: usize) -> Vec<(u32, f32)> {
        let Some(meta) = self.meta.filter(|m| m.count > 0) else {
            return Vec::new();
        };
        let qv = QueryVector::new(query);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            let mut scored: Vec<(f32, u32)> = Vec::with_capacity(self.num_nodes());
            for slot in 0..self.num_nodes() as u32 {
                if let Some(d) = self.distance_to_slot(meta.metric, &qv, slot) {
                    scored.push((d, slot));
                }
            }
            scored.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| self.doc_ids[a.1 as usize].cmp(&self.doc_ids[b.1 as usize]))
            });
            scored.truncate(limit);
            return scored.into_iter().map(|(d, s)| (s, d)).collect();
        }

        let Some(entry_slot) = self.entry_slot else {
            return Vec::new();
        };

        let (curr_ep, curr_dist) = if meta.max_level > 0 {
            self.greedy_descend(meta.metric, &qv, entry_slot, meta.max_level, 1)
        } else {
            (
                entry_slot,
                self.distance_to_slot(meta.metric, &qv, entry_slot),
            )
        };

        let ef = effective_ef_search(meta.count, limit);
        let raw_hits = self.search_layer(meta.metric, &qv, curr_ep, curr_dist, ef, 0);

        let mut hits: Vec<(f32, u32)> = raw_hits.into_iter().take(limit).collect();
        hits.sort_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| self.doc_ids[a.1 as usize].cmp(&self.doc_ids[b.1 as usize]))
        });
        hits.into_iter().map(|(d, s)| (s, d)).collect()
    }

    fn search_slots_filtered<F>(
        &self,
        query: &[f32],
        limit: usize,
        mut predicate: F,
    ) -> Vec<(u32, f32)>
    where
        F: FnMut(u32) -> bool,
    {
        let Some(meta) = self.meta.filter(|m| m.count > 0) else {
            return Vec::new();
        };
        let qv = QueryVector::new(query);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            let mut scored: Vec<(f32, u32)> = Vec::new();
            for slot in 0..self.num_nodes() as u32 {
                if !predicate(slot) {
                    continue;
                }
                if let Some(d) = self.distance_to_slot(meta.metric, &qv, slot) {
                    scored.push((d, slot));
                }
            }
            scored.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| self.doc_ids[a.1 as usize].cmp(&self.doc_ids[b.1 as usize]))
            });
            scored.truncate(limit);
            return scored.into_iter().map(|(d, s)| (s, d)).collect();
        }

        let Some(entry_slot) = self.entry_slot else {
            return Vec::new();
        };

        let (curr_ep, curr_dist) = if meta.max_level > 0 {
            self.greedy_descend(meta.metric, &qv, entry_slot, meta.max_level, 1)
        } else {
            (
                entry_slot,
                self.distance_to_slot(meta.metric, &qv, entry_slot),
            )
        };

        let ef = effective_ef_search(meta.count, limit);
        let mut hits =
            self.search_layer_filtered(meta.metric, &qv, curr_ep, curr_dist, ef, 0, &mut predicate);

        hits.sort_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| self.doc_ids[a.1 as usize].cmp(&self.doc_ids[b.1 as usize]))
        });
        hits.truncate(limit);
        hits.into_iter().map(|(d, s)| (s, d)).collect()
    }

    fn greedy_descend(
        &self,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        start_slot: u32,
        from_level: u8,
        to_level: u8,
    ) -> (u32, Option<f32>) {
        let mut curr_slot = start_slot;
        let mut curr_dist_opt = self.distance_to_slot(metric, qv, curr_slot);
        let mut curr_dist = curr_dist_opt.unwrap_or(f32::INFINITY);

        for lc in (to_level..=from_level).rev() {
            loop {
                let neighbors = self.layer_neighbors(curr_slot, lc);
                let mut best_slot = curr_slot;
                let mut best_dist = curr_dist;
                let mut best_found = curr_dist_opt.is_some();

                for &nb_slot in neighbors {
                    let Some(d) = self.distance_to_slot(metric, qv, nb_slot) else {
                        continue;
                    };
                    if d.total_cmp(&best_dist) == Ordering::Less
                        || (d.total_cmp(&best_dist) == Ordering::Equal && nb_slot < best_slot)
                    {
                        best_dist = d;
                        best_slot = nb_slot;
                        best_found = true;
                    }
                }
                if best_slot == curr_slot {
                    break;
                }
                curr_slot = best_slot;
                curr_dist = best_dist;
                curr_dist_opt = if best_found { Some(best_dist) } else { None };
            }
        }

        (curr_slot, curr_dist_opt)
    }

    fn search_heaps(&self, ef: usize) -> (BinaryHeap<MinSlotCand>, BinaryHeap<MaxSlotCand>) {
        // Each slot can enter each heap at most once. A requested beam wider
        // than the loaded graph needs no extra storage.
        let nodes = self.num_nodes();
        (
            BinaryHeap::with_capacity(ef.saturating_mul(2).min(nodes)),
            BinaryHeap::with_capacity(ef.saturating_add(1).min(nodes)),
        )
    }

    fn search_layer(
        &self,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_slot: u32,
        entry_dist: Option<f32>,
        ef: usize,
        level: u8,
    ) -> Vec<(f32, u32)> {
        let mut visited = VisitedBitset::new(self.num_nodes());
        let (mut candidates, mut results) = self.search_heaps(ef);

        if let Some(ep_dist) = entry_dist {
            visited.insert(entry_slot);
            candidates.push(MinSlotCand {
                dist: ep_dist,
                slot: entry_slot,
            });
            results.push(MaxSlotCand {
                dist: ep_dist,
                slot: entry_slot,
            });
        }

        while let Some(curr) = candidates.pop() {
            let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist.total_cmp(&farthest) == Ordering::Greater && results.len() >= ef {
                break;
            }

            for &nb_slot in self.layer_neighbors(curr.slot, level) {
                if !visited.insert(nb_slot) {
                    continue;
                }
                let Some(d) = self.distance_to_slot(metric, qv, nb_slot) else {
                    continue;
                };
                let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d.total_cmp(&farthest) == Ordering::Less || results.len() < ef {
                    candidates.push(MinSlotCand {
                        dist: d,
                        slot: nb_slot,
                    });
                    results.push(MaxSlotCand {
                        dist: d,
                        slot: nb_slot,
                    });
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }

        let mut sorted: Vec<(f32, u32)> = results.into_iter().map(|c| (c.dist, c.slot)).collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        sorted
    }

    fn search_layer_filtered<F>(
        &self,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_slot: u32,
        entry_dist: Option<f32>,
        ef: usize,
        level: u8,
        predicate: &mut F,
    ) -> Vec<(f32, u32)>
    where
        F: FnMut(u32) -> bool,
    {
        let mut visited = VisitedBitset::new(self.num_nodes());
        let (mut candidates, mut matched) = self.search_heaps(ef);

        if let Some(ep_dist) = entry_dist {
            visited.insert(entry_slot);
            candidates.push(MinSlotCand {
                dist: ep_dist,
                slot: entry_slot,
            });
            if predicate(entry_slot) {
                matched.push(MaxSlotCand {
                    dist: ep_dist,
                    slot: entry_slot,
                });
            }
        }

        while let Some(curr) = candidates.pop() {
            let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist.total_cmp(&farthest) == Ordering::Greater && matched.len() >= ef {
                break;
            }

            for &nb_slot in self.layer_neighbors(curr.slot, level) {
                if !visited.insert(nb_slot) {
                    continue;
                }
                let Some(d) = self.distance_to_slot(metric, qv, nb_slot) else {
                    continue;
                };
                let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d.total_cmp(&farthest) == Ordering::Less || matched.len() < ef {
                    candidates.push(MinSlotCand {
                        dist: d,
                        slot: nb_slot,
                    });
                    if predicate(nb_slot) {
                        matched.push(MaxSlotCand {
                            dist: d,
                            slot: nb_slot,
                        });
                        if matched.len() > ef {
                            matched.pop();
                        }
                    }
                }
            }
        }

        matched.into_iter().map(|c| (c.dist, c.slot)).collect()
    }
}

#[inline]
fn resolve_slot(internal_ids: &[u64], id: u64) -> Option<u32> {
    if let Some(&first) = internal_ids.first() {
        if let Some(delta) = id.checked_sub(first) {
            if let Ok(idx) = usize::try_from(delta) {
                if internal_ids.get(idx) == Some(&id) {
                    return u32::try_from(idx).ok();
                }
            }
        }
    }
    internal_ids
        .binary_search(&id)
        .ok()
        .and_then(|i| u32::try_from(i).ok())
}

struct VisitedBitset {
    words: Vec<u64>,
}

impl VisitedBitset {
    #[inline]
    fn new(num_nodes: usize) -> Self {
        Self {
            words: vec![0u64; num_nodes.div_ceil(64)],
        }
    }

    #[inline]
    fn insert(&mut self, slot: u32) -> bool {
        let idx = slot as usize;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        let prev = self.words[word];
        if (prev & mask) != 0 {
            false
        } else {
            self.words[word] = prev | mask;
            true
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct MinSlotCand {
    dist: f32,
    slot: u32,
}

impl PartialEq for MinSlotCand {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot && self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}

impl Eq for MinSlotCand {}

impl PartialOrd for MinSlotCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinSlotCand {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .dist
            .total_cmp(&self.dist)
            .then_with(|| other.slot.cmp(&self.slot))
    }
}

#[derive(Debug, Clone, Copy)]
struct MaxSlotCand {
    dist: f32,
    slot: u32,
}

impl PartialEq for MaxSlotCand {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot && self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}

impl Eq for MaxSlotCand {}

impl PartialOrd for MaxSlotCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MaxSlotCand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.slot.cmp(&other.slot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hybrid::{HybridDoc, HybridIndex, HybridQuery, TemporalBoost};
    use crate::kv::MemKv;
    use crate::vector::VectorQuantization;
    use serde_json::json;

    #[test]
    fn cached_bm25_refuses_unrepresentable_document_count_before_allocating() {
        use crate::kv::KvWrite;
        let index = Bm25Index::new(IndexScope::for_tenant("acme", "chunks").unwrap());
        let mut kv = MemKv::new();
        let stats = [u64::MAX.to_le_bytes(), 0u64.to_le_bytes()].concat();
        kv.put(index.meta_key(), stats).unwrap();
        assert!(matches!(
            DocumentTable::load(&index, &kv),
            Err(IndexError::Codec(_))
        ));
    }

    #[test]
    fn cached_bm25_checks_each_matching_document_once_even_when_rejected() {
        let scope = IndexScope::for_tenant("acme", "chunks").unwrap();
        let index = Bm25Index::new(scope.clone());
        let mut kv = MemKv::new();
        let terms: Vec<_> = (0..65).map(|i| format!("term{i}")).collect();
        let text = terms.join(" ");
        for i in 0..288 {
            index
                .upsert_document(
                    &mut kv,
                    &format!("chunk{i:03}"),
                    if i < 32 { &text } else { "unrelated" },
                    json!({"scoped": i < 2}),
                    i,
                )
                .unwrap();
        }

        let cache = HybridReadCache::new();
        let root = kv.root_fingerprint();
        let snapshot = cache.get_or_create_snapshot(&CacheKey {
            scope,
            root_fingerprint: root,
        });
        let bm25 = snapshot.get_or_load_bm25(&index, &kv).unwrap();
        let mut filter = SearchFilter::default();
        // The same 32 candidates exercise sparse, dense and >64-term accumulation.
        let checks = [2, 8, 65].map(|n| {
            filter.metadata_eq.insert("scoped".into(), json!(true));
            let mut checks = 0;
            let ranked = bm25.rank_postings(&terms[..n], 2, |doc| {
                checks += 1;
                filter.matches(&doc.namespace, &doc.metadata)
            });
            assert_eq!(ranked.len(), 2);
            let query = terms[..n].join(" ");
            // Reversing the predicate on the same snapshot must reconsider every ID.
            for (scoped, ids) in [
                (true, ["chunk000", "chunk001"]),
                (false, ["chunk002", "chunk003"]),
            ] {
                filter.metadata_eq.insert("scoped".into(), json!(scoped));
                let hits = index
                    .search_bm25_cached(&kv, &cache, root, &query, &filter, 2)
                    .unwrap();
                assert_eq!(hits, index.search_bm25(&kv, &query, &filter, 2).unwrap());
                assert_eq!([&hits[0].doc_id, &hits[1].doc_id], ids);
            }
            checks
        });
        assert_eq!(checks, [32, 32, 32]);
    }

    #[test]
    fn lru_eviction_and_hit_miss_accounting() {
        let cache = HybridReadCache::with_capacity(2);
        let scope = IndexScope::for_tenant("lru", "mem").unwrap();
        let idx = HybridIndex::cosine_sq8(scope.clone());

        let mut kv1 = MemKv::new();
        idx.upsert(
            &mut kv1,
            HybridDoc {
                id: "d1".into(),
                text: "alpha beta".into(),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                namespace: "ns".into(),
                metadata: json!({}),
                created_at_ms: 1,
            },
        )
        .unwrap();
        let r1 = kv1.root_fingerprint();

        let mut kv2 = kv1.fork();
        idx.upsert(
            &mut kv2,
            HybridDoc {
                id: "d2".into(),
                text: "beta gamma".into(),
                embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
                namespace: "ns".into(),
                metadata: json!({}),
                created_at_ms: 2,
            },
        )
        .unwrap();
        let r2 = kv2.root_fingerprint();

        let mut kv3 = kv2.fork();
        idx.upsert(
            &mut kv3,
            HybridDoc {
                id: "d3".into(),
                text: "gamma delta".into(),
                embedding: Some(vec![0.0, 0.0, 1.0, 0.0]),
                namespace: "ns".into(),
                metadata: json!({}),
                created_at_ms: 3,
            },
        )
        .unwrap();
        let r3 = kv3.root_fingerprint();

        let q = HybridQuery::hybrid("beta", vec![1.0, 0.0, 0.0, 0.0], 5);

        // Miss r1, miss r2 -> cache holds {r1, r2}.
        let _ = idx.search_cached(&kv1, &cache, r1, &q).unwrap();
        let _ = idx.search_cached(&kv2, &cache, r2, &q).unwrap();
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.misses(), 2);
        assert_eq!(cache.hits(), 0);

        // Touch r1 so r2 becomes LRU!
        let _ = idx.search_cached(&kv1, &cache, r1, &q).unwrap();
        assert_eq!(cache.hits(), 1);

        // Insert r3 -> evicts r2, retains r1 and r3!
        let _ = idx.search_cached(&kv3, &cache, r3, &q).unwrap();
        assert_eq!(cache.len(), 2);
        assert!(cache.contains(&scope, r1));
        assert!(!cache.contains(&scope, r2));
        assert!(cache.contains(&scope, r3));
    }

    #[test]
    fn concurrent_readers_produce_exact_results_under_shared_cache() {
        let mut kv = MemKv::new();
        let idx = HybridIndex::with_quantization(
            IndexScope::for_tenant("conc", "mem").unwrap(),
            DistanceMetric::Cosine,
            VectorQuantization::Sq8,
        );
        for i in 0..80usize {
            let mut emb = vec![0.0_f32; 16];
            emb[i % 16] = 1.0;
            emb[(i + 3) % 16] += 0.25;
            idx.upsert(
                &mut kv,
                HybridDoc {
                    id: format!("doc_{i:03}"),
                    text: format!("concurrent cow cache benchmark topic_{} item_{i}", i % 8),
                    embedding: Some(emb),
                    namespace: format!("ns_{}", i % 2),
                    metadata: json!({"bucket": i % 4}),
                    created_at_ms: 10_000 + i as u64,
                },
            )
            .unwrap();
        }

        let root = kv.root_fingerprint();
        let cache = Arc::new(HybridReadCache::new());
        let mut q = HybridQuery::hybrid("cow cache topic_3", vec![0.1; 16], 10);
        q.temporal_boost = Some(TemporalBoost {
            reference_time_ms: 20_000,
            half_life_ms: 5_000,
            weight: 0.25,
        });
        let expected = idx.search(&kv, &q).unwrap();

        std::thread::scope(|s| {
            for _ in 0..8 {
                let kv_ref = &kv;
                let idx_ref = &idx;
                let cache_ref = Arc::clone(&cache);
                let q_ref = &q;
                let exp_ref = &expected;
                s.spawn(move || {
                    for _ in 0..25 {
                        let got = idx_ref
                            .search_cached(kv_ref, &cache_ref, root, q_ref)
                            .unwrap();
                        assert_eq!(&got, exp_ref);
                    }
                });
            }
        });

        assert_eq!(cache.len(), 1);
        assert!(cache.hits() >= 190);
    }

    #[derive(Default)]
    struct SnapshotKv {
        inner: MemKv,
        scanned: std::cell::Cell<usize>,
        gets: std::cell::Cell<usize>,
        fail_prefix: Option<Vec<u8>>,
    }

    impl KvRead for SnapshotKv {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            self.gets.set(self.gets.get() + 1);
            self.inner.get(key)
        }

        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<crate::KvEntry>, IndexError> {
            if self.fail_prefix.as_deref() == Some(prefix) {
                return Err(IndexError::Storage("scan failed".into()));
            }
            let rows = self.inner.scan_prefix(prefix)?;
            self.scanned.set(self.scanned.get() + rows.len());
            Ok(rows)
        }
    }

    fn snapshot_fixture() -> (HybridIndex, SnapshotKv) {
        let mut kv = SnapshotKv::default();
        let idx = HybridIndex::cosine(IndexScope::for_tenant("lazy", "mem").unwrap());
        let text = (0..16)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        for i in (0..64).rev() {
            idx.upsert(
                &mut kv.inner,
                HybridDoc {
                    id: format!("doc_{i:02}"),
                    text: text.clone(),
                    embedding: Some(vec![1.0, i as f32]),
                    namespace: format!("ns{}", i % 2),
                    metadata: json!({"visible": i % 3 == 0}),
                    created_at_ms: i,
                },
            )
            .unwrap();
        }
        (idx, kv)
    }

    #[test]
    fn cached_vector_validation_precedes_corpus_scans_and_allows_retry() {
        let (idx, mut kv) = snapshot_fixture();
        let root = kv.inner.root_fingerprint();
        let cache = HybridReadCache::new();
        let mut query = HybridQuery::hybrid("term1 term2", vec![f32::NAN, 0.0], 5);
        query.namespace = Some("ns0".into());
        query.metadata_eq.insert("visible".into(), json!(true));
        assert!(matches!(
            idx.search_cached(&kv, &cache, root, &query),
            Err(IndexError::InvalidVector(_))
        ));
        assert_eq!((kv.scanned.get(), kv.gets.get()), (0, 0));

        query.embedding = Some(vec![1.0; 3]);
        let mismatch = IndexError::DimensionMismatch {
            expected: 2,
            actual: 3,
        };
        assert_eq!(
            idx.search_cached(&kv, &cache, root, &query),
            Err(mismatch.clone())
        );
        // Another handle on the same snapshot must still check its own metric.
        let l2 = VectorIndex::new(idx.scope().clone(), DistanceMetric::L2);
        assert_eq!(
            l2.search_vectors_cached(&kv, &cache, root, &[1.0, 0.0], 5),
            Err(IndexError::MetricMismatch {
                expected: DistanceMetric::Cosine,
                actual: DistanceMetric::L2,
            })
        );
        assert_eq!((kv.scanned.get(), kv.gets.get()), (0, 1));

        // The caller's text-only retry must not touch any vector rows.
        kv.fail_prefix = Some(idx.vector().vvec_prefix());
        query.embedding = None;
        let text_hits = idx.search(&kv.inner, &query).unwrap();
        assert_eq!(text_hits.len(), 5);
        assert_eq!(
            idx.search_cached(&kv, &cache, root, &query).unwrap(),
            text_hits
        );
        assert_eq!(kv.scanned.replace(0), 64 + 16 + 64 * 16);

        query.embedding = Some(vec![1.0, 0.0]);
        assert_eq!(
            idx.search_cached(&kv, &cache, root, &query),
            Err(IndexError::Storage("scan failed".into()))
        );
        assert_eq!(kv.scanned.replace(0), 64); // vdoc before failed vvec
        kv.fail_prefix = None;
        assert_eq!(
            idx.search_cached(&kv, &cache, root, &query).unwrap(),
            idx.search(&kv.inner, &query).unwrap()
        );
        assert_eq!(kv.scanned.replace(0), 2 * 64);
        assert_eq!(
            idx.vector()
                .search_vectors_cached(&kv, &cache, root, &[1.0; 3], 5),
            Err(mismatch)
        );
        assert_eq!((kv.scanned.get(), kv.gets.get()), (0, 2));
    }

    #[test]
    fn vector_query_defers_postings_and_reuses_documents_for_text() {
        let (idx, mut kv) = snapshot_fixture();
        let root = kv.inner.root_fingerprint();
        let cache = HybridReadCache::new();
        let mut q = HybridQuery::vector(vec![1.0, 0.0], 5);
        q.namespace = Some("ns0".into());
        q.metadata_eq.insert("visible".into(), json!(true));
        q.temporal_boost = Some(TemporalBoost {
            reference_time_ms: 64,
            half_life_ms: 16,
            weight: 0.5,
        });
        let expected = idx.search(&kv.inner, &q).unwrap();
        assert_eq!(expected.len(), 5);
        for rows in [3 * 64, 0] {
            assert_eq!(idx.search_cached(&kv, &cache, root, &q).unwrap(), expected);
            assert_eq!(kv.scanned.replace(0), rows); // doc, vdoc and vvec
            assert_eq!(kv.gets.get(), 2); // meta and vmeta
        }

        // A failed posting scan must leave the document table usable and BM25 retryable.
        let mut mixed = q.clone();
        mixed.text = Some("term1 term2".into());
        kv.fail_prefix = Some(idx.bm25().post_all_prefix());
        assert_eq!(
            idx.search_cached(&kv, &cache, root, &mixed),
            Err(IndexError::Storage("scan failed".into()))
        );
        assert_eq!(idx.search_cached(&kv, &cache, root, &q).unwrap(), expected);
        assert_eq!(kv.scanned.replace(0), 16); // frequencies before the failed scan

        kv.fail_prefix = None;
        let expected = idx.search(&kv.inner, &mixed).unwrap();
        for rows in [16 + 64 * 16, 0] {
            assert_eq!(
                idx.search_cached(&kv, &cache, root, &mixed).unwrap(),
                expected
            );
            assert_eq!(kv.scanned.replace(0), rows); // only frequencies and postings
            assert_eq!(kv.gets.get(), 2);
        }
    }

    #[test]
    fn concurrent_first_search_loads_snapshot_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        // Counts full prefix scans. `scan_prefix_each` is deliberately not
        // overridden, so the trait default routes through `scan_prefix`:
        // one BM25 snapshot load costs 3 scans (doc/df/post) and one vector
        // load below the HNSW threshold costs 2 (vdoc/vvec).
        struct CountingKv {
            inner: MemKv,
            scans: Arc<AtomicUsize>,
            gets: AtomicUsize,
        }
        impl KvRead for CountingKv {
            fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
                self.gets.fetch_add(1, Ordering::SeqCst);
                self.inner.get(key)
            }
            fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<crate::KvEntry>, IndexError> {
                self.scans.fetch_add(1, Ordering::SeqCst);
                self.inner.scan_prefix(prefix)
            }
        }

        let mut kv = MemKv::new();
        let idx = HybridIndex::cosine(IndexScope::for_tenant("singleflight", "mem").unwrap());
        for i in 0..40usize {
            let mut emb = vec![0.0_f32; 8];
            emb[i % 8] = 1.0;
            idx.upsert(
                &mut kv,
                HybridDoc {
                    id: format!("doc_{i:02}"),
                    text: format!("single flight loading topic_{}", i % 5),
                    embedding: Some(emb),
                    namespace: "ns".into(),
                    metadata: json!({}),
                    created_at_ms: 1_000 + i as u64,
                },
            )
            .unwrap();
        }
        let root = kv.root_fingerprint();
        let scans = Arc::new(AtomicUsize::new(0));
        let counting = CountingKv {
            inner: kv,
            scans: Arc::clone(&scans),
            gets: AtomicUsize::new(0),
        };
        let cache = Arc::new(HybridReadCache::new());
        let q = HybridQuery::hybrid("single flight", vec![0.5; 8], 5);
        let barrier = Arc::new(Barrier::new(8));

        std::thread::scope(|s| {
            for _ in 0..8 {
                let counting_ref = &counting;
                let idx_ref = &idx;
                let cache_ref = Arc::clone(&cache);
                let q_ref = &q;
                let barrier_ref = Arc::clone(&barrier);
                s.spawn(move || {
                    barrier_ref.wait();
                    let got = idx_ref
                        .search_cached(counting_ref, &cache_ref, root, q_ref)
                        .unwrap();
                    assert_eq!(got.len(), 5);
                });
            }
        });

        // Exactly one BM25 load (3 scans) + one vector load (2 scans),
        // however the eight first-callers raced.
        assert_eq!(scans.load(Ordering::SeqCst), 5);
        assert_eq!(counting.gets.load(Ordering::SeqCst), 2); // meta and vmeta
    }

    #[test]
    fn streaming_vector_slab_builder_handles_uniform_mixed_and_sparse_corpora() {
        let scope = IndexScope::for_tenant("slab", "parity").unwrap();

        // 1. Uniform Fp32 -> VectorSlab::Fp32
        let mut kv_fp32 = MemKv::new();
        let idx_fp32 = VectorIndex::cosine(scope.clone());
        idx_fp32
            .upsert_vector(&mut kv_fp32, "a", &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        idx_fp32
            .upsert_vector(&mut kv_fp32, "b", &[0.0, 1.0, 0.0, 0.0])
            .unwrap();
        let loaded_fp32 =
            LoadedVector::load(&idx_fp32, &kv_fp32, idx_fp32.metadata(&kv_fp32).unwrap()).unwrap();
        assert!(matches!(loaded_fp32.slab, VectorSlab::Fp32 { .. }));

        // 2. Uniform Sq8 -> VectorSlab::Sq8
        let mut kv_sq8 = MemKv::new();
        let idx_sq8 = VectorIndex::cosine_sq8(scope.clone());
        idx_sq8
            .upsert_vector(&mut kv_sq8, "a", &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        idx_sq8
            .upsert_vector(&mut kv_sq8, "b", &[0.0, 1.0, 0.0, 0.0])
            .unwrap();
        let loaded_sq8 =
            LoadedVector::load(&idx_sq8, &kv_sq8, idx_sq8.metadata(&kv_sq8).unwrap()).unwrap();
        assert!(matches!(loaded_sq8.slab, VectorSlab::Sq8 { .. }));

        // 3. Mixed Fp32 + Sq8 -> VectorSlab::Mixed with bit-for-bit search parity
        let mut kv_mixed = kv_fp32.fork();
        idx_sq8
            .upsert_vector(&mut kv_mixed, "c", &[0.7, 0.7, 0.0, 0.0])
            .unwrap();
        let loaded_mixed =
            LoadedVector::load(&idx_sq8, &kv_mixed, idx_sq8.metadata(&kv_mixed).unwrap()).unwrap();
        assert!(matches!(loaded_mixed.slab, VectorSlab::Mixed { .. }));
        let cache = HybridReadCache::new();
        let q = [0.8, 0.6, 0.0, 0.0];
        let direct = idx_sq8.search_vectors(&kv_mixed, &q, 3).unwrap();
        let cached = idx_sq8
            .search_vectors_cached(&kv_mixed, &cache, kv_mixed.root_fingerprint(), &q, 3)
            .unwrap();
        assert_eq!(direct, cached);
    }
}
