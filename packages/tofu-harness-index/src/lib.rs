//! `tofu-harness-index`: Pure-Rust, transactional, COW-KV-backed Hybrid Search Index.
//!
//! # Architecture & Responsibility
//!
//! Every index structure in this crate — Okapi BM25 inverted postings, corpus statistics,
//! document metadata, and the Malkov & Yashunin HNSW dense vector graph — is stored
//! exclusively as ordered key-value entries behind [`KvRead`] and [`KvWrite`].
//!
//! Because zero index state is held in sidecar files or process-global memory:
//! - Document mutations commit **atomically** in the same ACID transaction as agent state.
//! - Forking an underlying COW B+Tree branch forks both the BM25 index and HNSW vector
//!   graph in **O(1)** with complete branch isolation.
//! - Multi-tenant, multi-owner, and multi-session isolation is enforced structurally via
//!   explicit [`IndexScope`] key prefixes (never single-user globals).
//!
//! # Core Invariants
//!
//! - `#![forbid(unsafe_code)]`: 100% safe, pure Rust with zero C/C++ or assembly dependencies.
//! - **Zero panics on untrusted or corrupted KV bytes**: every decoder validates lengths,
//!   UTF-8, finite floats, and dimensions, returning explicit [`IndexError`] values.
//! - **Deterministic replay**: HNSW level assignments are derived from `BLAKE3(doc_id)` and
//!   all tie-breaks use canonical key/id order, making index state and search rankings
//!   bit-for-bit reproducible across replays.
//! - **Zero hardware-derived limits or hidden env-var knobs**.
//!
//! # Quick Start
//!
//! ```rust
//! use serde_json::json;
//! use tofu_harness_index::{HybridDoc, HybridIndex, HybridQuery, IndexScope, MemKv};
//!
//! let mut kv = MemKv::new();
//! let index = HybridIndex::cosine(IndexScope::for_tenant("acme", "memories")?);
//!
//! index.upsert(
//!     &mut kv,
//!     HybridDoc {
//!         id: "mem_1".into(),
//!         text: "Transactional COW B+Tree parseHttpResponse 向量数据库".into(),
//!         embedding: Some(vec![0.9, 0.1, 0.0, 0.0]),
//!         namespace: "session_1".into(),
//!         metadata: json!({"kind": "lesson"}),
//!         created_at_ms: 1_700_000_000_000,
//!     },
//! )?;
//!
//! let branch = kv.fork();
//! let hits = index.search(
//!     &branch,
//!     &HybridQuery::hybrid("parseHttpResponse 向量数据库", vec![0.95, 0.05, 0.0, 0.0], 5),
//! )?;
//! assert_eq!(hits[0].doc_id, "mem_1");
//! # Ok::<(), tofu_harness_index::IndexError>(())
//! ```

#![forbid(unsafe_code)]

pub mod bm25;
pub mod cache;
pub mod hybrid;
pub mod kv;
pub mod tokenizer;
pub mod vector;

use serde::{Deserialize, Serialize};

pub use bm25::{Bm25Index, CorpusStats, DocMeta, SearchFilter, SearchHit};
pub use cache::{HybridReadCache, LoadedBranchIndex, DEFAULT_CACHE_CAPACITY};
pub use hybrid::{HybridDoc, HybridHit, HybridIndex, HybridQuery, TemporalBoost, DEFAULT_RRF_K};
pub use kv::{KvEntry, KvRead, KvScanVisitor, KvValueVisitor, KvWrite, MemKv};
pub use tokenizer::{term_frequencies, tokenize};
pub use vector::{
    cosine_distance, dot_f32_u8, dot_product, encode_sq8_with_fp32, l2_norm, l2_squared, sum_f32,
    DistanceMetric, QuantizedVector, VectorHit, VectorIndex, VectorIndexConfig, VectorIndexMeta,
    VectorQuantization, EXACT_SCAN_THRESHOLD, HNSW_EF_CONSTRUCTION, HNSW_EF_SEARCH, HNSW_M,
    HNSW_M_MAX0, VEC_TAG_FP32, VEC_TAG_SQ8, VEC_TAG_SQ8_RERANK,
};

