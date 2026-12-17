//! Unified transactional Hybrid Search Index (BM25 + HNSW Vector + RRF + Filtering + Temporal Boost).
//!
//! # Responsibility
//!
//! Coordinates [`Bm25Index`] and [`VectorIndex`] under a shared [`IndexScope`] inside a
//! single transactional KV view so text postings, structured metadata, and HNSW vector
//! embeddings are upserted, deleted, forked, and queried atomically.
//!
//! # Scoring & Fusion
//!
//! - **Reciprocal Rank Fusion (RRF)**: combines 1-based BM25 rank (`r_bm25`) and vector
//!   ANN rank (`r_vec`) via `1 / (k + r_bm25) + 1 / (k + r_vec)` (default `k = 60.0`),
//!   eliminating brittle cross-modality score-scale calibration.
//! - **Exact predicate filtering**: `namespace` and `metadata_eq` predicates are enforced
//!   against the transactional document store for BOTH BM25 and HNSW retrieval paths.
//! - **Optional temporal boost**: monotonically boosts fresher memories via exponential
//!   half-life decay without ever zeroing out high-relevance historical facts.
//! - **Graceful degradation**: operates cleanly in text-only, vector-only, or true hybrid mode.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bm25::{Bm25Index, SearchFilter};
use crate::cache::HybridReadCache;
use crate::kv::{KvRead, KvWrite};
use crate::vector::{
    validate_vector, DistanceMetric, VectorIndex, VectorIndexConfig, VectorQuantization,
};
use crate::{validate_doc_id, IndexError, IndexScope};

/// Standard Cormack, Clarke & Buettcher (2009) Reciprocal Rank Fusion constant.
pub const DEFAULT_RRF_K: f32 = 60.0;

/// Document unit indexed transactionally by [`HybridIndex`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridDoc {
    pub id: String,
    pub text: String,
    pub embedding: Option<Vec<f32>>,
    pub namespace: String,
    pub metadata: Value,
    pub created_at_ms: u64,
}

/// Optional exponential half-life recency multiplier applied on top of the RRF score.
///
/// Formula: `score = rrf_score * (1.0 + weight * 0.5_f64.powf(age_ms / half_life_ms))`
/// where `age_ms = reference_time_ms.saturating_sub(created_at_ms)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TemporalBoost {
    /// Reference timestamp in epoch milliseconds (typically query time).
    pub reference_time_ms: u64,
    /// Decay half-life in milliseconds (`0` disables decay contribution cleanly).
    pub half_life_ms: u64,
    /// Non-negative boost weight (`0.0` leaves pure RRF unchanged; e.g. `0.25` gives up to
    /// +25% boost to brand-new memories).
    pub weight: f64,
}

/// Unified hybrid query supporting text-only, vector-only, or RRF-fused hybrid retrieval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridQuery {
    pub text: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub namespace: Option<String>,
    pub metadata_eq: BTreeMap<String, Value>,
    pub limit: usize,
    pub rrf_k: f32,
    pub temporal_boost: Option<TemporalBoost>,
}

impl Default for HybridQuery {
    fn default() -> Self {
        Self {
            text: None,
            embedding: None,
            namespace: None,
            metadata_eq: BTreeMap::new(),
            limit: 10,
            rrf_k: DEFAULT_RRF_K,
            temporal_boost: None,
        }
    }
}

impl HybridQuery {
    /// Constructs a text-only BM25 query.
    pub fn text(query: impl Into<String>, limit: usize) -> Self {
        Self {
            text: Some(query.into()),
            limit,
            ..Self::default()
        }
    }

    /// Constructs a vector-only ANN query.
    pub fn vector(embedding: Vec<f32>, limit: usize) -> Self {
        Self {
            embedding: Some(embedding),
            limit,
            ..Self::default()
        }
    }

    /// Constructs a true hybrid (BM25 + Vector + RRF) query.
    pub fn hybrid(query: impl Into<String>, embedding: Vec<f32>, limit: usize) -> Self {
        Self {
            text: Some(query.into()),
            embedding: Some(embedding),
            limit,
            ..Self::default()
        }
    }
}

