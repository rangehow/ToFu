//! Transactional KV-backed pure-Rust HNSW dense vector ANN index + SQ8 scalar quantization + exact linear scan.
//!
//! # Responsibility
//!
//! Stores dense fixed-dimension embeddings (in either full `f32` or 8-bit per-vector affine
//! scalar quantization `SQ8`) and a complete Malkov & Yashunin (2018) Hierarchical Navigable
//! Small World (HNSW) graph entirely inside ordered KV pairs under an [`IndexScope`] prefix.
//!
//! # Key Layout
//!
//! All keys share the scope prefix `<prefix>` and are 100% disjoint from BM25 keys:
//! - `<prefix>/vmeta` -> 32-byte binary [`VectorIndexMeta`] (31-byte legacy FP32 metadata remains
//!   transparently readable)
//! - `<prefix>/vid/<doc_id>` -> 8-byte LE `u64` internal node id
//! - `<prefix>/vdoc/<u64_be>` -> UTF-8 `doc_id`
//! - `<prefix>/vvec/<u64_be>` -> self-describing binary vector payload:
//!   - Legacy FP32 (untagged, `4 + 4*dim` bytes): `norm: f32 || values: [f32; dim]`
//!   - Tag `0x01` (FP32, `5 + 4*dim` bytes): `0x01 || norm: f32 || values: [f32; dim]`
//!   - Tag `0x02` (SQ8, `14 + dim` bytes): `0x02 || 0x00 || min_val: f32 || scale: f32 || norm: f32 || codes: [u8; dim]`
//!   - Tag `0x03` (SQ8 + FP32 rerank, `14 + 5*dim` bytes): `0x03 || 0x00 || min_val: f32 || scale: f32 || norm: f32 || codes: [u8; dim] || values: [f32; dim]`
//! - `<prefix>/vnode/<u64_be>/<level: u8>` -> `neighbors.len() * 8` bytes LE (`Vec<u64>`)
//!
//! Note on length disjointness: for every `dim >= 1`, `4 + 4*dim` NEVER equals `5 + 4*dim`,
//! `14 + dim` (`3*dim = 10` has no integer solution), or `14 + 5*dim`, so legacy untagged FP32
//! payloads decode with zero ambiguity alongside all tagged formats at every dimensionality.
//!
//! # Algorithmic Invariants
//!
//! - **Deterministic HNSW layout**: node layer assignment is derived deterministically from
//!   `BLAKE3(doc_id)` (`floor(-ln(u) / ln(M))`), and all heap/result tie-breaks use canonical
//!   node/document IDs so identical insertion streams produce identical graphs and rankings.
//! - **Exact small-corpus fast-path**: queries over `<= 256` vectors execute a zero-overhead
//!   exact linear scan, while `upsert_vector` continuously maintains the HNSW graph from the
//!   very first vector so scaling past 256 vectors is seamless.
//! - **Heuristic diversity pruning (Algorithm 4)**: neighbor selection uses Malkov & Yashunin's
//!   diversity heuristic with `keepPrunedConnections = true`, preserving inter-cluster bridges
//!   for high Recall@10 on clustered embeddings.
//! - **Zero-copy cold search & asymmetric SQ8 kernels**: uncached graph traversal reuses stack
//!   key/neighbor scratch buffers and scores raw KV byte slices directly with 8-way unrolled
//!   auto-SIMD kernels (`dot(q, min + scale * u8) = min * sum(q) + scale * dot(q, u8)`).

mod batch;
mod batch_state;
mod distance;
mod hnsw;
mod index;
mod quantization;
mod schema;
#[cfg(test)]
mod tests;

pub use distance::{cosine_distance, dot_f32_u8, dot_product, l2_norm, l2_squared, sum_f32};
pub(crate) use distance::{
    metric_distance, sq8_distance, stored_distance, sum_u8, to_vector_hit, validate_vector,
};
pub use index::VectorIndex;
pub(crate) use quantization::{
    decode_fp32_slice_into, decode_neighbors_into, parse_raw_vvec_header, DecodedRawVvec,
    QueryVector, Sq8Params, StoredVector,
};
pub use quantization::{encode_sq8_with_fp32, QuantizedVector};
pub(crate) use schema::effective_ef_search;
pub use schema::{
    DistanceMetric, VectorHit, VectorIndexConfig, VectorIndexMeta, VectorQuantization,
    EXACT_SCAN_THRESHOLD, HNSW_EF_CONSTRUCTION, HNSW_EF_SEARCH, HNSW_M, HNSW_M_MAX0, VEC_TAG_FP32,
    VEC_TAG_SQ8, VEC_TAG_SQ8_RERANK,
};