/// Explicit error taxonomy for all index operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IndexError {
    /// Underlying key-value backend failure.
    #[error("kv storage error: {0}")]
    Storage(String),

    /// Corrupted, truncated, or malformed binary/JSON payload read from KV.
    #[error("corrupted index payload: {0}")]
    Codec(String),

    /// Invalid caller-supplied argument (e.g., empty document ID, non-positive RRF constant).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Vector dimensionality does not match the initialized index dimension.
    #[error("vector dimension mismatch: expected {expected}, got {actual}")]
    DimensionMismatch { expected: usize, actual: usize },

    /// Vector is empty or contains non-finite (`NaN` / `Inf`) components.
    #[error("invalid vector: {0}")]
    InvalidVector(String),

    /// Vector index on disk was initialized with a different distance metric.
    #[error("distance metric mismatch: index uses {expected:?}, caller specified {actual:?}")]
    MetricMismatch {
        expected: DistanceMetric,
        actual: DistanceMetric,
    },
}

/// Multi-tenant logical scope identifying an isolated index namespace within a KV store.
///
/// Every key emitted by [`Bm25Index`], [`VectorIndex`], and [`HybridIndex`] begins with
/// `<prefix>/`, ensuring strict key-space isolation across tenants, owners, indices,
/// and branches.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IndexScope {
    prefix: Vec<u8>,
}

impl IndexScope {
    /// Creates a tenant-scoped index prefix: `t/<tenant_id>/<index_name>`.
    ///
    /// Both `tenant_id` and `index_name` must be non-empty and must not contain `/` or `\0`.
    pub fn for_tenant(tenant_id: &str, index_name: &str) -> Result<Self, IndexError> {
        validate_scope_segment("tenant_id", tenant_id)?;
        validate_scope_segment("index_name", index_name)?;
        Ok(Self {
            prefix: format!("t/{tenant_id}/{index_name}").into_bytes(),
        })
    }

    /// Creates a tenant- and owner-scoped index prefix: `to/<tenant_id>/<owner_id>/<index_name>`.
    ///
    /// Uses a distinct leading tag (`to/`) so owner-scoped indices can never collide with
    /// tenant-wide (`t/`) indices regardless of identifier names.
    pub fn for_owner(
        tenant_id: &str,
        owner_id: &str,
        index_name: &str,
    ) -> Result<Self, IndexError> {
        validate_scope_segment("tenant_id", tenant_id)?;
        validate_scope_segment("owner_id", owner_id)?;
        validate_scope_segment("index_name", index_name)?;
        Ok(Self {
            prefix: format!("to/{tenant_id}/{owner_id}/{index_name}").into_bytes(),
        })
    }

    /// Creates a scope from an explicit byte prefix (trailing `/` bytes are normalized away).
    ///
    /// The normalized prefix must be non-empty and must not contain NUL (`0x00`) bytes.
    pub fn from_prefix(prefix: impl Into<Vec<u8>>) -> Result<Self, IndexError> {
        let mut bytes = prefix.into();
        while bytes.last() == Some(&b'/') {
            bytes.pop();
        }
        if bytes.is_empty() {
            return Err(IndexError::InvalidArgument(
                "index scope prefix must not be empty".to_string(),
            ));
        }
        if bytes.contains(&0) {
            return Err(IndexError::InvalidArgument(
                "index scope prefix must not contain NUL bytes".to_string(),
            ));
        }
        Ok(Self { prefix: bytes })
    }

    /// Returns the canonical prefix bytes (without trailing `/`).
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.prefix
    }

    /// Builds a namespaced key `<prefix>/<suffix>`.
    #[inline]
    pub(crate) fn join_key(&self, suffix: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.prefix.len() + 1 + suffix.len());
        out.extend_from_slice(&self.prefix);
        out.push(b'/');
        out.extend_from_slice(suffix);
        out
    }

    /// Builds a namespaced key `<prefix>/<part1><part2>`.
    #[inline]
    pub(crate) fn join_key2(&self, part1: &[u8], part2: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.prefix.len() + 1 + part1.len() + part2.len());
        out.extend_from_slice(&self.prefix);
        out.push(b'/');
        out.extend_from_slice(part1);
        out.extend_from_slice(part2);
        out
    }
}

fn validate_scope_segment(label: &str, value: &str) -> Result<(), IndexError> {
    if value.is_empty() {
        return Err(IndexError::InvalidArgument(format!(
            "{label} must not be empty"
        )));
    }
    if value.contains('/') || value.contains('\0') {
        return Err(IndexError::InvalidArgument(format!(
            "{label} must not contain '/' or NUL bytes"
        )));
    }
    Ok(())
}