/// Fused hybrid search hit with transparent per-modality score & rank breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridHit {
    pub doc_id: String,
    /// Final fused ranking score (`rrf_score` with optional [`TemporalBoost`]).
    pub score: f64,
    /// Pure Reciprocal Rank Fusion score before temporal adjustment.
    pub rrf_score: f64,
    pub bm25_score: Option<f64>,
    pub bm25_rank: Option<usize>,
    pub vector_score: Option<f32>,
    pub vector_distance: Option<f32>,
    pub vector_rank: Option<usize>,
    pub matched_terms: Vec<String>,
    pub namespace: String,
    pub metadata: Value,
    pub created_at_ms: u64,
}

/// Stateless transactional handle unifying [`Bm25Index`] and [`VectorIndex`] under one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridIndex {
    bm25: Bm25Index,
    vector: VectorIndex,
}

impl HybridIndex {
    /// Creates a hybrid index handle under `scope` using `metric` for vector similarity.
    pub fn new(scope: IndexScope, metric: DistanceMetric) -> Self {
        Self {
            bm25: Bm25Index::new(scope.clone()),
            vector: VectorIndex::new(scope, metric),
        }
    }

    /// Creates a hybrid index handle using cosine similarity (standard for dense embeddings).
    pub fn cosine(scope: IndexScope) -> Self {
        Self::new(scope, DistanceMetric::Cosine)
    }

    /// Creates a hybrid index handle with an explicit vector distance `metric` and `quantization`.
    pub fn with_quantization(
        scope: IndexScope,
        metric: DistanceMetric,
        quantization: VectorQuantization,
    ) -> Self {
        Self {
            bm25: Bm25Index::new(scope.clone()),
            vector: VectorIndex::with_quantization(scope, metric, quantization),
        }
    }

    /// Creates a hybrid index handle configured with an explicit [`VectorIndexConfig`].
    pub fn with_vector_config(scope: IndexScope, config: VectorIndexConfig) -> Self {
        Self {
            bm25: Bm25Index::new(scope.clone()),
            vector: VectorIndex::with_config(scope, config),
        }
    }

    /// Creates a cosine-similarity hybrid index handle using `SQ8` scalar quantization.
    pub fn cosine_sq8(scope: IndexScope) -> Self {
        Self::with_quantization(scope, DistanceMetric::Cosine, VectorQuantization::Sq8)
    }

    /// Returns the index's key-prefix scope.
    #[inline]
    pub fn scope(&self) -> &IndexScope {
        self.bm25.scope()
    }

    /// Returns the configured write-path vector quantization mode.
    #[inline]
    pub fn quantization(&self) -> VectorQuantization {
        self.vector.quantization()
    }

    /// Returns a handle to the underlying BM25 sub-index.
    #[inline]
    pub fn bm25(&self) -> &Bm25Index {
        &self.bm25
    }

    /// Returns a handle to the underlying HNSW vector sub-index.
    #[inline]
    pub fn vector(&self) -> &VectorIndex {
        &self.vector
    }

    /// Atomically upserts a document's text, metadata, and optional vector embedding into `kv`.
    ///
    /// Pre-validates `doc.id` and `doc.embedding` (dimensions, finiteness, and metric)
    /// before mutating any keys so invalid inputs never leave partial index state.
    pub fn upsert<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc: HybridDoc,
    ) -> Result<(), IndexError> {
        validate_doc_id(&doc.id)?;

        // Pre-validate vector constraints before touching BM25 keys, caching `vmeta`
        // so `upsert_vector_validated` never re-validates or re-reads `vmeta`.
        let initial_vmeta = if let Some(ref emb) = doc.embedding {
            validate_vector(emb)?;
            let vmeta = self.vector.metadata(kv)?;
            if let Some(existing) = vmeta {
                if existing.dim as usize != emb.len() {
                    return Err(IndexError::DimensionMismatch {
                        expected: existing.dim as usize,
                        actual: emb.len(),
                    });
                }
                if existing.metric != self.vector.metric() {
                    return Err(IndexError::MetricMismatch {
                        expected: existing.metric,
                        actual: self.vector.metric(),
                    });
                }
            }
            vmeta
        } else {
            None
        };

        self.bm25.upsert_document_with_namespace_validated(
            kv,
            &doc.id,
            &doc.text,
            &doc.namespace,
            doc.metadata,
            doc.created_at_ms,
        )?;

        match doc.embedding {
            Some(ref emb) => {
                self.vector
                    .upsert_vector_validated(kv, &doc.id, emb, initial_vmeta)?;
            }
            None => {
                // If an updated document drops its embedding, remove any stale vector node.
                let _ = self.vector.delete_vector(kv, &doc.id)?;
            }
        }

        Ok(())
    }

    /// Atomically batch-upserts a slice of documents into both the BM25 inverted index and
    /// the HNSW vector graph.
    ///
    /// Pre-validates every document ID, vector finiteness, dimensionality, and metric BEFORE
    /// mutating any KV keys so invalid inputs never leave partial index state. Reuses a single
    /// contiguous vector slab, in-memory HNSW adjacency lists, and accumulated BM25 `df` deltas
    /// across the batch, flushing each dirty `vnode`, `df`, and metadata key ONCE at batch end
    /// while producing 100% bit-for-bit identical KV entries and recall to sequential [`Self::upsert`].
    pub fn upsert_batch<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        docs: &[HybridDoc],
    ) -> Result<(), IndexError> {
        if docs.is_empty() {
            return Ok(());
        }

        for doc in docs {
            validate_doc_id(&doc.id)?;
        }

        let initial_vmeta = self.vector.metadata(kv)?;
        let mut expected_dim = initial_vmeta.map(|m| m.dim as usize);
        for doc in docs {
            if let Some(ref emb) = doc.embedding {
                validate_vector(emb)?;
                u32::try_from(emb.len()).map_err(|_| {
                    IndexError::InvalidVector("vector length exceeds u32::MAX".to_string())
                })?;
                if let Some(existing) = initial_vmeta {
                    if existing.metric != self.vector.metric() {
                        return Err(IndexError::MetricMismatch {
                            expected: existing.metric,
                            actual: self.vector.metric(),
                        });
                    }
                }
                if let Some(edim) = expected_dim {
                    if emb.len() != edim {
                        return Err(IndexError::DimensionMismatch {
                            expected: edim,
                            actual: emb.len(),
                        });
                    }
                } else {
                    expected_dim = Some(emb.len());
                }
            }
        }

        self.bm25.upsert_documents_batch_validated(kv, docs)?;
        self.vector
            .upsert_vectors_batch_validated(kv, docs, initial_vmeta)?;
        Ok(())
    }

    /// Deletes a document from both the BM25 inverted index and the HNSW vector graph.
    ///
    /// Returns `Ok(true)` if the document existed in either sub-index.
    pub fn delete<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
    ) -> Result<bool, IndexError> {
        validate_doc_id(doc_id)?;
        let removed_bm25 = self.bm25.delete_document(kv, doc_id)?;
        let removed_vec = self.vector.delete_vector(kv, doc_id)?;
        Ok(removed_bm25 || removed_vec)
    }

    /// Executes a text-only, vector-only, or RRF-fused hybrid search over `kv`.
    pub fn search<K: KvRead + ?Sized>(
        &self,
        kv: &K,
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

        struct Accumulator {
            bm25_score: Option<f64>,
            bm25_rank: Option<usize>,
            vector_score: Option<f32>,
            vector_distance: Option<f32>,
            vector_rank: Option<usize>,
            matched_terms: Vec<String>,
            doc_loaded: bool,
            has_created_at: bool,
            namespace: String,
            metadata: Value,
            created_at_ms: u64,
        }

        let mut merged: HashMap<String, Accumulator> = HashMap::new();
        // Both legs see the same snapshot and predicate. BM25 matches already live
        // in `merged`. Keep rejected IDs (None) and vector-only matches (timestamp)
        // just for this query, so each document is checked at most once.
        let mut filter_cache: HashMap<String, Option<u64>> = HashMap::new();
        let mut doc_key_buf = self.bm25.doc_prefix();
        let doc_prefix_len = doc_key_buf.len();

        // 1. BM25 retrieval leg: always defers full `LightDocMeta` materialization until
        //    after RRF + TemporalBoost ranking & truncation to `query.limit`.
        if let Some(text) = text_query {
            if filter.is_empty() {
                let bm25_hits = self.bm25.search_bm25_deferred(kv, text, candidate_limit)?;
                for (idx, hit) in bm25_hits.into_iter().enumerate() {
                    let rank = idx + 1;
                    let (doc_loaded, has_created_at, namespace, metadata, created_at_ms) = match hit
                        .loaded_doc
                    {
                        Some(doc) => (true, true, doc.namespace, doc.metadata, doc.created_at_ms),
                        None => (false, false, String::new(), Value::Null, 0),
                    };
                    merged.insert(
                        hit.doc_id,
                        Accumulator {
                            bm25_score: Some(hit.score),
                            bm25_rank: Some(rank),
                            vector_score: None,
                            vector_distance: None,
                            vector_rank: None,
                            matched_terms: hit.matched_terms,
                            doc_loaded,
                            has_created_at,
                            namespace,
                            metadata,
                            created_at_ms,
                        },
                    );
                }
            } else {
                let bm25_hits = self.bm25.search_bm25_filtered_deferred(
                    kv,
                    text,
                    &filter,
                    candidate_limit,
                    |doc_id| {
                        if is_dual {
                            filter_cache.insert(doc_id, None);
                        }
                    },
                )?;
                for (idx, hit) in bm25_hits.into_iter().enumerate() {
                    let rank = idx + 1;
                    let (doc_loaded, namespace, metadata, created_at_ms) = match hit.loaded_doc {
                        Some(doc) => (true, doc.namespace, doc.metadata, doc.created_at_ms),
                        None => (false, String::new(), Value::Null, hit.created_at_ms),
                    };
                    merged.insert(
                        hit.doc_id,
                        Accumulator {
                            bm25_score: Some(hit.score),
                            bm25_rank: Some(rank),
                            vector_score: None,
                            vector_distance: None,
                            vector_rank: None,
                            matched_terms: hit.matched_terms,
                            doc_loaded,
                            has_created_at: true,
                            namespace,
                            metadata,
                            created_at_ms,
                        },
                    );
                }
            }
        }

        // 2. Vector HNSW / exact-scan retrieval leg.
        //    Uses O(1) binary header filtering when `!filter.is_empty()` and always defers
        //    full `LightDocMeta` decode to the final top-`query.limit` returned hits.
        if let Some(emb) = vec_query {
            let vec_hits = if filter.is_empty() {
                self.vector.search_vectors(kv, emb, candidate_limit)?
            } else {
                self.vector
                    .search_vectors_filtered(kv, emb, candidate_limit, |doc_id| {
                        if let Some(created_at) = filter_cache.get(doc_id) {
                            return Ok(created_at.is_some());
                        }
                        if merged.contains_key(doc_id) {
                            return Ok(true);
                        }
                        let created_at = self
                            .bm25
                            .check_document_filter_scratch(
                                kv,
                                &mut doc_key_buf,
                                doc_prefix_len,
                                doc_id,
                                &filter,
                            )?
                            .and_then(|(matched, ts)| matched.then_some(ts));
                        filter_cache.insert(doc_id.to_owned(), created_at);
                        Ok(created_at.is_some())
                    })?
            };

            for (idx, vhit) in vec_hits.into_iter().enumerate() {
                let rank = idx + 1;
                if let Some(acc) = merged.get_mut(&vhit.doc_id) {
                    acc.vector_score = Some(vhit.score);
                    acc.vector_distance = Some(vhit.distance);
                    acc.vector_rank = Some(rank);
                } else {
                    let created_at = filter_cache.get(&vhit.doc_id).copied().flatten();
                    merged.insert(
                        vhit.doc_id,
                        Accumulator {
                            bm25_score: None,
                            bm25_rank: None,
                            vector_score: Some(vhit.score),
                            vector_distance: Some(vhit.distance),
                            vector_rank: Some(rank),
                            matched_terms: Vec::new(),
                            doc_loaded: false,
                            has_created_at: created_at.is_some(),
                            namespace: String::new(),
                            metadata: Value::Null,
                            created_at_ms: created_at.unwrap_or_default(),
                        },
                    );
                }
            }
        }
        drop(filter_cache);

        // 3. Reciprocal Rank Fusion + optional temporal recency boost.
        //    When `TemporalBoost` is active on an unfiltered query, reads `created_at_ms`
        //    in O(1) directly from the 24-byte binary header with zero JSON parsing.
        let mut ranked: Vec<(String, f64, f64, Accumulator)> = Vec::with_capacity(merged.len());
        for (doc_id, mut acc) in merged {
            let mut rrf_score = 0.0_f64;
            if let Some(r) = acc.bm25_rank {
                rrf_score += 1.0 / (k + r as f64);
            }
            if let Some(r) = acc.vector_rank {
                rrf_score += 1.0 / (k + r as f64);
            }

            let score = match query.temporal_boost {
                None => rrf_score,
                Some(tb) => {
                    if !acc.has_created_at {
                        match self.bm25.get_document_created_at_ms_scratch(
                            kv,
                            &mut doc_key_buf,
                            doc_prefix_len,
                            &doc_id,
                        )? {
                            Some(ts) => {
                                acc.created_at_ms = ts;
                                acc.has_created_at = true;
                            }
                            None if acc.bm25_rank.is_some() => {
                                return Err(IndexError::Codec(format!(
                                    "dangling posting references missing DocMeta '{doc_id}'"
                                )));
                            }
                            None => {
                                acc.created_at_ms = 0;
                                acc.has_created_at = true;
                            }
                        }
                    }
                    apply_temporal_boost(rrf_score, acc.created_at_ms, tb)
                }
            };

            ranked.push((doc_id, score, rrf_score, acc));
        }

        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked.truncate(query.limit);

        let mut hits: Vec<HybridHit> = Vec::with_capacity(ranked.len());
        for (doc_id, score, rrf_score, acc) in ranked {
            let (namespace, metadata, created_at_ms) = if acc.doc_loaded {
                (acc.namespace, acc.metadata, acc.created_at_ms)
            } else {
                match self.bm25.get_document_light_scratch(
                    kv,
                    &mut doc_key_buf,
                    doc_prefix_len,
                    &doc_id,
                )? {
                    Some(doc) => (doc.namespace, doc.metadata, doc.created_at_ms),
                    None if acc.bm25_rank.is_some() => {
                        return Err(IndexError::Codec(format!(
                            "dangling posting references missing DocMeta '{doc_id}'"
                        )));
                    }
                    None => (String::new(), Value::Null, 0),
                }
            };
            hits.push(HybridHit {
                doc_id,
                score,
                rrf_score,
                bm25_score: acc.bm25_score,
                bm25_rank: acc.bm25_rank,
                vector_score: acc.vector_score,
                vector_distance: acc.vector_distance,
                vector_rank: acc.vector_rank,
                matched_terms: acc.matched_terms,
                namespace,
                metadata,
                created_at_ms,
            });
        }
        Ok(hits)
    }

    /// Executes a text-only, vector-only, or RRF-fused hybrid search accelerated by a
    /// COW-root-keyed [`HybridReadCache`].
    ///
    /// `root_fingerprint` MUST uniquely identify the immutable KV snapshot (e.g. a COW B+Tree
    /// root `BlockId` or [`crate::MemKv::root_fingerprint`]). On a cache hit, BM25, HNSW, RRF,
    /// filtering, and temporal scoring run completely in memory over contiguous slabs with zero
    /// KV deserialization while returning 100% bit-for-bit identical results to [`Self::search`].
    pub fn search_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &HybridReadCache,
        root_fingerprint: [u8; 32],
        query: &HybridQuery,
    ) -> Result<Vec<HybridHit>, IndexError> {
        cache.search_hybrid(self, kv, root_fingerprint, query)
    }
}