/// Validates a caller-supplied document identifier for safe, injective key encoding.
pub(crate) fn validate_doc_id(doc_id: &str) -> Result<(), IndexError> {
    if doc_id.is_empty() {
        return Err(IndexError::InvalidArgument(
            "doc_id must not be empty".to_string(),
        ));
    }
    if doc_id.as_bytes().contains(&0) {
        return Err(IndexError::InvalidArgument(
            "doc_id must not contain NUL bytes".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tenant_and_owner_scopes_maintain_disjoint_key_prefixes() {
        let tenant = IndexScope::for_tenant("acme", "memories").expect("tenant scope");
        let owner = IndexScope::for_owner("acme", "alice", "memories").expect("owner scope");
        let tenant_colliding =
            IndexScope::for_tenant("to", "acme").expect("tenant named 'to' scope");

        assert_eq!(tenant.as_bytes(), b"t/acme/memories");
        assert_eq!(owner.as_bytes(), b"to/acme/alice/memories");
        assert_eq!(tenant_colliding.as_bytes(), b"t/to/acme");

        // Slash-delimited keys from tenant vs owner scopes never prefix-overlap.
        let t_key = tenant.join_key(b"doc/1");
        let o_key = owner.join_key(b"doc/1");
        let tc_key = tenant_colliding.join_key(b"alice/memories/doc/1");
        assert_eq!(t_key, b"t/acme/memories/doc/1");
        assert_eq!(o_key, b"to/acme/alice/memories/doc/1");
        assert!(!o_key.starts_with(&tenant.join_key(b"")));
        assert!(!t_key.starts_with(&owner.join_key(b"")));
        assert!(!o_key.starts_with(&tenant_colliding.join_key(b"")));
        assert!(!tc_key.starts_with(&owner.join_key(b"")));

        assert_eq!(
            owner.join_key2(b"p/", b"term\0doc1"),
            b"to/acme/alice/memories/p/term\0doc1"
        );

        // End-to-end isolation on a shared MemKv.
        let mut kv = MemKv::new();
        let tenant_idx = HybridIndex::cosine(tenant);
        let owner_idx = HybridIndex::cosine(owner);
        tenant_idx
            .upsert(
                &mut kv,
                HybridDoc {
                    id: "shared-id".into(),
                    text: "tenant secret architecture note".into(),
                    embedding: Some(vec![1.0, 0.0]),
                    namespace: "ns".into(),
                    metadata: json!({"scope": "tenant"}),
                    created_at_ms: 100,
                },
            )
            .expect("upsert tenant doc");
        owner_idx
            .upsert(
                &mut kv,
                HybridDoc {
                    id: "shared-id".into(),
                    text: "owner private journal entry".into(),
                    embedding: Some(vec![1.0, 0.0]),
                    namespace: "ns".into(),
                    metadata: json!({"scope": "owner"}),
                    created_at_ms: 100,
                },
            )
            .expect("upsert owner doc");

        let tenant_hits = tenant_idx
            .search(&kv, &HybridQuery::text("journal", 5))
            .expect("tenant query");
        assert!(tenant_hits.is_empty());
        let owner_hits = owner_idx
            .search(&kv, &HybridQuery::text("architecture", 5))
            .expect("owner query");
        assert!(owner_hits.is_empty());

        let owner_self = owner_idx
            .search(&kv, &HybridQuery::text("journal", 5))
            .expect("owner self query");
        assert_eq!(owner_self.len(), 1);
        assert_eq!(owner_self[0].metadata, json!({"scope": "owner"}));
    }

    #[test]
    fn scope_constructors_reject_prefix_escape_empty_and_nul_segments() {
        assert_eq!(
            IndexScope::for_tenant("", "memories"),
            Err(IndexError::InvalidArgument(
                "tenant_id must not be empty".into()
            ))
        );
        assert_eq!(
            IndexScope::for_tenant("acme", ""),
            Err(IndexError::InvalidArgument(
                "index_name must not be empty".into()
            ))
        );
        assert_eq!(
            IndexScope::for_owner("acme", "", "memories"),
            Err(IndexError::InvalidArgument(
                "owner_id must not be empty".into()
            ))
        );

        // Prefix escaping via '/' in any segment is forbidden.
        assert_eq!(
            IndexScope::for_tenant("acme/other", "memories"),
            Err(IndexError::InvalidArgument(
                "tenant_id must not contain '/' or NUL bytes".into()
            ))
        );
        assert_eq!(
            IndexScope::for_owner("acme", "../escape", "memories"),
            Err(IndexError::InvalidArgument(
                "owner_id must not contain '/' or NUL bytes".into()
            ))
        );
        assert_eq!(
            IndexScope::for_owner("acme", "alice", "mem/sub"),
            Err(IndexError::InvalidArgument(
                "index_name must not contain '/' or NUL bytes".into()
            ))
        );

        // NUL byte injection in any segment is forbidden.
        assert_eq!(
            IndexScope::for_tenant("acme\0evil", "memories"),
            Err(IndexError::InvalidArgument(
                "tenant_id must not contain '/' or NUL bytes".into()
            ))
        );
        assert_eq!(
            IndexScope::for_owner("acme", "alice\0", "memories"),
            Err(IndexError::InvalidArgument(
                "owner_id must not contain '/' or NUL bytes".into()
            ))
        );

        // Explicit prefix normalizes trailing slashes and rejects empty/NUL.
        let normalized = IndexScope::from_prefix(b"custom/ns///".to_vec()).expect("normalize");
        assert_eq!(normalized.as_bytes(), b"custom/ns");
        assert_eq!(
            IndexScope::from_prefix(Vec::new()),
            Err(IndexError::InvalidArgument(
                "index scope prefix must not be empty".into()
            ))
        );
        assert_eq!(
            IndexScope::from_prefix(b"////".to_vec()),
            Err(IndexError::InvalidArgument(
                "index scope prefix must not be empty".into()
            ))
        );
        assert_eq!(
            IndexScope::from_prefix(b"custom\0ns".to_vec()),
            Err(IndexError::InvalidArgument(
                "index scope prefix must not contain NUL bytes".into()
            ))
        );

        // Serde roundtrip preserves scope equality.
        let encoded = serde_json::to_string(&normalized).expect("serialize scope");
        let decoded: IndexScope = serde_json::from_str(&encoded).expect("deserialize scope");
        assert_eq!(decoded, normalized);
    }

    #[test]
    fn validate_doc_id_enforces_non_empty_and_nul_free_injective_keys() {
        assert_eq!(
            validate_doc_id(""),
            Err(IndexError::InvalidArgument(
                "doc_id must not be empty".into()
            ))
        );
        for nul_id in ["\0", "prefix\0", "\0suffix", "mid\0dle", "文档\0id"] {
            assert_eq!(
                validate_doc_id(nul_id),
                Err(IndexError::InvalidArgument(
                    "doc_id must not contain NUL bytes".into()
                )),
                "expected NUL rejection for {nul_id:?}"
            );
        }

        // Valid ASCII, Unicode, punctuation, and long identifiers pass validation.
        let long_id = "d".repeat(4096);
        for ok_id in ["doc_1", "a/b/c", "记忆-🦀-42", "line\twith\nctrl", &long_id] {
            assert_eq!(validate_doc_id(ok_id), Ok(()));
        }

        // Distinct non-NUL doc_ids map injectively under NUL-delimited posting keys.
        let scope = IndexScope::for_tenant("t", "idx").expect("scope");
        let k1 = scope.join_key2(b"p/term\0", b"doc_1");
        let k2 = scope.join_key2(b"p/term\0", b"doc_10");
        assert_ne!(k1, k2);
    }

    #[test]
    fn index_error_display_messages_include_diagnostic_context() {
        assert_eq!(
            IndexError::Storage("io down".into()).to_string(),
            "kv storage error: io down"
        );
        assert_eq!(
            IndexError::Codec("bad header".into()).to_string(),
            "corrupted index payload: bad header"
        );
        assert_eq!(
            IndexError::InvalidArgument("empty".into()).to_string(),
            "invalid argument: empty"
        );
        assert_eq!(
            IndexError::DimensionMismatch {
                expected: 128,
                actual: 64
            }
            .to_string(),
            "vector dimension mismatch: expected 128, got 64"
        );
        assert_eq!(
            IndexError::InvalidVector("NaN".into()).to_string(),
            "invalid vector: NaN"
        );
        assert_eq!(
            IndexError::MetricMismatch {
                expected: DistanceMetric::Cosine,
                actual: DistanceMetric::L2
            }
            .to_string(),
            "distance metric mismatch: index uses Cosine, caller specified L2"
        );
    }
}