#[inline]
pub(crate) fn apply_temporal_boost(
    rrf_score: f64,
    created_at_ms: u64,
    boost: TemporalBoost,
) -> f64 {
    if boost.weight == 0.0 || boost.half_life_ms == 0 {
        return rrf_score;
    }
    let age_ms = boost.reference_time_ms.saturating_sub(created_at_ms) as f64;
    let recency = 0.5_f64.powf(age_ms / boost.half_life_ms as f64);
    rrf_score * (1.0 + boost.weight * recency)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kv::MemKv;
    use serde_json::json;

    fn test_hybrid() -> HybridIndex {
        HybridIndex::cosine(IndexScope::for_owner("acme", "agent-7", "memory").unwrap())
    }

    #[test]
    fn text_only_vector_only_and_rrf_hybrid_modes() {
        let mut kv = MemKv::new();
        let idx = test_hybrid();

        // Strong lexical + strong semantic match -> should win RRF fusion!
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: "both".to_string(),
                text: "COW B+Tree checkpoint commit durability".to_string(),
                embedding: Some(vec![0.95, 0.05, 0.0, 0.0]),
                namespace: "main".to_string(),
                metadata: json!({"tier": "core"}),
                created_at_ms: 1_000,
            },
        )
        .unwrap();
        // Lexical-only match (no embedding).
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: "lex_only".to_string(),
                text: "COW B+Tree checkpoint commit durability durability".to_string(),
                embedding: None,
                namespace: "main".to_string(),
                metadata: json!({"tier": "core"}),
                created_at_ms: 1_000,
            },
        )
        .unwrap();
        // Vector-only match (unrelated text).
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: "vec_only".to_string(),
                text: "quarterly coffee budget notes".to_string(),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                namespace: "main".to_string(),
                metadata: json!({"tier": "core"}),
                created_at_ms: 1_000,
            },
        )
        .unwrap();

        // Text-only mode.
        let text_hits = idx
            .search(&kv, &HybridQuery::text("checkpoint durability", 5))
            .unwrap();
        assert_eq!(text_hits.len(), 2);
        assert_eq!(text_hits[0].doc_id, "lex_only");
        assert!(text_hits[0].bm25_score.is_some());
        assert!(text_hits[0].vector_score.is_none());

        // Vector-only mode.
        let vec_hits = idx
            .search(&kv, &HybridQuery::vector(vec![1.0, 0.0, 0.0, 0.0], 5))
            .unwrap();
        assert_eq!(vec_hits.len(), 2);
        assert_eq!(vec_hits[0].doc_id, "vec_only");
        assert!(vec_hits[0].vector_score.is_some());
        assert!(vec_hits[0].bm25_score.is_none());

        // True hybrid RRF mode: `both` receives RRF contribution from BOTH legs and takes #1!
        let hybrid_hits = idx
            .search(
                &kv,
                &HybridQuery::hybrid("checkpoint durability", vec![1.0, 0.0, 0.0, 0.0], 5),
            )
            .unwrap();
        assert_eq!(hybrid_hits.len(), 3);
        assert_eq!(hybrid_hits[0].doc_id, "both");
        assert!(hybrid_hits[0].bm25_score.is_some());
        assert!(hybrid_hits[0].vector_score.is_some());
        let expected_both_rrf = 1.0 / (60.0 + 2.0) + 1.0 / (60.0 + 2.0);
        assert!((hybrid_hits[0].rrf_score - expected_both_rrf).abs() < 1e-12);
    }

    #[test]
    fn temporal_boost_prefers_fresher_tie_and_delete_cleans_both_indices() {
        let mut kv = MemKv::new();
        let idx = test_hybrid();

        idx.upsert(
            &mut kv,
            HybridDoc {
                id: "old".to_string(),
                text: "agent sandbox rollback".to_string(),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                namespace: "ns".to_string(),
                metadata: json!({}),
                created_at_ms: 1_000,
            },
        )
        .unwrap();
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: "fresh".to_string(),
                text: "agent sandbox rollback".to_string(),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                namespace: "ns".to_string(),
                metadata: json!({}),
                created_at_ms: 100_000,
            },
        )
        .unwrap();

        let mut q = HybridQuery::hybrid("agent sandbox rollback", vec![1.0, 0.0, 0.0, 0.0], 5);
        q.temporal_boost = Some(TemporalBoost {
            reference_time_ms: 100_000,
            half_life_ms: 10_000,
            weight: 0.5,
        });

        let hits = idx.search(&kv, &q).unwrap();
        assert_eq!(hits[0].doc_id, "fresh");
        assert!(hits[0].score > hits[1].score);

        // Delete both -> KV returns to completely empty!
        assert!(idx.delete(&mut kv, "old").unwrap());
        assert!(idx.delete(&mut kv, "fresh").unwrap());
        assert!(kv.is_empty());
    }

    #[test]
    fn upsert_dimension_mismatch_does_not_partially_mutate_bm25() {
        let mut kv = MemKv::new();
        let idx = test_hybrid();

        idx.upsert(
            &mut kv,
            HybridDoc {
                id: "d1".to_string(),
                text: "first document".to_string(),
                embedding: Some(vec![1.0, 0.0, 0.0]),
                namespace: "ns".to_string(),
                metadata: json!({}),
                created_at_ms: 1,
            },
        )
        .unwrap();

        let err = idx
            .upsert(
                &mut kv,
                HybridDoc {
                    id: "d2".to_string(),
                    text: "second document".to_string(),
                    embedding: Some(vec![1.0, 0.0]),
                    namespace: "ns".to_string(),
                    metadata: json!({}),
                    created_at_ms: 2,
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            IndexError::DimensionMismatch {
                expected: 3,
                actual: 2
            }
        ));
        assert_eq!(idx.bm25().corpus_stats(&kv).unwrap().doc_count, 1);
        assert!(idx.bm25().get_document(&kv, "d2").unwrap().is_none());
    }

    #[test]
    fn upsert_batch_is_bit_identical_to_sequential_upsert_and_atomic_on_error() {
        use crate::vector::VectorQuantization;

        for quant in [VectorQuantization::Fp32, VectorQuantization::Sq8] {
            let scope = IndexScope::for_owner("acme", "batch", "mem").unwrap();
            let idx = HybridIndex::with_quantization(scope, DistanceMetric::Cosine, quant);

            // 1. Fresh batch > EXACT_SCAN_THRESHOLD (300 docs) + duplicates + updates + None drops!
            let mut docs: Vec<HybridDoc> = (0..300usize)
                .map(|i| {
                    let mut emb = vec![0.0_f32; 16];
                    emb[i % 16] = 0.85;
                    emb[(i * 3 + 1) % 16] += 0.35;
                    HybridDoc {
                        id: format!("doc_{i:04}"),
                        text: format!(
                            "batch parity test topic_{} parseHttpResponse_v{} 事务索引_{}",
                            i % 11,
                            i % 7,
                            i % 5
                        ),
                        embedding: Some(emb),
                        namespace: if i % 2 == 0 { "work" } else { "infra" }.into(),
                        metadata: json!({"idx": i, "bucket": i % 4}),
                        created_at_ms: 100_000 + i as u64 * 100,
                    }
                })
                .collect();

            // Include an in-batch update and an in-batch embedding drop.
            docs.push(HybridDoc {
                id: "doc_0005".into(),
                text: "updated in batch with brand new terms alpha_omega".into(),
                embedding: Some(vec![0.25_f32; 16]),
                namespace: "work".into(),
                metadata: json!({"idx": 5, "updated": true}),
                created_at_ms: 999_000,
            });
            docs.push(HybridDoc {
                id: "doc_0010".into(),
                text: "dropped vector embedding kept lexical only".into(),
                embedding: None,
                namespace: "infra".into(),
                metadata: json!({"idx": 10, "vec": false}),
                created_at_ms: 999_500,
            });

            let mut kv_single = MemKv::new();
            for doc in &docs {
                idx.upsert(&mut kv_single, doc.clone()).unwrap();
            }

            let mut kv_batch = MemKv::new();
            idx.upsert_batch(&mut kv_batch, &docs).unwrap();

            assert_eq!(
                kv_batch.as_btree(),
                kv_single.as_btree(),
                "fresh upsert_batch KV must be bit-for-bit identical to sequential upsert ({quant:?})"
            );

            // 2. Incremental second batch over an existing non-empty index (mix of new, updated, None).
            let delta_docs = vec![
                HybridDoc {
                    id: "doc_0000".into(),
                    text: "second wave update replacing doc_0000".into(),
                    embedding: Some(vec![0.5_f32; 16]),
                    namespace: "work".into(),
                    metadata: json!({"wave": 2}),
                    created_at_ms: 1_500_000,
                },
                HybridDoc {
                    id: "doc_0020".into(),
                    text: "second wave drop vector".into(),
                    embedding: None,
                    namespace: "work".into(),
                    metadata: json!({"wave": 2}),
                    created_at_ms: 1_500_100,
                },
                HybridDoc {
                    id: "doc_new_1".into(),
                    text: "brand new doc_new_1 事务索引".into(),
                    embedding: Some(vec![0.1_f32; 16]),
                    namespace: "infra".into(),
                    metadata: json!({"wave": 2}),
                    created_at_ms: 1_500_200,
                },
            ];
            for doc in &delta_docs {
                idx.upsert(&mut kv_single, doc.clone()).unwrap();
            }
            idx.upsert_batch(&mut kv_batch, &delta_docs).unwrap();

            assert_eq!(
                kv_batch.as_btree(),
                kv_single.as_btree(),
                "incremental upsert_batch KV must be bit-for-bit identical to sequential upsert ({quant:?})"
            );

            // 3. Search parity (uncached + cached + TemporalBoost + SearchFilter).
            let mut q = HybridQuery::hybrid("topic_3 事务索引", vec![0.25_f32; 16], 10);
            q.temporal_boost = Some(TemporalBoost {
                reference_time_ms: 2_000_000,
                half_life_ms: 100_000,
                weight: 0.25,
            });
            let h_single = idx.search(&kv_single, &q).unwrap();
            let h_batch = idx.search(&kv_batch, &q).unwrap();
            assert_eq!(h_batch, h_single);

            let cache = HybridReadCache::new();
            let h_cached = idx
                .search_cached(&kv_batch, &cache, kv_batch.root_fingerprint(), &q)
                .unwrap();
            assert_eq!(h_cached, h_single);
        }

        // 4. Atomicity: invalid vector in second doc mutates ZERO KV keys!
        let mut kv = MemKv::new();
        let idx = test_hybrid();
        let bad_batch = vec![
            HybridDoc {
                id: "good".into(),
                text: "valid doc".into(),
                embedding: Some(vec![1.0, 0.0, 0.0]),
                namespace: "ns".into(),
                metadata: json!({}),
                created_at_ms: 1,
            },
            HybridDoc {
                id: "bad_dim".into(),
                text: "wrong dim".into(),
                embedding: Some(vec![1.0, 0.0]),
                namespace: "ns".into(),
                metadata: json!({}),
                created_at_ms: 2,
            },
        ];
        assert!(matches!(
            idx.upsert_batch(&mut kv, &bad_batch),
            Err(IndexError::DimensionMismatch {
                expected: 3,
                actual: 2
            })
        ));
        assert!(kv.is_empty(), "failed upsert_batch must leave KV untouched");
    }
}
