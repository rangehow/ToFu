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

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::cache::HybridReadCache;
use crate::kv::{KvRead, KvWrite};
use crate::{validate_doc_id, IndexError, IndexScope};

/// Protocol-standard HNSW max bidirectional links per node on layers `>= 1`.
pub const HNSW_M: usize = 16;

/// Protocol-standard HNSW max bidirectional links per node on base layer `0` (`2 * M`).
pub const HNSW_M_MAX0: usize = 32;

/// Protocol-standard HNSW dynamic candidate beam width during graph construction.
pub const HNSW_EF_CONSTRUCTION: usize = 64;

/// Protocol-standard HNSW minimum dynamic candidate beam width during search.
pub const HNSW_EF_SEARCH: usize = 64;

/// Vector count at or below which queries take the exact linear scan fast-path (100% recall).
pub const EXACT_SCAN_THRESHOLD: u64 = 256;

/// Computes the deterministic HNSW layer-0 search beam width `ef` for a corpus of `count`
/// vectors and requested `limit`.
///
/// Always at least `HNSW_EF_SEARCH.max(limit)` (64 for small/medium corpora up to ~1,800 vectors),
/// and scales smoothly as `3/2 * isqrt(count)` for larger graphs (e.g. `105` at 5k, `150` at 10k)
/// so Recall@10 remains >= 0.95 across both clustered and inter-cluster queries at scale.
#[inline]
pub(crate) fn effective_ef_search(count: u64, limit: usize) -> usize {
    let scale_ef = usize::try_from(count.isqrt())
        .unwrap_or(usize::MAX)
        .saturating_mul(3)
        / 2;
    HNSW_EF_SEARCH.max(limit).max(scale_ef)
}

const VMETA_LEGACY_ENCODED_LEN: usize = 31;
const VMETA_ENCODED_LEN: usize = 32;

/// Self-describing binary header tag for full-precision FP32 vectors.
pub const VEC_TAG_FP32: u8 = 0x01;
/// Self-describing binary header tag for 8-bit affine scalar quantized (`SQ8`) vectors.
pub const VEC_TAG_SQ8: u8 = 0x02;
/// Self-describing binary header tag for `SQ8` codes paired with full-precision FP32 rerank data.
pub const VEC_TAG_SQ8_RERANK: u8 = 0x03;

/// Supported dense vector distance metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DistanceMetric {
    /// Cosine distance (`1.0 - cosine_similarity`), invariant to positive vector scaling.
    Cosine,
    /// Negative inner product (`-dot(a, b)`), suited for MIPS / normalized embeddings.
    DotProduct,
    /// Euclidean (L2) distance (`sqrt(sum((a_i - b_i)^2))`).
    L2,
}

impl DistanceMetric {
    #[inline]
    fn to_tag(self) -> u8 {
        match self {
            Self::Cosine => 0,
            Self::DotProduct => 1,
            Self::L2 => 2,
        }
    }

    #[inline]
    fn from_tag(tag: u8) -> Result<Self, IndexError> {
        match tag {
            0 => Ok(Self::Cosine),
            1 => Ok(Self::DotProduct),
            2 => Ok(Self::L2),
            other => Err(IndexError::Codec(format!(
                "unknown vector distance metric tag: {other}"
            ))),
        }
    }
}

/// Storage quantization mode for dense vectors in [`VectorIndex`].
///
/// Quantization affects how newly written vectors are encoded in KV; reads decode legacy FP32,
/// tagged FP32 (`0x01`), SQ8 (`0x02`), and SQ8+FP32 (`0x03`) payloads transparently in any mix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VectorQuantization {
    /// Full 32-bit floating point (`5 + 4 * dim` bytes). Default for backward compatibility.
    #[default]
    Fp32,
    /// Per-vector 8-bit affine scalar quantization (`14 + dim` bytes, ~3.6–4.0× smaller at 128d–1536d).
    Sq8,
}

impl VectorQuantization {
    #[inline]
    fn to_tag(self) -> u8 {
        match self {
            Self::Fp32 => 0,
            Self::Sq8 => 1,
        }
    }

    #[inline]
    fn from_tag(tag: u8) -> Result<Self, IndexError> {
        match tag {
            0 => Ok(Self::Fp32),
            1 => Ok(Self::Sq8),
            other => Err(IndexError::Codec(format!(
                "unknown vector quantization tag: {other}"
            ))),
        }
    }
}

/// Configuration for constructing a [`VectorIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VectorIndexConfig {
    /// Vector similarity / distance metric.
    pub metric: DistanceMetric,
    /// Storage quantization applied to newly upserted vectors.
    pub quantization: VectorQuantization,
}

impl Default for VectorIndexConfig {
    fn default() -> Self {
        Self {
            metric: DistanceMetric::Cosine,
            quantization: VectorQuantization::Fp32,
        }
    }
}

/// Vector index metadata persisted at `<prefix>/vmeta`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorIndexMeta {
    pub dim: u32,
    pub metric: DistanceMetric,
    pub entry_point: Option<u64>,
    pub max_level: u8,
    pub next_internal_id: u64,
    pub count: u64,
    /// Quantization mode recorded by the most recent writer (defaults to [`VectorQuantization::Fp32`]
    /// when decoding legacy 31-byte metadata).
    #[serde(default)]
    pub quantization: VectorQuantization,
}

impl VectorIndexMeta {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(VMETA_ENCODED_LEN);
        buf.extend_from_slice(&self.dim.to_le_bytes());
        buf.push(self.metric.to_tag());
        match self.entry_point {
            Some(ep) => {
                buf.push(1);
                buf.extend_from_slice(&ep.to_le_bytes());
            }
            None => {
                buf.push(0);
                buf.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        buf.push(self.max_level);
        buf.extend_from_slice(&self.next_internal_id.to_le_bytes());
        buf.extend_from_slice(&self.count.to_le_bytes());
        buf.push(self.quantization.to_tag());
        buf
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        if bytes.len() != VMETA_LEGACY_ENCODED_LEN && bytes.len() != VMETA_ENCODED_LEN {
            return Err(IndexError::Codec(format!(
                "expected {VMETA_LEGACY_ENCODED_LEN} or {VMETA_ENCODED_LEN} bytes for VectorIndexMeta, got {}",
                bytes.len()
            )));
        }
        let dim = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if dim == 0 {
            return Err(IndexError::Codec(
                "VectorIndexMeta has zero dimension".to_string(),
            ));
        }
        let metric = DistanceMetric::from_tag(bytes[4])?;
        let has_ep = bytes[5];
        let ep_raw = u64::from_le_bytes([
            bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
        ]);
        let entry_point = match has_ep {
            0 => None,
            1 => Some(ep_raw),
            other => {
                return Err(IndexError::Codec(format!(
                    "invalid entry_point presence flag: {other}"
                )));
            }
        };
        let max_level = bytes[14];
        let next_internal_id = u64::from_le_bytes([
            bytes[15], bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
        ]);
        let count = u64::from_le_bytes([
            bytes[23], bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
        ]);
        let quantization = if bytes.len() == VMETA_ENCODED_LEN {
            VectorQuantization::from_tag(bytes[31])?
        } else {
            VectorQuantization::Fp32
        };
        Ok(Self {
            dim,
            metric,
            entry_point,
            max_level,
            next_internal_id,
            count,
            quantization,
        })
    }
}

/// Per-vector affine 8-bit scalar quantization (`SQ8`) representation.
///
/// Each element `v[i]` is approximated as `min_val + scale * (codes[i] as f32)`, where
/// `scale = (max_val - min_val) / 255.0` (or `0.0` for constant vectors), and `norm` stores
/// the exact pre-quantization Euclidean L2 norm so Cosine and L2 distances remain accurate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuantizedVector {
    /// Minimum element value in the original `f32` vector.
    pub min_val: f32,
    /// Quantization step `(max_val - min_val) / 255.0`, or `0.0` if all elements are equal.
    pub scale: f32,
    /// Exact pre-quantization Euclidean L2 norm.
    pub norm: f32,
    /// `dim` quantized 8-bit unsigned codes in `[0, 255]`.
    pub codes: Vec<u8>,
}

impl QuantizedVector {
    /// Quantizes a validated `f32` slice into a [`QuantizedVector`].
    ///
    /// Returns [`IndexError::InvalidVector`] if `values` is empty or contains non-finite values.
    pub fn encode(values: &[f32]) -> Result<Self, IndexError> {
        validate_vector(values)?;
        let norm = l2_norm(values);
        Ok(Self::from_validated(values, norm))
    }

    /// Quantizes an already-validated finite non-empty vector with known `norm`.
    pub(crate) fn from_validated(values: &[f32], norm: f32) -> Self {
        let mut min_val = values[0];
        let mut max_val = values[0];
        for &x in &values[1..] {
            if x < min_val {
                min_val = x;
            }
            if x > max_val {
                max_val = x;
            }
        }

        // Compute range in f64 so extreme finite values (e.g. -1e38..1e38) never overflow f32.
        let range_f64 = f64::from(max_val) - f64::from(min_val);
        let mut codes = Vec::with_capacity(values.len());
        if range_f64 <= 0.0 {
            codes.resize(values.len(), 0u8);
            return Self {
                min_val,
                scale: 0.0,
                norm,
                codes,
            };
        }

        let scale = (range_f64 / 255.0) as f32;
        if scale == 0.0 || !scale.is_finite() {
            codes.resize(values.len(), 0u8);
            return Self {
                min_val,
                scale: 0.0,
                norm,
                codes,
            };
        }

        let inv_scale_f64 = 255.0 / range_f64;
        let min_f64 = f64::from(min_val);
        for &x in values {
            let q = ((f64::from(x) - min_f64) * inv_scale_f64)
                .round()
                .clamp(0.0, 255.0) as u8;
            codes.push(q);
        }

        Self {
            min_val,
            scale,
            norm,
            codes,
        }
    }

    /// Returns the vector dimensionality.
    #[inline]
    pub fn dim(&self) -> usize {
        self.codes.len()
    }

    /// Reconstructs an approximate `f32` vector (`min_val + scale * code`).
    pub fn dequantize(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.codes.len());
        for &c in &self.codes {
            out.push(self.min_val + self.scale * f32::from(c));
        }
        out
    }

    /// Serializes into the self-describing `0x02` SQ8 binary format (`14 + dim` bytes).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 + self.codes.len());
        out.push(VEC_TAG_SQ8);
        out.push(0x00);
        out.extend_from_slice(&self.min_val.to_le_bytes());
        out.extend_from_slice(&self.scale.to_le_bytes());
        out.extend_from_slice(&self.norm.to_le_bytes());
        out.extend_from_slice(&self.codes);
        out
    }

    /// Decodes a `0x02` SQ8 binary payload, validating length, header, and finite parameters.
    pub fn from_bytes(bytes: &[u8], expected_dim: usize) -> Result<Self, IndexError> {
        let expected_len = 14usize
            .checked_add(expected_dim)
            .ok_or_else(|| IndexError::Codec("SQ8 vector byte length overflow".to_string()))?;
        if bytes.len() != expected_len {
            return Err(IndexError::Codec(format!(
                "expected {expected_len} bytes for {expected_dim}-dim SQ8 vector, got {}",
                bytes.len()
            )));
        }
        if bytes[0] != VEC_TAG_SQ8 || bytes[1] != 0x00 {
            return Err(IndexError::Codec(format!(
                "invalid SQ8 header bytes [{:#04x}, {:#04x}]",
                bytes[0], bytes[1]
            )));
        }
        let params = decode_sq8_params(&bytes[2..14])?;
        Ok(Self {
            min_val: params.min_val,
            scale: params.scale,
            norm: params.norm,
            codes: bytes[14..].to_vec(),
        })
    }

    /// Computes asymmetric dot product `dot(query, dequantized(self))` using a precomputed `query_sum`.
    #[inline]
    pub fn asymmetric_dot(&self, query: &[f32], query_sum: f32) -> f32 {
        self.min_val * query_sum + self.scale * dot_f32_u8(query, &self.codes)
    }

    /// Computes asymmetric internal metric distance between full-precision `query` and `self`.
    #[inline]
    pub fn asymmetric_distance(
        &self,
        metric: DistanceMetric,
        query: &[f32],
        query_norm: f32,
        query_norm_sq: f32,
        query_sum: f32,
    ) -> f32 {
        let qv = QueryVector {
            values: query,
            norm: query_norm,
            norm_sq: query_norm_sq,
            sum: query_sum,
        };
        let params = Sq8Params {
            min_val: self.min_val,
            scale: self.scale,
            norm: self.norm,
        };
        sq8_distance(metric, &qv, params, &self.codes)
    }
}

/// Compact 12-byte SQ8 affine parameters stored contiguously inside [`crate::cache::LoadedBranchIndex`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Sq8Params {
    pub(crate) min_val: f32,
    pub(crate) scale: f32,
    pub(crate) norm: f32,
}

/// Precomputed query scalars computed ONCE per search call for asymmetric FP32-vs-SQ8 scoring.
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueryVector<'a> {
    pub(crate) values: &'a [f32],
    pub(crate) norm: f32,
    pub(crate) norm_sq: f32,
    pub(crate) sum: f32,
}

impl<'a> QueryVector<'a> {
    #[inline]
    pub(crate) fn new(values: &'a [f32]) -> Self {
        let norm_sq = dot_product(values, values);
        let norm = if norm_sq.is_finite() && norm_sq > 0.0 {
            norm_sq.sqrt()
        } else {
            l2_norm(values)
        };
        let sum = sum_f32(values);
        Self {
            values,
            norm,
            norm_sq,
            sum,
        }
    }
}

/// Ranked vector similarity search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorHit {
    pub doc_id: String,
    /// Similarity score where HIGHER is better:
    /// - `Cosine`: cosine similarity in `[-1.0, 1.0]`
    /// - `DotProduct`: inner product `a · b`
    /// - `L2`: `1.0 / (1.0 + euclidean_distance)` in `(0.0, 1.0]`
    pub score: f32,
    /// Metric distance where LOWER is closer:
    /// - `Cosine`: `1.0 - cosine_similarity` in `[0.0, 2.0]`
    /// - `DotProduct`: `-dot(a, b)`
    /// - `L2`: Euclidean distance `sqrt(sum((a_i - b_i)^2))`
    pub distance: f32,
}

/// Decoded vector payload cached ephemerally during construction or held in mixed read slabs.
#[derive(Debug, Clone)]
pub(crate) enum StoredVector {
    Fp32 {
        norm: f32,
        values: Vec<f32>,
    },
    Sq8 {
        params: Sq8Params,
        code_sum: u32,
        codes: Vec<u8>,
    },
    Sq8WithFp32 {
        params: Sq8Params,
        values: Vec<f32>,
    },
}

impl StoredVector {
    #[inline]
    fn from_quantized(qv: QuantizedVector) -> Self {
        let code_sum = sum_u8(&qv.codes);
        Self::Sq8 {
            params: Sq8Params {
                min_val: qv.min_val,
                scale: qv.scale,
                norm: qv.norm,
            },
            code_sum,
            codes: qv.codes,
        }
    }
}

/// Reusable scratch buffers for HNSW beam search, avoiding per-layer heap churn.
struct HnswSearchScratch {
    visited: HashSet<u64>,
    candidates: BinaryHeap<MinCand>,
    results: BinaryHeap<MaxCand>,
}

impl HnswSearchScratch {
    fn with_ef(ef: usize) -> Self {
        Self {
            visited: HashSet::with_capacity(ef.saturating_mul(4)),
            candidates: BinaryHeap::with_capacity(ef.saturating_mul(2)),
            results: BinaryHeap::with_capacity(ef + 1),
        }
    }

    fn clear(&mut self) {
        self.visited.clear();
        self.candidates.clear();
        self.results.clear();
    }
}

/// Reusable scratch buffers for HNSW heuristic pruning, avoiding per-neighbor allocations.
struct HnswPruneScratch {
    scored: Vec<(f32, u64)>,
    seen: HashSet<u64>,
    selected: Vec<(f32, u64)>,
    discarded: Vec<(f32, u64)>,
}

impl HnswPruneScratch {
    fn new() -> Self {
        Self {
            scored: Vec::with_capacity(HNSW_M_MAX0 + 1),
            seen: HashSet::with_capacity(HNSW_M_MAX0 + 1),
            selected: Vec::with_capacity(HNSW_M_MAX0),
            discarded: Vec::with_capacity(HNSW_M_MAX0),
        }
    }
}

/// Contiguous vector storage slab used across an entire [`VectorIndex::upsert_vectors_batch_validated`]
/// call so HNSW graph construction and Algorithm-4 heuristic pruning run over L1/L2-resident slices.
enum BatchVecSlab {
    Fp32 {
        norms: Vec<f32>,
        data: Vec<f32>,
    },
    Sq8 {
        params: Vec<Sq8Params>,
        code_sums: Vec<u32>,
        codes: Vec<u8>,
    },
    Mixed {
        vectors: Vec<Option<StoredVector>>,
    },
}

impl BatchVecSlab {
    fn new(quantization: VectorQuantization, dim: usize, reserve_nodes: usize) -> Self {
        match quantization {
            VectorQuantization::Fp32 => Self::Fp32 {
                norms: Vec::with_capacity(reserve_nodes),
                data: Vec::with_capacity(reserve_nodes.saturating_mul(dim)),
            },
            VectorQuantization::Sq8 => Self::Sq8 {
                params: Vec::with_capacity(reserve_nodes),
                code_sums: Vec::with_capacity(reserve_nodes),
                codes: Vec::with_capacity(reserve_nodes.saturating_mul(dim)),
            },
        }
    }

    fn convert_to_mixed(&mut self, present: &[bool], dim: usize) -> &mut Vec<Option<StoredVector>> {
        let prev = std::mem::replace(
            self,
            Self::Mixed {
                vectors: Vec::new(),
            },
        );
        let vectors = match prev {
            Self::Mixed { vectors } => vectors,
            Self::Fp32 { norms, data } => {
                let mut out = Vec::with_capacity(norms.len() + 1);
                for (i, &is_present) in present.iter().enumerate() {
                    if is_present {
                        out.push(Some(StoredVector::Fp32 {
                            norm: norms[i],
                            values: data[i * dim..(i + 1) * dim].to_vec(),
                        }));
                    } else {
                        out.push(None);
                    }
                }
                out
            }
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                let mut out = Vec::with_capacity(params.len() + 1);
                for (i, &is_present) in present.iter().enumerate() {
                    if is_present {
                        out.push(Some(StoredVector::Sq8 {
                            params: params[i],
                            code_sum: code_sums[i],
                            codes: codes[i * dim..(i + 1) * dim].to_vec(),
                        }));
                    } else {
                        out.push(None);
                    }
                }
                out
            }
        };
        *self = Self::Mixed { vectors };
        match self {
            Self::Mixed { vectors } => vectors,
            _ => unreachable!(),
        }
    }

    fn push_absent(&mut self, dim: usize) {
        match self {
            Self::Fp32 { norms, data } => {
                norms.push(0.0);
                data.resize(data.len() + dim, 0.0);
            }
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                params.push(Sq8Params {
                    min_val: 0.0,
                    scale: 0.0,
                    norm: 0.0,
                });
                code_sums.push(0);
                codes.resize(codes.len() + dim, 0);
            }
            Self::Mixed { vectors } => {
                vectors.push(None);
            }
        }
    }

    fn push_fp32(&mut self, present: &[bool], dim: usize, norm: f32, values: &[f32]) {
        match self {
            Self::Fp32 { norms, data } => {
                norms.push(norm);
                data.extend_from_slice(values);
            }
            _ => {
                let vectors = self.convert_to_mixed(present, dim);
                vectors.push(Some(StoredVector::Fp32 {
                    norm,
                    values: values.to_vec(),
                }));
            }
        }
    }

    fn push_sq8(&mut self, present: &[bool], dim: usize, p: Sq8Params, code_sum: u32, c: &[u8]) {
        match self {
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                params.push(p);
                code_sums.push(code_sum);
                codes.extend_from_slice(c);
            }
            _ => {
                let vectors = self.convert_to_mixed(present, dim);
                vectors.push(Some(StoredVector::Sq8 {
                    params: p,
                    code_sum,
                    codes: c.to_vec(),
                }));
            }
        }
    }

    fn push_stored(&mut self, present: &[bool], dim: usize, stored: StoredVector) {
        match (self, stored) {
            (Self::Fp32 { norms, data }, StoredVector::Fp32 { norm, values }) => {
                norms.push(norm);
                data.extend_from_slice(&values);
            }
            (
                Self::Sq8 {
                    params,
                    code_sums,
                    codes,
                },
                StoredVector::Sq8 {
                    params: p,
                    code_sum,
                    codes: c,
                },
            ) => {
                params.push(p);
                code_sums.push(code_sum);
                codes.extend_from_slice(&c);
            }
            (this, other) => {
                let vectors = this.convert_to_mixed(present, dim);
                vectors.push(Some(other));
            }
        }
    }

    #[inline]
    fn distance_to_query(
        &self,
        metric: DistanceMetric,
        dim: usize,
        qv: &QueryVector<'_>,
        slot: usize,
    ) -> f32 {
        match self {
            Self::Fp32 { norms, data } => {
                let start = slot * dim;
                metric_distance(
                    metric,
                    qv.values,
                    qv.norm,
                    &data[start..start + dim],
                    norms[slot],
                )
            }
            Self::Sq8 { params, codes, .. } => {
                let start = slot * dim;
                sq8_distance(metric, qv, params[slot], &codes[start..start + dim])
            }
            Self::Mixed { vectors } => {
                let stored = vectors[slot]
                    .as_ref()
                    .expect("present slot must hold vector");
                stored_distance(metric, qv, stored)
            }
        }
    }

    #[inline]
    fn pair_distance(&self, metric: DistanceMetric, dim: usize, a: usize, b: usize) -> f32 {
        match self {
            Self::Fp32 { norms, data } => {
                let sa = a * dim;
                let sb = b * dim;
                metric_distance(
                    metric,
                    &data[sa..sa + dim],
                    norms[a],
                    &data[sb..sb + dim],
                    norms[b],
                )
            }
            Self::Sq8 {
                params,
                code_sums,
                codes,
            } => {
                let sa = a * dim;
                let sb = b * dim;
                sq8_pair_distance(
                    metric,
                    params[a],
                    code_sums[a],
                    &codes[sa..sa + dim],
                    params[b],
                    code_sums[b],
                    &codes[sb..sb + dim],
                )
            }
            Self::Mixed { vectors } => {
                let va = vectors[a].as_ref().expect("present slot must hold vector");
                let vb = vectors[b].as_ref().expect("present slot must hold vector");
                stored_pair_distance(metric, va, vb)
            }
        }
    }
}

/// Reusable scratch buffers for batch HNSW pruning with dense slot indices.
struct BatchPruneScratch {
    scored: Vec<(f32, u64, u32)>,
    selected: Vec<(f32, u64, u32)>,
    discarded: Vec<(f32, u64, u32)>,
}

impl BatchPruneScratch {
    fn new() -> Self {
        Self {
            scored: Vec::with_capacity(HNSW_M_MAX0 + 1),
            selected: Vec::with_capacity(HNSW_M_MAX0),
            discarded: Vec::with_capacity(HNSW_M_MAX0),
        }
    }
}

/// In-memory working graph + contiguous vector slab reused across an entire batch insert so
/// HNSW search, heuristic pruning, and bidirectional linking run directly in RAM and flush
/// each dirty `vnode` KV entry at most ONCE at batch end.
struct BatchVectorState {
    dim: usize,
    slab: BatchVecSlab,
    present: Vec<bool>,
    slot_to_id: Vec<u64>,
    fast_base_id: u64,
    fast_slots: Vec<u32>,
    id_to_slot: HashMap<u64, u32>,
    l0_adj: Vec<Option<Vec<u64>>>,
    l0_dirty: Vec<bool>,
    dirty_l0_slots: Vec<u32>,
    upper_adj: HashMap<(u64, u8), Vec<u64>>,
    dirty_upper: HashSet<(u64, u8)>,
    visited_stamps: Vec<u32>,
    visited_stamp: u32,
    seen_stamps: Vec<u32>,
    seen_stamp: u32,
}

impl BatchVectorState {
    fn new(
        dim: usize,
        quantization: VectorQuantization,
        fast_base_id: u64,
        reserve_nodes: usize,
    ) -> Self {
        Self {
            dim,
            slab: BatchVecSlab::new(quantization, dim, reserve_nodes),
            present: Vec::with_capacity(reserve_nodes),
            slot_to_id: Vec::with_capacity(reserve_nodes),
            fast_base_id,
            fast_slots: Vec::with_capacity(reserve_nodes),
            id_to_slot: HashMap::new(),
            l0_adj: Vec::with_capacity(reserve_nodes),
            l0_dirty: Vec::with_capacity(reserve_nodes),
            dirty_l0_slots: Vec::with_capacity(reserve_nodes),
            upper_adj: HashMap::new(),
            dirty_upper: HashSet::new(),
            visited_stamps: Vec::with_capacity(reserve_nodes),
            visited_stamp: 0,
            seen_stamps: Vec::with_capacity(reserve_nodes),
            seen_stamp: 0,
        }
    }

    #[inline]
    fn lookup_slot(&self, id: u64) -> Option<u32> {
        if let Some(delta) = id.checked_sub(self.fast_base_id) {
            if let Ok(idx) = usize::try_from(delta) {
                if let Some(&slot) = self.fast_slots.get(idx) {
                    return (slot != u32::MAX).then_some(slot);
                }
            }
        }
        self.id_to_slot.get(&id).copied()
    }

    fn register_slot(&mut self, id: u64, slot: u32) {
        if id == self.fast_base_id.wrapping_add(self.fast_slots.len() as u64) {
            self.fast_slots.push(slot);
        } else {
            self.id_to_slot.insert(id, slot);
        }
    }

    fn push_slot_meta(&mut self, id: u64, is_present: bool) -> Result<u32, IndexError> {
        let slot = u32::try_from(self.present.len()).map_err(|_| {
            IndexError::Codec("batch vector slot count exceeds u32::MAX".to_string())
        })?;
        self.present.push(is_present);
        self.slot_to_id.push(id);
        self.l0_adj.push(None);
        self.l0_dirty.push(false);
        self.visited_stamps.push(0);
        self.seen_stamps.push(0);
        self.register_slot(id, slot);
        Ok(slot)
    }

    fn insert_fresh_fp32(&mut self, id: u64, norm: f32, values: &[f32]) -> Result<u32, IndexError> {
        self.slab.push_fp32(&self.present, self.dim, norm, values);
        self.push_slot_meta(id, true)
    }

    fn insert_fresh_sq8(&mut self, id: u64, qv: &QuantizedVector) -> Result<u32, IndexError> {
        let params = Sq8Params {
            min_val: qv.min_val,
            scale: qv.scale,
            norm: qv.norm,
        };
        let code_sum = sum_u8(&qv.codes);
        self.slab
            .push_sq8(&self.present, self.dim, params, code_sum, &qv.codes);
        self.push_slot_meta(id, true)
    }

    #[inline]
    fn ensure_slot_loaded<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<u32, IndexError> {
        if let Some(slot) = self.lookup_slot(id) {
            return Ok(slot);
        }
        self.load_slot_from_kv(kv, scratch, id)
    }

    #[cold]
    #[inline(never)]
    fn load_slot_from_kv<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
    ) -> Result<u32, IndexError> {
        let mut decoded: Option<StoredVector> = None;
        let dim = self.dim;
        kv.get_with(scratch.vvec_key(id), &mut |bytes| {
            decoded = Some(decode_stored_vector(bytes, dim)?);
            Ok(())
        })?;
        match decoded {
            Some(stored) => {
                self.slab.push_stored(&self.present, self.dim, stored);
                self.push_slot_meta(id, true)
            }
            None => {
                self.slab.push_absent(self.dim);
                self.push_slot_meta(id, false)
            }
        }
    }

    #[inline]
    fn next_visited_stamp(&mut self) -> u32 {
        self.visited_stamp = self.visited_stamp.wrapping_add(1);
        if self.visited_stamp == 0 {
            self.visited_stamps.fill(0);
            self.visited_stamp = 1;
        }
        self.visited_stamp
    }

    #[inline]
    fn next_seen_stamp(&mut self) -> u32 {
        self.seen_stamp = self.seen_stamp.wrapping_add(1);
        if self.seen_stamp == 0 {
            self.seen_stamps.fill(0);
            self.seen_stamp = 1;
        }
        self.seen_stamp
    }

    #[inline]
    fn try_append_neighbor_in_place(
        &mut self,
        slot: u32,
        id: u64,
        level: u8,
        new_id: u64,
        m_max: usize,
    ) -> Option<bool> {
        if level == 0 {
            let idx = slot as usize;
            let links = self.l0_adj[idx].as_mut()?;
            if links.contains(&new_id) {
                return Some(true);
            }
            if links.len() < m_max {
                links.push(new_id);
                if !self.l0_dirty[idx] {
                    self.l0_dirty[idx] = true;
                    self.dirty_l0_slots.push(slot);
                }
                return Some(true);
            }
            Some(false)
        } else {
            let links = self.upper_adj.get_mut(&(id, level))?;
            if links.contains(&new_id) {
                return Some(true);
            }
            if links.len() < m_max {
                links.push(new_id);
                self.dirty_upper.insert((id, level));
                return Some(true);
            }
            Some(false)
        }
    }

    fn read_neighbors_into<K: KvRead + ?Sized>(
        &mut self,
        kv: &K,
        scratch: &mut KeyScratch,
        id: u64,
        level: u8,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if level == 0 {
            let slot = self.ensure_slot_loaded(kv, scratch, id)? as usize;
            if let Some(ref cached) = self.l0_adj[slot] {
                out.extend_from_slice(cached);
                return Ok(());
            }
            let mut loaded = Vec::new();
            kv.get_with(scratch.vnode_key(id, 0), &mut |bytes| {
                decode_neighbors_into(bytes, &mut loaded)
            })?;
            out.extend_from_slice(&loaded);
            self.l0_adj[slot] = Some(loaded);
            Ok(())
        } else {
            if let Some(cached) = self.upper_adj.get(&(id, level)) {
                out.extend_from_slice(cached);
                return Ok(());
            }
            let mut loaded = Vec::new();
            kv.get_with(scratch.vnode_key(id, level), &mut |bytes| {
                decode_neighbors_into(bytes, &mut loaded)
            })?;
            out.extend_from_slice(&loaded);
            self.upper_adj.insert((id, level), loaded);
            Ok(())
        }
    }

    fn set_neighbors(&mut self, slot: u32, id: u64, level: u8, neighbors: Vec<u64>) {
        if level == 0 {
            let idx = slot as usize;
            if let Some(ref mut existing) = self.l0_adj[idx] {
                existing.clear();
                existing.extend_from_slice(&neighbors);
            } else {
                let mut buf = Vec::with_capacity(HNSW_M_MAX0.max(neighbors.len()));
                buf.extend_from_slice(&neighbors);
                self.l0_adj[idx] = Some(buf);
            }
            if !self.l0_dirty[idx] {
                self.l0_dirty[idx] = true;
                self.dirty_l0_slots.push(slot);
            }
        } else {
            self.upper_adj.insert((id, level), neighbors);
            self.dirty_upper.insert((id, level));
        }
    }

    fn set_neighbors_from_slice(&mut self, slot: u32, id: u64, level: u8, neighbors: &[u64]) {
        if level == 0 {
            let idx = slot as usize;
            if let Some(ref mut existing) = self.l0_adj[idx] {
                existing.clear();
                existing.extend_from_slice(neighbors);
            } else {
                let mut buf = Vec::with_capacity(HNSW_M_MAX0.max(neighbors.len()));
                buf.extend_from_slice(neighbors);
                self.l0_adj[idx] = Some(buf);
            }
            if !self.l0_dirty[idx] {
                self.l0_dirty[idx] = true;
                self.dirty_l0_slots.push(slot);
            }
        } else {
            let entry = self
                .upper_adj
                .entry((id, level))
                .or_insert_with(|| Vec::with_capacity(HNSW_M.max(neighbors.len())));
            entry.clear();
            entry.extend_from_slice(neighbors);
            self.dirty_upper.insert((id, level));
        }
    }

    fn flush_dirty<K: KvWrite + ?Sized>(
        &mut self,
        kv: &mut K,
        scratch: &mut KeyScratch,
    ) -> Result<(), IndexError> {
        for slot in self.dirty_l0_slots.drain(..) {
            let idx = slot as usize;
            self.l0_dirty[idx] = false;
            let id = self.slot_to_id[idx];
            if let Some(ref links) = self.l0_adj[idx] {
                kv.put(scratch.vnode_key(id, 0).to_vec(), encode_neighbors(links))?;
            }
        }
        for (id, lc) in self.dirty_upper.drain() {
            if let Some(links) = self.upper_adj.get(&(id, lc)) {
                kv.put(scratch.vnode_key(id, lc).to_vec(), encode_neighbors(links))?;
            }
        }
        Ok(())
    }

    /// Invalidates cached adjacency lists and tombstones `del_id` after an in-batch
    /// `delete_vector` repaired neighbor edges in KV, while keeping surviving vectors in RAM.
    fn invalidate_after_delete(&mut self, del_id: Option<u64>) {
        if let Some(id) = del_id {
            if let Some(slot) = self.lookup_slot(id) {
                self.present[slot as usize] = false;
            }
        }
        for adj in &mut self.l0_adj {
            *adj = None;
        }
        self.l0_dirty.fill(false);
        self.dirty_l0_slots.clear();
        self.upper_adj.clear();
        self.dirty_upper.clear();
    }
}

/// Reusable stack-owned KV key buffers eliminating per-hop heap allocations during HNSW traversal.
struct KeyScratch {
    vvec_buf: Vec<u8>,
    vvec_id_offset: usize,
    vnode_buf: Vec<u8>,
    vnode_id_offset: usize,
    vdoc_buf: Vec<u8>,
    vdoc_id_offset: usize,
}

impl KeyScratch {
    fn new(scope: &IndexScope) -> Self {
        let prefix = scope.as_bytes();

        let mut vvec_buf = Vec::with_capacity(prefix.len() + 1 + 5 + 8);
        vvec_buf.extend_from_slice(prefix);
        vvec_buf.push(b'/');
        vvec_buf.extend_from_slice(b"vvec/");
        let vvec_id_offset = vvec_buf.len();
        vvec_buf.extend_from_slice(&[0u8; 8]);

        let mut vnode_buf = Vec::with_capacity(prefix.len() + 1 + 6 + 8 + 1 + 1);
        vnode_buf.extend_from_slice(prefix);
        vnode_buf.push(b'/');
        vnode_buf.extend_from_slice(b"vnode/");
        let vnode_id_offset = vnode_buf.len();
        vnode_buf.extend_from_slice(&[0u8; 8]);
        vnode_buf.push(b'/');
        vnode_buf.push(0u8);

        let mut vdoc_buf = Vec::with_capacity(prefix.len() + 1 + 5 + 8);
        vdoc_buf.extend_from_slice(prefix);
        vdoc_buf.push(b'/');
        vdoc_buf.extend_from_slice(b"vdoc/");
        let vdoc_id_offset = vdoc_buf.len();
        vdoc_buf.extend_from_slice(&[0u8; 8]);

        Self {
            vvec_buf,
            vvec_id_offset,
            vnode_buf,
            vnode_id_offset,
            vdoc_buf,
            vdoc_id_offset,
        }
    }

    #[inline]
    fn vvec_key(&mut self, internal_id: u64) -> &[u8] {
        self.vvec_buf[self.vvec_id_offset..self.vvec_id_offset + 8]
            .copy_from_slice(&internal_id.to_be_bytes());
        &self.vvec_buf
    }

    #[inline]
    fn vnode_key(&mut self, internal_id: u64, level: u8) -> &[u8] {
        self.vnode_buf[self.vnode_id_offset..self.vnode_id_offset + 8]
            .copy_from_slice(&internal_id.to_be_bytes());
        self.vnode_buf[self.vnode_id_offset + 9] = level;
        &self.vnode_buf
    }

    #[inline]
    fn vdoc_key(&mut self, internal_id: u64) -> &[u8] {
        self.vdoc_buf[self.vdoc_id_offset..self.vdoc_id_offset + 8]
            .copy_from_slice(&internal_id.to_be_bytes());
        &self.vdoc_buf
    }
}

/// Stateless handle to a KV-backed HNSW vector index scoped to an [`IndexScope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorIndex {
    scope: IndexScope,
    metric: DistanceMetric,
    quantization: VectorQuantization,
}

impl VectorIndex {
    /// Creates a full-precision (`Fp32`) vector index handle under `scope` using `metric`.
    pub fn new(scope: IndexScope, metric: DistanceMetric) -> Self {
        Self {
            scope,
            metric,
            quantization: VectorQuantization::Fp32,
        }
    }

    /// Creates a cosine-similarity `Fp32` vector index handle under `scope`.
    pub fn cosine(scope: IndexScope) -> Self {
        Self::new(scope, DistanceMetric::Cosine)
    }

    /// Creates a vector index handle configured with an explicit [`VectorIndexConfig`].
    pub fn with_config(scope: IndexScope, config: VectorIndexConfig) -> Self {
        Self {
            scope,
            metric: config.metric,
            quantization: config.quantization,
        }
    }

    /// Creates a vector index handle with explicit `metric` and `quantization`.
    pub fn with_quantization(
        scope: IndexScope,
        metric: DistanceMetric,
        quantization: VectorQuantization,
    ) -> Self {
        Self {
            scope,
            metric,
            quantization,
        }
    }

    /// Creates a cosine-similarity `SQ8`-quantized vector index handle under `scope`.
    pub fn cosine_sq8(scope: IndexScope) -> Self {
        Self::with_quantization(scope, DistanceMetric::Cosine, VectorQuantization::Sq8)
    }

    /// Returns the index's key-prefix scope.
    #[inline]
    pub fn scope(&self) -> &IndexScope {
        &self.scope
    }

    /// Returns the configured distance metric.
    #[inline]
    pub fn metric(&self) -> DistanceMetric {
        self.metric
    }

    /// Returns the configured write-path vector quantization mode.
    #[inline]
    pub fn quantization(&self) -> VectorQuantization {
        self.quantization
    }

    /// Returns the full [`VectorIndexConfig`].
    #[inline]
    pub fn config(&self) -> VectorIndexConfig {
        VectorIndexConfig {
            metric: self.metric,
            quantization: self.quantization,
        }
    }

    /// Computes the deterministic HNSW layer for `doc_id` from `BLAKE3(doc_id)`.
    pub fn level_for_doc_id(doc_id: &str) -> u8 {
        let hash = blake3::hash(doc_id.as_bytes());
        let mut raw_bytes = [0u8; 8];
        raw_bytes.copy_from_slice(&hash.as_bytes()[..8]);
        let raw = u64::from_le_bytes(raw_bytes);
        // Strictly positive uniform sample in (0.0, 1.0] using 53 mantissa bits.
        let u = ((raw >> 11) + 1) as f64 / ((1u64 << 53) as f64);
        let ml = 1.0_f64 / (HNSW_M as f64).ln();
        (-u.ln() * ml).floor().clamp(0.0, 31.0) as u8
    }

    #[inline]
    pub(crate) fn vmeta_key(&self) -> Vec<u8> {
        self.scope.join_key(b"vmeta")
    }

    #[inline]
    fn vid_key(&self, doc_id: &str) -> Vec<u8> {
        self.scope.join_key2(b"vid/", doc_id.as_bytes())
    }

    #[inline]
    pub(crate) fn vdoc_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vdoc/")
    }

    #[inline]
    pub(crate) fn vvec_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vvec/")
    }

    #[inline]
    pub(crate) fn vnode_prefix(&self) -> Vec<u8> {
        self.scope.join_key(b"vnode/")
    }

    #[inline]
    fn vnode_node_prefix(&self, internal_id: u64) -> Vec<u8> {
        let prefix = self.scope.as_bytes();
        let mut out = Vec::with_capacity(prefix.len() + 1 + 6 + 8 + 1);
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(b"vnode/");
        out.extend_from_slice(&internal_id.to_be_bytes());
        out.push(b'/');
        out
    }

    /// Reads the persisted [`VectorIndexMeta`], or `None` if no vectors are indexed.
    pub fn metadata<K: KvRead + ?Sized>(
        &self,
        kv: &K,
    ) -> Result<Option<VectorIndexMeta>, IndexError> {
        let mut out = None;
        kv.get_with(&self.vmeta_key(), &mut |bytes| {
            out = Some(VectorIndexMeta::decode(bytes)?);
            Ok(())
        })?;
        Ok(out)
    }

    /// Inserts or replaces the embedding for `doc_id`, maintaining the full HNSW graph.
    pub fn upsert_vector<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        vector: &[f32],
    ) -> Result<(), IndexError> {
        validate_doc_id(doc_id)?;
        validate_vector(vector)?;

        let dim = u32::try_from(vector.len())
            .map_err(|_| IndexError::InvalidVector("vector length exceeds u32::MAX".to_string()))?;

        // Validate against existing index metadata before mutating any keys.
        let initial_meta = self.metadata(kv)?;
        if let Some(existing_meta) = initial_meta {
            if existing_meta.dim != dim {
                return Err(IndexError::DimensionMismatch {
                    expected: existing_meta.dim as usize,
                    actual: vector.len(),
                });
            }
            if existing_meta.metric != self.metric {
                return Err(IndexError::MetricMismatch {
                    expected: existing_meta.metric,
                    actual: self.metric,
                });
            }
        }

        self.upsert_vector_validated(kv, doc_id, vector, initial_meta)
    }

    /// Inserts or replaces a pre-validated embedding using pre-loaded `initial_meta`.
    ///
    /// Callers MUST have validated `doc_id`, `vector`, and `initial_meta` dimension/metric
    /// compatibility before calling this method.
    pub(crate) fn upsert_vector_validated<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
        vector: &[f32],
        initial_meta: Option<VectorIndexMeta>,
    ) -> Result<(), IndexError> {
        let dim = u32::try_from(vector.len())
            .map_err(|_| IndexError::InvalidVector("vector length exceeds u32::MAX".to_string()))?;

        // If `doc_id` already exists, cleanly remove the old graph node before re-linking.
        let vid_key = self.vid_key(doc_id);
        let mut meta = if kv.get_with(&vid_key, &mut |_| Ok(()))? {
            let prev_next = initial_meta.map(|m| m.next_internal_id);
            self.delete_vector(kv, doc_id)?;
            match self.metadata(kv)? {
                Some(m) => m,
                None => VectorIndexMeta {
                    dim,
                    metric: self.metric,
                    entry_point: None,
                    max_level: 0,
                    next_internal_id: prev_next.unwrap_or(1),
                    count: 0,
                    quantization: self.quantization,
                },
            }
        } else {
            match initial_meta {
                Some(m) => m,
                None => VectorIndexMeta {
                    dim,
                    metric: self.metric,
                    entry_point: None,
                    max_level: 0,
                    next_internal_id: 1,
                    count: 0,
                    quantization: self.quantization,
                },
            }
        };
        meta.quantization = self.quantization;

        let new_id = meta.next_internal_id;
        meta.next_internal_id = meta
            .next_internal_id
            .checked_add(1)
            .ok_or_else(|| IndexError::Codec("vector internal ID counter overflow".to_string()))?;

        let node_level = Self::level_for_doc_id(doc_id);
        let qv = QueryVector::new(vector);
        let (encoded_vec, new_stored) = match self.quantization {
            VectorQuantization::Fp32 => (
                encode_fp32_vector(qv.norm, vector),
                StoredVector::Fp32 {
                    norm: qv.norm,
                    values: vector.to_vec(),
                },
            ),
            VectorQuantization::Sq8 => {
                let quantized = QuantizedVector::from_validated(vector, qv.norm);
                let bytes = quantized.to_bytes();
                (bytes, StoredVector::from_quantized(quantized))
            }
        };

        let mut scratch = KeyScratch::new(&self.scope);
        kv.put(vid_key, new_id.to_le_bytes().to_vec())?;
        kv.put(
            scratch.vdoc_key(new_id).to_vec(),
            doc_id.as_bytes().to_vec(),
        )?;
        kv.put(scratch.vvec_key(new_id).to_vec(), encoded_vec)?;

        let Some(entry_point) = meta.entry_point else {
            for lc in 0..=node_level {
                kv.put(scratch.vnode_key(new_id, lc).to_vec(), Vec::new())?;
            }
            meta.entry_point = Some(new_id);
            meta.max_level = node_level;
            meta.count = 1;
            kv.put(self.vmeta_key(), meta.encode())?;
            return Ok(());
        };

        let dim_usize = meta.dim as usize;
        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let mut selected_neighbors: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut pruned_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut layer_candidates: Vec<(f32, u64)> = Vec::with_capacity(HNSW_EF_CONSTRUCTION);
        let mut search_scratch = HnswSearchScratch::with_ef(HNSW_EF_CONSTRUCTION);
        let mut prune_scratch = HnswPruneScratch::new();
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();
        cache.insert(new_id, Some(new_stored));

        // Phase 1: Greedy descent from top layer down to `node_level + 1`.
        let mut curr_ep = entry_point;
        if meta.max_level > node_level {
            curr_ep = self.greedy_descend_cached(
                kv,
                &mut scratch,
                &mut neighbors_buf,
                &mut cache,
                dim_usize,
                meta.metric,
                &qv,
                curr_ep,
                meta.max_level,
                node_level + 1,
            )?;
        }

        // Phase 2: Beam search and heuristic bidirectional linking on layers `min(L, max_level)..=0`.
        let connect_top = node_level.min(meta.max_level);
        for lc in (0..=connect_top).rev() {
            self.search_layer_cached_into(
                kv,
                &mut scratch,
                &mut neighbors_buf,
                &mut cache,
                &mut search_scratch,
                dim_usize,
                meta.metric,
                &qv,
                curr_ep,
                HNSW_EF_CONSTRUCTION,
                lc,
                &mut layer_candidates,
            )?;

            let m_max = max_links_for_level(lc);
            self.select_neighbors_heuristic_into(
                kv,
                &mut scratch,
                &mut cache,
                &mut prune_scratch,
                dim_usize,
                meta.metric,
                &layer_candidates,
                m_max,
                &mut selected_neighbors,
            )?;

            kv.put(
                scratch.vnode_key(new_id, lc).to_vec(),
                encode_neighbors(&selected_neighbors),
            )?;

            for &nb_id in &selected_neighbors {
                self.read_neighbors_into(kv, &mut scratch, nb_id, lc, &mut neighbors_buf)?;
                if !neighbors_buf.contains(&new_id) {
                    neighbors_buf.push(new_id);
                }
                let updated_links: &[u64] = if neighbors_buf.len() > m_max {
                    self.prune_neighbors_for_node_into(
                        kv,
                        &mut scratch,
                        &mut cache,
                        &mut prune_scratch,
                        dim_usize,
                        meta.metric,
                        nb_id,
                        &neighbors_buf,
                        m_max,
                        &mut pruned_buf,
                    )?;
                    &pruned_buf
                } else {
                    &neighbors_buf
                };
                kv.put(
                    scratch.vnode_key(nb_id, lc).to_vec(),
                    encode_neighbors(updated_links),
                )?;
            }

            if let Some(&(_, closest_id)) = layer_candidates.first() {
                curr_ep = closest_id;
            }
        }

        // Phase 3: Promote `new_id` if its deterministic level exceeds the current graph height.
        if node_level > meta.max_level {
            for lc in (meta.max_level + 1)..=node_level {
                kv.put(scratch.vnode_key(new_id, lc).to_vec(), Vec::new())?;
            }
            meta.entry_point = Some(new_id);
            meta.max_level = node_level;
        }

        meta.count = meta
            .count
            .checked_add(1)
            .ok_or_else(|| IndexError::Codec("vector count overflow".to_string()))?;
        kv.put(self.vmeta_key(), meta.encode())?;
        Ok(())
    }

    /// Batch-upserts (or removes when `embedding` is `None`) pre-validated documents,
    /// reusing ONE contiguous [`BatchVecSlab`], in-memory HNSW adjacency lists, and
    /// stamp-array visited tracking across the entire batch, flushing each dirty `vnode`
    /// and `vmeta` entry ONCE at batch end.
    ///
    /// Produces 100% bit-for-bit identical KV state to sequential `upsert_vector` /
    /// `delete_vector` calls.
    pub(crate) fn upsert_vectors_batch_validated<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        docs: &[crate::hybrid::HybridDoc],
        initial_meta: Option<VectorIndexMeta>,
    ) -> Result<(), IndexError> {
        if docs.is_empty() {
            return Ok(());
        }

        let mut meta_opt = initial_meta;
        let mut initial_empty = meta_opt.is_none_or(|m| m.count == 0);
        let mut seen_in_batch: HashSet<&str> = if initial_empty {
            HashSet::with_capacity(docs.len())
        } else {
            HashSet::new()
        };
        let mut scratch = KeyScratch::new(&self.scope);
        let mut state_opt: Option<BatchVectorState> = None;
        let mut meta_dirty = false;

        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let mut selected_neighbors: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut pruned_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut layer_candidates: Vec<(f32, u64)> = Vec::with_capacity(HNSW_EF_CONSTRUCTION);
        let mut search_candidates: BinaryHeap<MinCand> =
            BinaryHeap::with_capacity(HNSW_EF_CONSTRUCTION.saturating_mul(2));
        let mut search_results: BinaryHeap<MaxCand> =
            BinaryHeap::with_capacity(HNSW_EF_CONSTRUCTION + 1);
        let mut prune_scratch = BatchPruneScratch::new();

        for doc in docs {
            let doc_id = doc.id.as_str();
            let Some(ref vector) = doc.embedding else {
                if initial_empty && !seen_in_batch.contains(doc_id) {
                    continue;
                }
                let vid_key = self.vid_key(doc_id);
                let mut existing_id = None;
                kv.get_with(&vid_key, &mut |bytes| {
                    existing_id = Some(decode_u64_le(bytes, "vid")?);
                    Ok(())
                })?;
                if existing_id.is_some() {
                    if let Some(ref mut state) = state_opt {
                        state.flush_dirty(kv, &mut scratch)?;
                    }
                    if meta_dirty {
                        if let Some(meta) = meta_opt {
                            kv.put(self.vmeta_key(), meta.encode())?;
                        }
                        meta_dirty = false;
                    }
                    self.delete_vector(kv, doc_id)?;
                    meta_opt = self.metadata(kv)?;
                    if meta_opt.is_none_or(|m| m.count == 0) {
                        initial_empty = true;
                        seen_in_batch.clear();
                        state_opt = None;
                    } else if let Some(ref mut state) = state_opt {
                        state.invalidate_after_delete(existing_id);
                    }
                }
                continue;
            };

            let dim = u32::try_from(vector.len()).map_err(|_| {
                IndexError::InvalidVector("vector length exceeds u32::MAX".to_string())
            })?;
            let vid_key = self.vid_key(doc_id);

            let existing_id = if initial_empty && seen_in_batch.insert(doc_id) {
                None
            } else {
                let mut found = None;
                kv.get_with(&vid_key, &mut |bytes| {
                    found = Some(decode_u64_le(bytes, "vid")?);
                    Ok(())
                })?;
                found
            };

            if existing_id.is_some() {
                let prev_next = meta_opt.map(|m| m.next_internal_id);
                if let Some(ref mut state) = state_opt {
                    state.flush_dirty(kv, &mut scratch)?;
                }
                if meta_dirty {
                    if let Some(meta) = meta_opt {
                        kv.put(self.vmeta_key(), meta.encode())?;
                    }
                }
                self.delete_vector(kv, doc_id)?;
                meta_opt = match self.metadata(kv)? {
                    Some(m) => Some(m),
                    None => Some(VectorIndexMeta {
                        dim,
                        metric: self.metric,
                        entry_point: None,
                        max_level: 0,
                        next_internal_id: prev_next.unwrap_or(1),
                        count: 0,
                        quantization: self.quantization,
                    }),
                };
                if let Some(ref mut state) = state_opt {
                    state.invalidate_after_delete(existing_id);
                }
            }

            let meta = meta_opt.get_or_insert_with(|| VectorIndexMeta {
                dim,
                metric: self.metric,
                entry_point: None,
                max_level: 0,
                next_internal_id: 1,
                count: 0,
                quantization: self.quantization,
            });
            meta.quantization = self.quantization;

            let new_id = meta.next_internal_id;
            meta.next_internal_id = meta.next_internal_id.checked_add(1).ok_or_else(|| {
                IndexError::Codec("vector internal ID counter overflow".to_string())
            })?;

            let node_level = Self::level_for_doc_id(doc_id);
            let qv = QueryVector::new(vector);
            let state = state_opt.get_or_insert_with(|| {
                BatchVectorState::new(meta.dim as usize, self.quantization, new_id, docs.len())
            });

            let (encoded_vec, new_slot) = match self.quantization {
                VectorQuantization::Fp32 => {
                    let bytes = encode_fp32_vector(qv.norm, vector);
                    let slot = state.insert_fresh_fp32(new_id, qv.norm, vector)?;
                    (bytes, slot)
                }
                VectorQuantization::Sq8 => {
                    let quantized = QuantizedVector::from_validated(vector, qv.norm);
                    let bytes = quantized.to_bytes();
                    let slot = state.insert_fresh_sq8(new_id, &quantized)?;
                    (bytes, slot)
                }
            };

            kv.put(vid_key, new_id.to_le_bytes().to_vec())?;
            kv.put(
                scratch.vdoc_key(new_id).to_vec(),
                doc_id.as_bytes().to_vec(),
            )?;
            kv.put(scratch.vvec_key(new_id).to_vec(), encoded_vec)?;

            let Some(entry_point) = meta.entry_point else {
                for lc in 0..=node_level {
                    state.set_neighbors(new_slot, new_id, lc, Vec::new());
                }
                meta.entry_point = Some(new_id);
                meta.max_level = node_level;
                meta.count = 1;
                meta_dirty = true;
                continue;
            };

            // Phase 1: Greedy descent from top layer down to `node_level + 1`.
            let mut curr_ep = entry_point;
            if meta.max_level > node_level {
                curr_ep = self.greedy_descend_batch(
                    kv,
                    &mut scratch,
                    &mut neighbors_buf,
                    state,
                    meta.metric,
                    &qv,
                    curr_ep,
                    meta.max_level,
                    node_level + 1,
                )?;
            }

            // Phase 2: Beam search and heuristic bidirectional linking on layers `min(L, max_level)..=0`.
            let connect_top = node_level.min(meta.max_level);
            for lc in (0..=connect_top).rev() {
                self.search_layer_batch_into(
                    kv,
                    &mut scratch,
                    &mut neighbors_buf,
                    state,
                    &mut search_candidates,
                    &mut search_results,
                    meta.metric,
                    &qv,
                    curr_ep,
                    HNSW_EF_CONSTRUCTION,
                    lc,
                    &mut layer_candidates,
                )?;

                let m_max = max_links_for_level(lc);
                self.select_neighbors_heuristic_batch_into(
                    kv,
                    &mut scratch,
                    state,
                    &mut prune_scratch,
                    meta.metric,
                    &layer_candidates,
                    m_max,
                    &mut selected_neighbors,
                )?;

                state.set_neighbors_from_slice(new_slot, new_id, lc, &selected_neighbors);

                for &nb_id in &selected_neighbors {
                    let nb_slot = state.ensure_slot_loaded(kv, &mut scratch, nb_id)?;
                    if state.try_append_neighbor_in_place(nb_slot, nb_id, lc, new_id, m_max)
                        == Some(true)
                    {
                        continue;
                    }
                    state.read_neighbors_into(kv, &mut scratch, nb_id, lc, &mut neighbors_buf)?;
                    if !neighbors_buf.contains(&new_id) {
                        neighbors_buf.push(new_id);
                    }
                    if neighbors_buf.len() > m_max {
                        self.prune_neighbors_for_node_batch_into(
                            kv,
                            &mut scratch,
                            state,
                            &mut prune_scratch,
                            meta.metric,
                            nb_id,
                            nb_slot,
                            &neighbors_buf,
                            m_max,
                            &mut pruned_buf,
                        )?;
                        state.set_neighbors_from_slice(nb_slot, nb_id, lc, &pruned_buf);
                    } else {
                        state.set_neighbors_from_slice(nb_slot, nb_id, lc, &neighbors_buf);
                    }
                }

                if let Some(&(_, closest_id)) = layer_candidates.first() {
                    curr_ep = closest_id;
                }
            }

            // Phase 3: Promote `new_id` if its deterministic level exceeds the current graph height.
            if node_level > meta.max_level {
                for lc in (meta.max_level + 1)..=node_level {
                    state.set_neighbors(new_slot, new_id, lc, Vec::new());
                }
                meta.entry_point = Some(new_id);
                meta.max_level = node_level;
            }

            meta.count = meta
                .count
                .checked_add(1)
                .ok_or_else(|| IndexError::Codec("vector count overflow".to_string()))?;
            meta_dirty = true;
        }

        if let Some(ref mut state) = state_opt {
            state.flush_dirty(kv, &mut scratch)?;
        }
        if meta_dirty {
            if let Some(meta) = meta_opt {
                kv.put(self.vmeta_key(), meta.encode())?;
            }
        }
        Ok(())
    }

    /// Removes `doc_id`'s vector from the index, repairing local HNSW links and updating
    /// `entry_point` / `max_level` if the deleted node was the graph entry point.
    ///
    /// Returns `Ok(true)` if the vector existed and was deleted, or `Ok(false)` if absent.
    pub fn delete_vector<K: KvWrite + ?Sized>(
        &self,
        kv: &mut K,
        doc_id: &str,
    ) -> Result<bool, IndexError> {
        validate_doc_id(doc_id)?;

        let Some(id_bytes) = kv.get(&self.vid_key(doc_id))? else {
            return Ok(false);
        };
        let del_id = decode_u64_le(&id_bytes, "vid")?;

        let Some(mut meta) = self.metadata(kv)? else {
            return Err(IndexError::Codec(format!(
                "vid exists for '{doc_id}' but vmeta is missing"
            )));
        };

        // Read every layer belonging to `del_id` via streaming scan.
        let node_prefix = self.vnode_node_prefix(del_id);
        let mut deleted_layers: Vec<(u8, Vec<u64>)> = Vec::new();
        kv.scan_prefix_each(&node_prefix, &mut |key, val| {
            if key.len() != node_prefix.len() + 1 {
                return Err(IndexError::Codec(
                    "malformed vnode key length during delete".to_string(),
                ));
            }
            let lc = key[node_prefix.len()];
            let mut neighbors = Vec::new();
            decode_neighbors_into(val, &mut neighbors)?;
            deleted_layers.push((lc, neighbors));
            Ok(())
        })?;

        let mut scratch = KeyScratch::new(&self.scope);

        // Delete the node's own keys first so subsequent live checks recognize `del_id` as gone.
        for &(lc, _) in &deleted_layers {
            kv.delete(scratch.vnode_key(del_id, lc))?;
        }
        kv.delete(&self.vid_key(doc_id))?;
        kv.delete(scratch.vdoc_key(del_id))?;
        kv.delete(scratch.vvec_key(del_id))?;

        let dim_usize = meta.dim as usize;
        let mut nb_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let mut pruned_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0);
        let mut prune_scratch = HnswPruneScratch::new();
        let mut cache: HashMap<u64, Option<StoredVector>> = HashMap::new();
        let mut top_layer_live_peer: Option<u64> = None;

        // Clean back-links and perform 1-hop neighborhood repair on each layer.
        for (lc, del_neighbors) in deleted_layers {
            let mut live_peers = Vec::new();
            for nb_id in del_neighbors {
                if nb_id == del_id {
                    continue;
                }
                if self.ensure_vector_loaded(kv, &mut scratch, &mut cache, dim_usize, nb_id)?
                    && !live_peers.contains(&nb_id)
                {
                    live_peers.push(nb_id);
                }
            }
            if lc == meta.max_level && top_layer_live_peer.is_none() {
                top_layer_live_peer = live_peers.first().copied();
            }

            let m_max = max_links_for_level(lc);
            for &nb_id in &live_peers {
                self.read_neighbors_into(kv, &mut scratch, nb_id, lc, &mut nb_buf)?;
                nb_buf.retain(|&id| id != del_id);

                // Reconnect `nb_id` to surviving 1-hop peers so deleting a bridge node never
                // fragments the graph.
                let updated: &[u64] = if nb_buf.len() < m_max && live_peers.len() > 1 {
                    for &peer_id in &live_peers {
                        if peer_id != nb_id && !nb_buf.contains(&peer_id) {
                            nb_buf.push(peer_id);
                        }
                    }
                    if nb_buf.len() > m_max {
                        self.prune_neighbors_for_node_into(
                            kv,
                            &mut scratch,
                            &mut cache,
                            &mut prune_scratch,
                            dim_usize,
                            meta.metric,
                            nb_id,
                            &nb_buf,
                            m_max,
                            &mut pruned_buf,
                        )?;
                        &pruned_buf
                    } else {
                        &nb_buf
                    }
                } else {
                    &nb_buf
                };

                kv.put(
                    scratch.vnode_key(nb_id, lc).to_vec(),
                    encode_neighbors(updated),
                )?;
            }
        }

        meta.count = meta.count.saturating_sub(1);
        if meta.count == 0 {
            kv.delete(&self.vmeta_key())?;
            return Ok(true);
        }

        // Replace entry point if the deleted node was the entry point.
        if meta.entry_point == Some(del_id) {
            if let Some(peer) = top_layer_live_peer {
                meta.entry_point = Some(peer);
            } else {
                let (best_ep, best_level) = self.find_highest_level_node(kv)?;
                meta.entry_point = best_ep;
                meta.max_level = best_level;
            }
        }

        kv.put(self.vmeta_key(), meta.encode())?;
        Ok(true)
    }

    /// Searches for the `limit` nearest vectors to `query`.
    ///
    /// Automatically uses an exact linear scan when `count <= 256` and multi-layer HNSW
    /// traversal above `256`. Uses zero-copy raw byte distance evaluation and reusable key
    /// scratch buffers, resolving document IDs only for the final top-`limit` hits.
    pub fn search_vectors<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        query: &[f32],
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        validate_vector(query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let Some(meta) = self.metadata(kv)? else {
            return Ok(Vec::new());
        };
        if meta.count == 0 {
            return Ok(Vec::new());
        }
        if meta.dim as usize != query.len() {
            return Err(IndexError::DimensionMismatch {
                expected: meta.dim as usize,
                actual: query.len(),
            });
        }
        if meta.metric != self.metric {
            return Err(IndexError::MetricMismatch {
                expected: meta.metric,
                actual: self.metric,
            });
        }

        let qv = QueryVector::new(query);
        let dim_usize = meta.dim as usize;
        let mut scratch = KeyScratch::new(&self.scope);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            return self.exact_scan_unfiltered(
                kv,
                &mut scratch,
                dim_usize,
                meta.metric,
                &qv,
                limit,
            );
        }

        let Some(entry_point) = meta.entry_point else {
            return Ok(Vec::new());
        };

        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let (curr_ep, curr_dist) = if meta.max_level > 0 {
            self.greedy_descend_zerocopy(
                kv,
                &mut scratch,
                &mut neighbors_buf,
                dim_usize,
                meta.metric,
                &qv,
                entry_point,
                meta.max_level,
                1,
            )?
        } else {
            let d = self.distance_to_node_zerocopy(
                kv,
                &mut scratch,
                dim_usize,
                meta.metric,
                &qv,
                entry_point,
            )?;
            (entry_point, d)
        };

        let ef = effective_ef_search(meta.count, limit);
        let raw_hits = self.search_layer_zerocopy(
            kv,
            &mut scratch,
            &mut neighbors_buf,
            dim_usize,
            meta.metric,
            &qv,
            curr_ep,
            curr_dist,
            ef,
            0,
        )?;

        let mut hits: Vec<(f32, String)> = Vec::with_capacity(limit.min(raw_hits.len()));
        for (dist, internal_id) in raw_hits.into_iter().take(limit) {
            let doc_id = self.get_doc_id_scratch(kv, &mut scratch, internal_id)?;
            hits.push((dist, doc_id));
        }
        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        Ok(hits
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, meta.metric, internal_dist))
            .collect())
    }

    /// Searches for the `limit` nearest vectors to `query` accelerated by a COW-root-keyed [`HybridReadCache`].
    ///
    /// Produces 100% bit-for-bit identical results to [`Self::search_vectors`], while serving warm
    /// snapshots directly out of contiguous in-memory vector slabs and CSR HNSW adjacency lists
    /// with zero KV deserialization.
    pub fn search_vectors_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        cache: &HybridReadCache,
        root_fingerprint: [u8; 32],
        query: &[f32],
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        cache.search_vectors(self, kv, root_fingerprint, query, limit)
    }

    /// Searches for the `limit` nearest vectors to `query` whose `doc_id` satisfies `predicate`.
    ///
    /// During HNSW traversal, non-matching nodes are still traversed to preserve graph
    /// navigability while only matching nodes count toward the dynamic candidate beam `ef`.
    pub fn search_vectors_filtered<K, F>(
        &self,
        kv: &K,
        query: &[f32],
        limit: usize,
        mut predicate: F,
    ) -> Result<Vec<VectorHit>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        validate_vector(query)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let Some(meta) = self.metadata(kv)? else {
            return Ok(Vec::new());
        };
        if meta.count == 0 {
            return Ok(Vec::new());
        }
        if meta.dim as usize != query.len() {
            return Err(IndexError::DimensionMismatch {
                expected: meta.dim as usize,
                actual: query.len(),
            });
        }
        if meta.metric != self.metric {
            return Err(IndexError::MetricMismatch {
                expected: meta.metric,
                actual: self.metric,
            });
        }

        let qv = QueryVector::new(query);
        let dim_usize = meta.dim as usize;
        let mut scratch = KeyScratch::new(&self.scope);

        if meta.count <= EXACT_SCAN_THRESHOLD {
            return self.exact_scan_filtered(
                kv,
                &mut scratch,
                dim_usize,
                meta.metric,
                &qv,
                limit,
                &mut predicate,
            );
        }

        let Some(entry_point) = meta.entry_point else {
            return Ok(Vec::new());
        };

        let mut neighbors_buf: Vec<u64> = Vec::with_capacity(HNSW_M_MAX0 + 1);
        let (curr_ep, curr_dist) = if meta.max_level > 0 {
            self.greedy_descend_zerocopy(
                kv,
                &mut scratch,
                &mut neighbors_buf,
                dim_usize,
                meta.metric,
                &qv,
                entry_point,
                meta.max_level,
                1,
            )?
        } else {
            let d = self.distance_to_node_zerocopy(
                kv,
                &mut scratch,
                dim_usize,
                meta.metric,
                &qv,
                entry_point,
            )?;
            (entry_point, d)
        };

        let ef = effective_ef_search(meta.count, limit);
        let mut hits = self.search_layer_filtered_zerocopy(
            kv,
            &mut scratch,
            &mut neighbors_buf,
            dim_usize,
            meta.metric,
            &qv,
            curr_ep,
            curr_dist,
            ef,
            0,
            &mut predicate,
        )?;

        hits.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        hits.truncate(limit);

        Ok(hits
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, meta.metric, internal_dist))
            .collect())
    }

    fn exact_scan_unfiltered<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        limit: usize,
    ) -> Result<Vec<VectorHit>, IndexError> {
        let prefix = self.vvec_prefix();
        let mut scored: Vec<(f32, u64)> = Vec::new();

        kv.scan_prefix_each(&prefix, &mut |key, val| {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vvec key length during exact scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let internal_id = u64::from_be_bytes(id_bytes);

            let dist = distance_from_raw_vvec(val, dim, metric, qv)?;
            scored.push((dist, internal_id));
            Ok(())
        })?;

        if scored.is_empty() {
            return Ok(Vec::new());
        }

        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        // Resolve `vdoc` only for top-`limit` (plus any exact distance ties at the cutoff so
        // canonical `doc_id` tie-breaking stays 100% exact).
        let resolve_count = if scored.len() > limit {
            let cutoff_dist = scored[limit - 1].0;
            let mut n = limit;
            while n < scored.len() && scored[n].0.total_cmp(&cutoff_dist) == Ordering::Equal {
                n += 1;
            }
            n
        } else {
            scored.len()
        };

        let mut resolved: Vec<(f32, String)> = Vec::with_capacity(resolve_count);
        for &(dist, internal_id) in &scored[..resolve_count] {
            let doc_id = self.get_doc_id_scratch(kv, scratch, internal_id)?;
            resolved.push((dist, doc_id));
        }

        resolved.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        resolved.truncate(limit);

        Ok(resolved
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, metric, internal_dist))
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn exact_scan_filtered<K, F>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        limit: usize,
        predicate: &mut F,
    ) -> Result<Vec<VectorHit>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        let prefix = self.vvec_prefix();
        let mut scored: Vec<(f32, String)> = Vec::new();

        kv.scan_prefix_each(&prefix, &mut |key, val| {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vvec key length during exact scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let internal_id = u64::from_be_bytes(id_bytes);

            let doc_id = self.get_doc_id_scratch(kv, scratch, internal_id)?;
            if !predicate(&doc_id)? {
                return Ok(());
            }

            let dist = distance_from_raw_vvec(val, dim, metric, qv)?;
            scored.push((dist, doc_id));
            Ok(())
        })?;

        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        scored.truncate(limit);

        Ok(scored
            .into_iter()
            .map(|(internal_dist, doc_id)| to_vector_hit(doc_id, metric, internal_dist))
            .collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn greedy_descend_zerocopy<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        start_ep: u64,
        from_level: u8,
        to_level: u8,
    ) -> Result<(u64, Option<f32>), IndexError> {
        let mut curr_id = start_ep;
        let mut curr_dist_opt =
            self.distance_to_node_zerocopy(kv, scratch, dim, metric, qv, curr_id)?;
        let mut curr_dist = curr_dist_opt.unwrap_or(f32::INFINITY);

        for lc in (to_level..=from_level).rev() {
            loop {
                self.read_neighbors_into(kv, scratch, curr_id, lc, neighbors_buf)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;
                let mut best_found = curr_dist_opt.is_some();

                for &nb_id in neighbors_buf.iter() {
                    let Some(d) =
                        self.distance_to_node_zerocopy(kv, scratch, dim, metric, qv, nb_id)?
                    else {
                        continue;
                    };
                    if d.total_cmp(&best_dist) == Ordering::Less
                        || (d.total_cmp(&best_dist) == Ordering::Equal && nb_id < best_id)
                    {
                        best_dist = d;
                        best_id = nb_id;
                        best_found = true;
                    }
                }
                if best_id == curr_id {
                    break;
                }
                curr_id = best_id;
                curr_dist = best_dist;
                curr_dist_opt = if best_found { Some(best_dist) } else { None };
            }
        }

        Ok((curr_id, curr_dist_opt))
    }

    #[allow(clippy::too_many_arguments)]
    fn greedy_descend_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        start_ep: u64,
        from_level: u8,
        to_level: u8,
    ) -> Result<u64, IndexError> {
        let mut curr_id = start_ep;
        let mut curr_dist = self
            .distance_to_node_cached(kv, scratch, cache, dim, metric, qv, curr_id)?
            .unwrap_or(f32::INFINITY);

        for lc in (to_level..=from_level).rev() {
            loop {
                self.read_neighbors_into(kv, scratch, curr_id, lc, neighbors_buf)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;
                for &nb_id in neighbors_buf.iter() {
                    let Some(d) =
                        self.distance_to_node_cached(kv, scratch, cache, dim, metric, qv, nb_id)?
                    else {
                        continue;
                    };
                    if d.total_cmp(&best_dist) == Ordering::Less
                        || (d.total_cmp(&best_dist) == Ordering::Equal && nb_id < best_id)
                    {
                        best_dist = d;
                        best_id = nb_id;
                    }
                }
                if best_id == curr_id {
                    break;
                }
                curr_id = best_id;
                curr_dist = best_dist;
            }
        }

        Ok(curr_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn greedy_descend_batch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        state: &mut BatchVectorState,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        start_ep: u64,
        from_level: u8,
        to_level: u8,
    ) -> Result<u64, IndexError> {
        let mut curr_id = start_ep;
        let curr_slot = state.ensure_slot_loaded(kv, scratch, curr_id)? as usize;
        let mut curr_dist = if state.present[curr_slot] {
            state
                .slab
                .distance_to_query(metric, state.dim, qv, curr_slot)
        } else {
            f32::INFINITY
        };

        for lc in (to_level..=from_level).rev() {
            loop {
                state.read_neighbors_into(kv, scratch, curr_id, lc, neighbors_buf)?;
                let mut best_id = curr_id;
                let mut best_dist = curr_dist;
                for &nb_id in neighbors_buf.iter() {
                    let nb_slot = state.ensure_slot_loaded(kv, scratch, nb_id)? as usize;
                    if !state.present[nb_slot] {
                        continue;
                    }
                    let d = state.slab.distance_to_query(metric, state.dim, qv, nb_slot);
                    if d.total_cmp(&best_dist) == Ordering::Less
                        || (d.total_cmp(&best_dist) == Ordering::Equal && nb_id < best_id)
                    {
                        best_dist = d;
                        best_id = nb_id;
                    }
                }
                if best_id == curr_id {
                    break;
                }
                curr_id = best_id;
                curr_dist = best_dist;
            }
        }

        Ok(curr_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_layer_batch_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        state: &mut BatchVectorState,
        candidates: &mut BinaryHeap<MinCand>,
        results: &mut BinaryHeap<MaxCand>,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_point: u64,
        ef: usize,
        level: u8,
        out: &mut Vec<(f32, u64)>,
    ) -> Result<(), IndexError> {
        candidates.clear();
        results.clear();
        out.clear();
        let stamp = state.next_visited_stamp();

        let ep_slot = state.ensure_slot_loaded(kv, scratch, entry_point)? as usize;
        if state.present[ep_slot] {
            let ep_dist = state.slab.distance_to_query(metric, state.dim, qv, ep_slot);
            state.visited_stamps[ep_slot] = stamp;
            candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            results.push(MaxCand {
                dist: ep_dist,
                id: entry_point,
            });
        }

        while let Some(curr) = candidates.pop() {
            let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist > farthest && results.len() >= ef {
                break;
            }

            state.read_neighbors_into(kv, scratch, curr.id, level, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                let nb_slot = state.ensure_slot_loaded(kv, scratch, nb_id)? as usize;
                if state.visited_stamps[nb_slot] == stamp {
                    continue;
                }
                state.visited_stamps[nb_slot] = stamp;
                if !state.present[nb_slot] {
                    continue;
                }
                let d = state.slab.distance_to_query(metric, state.dim, qv, nb_slot);
                let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d < farthest || results.len() < ef {
                    candidates.push(MinCand { dist: d, id: nb_id });
                    results.push(MaxCand { dist: d, id: nb_id });
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }

        out.extend(results.drain().map(|c| (c.dist, c.id)));
        out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn select_neighbors_heuristic_batch_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        state: &mut BatchVectorState,
        prune: &mut BatchPruneScratch,
        metric: DistanceMetric,
        sorted_candidates: &[(f32, u64)],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if sorted_candidates.is_empty() || max_m == 0 {
            return Ok(());
        }

        prune.scored.clear();
        for &(cand_dist, cand_id) in sorted_candidates {
            let cand_slot = state.ensure_slot_loaded(kv, scratch, cand_id)?;
            if state.present[cand_slot as usize] {
                prune.scored.push((cand_dist, cand_id, cand_slot));
            }
        }

        prune.selected.clear();
        prune.discarded.clear();
        run_diversity_heuristic_on_slab(&state.slab, metric, state.dim, max_m, prune);
        out.extend(prune.selected.iter().map(|&(_, id, _)| id));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prune_neighbors_for_node_batch_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        state: &mut BatchVectorState,
        prune: &mut BatchPruneScratch,
        metric: DistanceMetric,
        owner_id: u64,
        owner_slot: u32,
        candidate_ids: &[u64],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if !state.present[owner_slot as usize] {
            return Ok(());
        }

        let seen_stamp = state.next_seen_stamp();
        prune.scored.clear();
        let dim = state.dim;
        for &cid in candidate_ids {
            if cid == owner_id {
                continue;
            }
            let cslot = state.ensure_slot_loaded(kv, scratch, cid)?;
            let cidx = cslot as usize;
            if state.seen_stamps[cidx] == seen_stamp {
                continue;
            }
            state.seen_stamps[cidx] = seen_stamp;
            if state.present[cidx] {
                let d = state
                    .slab
                    .pair_distance(metric, dim, owner_slot as usize, cidx);
                prune.scored.push((d, cid, cslot));
            }
        }
        prune
            .scored
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        prune.selected.clear();
        prune.discarded.clear();
        run_diversity_heuristic_on_slab(&state.slab, metric, dim, max_m, prune);
        out.extend(prune.selected.iter().map(|&(_, id, _)| id));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn search_layer_zerocopy<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_point: u64,
        entry_dist: Option<f32>,
        ef: usize,
        level: u8,
    ) -> Result<Vec<(f32, u64)>, IndexError> {
        let mut visited: HashSet<u64> = HashSet::with_capacity(ef.saturating_mul(4));
        let mut candidates: BinaryHeap<MinCand> = BinaryHeap::with_capacity(ef.saturating_mul(2));
        let mut results: BinaryHeap<MaxCand> = BinaryHeap::with_capacity(ef + 1);

        if let Some(ep_dist) = entry_dist {
            visited.insert(entry_point);
            candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            results.push(MaxCand {
                dist: ep_dist,
                id: entry_point,
            });
        }

        while let Some(curr) = candidates.pop() {
            let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist > farthest && results.len() >= ef {
                break;
            }

            self.read_neighbors_into(kv, scratch, curr.id, level, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                if !visited.insert(nb_id) {
                    continue;
                }
                let Some(d) =
                    self.distance_to_node_zerocopy(kv, scratch, dim, metric, qv, nb_id)?
                else {
                    continue;
                };
                let farthest = results.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d < farthest || results.len() < ef {
                    candidates.push(MinCand { dist: d, id: nb_id });
                    results.push(MaxCand { dist: d, id: nb_id });
                    if results.len() > ef {
                        results.pop();
                    }
                }
            }
        }

        let mut sorted: Vec<(f32, u64)> = results.into_iter().map(|c| (c.dist, c.id)).collect();
        sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(sorted)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_layer_cached_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        search: &mut HnswSearchScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_point: u64,
        ef: usize,
        level: u8,
        out: &mut Vec<(f32, u64)>,
    ) -> Result<(), IndexError> {
        search.clear();
        out.clear();

        if let Some(ep_dist) =
            self.distance_to_node_cached(kv, scratch, cache, dim, metric, qv, entry_point)?
        {
            search.visited.insert(entry_point);
            search.candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            search.results.push(MaxCand {
                dist: ep_dist,
                id: entry_point,
            });
        }

        while let Some(curr) = search.candidates.pop() {
            let farthest = search
                .results
                .peek()
                .map(|r| r.dist)
                .unwrap_or(f32::INFINITY);
            if curr.dist > farthest && search.results.len() >= ef {
                break;
            }

            self.read_neighbors_into(kv, scratch, curr.id, level, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                if !search.visited.insert(nb_id) {
                    continue;
                }
                let Some(d) =
                    self.distance_to_node_cached(kv, scratch, cache, dim, metric, qv, nb_id)?
                else {
                    continue;
                };
                let farthest = search
                    .results
                    .peek()
                    .map(|r| r.dist)
                    .unwrap_or(f32::INFINITY);
                if d < farthest || search.results.len() < ef {
                    search.candidates.push(MinCand { dist: d, id: nb_id });
                    search.results.push(MaxCand { dist: d, id: nb_id });
                    if search.results.len() > ef {
                        search.results.pop();
                    }
                }
            }
        }

        out.extend(search.results.drain().map(|c| (c.dist, c.id)));
        out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn search_layer_filtered_zerocopy<K, F>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        neighbors_buf: &mut Vec<u64>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        entry_point: u64,
        entry_dist: Option<f32>,
        ef: usize,
        level: u8,
        predicate: &mut F,
    ) -> Result<Vec<(f32, String)>, IndexError>
    where
        K: KvRead + ?Sized,
        F: FnMut(&str) -> Result<bool, IndexError>,
    {
        let mut visited: HashSet<u64> = HashSet::with_capacity(ef.saturating_mul(4));
        let mut candidates: BinaryHeap<MinCand> = BinaryHeap::with_capacity(ef.saturating_mul(2));
        let mut matched: BinaryHeap<MaxCand> = BinaryHeap::with_capacity(ef + 1);
        let mut doc_ids: HashMap<u64, String> = HashMap::with_capacity(ef + 1);

        if let Some(ep_dist) = entry_dist {
            visited.insert(entry_point);
            candidates.push(MinCand {
                dist: ep_dist,
                id: entry_point,
            });
            let ep_doc = self.get_doc_id_scratch(kv, scratch, entry_point)?;
            if predicate(&ep_doc)? {
                doc_ids.insert(entry_point, ep_doc);
                matched.push(MaxCand {
                    dist: ep_dist,
                    id: entry_point,
                });
            }
        }

        while let Some(curr) = candidates.pop() {
            let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
            if curr.dist > farthest && matched.len() >= ef {
                break;
            }

            self.read_neighbors_into(kv, scratch, curr.id, level, neighbors_buf)?;
            for &nb_id in neighbors_buf.iter() {
                if !visited.insert(nb_id) {
                    continue;
                }
                let Some(d) =
                    self.distance_to_node_zerocopy(kv, scratch, dim, metric, qv, nb_id)?
                else {
                    continue;
                };
                let farthest = matched.peek().map(|r| r.dist).unwrap_or(f32::INFINITY);
                if d < farthest || matched.len() < ef {
                    candidates.push(MinCand { dist: d, id: nb_id });
                    let nb_doc = self.get_doc_id_scratch(kv, scratch, nb_id)?;
                    if predicate(&nb_doc)? {
                        doc_ids.insert(nb_id, nb_doc);
                        matched.push(MaxCand { dist: d, id: nb_id });
                        if matched.len() > ef {
                            if let Some(evicted) = matched.pop() {
                                doc_ids.remove(&evicted.id);
                            }
                        }
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(matched.len());
        for cand in matched {
            if let Some(doc_id) = doc_ids.remove(&cand.id) {
                out.push((cand.dist, doc_id));
            }
        }
        Ok(out)
    }

    /// Malkov & Yashunin Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC`, `keepPrunedConnections = true`).
    #[allow(clippy::too_many_arguments)]
    fn select_neighbors_heuristic_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        prune: &mut HnswPruneScratch,
        dim: usize,
        metric: DistanceMetric,
        sorted_candidates: &[(f32, u64)],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if sorted_candidates.is_empty() || max_m == 0 {
            return Ok(());
        }

        for &(_, cand_id) in sorted_candidates {
            self.ensure_vector_loaded(kv, scratch, cache, dim, cand_id)?;
        }

        prune.selected.clear();
        prune.discarded.clear();

        for &(cand_dist, cand_id) in sorted_candidates {
            if prune.selected.len() >= max_m {
                break;
            }
            let Some(Some(cand_vec)) = cache.get(&cand_id) else {
                continue;
            };

            let mut diverse = true;
            for &(_, sel_id) in &prune.selected {
                if let Some(Some(sel_vec)) = cache.get(&sel_id) {
                    let inter_dist = stored_pair_distance(metric, cand_vec, sel_vec);
                    if inter_dist < cand_dist {
                        diverse = false;
                        break;
                    }
                }
            }

            if diverse {
                prune.selected.push((cand_dist, cand_id));
            } else {
                prune.discarded.push((cand_dist, cand_id));
            }
        }

        // `keepPrunedConnections = true`: fill remaining slots with closest discarded candidates.
        for &(cand_dist, cand_id) in &prune.discarded {
            if prune.selected.len() >= max_m {
                break;
            }
            prune.selected.push((cand_dist, cand_id));
        }

        out.extend(prune.selected.iter().map(|&(_, id)| id));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn prune_neighbors_for_node_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        prune: &mut HnswPruneScratch,
        dim: usize,
        metric: DistanceMetric,
        owner_id: u64,
        candidate_ids: &[u64],
        max_m: usize,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        if !self.ensure_vector_loaded(kv, scratch, cache, dim, owner_id)? {
            return Ok(());
        }
        for &cid in candidate_ids {
            if cid != owner_id {
                self.ensure_vector_loaded(kv, scratch, cache, dim, cid)?;
            }
        }

        let Some(Some(owner_vec)) = cache.get(&owner_id) else {
            return Ok(());
        };

        prune.scored.clear();
        prune.seen.clear();
        for &cid in candidate_ids {
            if cid == owner_id || !prune.seen.insert(cid) {
                continue;
            }
            if let Some(Some(cvec)) = cache.get(&cid) {
                let d = stored_pair_distance(metric, owner_vec, cvec);
                prune.scored.push((d, cid));
            }
        }
        prune
            .scored
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        // All candidate vectors are already loaded into `cache` above; run
        // heuristic selection directly from `prune.scored` without re-borrowing `prune`.
        prune.selected.clear();
        prune.discarded.clear();
        for &(cand_dist, cand_id) in &prune.scored {
            if prune.selected.len() >= max_m {
                break;
            }
            let Some(Some(cand_vec)) = cache.get(&cand_id) else {
                continue;
            };
            let mut diverse = true;
            for &(_, sel_id) in &prune.selected {
                if let Some(Some(sel_vec)) = cache.get(&sel_id) {
                    if stored_pair_distance(metric, cand_vec, sel_vec) < cand_dist {
                        diverse = false;
                        break;
                    }
                }
            }
            if diverse {
                prune.selected.push((cand_dist, cand_id));
            } else {
                prune.discarded.push((cand_dist, cand_id));
            }
        }
        for &(cand_dist, cand_id) in &prune.discarded {
            if prune.selected.len() >= max_m {
                break;
            }
            prune.selected.push((cand_dist, cand_id));
        }
        out.extend(prune.selected.iter().map(|&(_, id)| id));
        Ok(())
    }

    fn find_highest_level_node<K: KvRead + ?Sized>(
        &self,
        kv: &K,
    ) -> Result<(Option<u64>, u8), IndexError> {
        let prefix = self.vdoc_prefix();
        let mut best: Option<(u8, u64)> = None;

        kv.scan_prefix_each(&prefix, &mut |key, val| {
            if key.len() != prefix.len() + 8 {
                return Err(IndexError::Codec(
                    "malformed vdoc key length during entry point scan".to_string(),
                ));
            }
            let mut id_bytes = [0u8; 8];
            id_bytes.copy_from_slice(&key[prefix.len()..]);
            let id = u64::from_be_bytes(id_bytes);
            let doc_id = std::str::from_utf8(val)
                .map_err(|e| IndexError::Codec(format!("non-UTF8 vdoc value: {e}")))?;
            let level = Self::level_for_doc_id(doc_id);
            match best {
                None => best = Some((level, id)),
                Some((best_level, best_id))
                    if level > best_level || (level == best_level && id < best_id) =>
                {
                    best = Some((level, id));
                }
                _ => {}
            }
            Ok(())
        })?;

        Ok(match best {
            Some((level, id)) => (Some(id), level),
            None => (None, 0),
        })
    }

    fn get_doc_id_scratch<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        internal_id: u64,
    ) -> Result<String, IndexError> {
        let mut out = None;
        kv.get_with(scratch.vdoc_key(internal_id), &mut |bytes| {
            let s = std::str::from_utf8(bytes).map_err(|e| {
                IndexError::Codec(format!("non-UTF8 vdoc for id {internal_id}: {e}"))
            })?;
            out = Some(s.to_owned());
            Ok(())
        })?;
        out.ok_or_else(|| {
            IndexError::Codec(format!(
                "missing vdoc entry for internal vector id {internal_id}"
            ))
        })
    }

    #[cfg(test)]
    fn get_doc_id<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        internal_id: u64,
    ) -> Result<String, IndexError> {
        let mut scratch = KeyScratch::new(&self.scope);
        self.get_doc_id_scratch(kv, &mut scratch, internal_id)
    }

    fn read_neighbors_into<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        internal_id: u64,
        level: u8,
        out: &mut Vec<u64>,
    ) -> Result<(), IndexError> {
        out.clear();
        kv.get_with(scratch.vnode_key(internal_id, level), &mut |bytes| {
            decode_neighbors_into(bytes, out)
        })?;
        Ok(())
    }

    fn ensure_vector_loaded<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        internal_id: u64,
    ) -> Result<bool, IndexError> {
        if let Some(entry) = cache.get(&internal_id) {
            return Ok(entry.is_some());
        }
        let mut decoded = None;
        kv.get_with(scratch.vvec_key(internal_id), &mut |bytes| {
            decoded = Some(decode_stored_vector(bytes, dim)?);
            Ok(())
        })?;
        let present = decoded.is_some();
        cache.insert(internal_id, decoded);
        Ok(present)
    }

    #[allow(clippy::too_many_arguments)]
    fn distance_to_node_zerocopy<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        internal_id: u64,
    ) -> Result<Option<f32>, IndexError> {
        let mut dist = None;
        kv.get_with(scratch.vvec_key(internal_id), &mut |bytes| {
            dist = Some(distance_from_raw_vvec(bytes, dim, metric, qv)?);
            Ok(())
        })?;
        Ok(dist)
    }

    #[allow(clippy::too_many_arguments)]
    fn distance_to_node_cached<K: KvRead + ?Sized>(
        &self,
        kv: &K,
        scratch: &mut KeyScratch,
        cache: &mut HashMap<u64, Option<StoredVector>>,
        dim: usize,
        metric: DistanceMetric,
        qv: &QueryVector<'_>,
        internal_id: u64,
    ) -> Result<Option<f32>, IndexError> {
        if !self.ensure_vector_loaded(kv, scratch, cache, dim, internal_id)? {
            return Ok(None);
        }
        let Some(Some(stored)) = cache.get(&internal_id) else {
            return Ok(None);
        };
        Ok(Some(stored_distance(metric, qv, stored)))
    }
}

#[inline]
fn max_links_for_level(level: u8) -> usize {
    if level == 0 {
        HNSW_M_MAX0
    } else {
        HNSW_M
    }
}

/// Exact, division-free-on-fast-path evaluation of `cosine_distance(a, na, b, nb) < threshold`.
///
/// For any finite positive norms, `1.0 - clamp(dot / (na * nb), -1, 1) < threshold` is
/// equivalent to `dot > (1.0 - threshold) * (na * nb)` outside an 8-ULP rounding band
/// around the boundary; inside that band (or on degenerate/zero norms) it evaluates the
/// exact [`cosine_distance`] formula so results are 100% bit-for-bit identical.
#[inline]
fn cosine_distance_lt_exact(a: &[f32], na: f32, b: &[f32], nb: f32, threshold: f32) -> bool {
    let denom = na * nb;
    if denom > 0.0 && denom.is_finite() && threshold > 0.0 && threshold < 2.0 {
        let dot = dot_product(a, b);
        let target = (1.0_f32 - threshold) * denom;
        let band = 8.0_f32 * f32::EPSILON * denom;
        if dot > target + band {
            return true;
        }
        if dot < target - band {
            return false;
        }
        return 1.0_f32 - (dot / denom).clamp(-1.0, 1.0) < threshold;
    }
    cosine_distance(a, na, b, nb) < threshold
}

/// Executes Malkov & Yashunin Algorithm 4 diversity heuristic with `BatchVecSlab` and
/// `DistanceMetric` dispatched ONCE outside the O(M^2) inner pair-distance loop.
fn run_diversity_heuristic_on_slab(
    slab: &BatchVecSlab,
    metric: DistanceMetric,
    dim: usize,
    max_m: usize,
    prune: &mut BatchPruneScratch,
) {
    match (slab, metric) {
        (BatchVecSlab::Fp32 { norms, data }, DistanceMetric::Cosine) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let ca = cand_slot as usize;
                let sa = ca * dim;
                let va = &data[sa..sa + dim];
                let na = norms[ca];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let cb = sel_slot as usize;
                    let sb = cb * dim;
                    if cosine_distance_lt_exact(va, na, &data[sb..sb + dim], norms[cb], cand_dist) {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (BatchVecSlab::Fp32 { data, .. }, DistanceMetric::DotProduct) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let sa = (cand_slot as usize) * dim;
                let va = &data[sa..sa + dim];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let sb = (sel_slot as usize) * dim;
                    if -dot_product(va, &data[sb..sb + dim]) < cand_dist {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (BatchVecSlab::Fp32 { data, .. }, DistanceMetric::L2) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let sa = (cand_slot as usize) * dim;
                let va = &data[sa..sa + dim];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let sb = (sel_slot as usize) * dim;
                    if l2_squared(va, &data[sb..sb + dim]) < cand_dist {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (
            BatchVecSlab::Sq8 {
                params,
                code_sums,
                codes,
            },
            metric,
        ) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let ca = cand_slot as usize;
                let sa = ca * dim;
                let va = &codes[sa..sa + dim];
                let pa = params[ca];
                let sum_a = code_sums[ca];
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    let cb = sel_slot as usize;
                    let sb = cb * dim;
                    if sq8_pair_distance(
                        metric,
                        pa,
                        sum_a,
                        va,
                        params[cb],
                        code_sums[cb],
                        &codes[sb..sb + dim],
                    ) < cand_dist
                    {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
        (BatchVecSlab::Mixed { .. }, metric) => {
            for &(cand_dist, cand_id, cand_slot) in &prune.scored {
                if prune.selected.len() >= max_m {
                    break;
                }
                let mut diverse = true;
                for &(_, _, sel_slot) in &prune.selected {
                    if slab.pair_distance(metric, dim, cand_slot as usize, sel_slot as usize)
                        < cand_dist
                    {
                        diverse = false;
                        break;
                    }
                }
                if diverse {
                    prune.selected.push((cand_dist, cand_id, cand_slot));
                } else {
                    prune.discarded.push((cand_dist, cand_id, cand_slot));
                }
            }
        }
    }

    for &(cand_dist, cand_id, cand_slot) in &prune.discarded {
        if prune.selected.len() >= max_m {
            break;
        }
        prune.selected.push((cand_dist, cand_id, cand_slot));
    }
}

/// Validates that `v` is non-empty and contains exclusively finite `f32` values.
pub(crate) fn validate_vector(v: &[f32]) -> Result<(), IndexError> {
    if v.is_empty() {
        return Err(IndexError::InvalidVector(
            "vector must not be empty".to_string(),
        ));
    }
    if v.iter().any(|x| !x.is_finite()) {
        return Err(IndexError::InvalidVector(
            "vector must contain only finite f32 values".to_string(),
        ));
    }
    Ok(())
}

/// Chunked 8-way unrolled dot product designed for LLVM auto-SIMD vectorization.
#[inline]
pub fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    let chunks_a = a.chunks_exact(8);
    let chunks_b = b.chunks_exact(8);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;
    let mut acc4 = 0.0_f32;
    let mut acc5 = 0.0_f32;
    let mut acc6 = 0.0_f32;
    let mut acc7 = 0.0_f32;

    for (ca, cb) in chunks_a.zip(chunks_b) {
        acc0 += ca[0] * cb[0];
        acc1 += ca[1] * cb[1];
        acc2 += ca[2] * cb[2];
        acc3 += ca[3] * cb[3];
        acc4 += ca[4] * cb[4];
        acc5 += ca[5] * cb[5];
        acc6 += ca[6] * cb[6];
        acc7 += ca[7] * cb[7];
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        sum += x * y;
    }
    sum
}

/// Chunked 8-way unrolled sum of `f32` elements, computed once per query for asymmetric SQ8 scoring.
#[inline]
pub fn sum_f32(v: &[f32]) -> f32 {
    let chunks = v.chunks_exact(8);
    let rem = chunks.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;
    let mut acc4 = 0.0_f32;
    let mut acc5 = 0.0_f32;
    let mut acc6 = 0.0_f32;
    let mut acc7 = 0.0_f32;

    for c in chunks {
        acc0 += c[0];
        acc1 += c[1];
        acc2 += c[2];
        acc3 += c[3];
        acc4 += c[4];
        acc5 += c[5];
        acc6 += c[6];
        acc7 += c[7];
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    for &x in rem {
        sum += x;
    }
    sum
}

/// Chunked 8-way unrolled asymmetric `f32`-vs-`u8` dot product (`sum(query[i] * codes[i] as f32)`).
///
/// Designed for LLVM auto-SIMD vectorization with zero per-element subtraction inside the hot loop.
#[inline]
pub fn dot_f32_u8(query: &[f32], codes: &[u8]) -> f32 {
    let chunks_q = query.chunks_exact(8);
    let chunks_c = codes.chunks_exact(8);
    let rem_q = chunks_q.remainder();
    let rem_c = chunks_c.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;
    let mut acc4 = 0.0_f32;
    let mut acc5 = 0.0_f32;
    let mut acc6 = 0.0_f32;
    let mut acc7 = 0.0_f32;

    for (cq, cc) in chunks_q.zip(chunks_c) {
        acc0 += cq[0] * f32::from(cc[0]);
        acc1 += cq[1] * f32::from(cc[1]);
        acc2 += cq[2] * f32::from(cc[2]);
        acc3 += cq[3] * f32::from(cc[3]);
        acc4 += cq[4] * f32::from(cc[4]);
        acc5 += cq[5] * f32::from(cc[5]);
        acc6 += cq[6] * f32::from(cc[6]);
        acc7 += cq[7] * f32::from(cc[7]);
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    for (&x, &c) in rem_q.iter().zip(rem_c.iter()) {
        sum += x * f32::from(c);
    }
    sum
}

#[inline]
pub(crate) fn sum_u8(codes: &[u8]) -> u32 {
    let chunks = codes.chunks_exact(8);
    let rem = chunks.remainder();
    let mut a0 = 0u32;
    let mut a1 = 0u32;
    let mut a2 = 0u32;
    let mut a3 = 0u32;
    let mut a4 = 0u32;
    let mut a5 = 0u32;
    let mut a6 = 0u32;
    let mut a7 = 0u32;
    for c in chunks {
        a0 = a0.wrapping_add(u32::from(c[0]));
        a1 = a1.wrapping_add(u32::from(c[1]));
        a2 = a2.wrapping_add(u32::from(c[2]));
        a3 = a3.wrapping_add(u32::from(c[3]));
        a4 = a4.wrapping_add(u32::from(c[4]));
        a5 = a5.wrapping_add(u32::from(c[5]));
        a6 = a6.wrapping_add(u32::from(c[6]));
        a7 = a7.wrapping_add(u32::from(c[7]));
    }
    let mut total = a0
        .wrapping_add(a1)
        .wrapping_add(a2.wrapping_add(a3))
        .wrapping_add(a4.wrapping_add(a5).wrapping_add(a6.wrapping_add(a7)));
    for &c in rem {
        total = total.wrapping_add(u32::from(c));
    }
    total
}

#[inline]
fn dot_u8_u8(a: &[u8], b: &[u8]) -> u64 {
    // Accumulate 8 u32 lanes in blocks of up to 8192 chunks (65,536 elements):
    // max per lane = 8192 * 255 * 255 = 532,676,608 < u32::MAX, so zero overflow
    // while enabling 2x wider packed 32-bit SIMD lanes than u64 accumulation.
    let n = a.len().min(b.len());
    let mut total = 0u64;
    let mut offset = 0usize;
    while offset < n {
        let block_end = (offset + 65_536).min(n);
        let chunks_a = a[offset..block_end].chunks_exact(8);
        let chunks_b = b[offset..block_end].chunks_exact(8);
        let rem_a = chunks_a.remainder();
        let rem_b = chunks_b.remainder();

        let mut acc0 = 0u32;
        let mut acc1 = 0u32;
        let mut acc2 = 0u32;
        let mut acc3 = 0u32;
        let mut acc4 = 0u32;
        let mut acc5 = 0u32;
        let mut acc6 = 0u32;
        let mut acc7 = 0u32;

        for (ca, cb) in chunks_a.zip(chunks_b) {
            acc0 += u32::from(ca[0]) * u32::from(cb[0]);
            acc1 += u32::from(ca[1]) * u32::from(cb[1]);
            acc2 += u32::from(ca[2]) * u32::from(cb[2]);
            acc3 += u32::from(ca[3]) * u32::from(cb[3]);
            acc4 += u32::from(ca[4]) * u32::from(cb[4]);
            acc5 += u32::from(ca[5]) * u32::from(cb[5]);
            acc6 += u32::from(ca[6]) * u32::from(cb[6]);
            acc7 += u32::from(ca[7]) * u32::from(cb[7]);
        }

        let mut block_sum = u64::from(acc0)
            + u64::from(acc1)
            + u64::from(acc2)
            + u64::from(acc3)
            + u64::from(acc4)
            + u64::from(acc5)
            + u64::from(acc6)
            + u64::from(acc7);
        for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
            block_sum += u64::from(u32::from(x) * u32::from(y));
        }
        total += block_sum;
        offset = block_end;
    }
    total
}

/// Chunked 8-way unrolled squared Euclidean distance (`sum((a_i - b_i)^2)`).
#[inline]
pub fn l2_squared(a: &[f32], b: &[f32]) -> f32 {
    let chunks_a = a.chunks_exact(8);
    let chunks_b = b.chunks_exact(8);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;
    let mut acc4 = 0.0_f32;
    let mut acc5 = 0.0_f32;
    let mut acc6 = 0.0_f32;
    let mut acc7 = 0.0_f32;

    for (ca, cb) in chunks_a.zip(chunks_b) {
        let d0 = ca[0] - cb[0];
        let d1 = ca[1] - cb[1];
        let d2 = ca[2] - cb[2];
        let d3 = ca[3] - cb[3];
        let d4 = ca[4] - cb[4];
        let d5 = ca[5] - cb[5];
        let d6 = ca[6] - cb[6];
        let d7 = ca[7] - cb[7];
        acc0 += d0 * d0;
        acc1 += d1 * d1;
        acc2 += d2 * d2;
        acc3 += d3 * d3;
        acc4 += d4 * d4;
        acc5 += d5 * d5;
        acc6 += d6 * d6;
        acc7 += d7 * d7;
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    for (&x, &y) in rem_a.iter().zip(rem_b.iter()) {
        let d = x - y;
        sum += d * d;
    }
    sum
}

/// Computes the Euclidean L2 norm of `v`, falling back to overflow/underflow-safe scaling
/// only when `dot_product(v, v)` overflows `f32` or underflows to `0.0`.
#[inline]
pub fn l2_norm(v: &[f32]) -> f32 {
    let sum_sq = dot_product(v, v);
    if sum_sq.is_finite() && sum_sq > 0.0 {
        return sum_sq.sqrt();
    }
    let max_abs = v.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
    if max_abs == 0.0 || !max_abs.is_finite() {
        return max_abs;
    }
    let inv = 1.0_f64 / f64::from(max_abs);
    let mut scaled_sq = 0.0_f64;
    for &x in v {
        let s = f64::from(x) * inv;
        scaled_sq += s * s;
    }
    let norm_f64 = f64::from(max_abs) * scaled_sq.sqrt();
    if norm_f64.is_finite() && norm_f64 <= f64::from(f32::MAX) {
        norm_f64 as f32
    } else {
        f32::MAX
    }
}

/// Computes cosine distance (`1.0 - cosine_similarity`) in `[0.0, 2.0]` using cached L2 norms.
///
/// Zero-norm vectors cleanly yield distance `1.0` (similarity `0.0`) without `NaN`.
#[inline]
pub fn cosine_distance(a: &[f32], norm_a: f32, b: &[f32], norm_b: f32) -> f32 {
    let denom = norm_a * norm_b;
    if denom == 0.0 {
        1.0
    } else {
        1.0 - (dot_product(a, b) / denom).clamp(-1.0, 1.0)
    }
}

#[inline]
pub(crate) fn metric_distance(
    metric: DistanceMetric,
    a: &[f32],
    norm_a: f32,
    b: &[f32],
    norm_b: f32,
) -> f32 {
    match metric {
        DistanceMetric::Cosine => cosine_distance(a, norm_a, b, norm_b),
        DistanceMetric::DotProduct => -dot_product(a, b),
        DistanceMetric::L2 => l2_squared(a, b),
    }
}

#[inline]
pub(crate) fn sq8_distance(
    metric: DistanceMetric,
    query: &QueryVector<'_>,
    params: Sq8Params,
    codes: &[u8],
) -> f32 {
    let approx_dot = params.min_val * query.sum + params.scale * dot_f32_u8(query.values, codes);
    match metric {
        DistanceMetric::Cosine => {
            let denom = query.norm * params.norm;
            if denom == 0.0 {
                1.0
            } else {
                1.0 - (approx_dot / denom).clamp(-1.0, 1.0)
            }
        }
        DistanceMetric::DotProduct => -approx_dot,
        DistanceMetric::L2 => {
            let d2 = (f64::from(query.norm_sq) + f64::from(params.norm) * f64::from(params.norm)
                - 2.0 * f64::from(approx_dot))
            .max(0.0);
            d2 as f32
        }
    }
}

#[inline]
pub(crate) fn stored_distance(
    metric: DistanceMetric,
    query: &QueryVector<'_>,
    stored: &StoredVector,
) -> f32 {
    match stored {
        StoredVector::Fp32 { norm, values } => {
            metric_distance(metric, query.values, query.norm, values, *norm)
        }
        StoredVector::Sq8 { params, codes, .. } => sq8_distance(metric, query, *params, codes),
        StoredVector::Sq8WithFp32 { params, values } => {
            metric_distance(metric, query.values, query.norm, values, params.norm)
        }
    }
}

#[inline]
fn sq8_pair_distance(
    metric: DistanceMetric,
    pa: Sq8Params,
    sum_a: u32,
    codes_a: &[u8],
    pb: Sq8Params,
    sum_b: u32,
    codes_b: &[u8],
) -> f32 {
    let d = codes_a.len() as f64;
    let ma = f64::from(pa.min_val);
    let sa = f64::from(pa.scale);
    let mb = f64::from(pb.min_val);
    let sb = f64::from(pb.scale);
    let raw_dot = dot_u8_u8(codes_a, codes_b) as f64;
    let approx_dot =
        d * ma * mb + ma * sb * f64::from(sum_b) + mb * sa * f64::from(sum_a) + sa * sb * raw_dot;

    match metric {
        DistanceMetric::Cosine => {
            let denom = f64::from(pa.norm) * f64::from(pb.norm);
            if denom == 0.0 {
                1.0
            } else {
                (1.0 - (approx_dot / denom).clamp(-1.0, 1.0)) as f32
            }
        }
        DistanceMetric::DotProduct => -(approx_dot as f32),
        DistanceMetric::L2 => {
            let d2 = (f64::from(pa.norm) * f64::from(pa.norm)
                + f64::from(pb.norm) * f64::from(pb.norm)
                - 2.0 * approx_dot)
                .max(0.0);
            d2 as f32
        }
    }
}

#[inline]
fn stored_pair_distance(metric: DistanceMetric, a: &StoredVector, b: &StoredVector) -> f32 {
    match (a, b) {
        (
            StoredVector::Fp32 {
                norm: na,
                values: va,
            },
            StoredVector::Fp32 {
                norm: nb,
                values: vb,
            },
        ) => metric_distance(metric, va, *na, vb, *nb),
        (
            StoredVector::Sq8 {
                params: pa,
                code_sum: sa,
                codes: ca,
            },
            StoredVector::Sq8 {
                params: pb,
                code_sum: sb,
                codes: cb,
            },
        ) => sq8_pair_distance(metric, *pa, *sa, ca, *pb, *sb, cb),
        (
            StoredVector::Fp32 {
                norm: na,
                values: va,
            },
            StoredVector::Sq8 { params, codes, .. },
        )
        | (
            StoredVector::Sq8WithFp32 {
                params: Sq8Params { norm: na, .. },
                values: va,
            },
            StoredVector::Sq8 { params, codes, .. },
        ) => {
            let qv = QueryVector {
                values: va,
                norm: *na,
                norm_sq: (*na) * (*na),
                sum: sum_f32(va),
            };
            sq8_distance(metric, &qv, *params, codes)
        }
        (
            StoredVector::Sq8 { params, codes, .. },
            StoredVector::Fp32 {
                norm: nb,
                values: vb,
            },
        )
        | (
            StoredVector::Sq8 { params, codes, .. },
            StoredVector::Sq8WithFp32 {
                params: Sq8Params { norm: nb, .. },
                values: vb,
            },
        ) => {
            let qv = QueryVector {
                values: vb,
                norm: *nb,
                norm_sq: (*nb) * (*nb),
                sum: sum_f32(vb),
            };
            sq8_distance(metric, &qv, *params, codes)
        }
        (
            StoredVector::Sq8WithFp32 {
                params: Sq8Params { norm: na, .. },
                values: va,
            },
            StoredVector::Fp32 {
                norm: nb,
                values: vb,
            },
        )
        | (
            StoredVector::Fp32 {
                norm: na,
                values: va,
            },
            StoredVector::Sq8WithFp32 {
                params: Sq8Params { norm: nb, .. },
                values: vb,
            },
        )
        | (
            StoredVector::Sq8WithFp32 {
                params: Sq8Params { norm: na, .. },
                values: va,
            },
            StoredVector::Sq8WithFp32 {
                params: Sq8Params { norm: nb, .. },
                values: vb,
            },
        ) => metric_distance(metric, va, *na, vb, *nb),
    }
}

#[inline]
pub(crate) fn to_vector_hit(
    doc_id: String,
    metric: DistanceMetric,
    internal_dist: f32,
) -> VectorHit {
    match metric {
        DistanceMetric::Cosine => {
            let distance = internal_dist.max(0.0);
            let score = (1.0 - distance).clamp(-1.0, 1.0);
            VectorHit {
                doc_id,
                score,
                distance,
            }
        }
        DistanceMetric::DotProduct => VectorHit {
            doc_id,
            score: -internal_dist,
            distance: internal_dist,
        },
        DistanceMetric::L2 => {
            let euclid = internal_dist.max(0.0).sqrt();
            VectorHit {
                doc_id,
                score: 1.0 / (1.0 + euclid),
                distance: euclid,
            }
        }
    }
}

fn encode_fp32_vector(norm: f32, values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + values.len() * 4);
    out.push(VEC_TAG_FP32);
    out.extend_from_slice(&norm.to_le_bytes());
    for &x in values {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Encodes a vector into the `0x03` self-describing SQ8 + FP32 rerank binary format (`14 + 5*dim` bytes).
pub fn encode_sq8_with_fp32(values: &[f32]) -> Result<Vec<u8>, IndexError> {
    let qv = QuantizedVector::encode(values)?;
    let mut out = Vec::with_capacity(14 + qv.codes.len() + values.len() * 4);
    out.push(VEC_TAG_SQ8_RERANK);
    out.push(0x00);
    out.extend_from_slice(&qv.min_val.to_le_bytes());
    out.extend_from_slice(&qv.scale.to_le_bytes());
    out.extend_from_slice(&qv.norm.to_le_bytes());
    out.extend_from_slice(&qv.codes);
    for &x in values {
        out.extend_from_slice(&x.to_le_bytes());
    }
    Ok(out)
}

#[inline]
fn decode_sq8_params(bytes: &[u8]) -> Result<Sq8Params, IndexError> {
    let min_val = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let scale = f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let norm = f32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if !min_val.is_finite() {
        return Err(IndexError::Codec(
            "corrupted non-finite SQ8 min_val".to_string(),
        ));
    }
    if !scale.is_finite() || scale < 0.0 {
        return Err(IndexError::Codec("corrupted SQ8 scale".to_string()));
    }
    if !norm.is_finite() || norm < 0.0 {
        return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
    }
    Ok(Sq8Params {
        min_val,
        scale,
        norm,
    })
}

pub(crate) fn decode_fp32_slice_into(bytes: &[u8], out: &mut Vec<f32>) -> Result<(), IndexError> {
    let prev_len = out.len();
    out.reserve(bytes.len() / 4);
    let chunks = bytes.chunks_exact(32);
    let rem = chunks.remainder();
    let mut any_non_finite = false;
    for cb in chunks {
        let v0 = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        let v1 = f32::from_le_bytes([cb[4], cb[5], cb[6], cb[7]]);
        let v2 = f32::from_le_bytes([cb[8], cb[9], cb[10], cb[11]]);
        let v3 = f32::from_le_bytes([cb[12], cb[13], cb[14], cb[15]]);
        let v4 = f32::from_le_bytes([cb[16], cb[17], cb[18], cb[19]]);
        let v5 = f32::from_le_bytes([cb[20], cb[21], cb[22], cb[23]]);
        let v6 = f32::from_le_bytes([cb[24], cb[25], cb[26], cb[27]]);
        let v7 = f32::from_le_bytes([cb[28], cb[29], cb[30], cb[31]]);
        any_non_finite |= !(v0.is_finite()
            & v1.is_finite()
            & v2.is_finite()
            & v3.is_finite()
            & v4.is_finite()
            & v5.is_finite()
            & v6.is_finite()
            & v7.is_finite());
        out.extend_from_slice(&[v0, v1, v2, v3, v4, v5, v6, v7]);
    }
    for cb in rem.chunks_exact(4) {
        let v = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        any_non_finite |= !v.is_finite();
        out.push(v);
    }
    if any_non_finite {
        out.truncate(prev_len);
        return Err(IndexError::Codec(
            "corrupted non-finite f32 in stored vector".to_string(),
        ));
    }
    Ok(())
}

fn decode_fp32_slice(bytes: &[u8], expected_dim: usize) -> Result<Vec<f32>, IndexError> {
    let mut values = Vec::with_capacity(expected_dim);
    decode_fp32_slice_into(bytes, &mut values)?;
    Ok(values)
}

/// Zero-copy parsed view over a raw `vvec` binary payload, enabling streaming
/// direct-to-slab decoding without per-vector intermediate allocations.
pub(crate) enum DecodedRawVvec<'a> {
    Fp32 {
        norm: f32,
        raw_f32: &'a [u8],
    },
    Sq8 {
        params: Sq8Params,
        codes: &'a [u8],
    },
    Sq8WithFp32 {
        params: Sq8Params,
        raw_f32: &'a [u8],
    },
}

pub(crate) fn parse_raw_vvec_header(
    bytes: &[u8],
    expected_dim: usize,
) -> Result<DecodedRawVvec<'_>, IndexError> {
    let fp32_payload_bytes = expected_dim
        .checked_mul(4)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let legacy_len = 4usize
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let tagged_fp32_len = 5usize
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let sq8_len = 14usize
        .checked_add(expected_dim)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let sq8_rerank_len = sq8_len
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;

    let len = bytes.len();
    if len == legacy_len {
        let norm = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if !norm.is_finite() || norm < 0.0 {
            return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
        }
        return Ok(DecodedRawVvec::Fp32 {
            norm,
            raw_f32: &bytes[4..],
        });
    }
    if len == tagged_fp32_len && bytes[0] == VEC_TAG_FP32 {
        let norm = f32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        if !norm.is_finite() || norm < 0.0 {
            return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
        }
        return Ok(DecodedRawVvec::Fp32 {
            norm,
            raw_f32: &bytes[5..],
        });
    }
    if len == sq8_len && bytes[0] == VEC_TAG_SQ8 && bytes[1] == 0x00 {
        let params = decode_sq8_params(&bytes[2..14])?;
        return Ok(DecodedRawVvec::Sq8 {
            params,
            codes: &bytes[14..],
        });
    }
    if len == sq8_rerank_len && bytes[0] == VEC_TAG_SQ8_RERANK && bytes[1] == 0x00 {
        let params = decode_sq8_params(&bytes[2..14])?;
        return Ok(DecodedRawVvec::Sq8WithFp32 {
            params,
            raw_f32: &bytes[14 + expected_dim..],
        });
    }

    Err(IndexError::Codec(format!(
        "invalid {expected_dim}-dim vector payload (len={len}, tag={:#04x})",
        bytes.first().copied().unwrap_or(0)
    )))
}

#[cold]
#[inline(never)]
fn validate_fp32_le_bytes(raw_b: &[u8]) -> Result<(), IndexError> {
    for cb in raw_b.chunks_exact(4) {
        let y = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        if !y.is_finite() {
            return Err(IndexError::Codec(
                "corrupted non-finite f32 in stored vector".to_string(),
            ));
        }
    }
    Ok(())
}

#[inline]
fn dot_product_f32_le_bytes(a: &[f32], raw_b: &[u8]) -> Result<f32, IndexError> {
    let chunks_a = a.chunks_exact(8);
    let chunks_b = raw_b.chunks_exact(32);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;
    let mut acc4 = 0.0_f32;
    let mut acc5 = 0.0_f32;
    let mut acc6 = 0.0_f32;
    let mut acc7 = 0.0_f32;

    for (ca, cb) in chunks_a.zip(chunks_b) {
        let b0 = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        let b1 = f32::from_le_bytes([cb[4], cb[5], cb[6], cb[7]]);
        let b2 = f32::from_le_bytes([cb[8], cb[9], cb[10], cb[11]]);
        let b3 = f32::from_le_bytes([cb[12], cb[13], cb[14], cb[15]]);
        let b4 = f32::from_le_bytes([cb[16], cb[17], cb[18], cb[19]]);
        let b5 = f32::from_le_bytes([cb[20], cb[21], cb[22], cb[23]]);
        let b6 = f32::from_le_bytes([cb[24], cb[25], cb[26], cb[27]]);
        let b7 = f32::from_le_bytes([cb[28], cb[29], cb[30], cb[31]]);
        acc0 += ca[0] * b0;
        acc1 += ca[1] * b1;
        acc2 += ca[2] * b2;
        acc3 += ca[3] * b3;
        acc4 += ca[4] * b4;
        acc5 += ca[5] * b5;
        acc6 += ca[6] * b6;
        acc7 += ca[7] * b7;
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    for (&x, cb) in rem_a.iter().zip(rem_b.chunks_exact(4)) {
        let y = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        sum += x * y;
    }
    // Since `a` is guaranteed finite, any NaN or +/-Inf in `raw_b` forces `sum`
    // to be NaN or +/-Inf (even 0.0 * Inf == NaN). Validating once after the loop
    // lets LLVM emit branchless packed SIMD FMA/mul+add instructions while keeping
    // 100% identical error semantics (including finite overflow returning Ok(Inf)).
    if !sum.is_finite() {
        validate_fp32_le_bytes(raw_b)?;
    }
    Ok(sum)
}

#[inline]
fn l2_squared_f32_le_bytes(a: &[f32], raw_b: &[u8]) -> Result<f32, IndexError> {
    let chunks_a = a.chunks_exact(8);
    let chunks_b = raw_b.chunks_exact(32);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();

    let mut acc0 = 0.0_f32;
    let mut acc1 = 0.0_f32;
    let mut acc2 = 0.0_f32;
    let mut acc3 = 0.0_f32;
    let mut acc4 = 0.0_f32;
    let mut acc5 = 0.0_f32;
    let mut acc6 = 0.0_f32;
    let mut acc7 = 0.0_f32;

    for (ca, cb) in chunks_a.zip(chunks_b) {
        let b0 = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        let b1 = f32::from_le_bytes([cb[4], cb[5], cb[6], cb[7]]);
        let b2 = f32::from_le_bytes([cb[8], cb[9], cb[10], cb[11]]);
        let b3 = f32::from_le_bytes([cb[12], cb[13], cb[14], cb[15]]);
        let b4 = f32::from_le_bytes([cb[16], cb[17], cb[18], cb[19]]);
        let b5 = f32::from_le_bytes([cb[20], cb[21], cb[22], cb[23]]);
        let b6 = f32::from_le_bytes([cb[24], cb[25], cb[26], cb[27]]);
        let b7 = f32::from_le_bytes([cb[28], cb[29], cb[30], cb[31]]);
        let d0 = ca[0] - b0;
        let d1 = ca[1] - b1;
        let d2 = ca[2] - b2;
        let d3 = ca[3] - b3;
        let d4 = ca[4] - b4;
        let d5 = ca[5] - b5;
        let d6 = ca[6] - b6;
        let d7 = ca[7] - b7;
        acc0 += d0 * d0;
        acc1 += d1 * d1;
        acc2 += d2 * d2;
        acc3 += d3 * d3;
        acc4 += d4 * d4;
        acc5 += d5 * d5;
        acc6 += d6 * d6;
        acc7 += d7 * d7;
    }

    let mut sum = ((acc0 + acc1) + (acc2 + acc3)) + ((acc4 + acc5) + (acc6 + acc7));
    for (&x, cb) in rem_a.iter().zip(rem_b.chunks_exact(4)) {
        let y = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        let d = x - y;
        sum += d * d;
    }
    if !sum.is_finite() {
        validate_fp32_le_bytes(raw_b)?;
    }
    Ok(sum)
}

#[inline]
fn distance_from_fp32_bytes(
    metric: DistanceMetric,
    qv: &QueryVector<'_>,
    norm: f32,
    raw_f32: &[u8],
) -> Result<f32, IndexError> {
    match metric {
        DistanceMetric::Cosine => {
            let dot = dot_product_f32_le_bytes(qv.values, raw_f32)?;
            let denom = qv.norm * norm;
            if denom == 0.0 {
                Ok(1.0)
            } else {
                Ok(1.0 - (dot / denom).clamp(-1.0, 1.0))
            }
        }
        DistanceMetric::DotProduct => Ok(-dot_product_f32_le_bytes(qv.values, raw_f32)?),
        DistanceMetric::L2 => l2_squared_f32_le_bytes(qv.values, raw_f32),
    }
}

/// Evaluates vector distance directly from raw KV `vvec` bytes with zero heap allocation.
///
/// Produces bit-for-bit identical IEEE-754 distances to [`decode_stored_vector`] + [`stored_distance`].
fn distance_from_raw_vvec(
    bytes: &[u8],
    expected_dim: usize,
    metric: DistanceMetric,
    qv: &QueryVector<'_>,
) -> Result<f32, IndexError> {
    let fp32_payload_bytes = expected_dim
        .checked_mul(4)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let legacy_len = 4usize
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let tagged_fp32_len = 5usize
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let sq8_len = 14usize
        .checked_add(expected_dim)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let sq8_rerank_len = sq8_len
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;

    let len = bytes.len();
    if len == legacy_len {
        let norm = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if !norm.is_finite() || norm < 0.0 {
            return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
        }
        return distance_from_fp32_bytes(metric, qv, norm, &bytes[4..]);
    }
    if len == tagged_fp32_len && bytes[0] == VEC_TAG_FP32 {
        let norm = f32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        if !norm.is_finite() || norm < 0.0 {
            return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
        }
        return distance_from_fp32_bytes(metric, qv, norm, &bytes[5..]);
    }
    if len == sq8_len && bytes[0] == VEC_TAG_SQ8 && bytes[1] == 0x00 {
        let params = decode_sq8_params(&bytes[2..14])?;
        return Ok(sq8_distance(metric, qv, params, &bytes[14..]));
    }
    if len == sq8_rerank_len && bytes[0] == VEC_TAG_SQ8_RERANK && bytes[1] == 0x00 {
        let params = decode_sq8_params(&bytes[2..14])?;
        return distance_from_fp32_bytes(metric, qv, params.norm, &bytes[14 + expected_dim..]);
    }

    Err(IndexError::Codec(format!(
        "invalid {expected_dim}-dim vector payload (len={len}, tag={:#04x})",
        bytes.first().copied().unwrap_or(0)
    )))
}

/// Decodes any self-describing (`0x01`/`0x02`/`0x03`) or legacy untagged FP32 vector payload.
pub(crate) fn decode_stored_vector(
    bytes: &[u8],
    expected_dim: usize,
) -> Result<StoredVector, IndexError> {
    let fp32_payload_bytes = expected_dim
        .checked_mul(4)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let legacy_len = 4usize
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let tagged_fp32_len = 5usize
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let sq8_len = 14usize
        .checked_add(expected_dim)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;
    let sq8_rerank_len = sq8_len
        .checked_add(fp32_payload_bytes)
        .ok_or_else(|| IndexError::Codec("vector byte length overflow".to_string()))?;

    let len = bytes.len();
    if len == legacy_len {
        let norm = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if !norm.is_finite() || norm < 0.0 {
            return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
        }
        let values = decode_fp32_slice(&bytes[4..], expected_dim)?;
        return Ok(StoredVector::Fp32 { norm, values });
    }
    if len == tagged_fp32_len && bytes[0] == VEC_TAG_FP32 {
        let norm = f32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        if !norm.is_finite() || norm < 0.0 {
            return Err(IndexError::Codec("corrupted cached L2 norm".to_string()));
        }
        let values = decode_fp32_slice(&bytes[5..], expected_dim)?;
        return Ok(StoredVector::Fp32 { norm, values });
    }
    if len == sq8_len && bytes[0] == VEC_TAG_SQ8 && bytes[1] == 0x00 {
        let params = decode_sq8_params(&bytes[2..14])?;
        let codes = bytes[14..].to_vec();
        let code_sum = sum_u8(&codes);
        return Ok(StoredVector::Sq8 {
            params,
            code_sum,
            codes,
        });
    }
    if len == sq8_rerank_len && bytes[0] == VEC_TAG_SQ8_RERANK && bytes[1] == 0x00 {
        let params = decode_sq8_params(&bytes[2..14])?;
        let values = decode_fp32_slice(&bytes[14 + expected_dim..], expected_dim)?;
        return Ok(StoredVector::Sq8WithFp32 { params, values });
    }

    Err(IndexError::Codec(format!(
        "invalid {expected_dim}-dim vector payload (len={len}, tag={:#04x})",
        bytes.first().copied().unwrap_or(0)
    )))
}

fn encode_neighbors(neighbors: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(neighbors.len() * 8);
    for &id in neighbors {
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

pub(crate) fn decode_neighbors_into(bytes: &[u8], out: &mut Vec<u64>) -> Result<(), IndexError> {
    if bytes.len() % 8 != 0 {
        return Err(IndexError::Codec(format!(
            "neighbor list byte length {} is not a multiple of 8",
            bytes.len()
        )));
    }
    out.clear();
    out.reserve(bytes.len() / 8);
    for chunk in bytes.chunks_exact(8) {
        out.push(u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]));
    }
    Ok(())
}

fn decode_u64_le(bytes: &[u8], label: &str) -> Result<u64, IndexError> {
    if bytes.len() != 8 {
        return Err(IndexError::Codec(format!(
            "expected 8 bytes for {label}, got {}",
            bytes.len()
        )));
    }
    let mut arr = [0u8; 8];
    arr.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(arr))
}

/// Min-heap candidate (pops smallest `(dist, id)` first).
#[derive(Debug, Clone, Copy)]
struct MinCand {
    dist: f32,
    id: u64,
}

impl PartialEq for MinCand {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}

impl Eq for MinCand {}

impl PartialOrd for MinCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinCand {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed ordering so BinaryHeap behaves as a min-heap.
        other
            .dist
            .total_cmp(&self.dist)
            .then_with(|| other.id.cmp(&self.id))
    }
}

/// Max-heap candidate (pops largest `(dist, id)` first).
#[derive(Debug, Clone, Copy)]
struct MaxCand {
    dist: f32,
    id: u64,
}

impl PartialEq for MaxCand {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.total_cmp(&other.dist) == Ordering::Equal
    }
}

impl Eq for MaxCand {}

impl PartialOrd for MaxCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MaxCand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.id.cmp(&other.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kv::MemKv;

    fn test_vec_index(metric: DistanceMetric) -> VectorIndex {
        VectorIndex::new(IndexScope::for_tenant("acme", "vecs").unwrap(), metric)
    }

    #[test]
    fn exact_scan_cosine_dot_and_l2() {
        for quantization in [VectorQuantization::Fp32, VectorQuantization::Sq8] {
            for metric in [
                DistanceMetric::Cosine,
                DistanceMetric::DotProduct,
                DistanceMetric::L2,
            ] {
                let mut kv = MemKv::new();
                let idx = VectorIndex::with_quantization(
                    IndexScope::for_tenant("acme", "vecs").unwrap(),
                    metric,
                    quantization,
                );

                idx.upsert_vector(&mut kv, "north", &[1.0, 0.0, 0.0, 0.0])
                    .unwrap();
                idx.upsert_vector(&mut kv, "east", &[0.0, 1.0, 0.0, 0.0])
                    .unwrap();
                idx.upsert_vector(
                    &mut kv,
                    "northeast",
                    &[
                        std::f32::consts::FRAC_1_SQRT_2,
                        std::f32::consts::FRAC_1_SQRT_2,
                        0.0,
                        0.0,
                    ],
                )
                .unwrap();

                let hits = idx.search_vectors(&kv, &[0.95, 0.05, 0.0, 0.0], 3).unwrap();
                assert_eq!(hits.len(), 3);
                assert_eq!(hits[0].doc_id, "north");
                assert_eq!(hits[1].doc_id, "northeast");
                assert_eq!(hits[2].doc_id, "east");
                assert!(hits[0].score > hits[1].score);
                assert!(hits[1].score > hits[2].score);
            }
        }
    }

    #[test]
    fn dimension_metric_and_non_finite_validation() {
        let mut kv = MemKv::new();
        let idx = test_vec_index(DistanceMetric::Cosine);

        assert!(matches!(
            idx.upsert_vector(&mut kv, "empty", &[]),
            Err(IndexError::InvalidVector(_))
        ));
        assert!(matches!(
            idx.upsert_vector(&mut kv, "nan", &[1.0, f32::NAN]),
            Err(IndexError::InvalidVector(_))
        ));
        assert!(matches!(
            idx.upsert_vector(&mut kv, "inf", &[1.0, f32::INFINITY]),
            Err(IndexError::InvalidVector(_))
        ));

        idx.upsert_vector(&mut kv, "ok", &[1.0, 0.0, 0.0]).unwrap();
        assert!(matches!(
            idx.upsert_vector(&mut kv, "bad_dim", &[1.0, 0.0]),
            Err(IndexError::DimensionMismatch {
                expected: 3,
                actual: 2
            })
        ));

        let l2_idx = test_vec_index(DistanceMetric::L2);
        assert!(matches!(
            l2_idx.search_vectors(&kv, &[1.0, 0.0, 0.0], 5),
            Err(IndexError::MetricMismatch {
                expected: DistanceMetric::Cosine,
                actual: DistanceMetric::L2
            })
        ));
    }

    #[test]
    fn update_and_delete_including_entry_point_and_full_cleanup() {
        let mut kv = MemKv::new();
        let idx = test_vec_index(DistanceMetric::Cosine);

        for i in 0..40usize {
            let angle = (i as f32) * 0.15;
            idx.upsert_vector(
                &mut kv,
                &format!("v{i}"),
                &[angle.cos(), angle.sin(), 0.1, 0.0],
            )
            .unwrap();
        }

        let meta_before = idx.metadata(&kv).unwrap().unwrap();
        let ep_id = meta_before.entry_point.unwrap();
        let ep_doc = idx.get_doc_id(&kv, ep_id).unwrap();
        assert!(idx.delete_vector(&mut kv, &ep_doc).unwrap());
        assert!(!idx.delete_vector(&mut kv, &ep_doc).unwrap());

        let meta_after = idx.metadata(&kv).unwrap().unwrap();
        assert_eq!(meta_after.count, 39);
        assert_ne!(meta_after.entry_point, Some(ep_id));
        assert!(meta_after.entry_point.is_some());

        idx.upsert_vector(&mut kv, "v0", &[0.0, 0.0, 1.0, 0.0])
            .unwrap();
        let hits = idx.search_vectors(&kv, &[0.0, 0.0, 1.0, 0.0], 1).unwrap();
        assert_eq!(hits[0].doc_id, "v0");
        assert!((hits[0].score - 1.0).abs() < 1e-5);

        for i in 0..40usize {
            idx.delete_vector(&mut kv, &format!("v{i}")).unwrap();
        }
        assert!(idx.metadata(&kv).unwrap().is_none());
        assert!(
            kv.is_empty(),
            "expected empty KV after deleting all vectors, got {} keys",
            kv.len()
        );
    }

    #[test]
    fn zero_norm_vector_cosine_has_no_nan() {
        for quantization in [VectorQuantization::Fp32, VectorQuantization::Sq8] {
            let mut kv = MemKv::new();
            let idx = VectorIndex::with_quantization(
                IndexScope::for_tenant("acme", "vecs").unwrap(),
                DistanceMetric::Cosine,
                quantization,
            );
            idx.upsert_vector(&mut kv, "zero", &[0.0, 0.0, 0.0, 0.0])
                .unwrap();
            idx.upsert_vector(&mut kv, "unit", &[1.0, 0.0, 0.0, 0.0])
                .unwrap();

            let hits = idx.search_vectors(&kv, &[1.0, 0.0, 0.0, 0.0], 2).unwrap();
            assert_eq!(hits.len(), 2);
            assert_eq!(hits[0].doc_id, "unit");
            assert_eq!(hits[1].doc_id, "zero");
            assert!(hits[1].score.is_finite());
            assert!((hits[1].score - 0.0).abs() < 1e-6);
        }
    }

    #[test]
    fn sq8_roundtrip_edge_cases_and_all_dim_tag_disambiguation() {
        // Constant positive, negative, zero, and extreme-range vectors.
        for vec in [
            vec![0.0_f32; 16],
            vec![3.5_f32; 17],
            vec![-7.25_f32; 3],
            vec![-1e37_f32, 0.0, 1e37_f32],
            vec![0.25_f32],
        ] {
            let qv = QuantizedVector::encode(&vec).unwrap();
            let bytes = qv.to_bytes();
            assert_eq!(bytes[0], VEC_TAG_SQ8);
            assert_eq!(bytes.len(), 14 + vec.len());
            let decoded = QuantizedVector::from_bytes(&bytes, vec.len()).unwrap();
            assert_eq!(decoded, qv);
        }

        // Verify zero ambiguity at dim = 3 across legacy untagged FP32, 0x01, 0x02, and 0x03!
        // Choose a norm whose LE first byte is literally 0x02 to prove legacy FP32 never collides.
        let v3 = [0.25_f32, -0.5, 0.75];
        let mut legacy = Vec::with_capacity(16);
        let sneaky_norm = f32::from_le_bytes([0x02, 0x00, 0x80, 0x3f]); // ~1.0000002 with byte[0] = 0x02
        legacy.extend_from_slice(&sneaky_norm.to_le_bytes());
        for &x in &v3 {
            legacy.extend_from_slice(&x.to_le_bytes());
        }
        assert!(matches!(
            decode_stored_vector(&legacy, 3).unwrap(),
            StoredVector::Fp32 { .. }
        ));

        let tagged_fp32 = encode_fp32_vector(l2_norm(&v3), &v3);
        assert_eq!(tagged_fp32.len(), 17);
        assert!(matches!(
            decode_stored_vector(&tagged_fp32, 3).unwrap(),
            StoredVector::Fp32 { .. }
        ));

        let tagged_sq8 = QuantizedVector::encode(&v3).unwrap().to_bytes();
        assert_eq!(tagged_sq8.len(), 17);
        assert!(matches!(
            decode_stored_vector(&tagged_sq8, 3).unwrap(),
            StoredVector::Sq8 { .. }
        ));

        let tagged_rerank = encode_sq8_with_fp32(&v3).unwrap();
        assert_eq!(tagged_rerank.len(), 14 + 15);
        assert!(matches!(
            decode_stored_vector(&tagged_rerank, 3).unwrap(),
            StoredVector::Sq8WithFp32 { .. }
        ));

        // Verify zero-copy distance equals decoded distance for every format and metric!
        let query = [0.4_f32, -0.3, 0.85];
        let qv = QueryVector::new(&query);
        for raw in [&legacy, &tagged_fp32, &tagged_sq8, &tagged_rerank] {
            let decoded = decode_stored_vector(raw, 3).unwrap();
            for metric in [
                DistanceMetric::Cosine,
                DistanceMetric::DotProduct,
                DistanceMetric::L2,
            ] {
                let d_zero = distance_from_raw_vvec(raw, 3, metric, &qv).unwrap();
                let d_dec = stored_distance(metric, &qv, &decoded);
                assert_eq!(
                    d_zero.to_bits(),
                    d_dec.to_bits(),
                    "zero-copy vs decoded mismatch for metric {metric:?}"
                );
            }
        }
    }

    #[test]
    fn legacy_vmeta_31_bytes_decodes_as_fp32_and_corrupt_sq8_returns_codec_error() {
        let meta = VectorIndexMeta {
            dim: 128,
            metric: DistanceMetric::Cosine,
            entry_point: Some(7),
            max_level: 2,
            next_internal_id: 100,
            count: 99,
            quantization: VectorQuantization::Fp32,
        };
        let encoded_v2 = meta.encode();
        assert_eq!(encoded_v2.len(), 32);
        let decoded_v1 = VectorIndexMeta::decode(&encoded_v2[..31]).unwrap();
        assert_eq!(decoded_v1, meta);
        assert_eq!(decoded_v1.quantization, VectorQuantization::Fp32);

        let mut bad_q = encoded_v2.clone();
        bad_q[31] = 99;
        assert!(matches!(
            VectorIndexMeta::decode(&bad_q),
            Err(IndexError::Codec(_))
        ));

        // Corrupt SQ8 payloads (bad flags, negative scale, NaN min_val).
        let mut sq8 = QuantizedVector::encode(&[1.0, 2.0, 3.0, 4.0])
            .unwrap()
            .to_bytes();
        let mut bad_flag = sq8.clone();
        bad_flag[1] = 0xFF;
        assert!(matches!(
            decode_stored_vector(&bad_flag, 4),
            Err(IndexError::Codec(_))
        ));

        sq8[6..10].copy_from_slice(&(-1.0_f32).to_le_bytes());
        assert!(matches!(
            decode_stored_vector(&sq8, 4),
            Err(IndexError::Codec(_))
        ));
    }

    #[test]
    fn fp32_le_bytes_auto_simd_preserves_nan_inf_and_finite_overflow_semantics() {
        let encode_f32s = |vals: &[f32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(vals.len() * 4);
            for &v in vals {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out
        };

        // Valid vector across multiple 8-wide chunks + remainder matches slice kernels bit-for-bit.
        let a: Vec<f32> = (0..19).map(|i| (i as f32) * 0.125 - 1.0).collect();
        let b: Vec<f32> = (0..19).map(|i| ((18 - i) as f32) * 0.0625 - 0.5).collect();
        let raw_b = encode_f32s(&b);
        assert_eq!(
            dot_product_f32_le_bytes(&a, &raw_b).unwrap().to_bits(),
            dot_product(&a, &b).to_bits()
        );
        assert_eq!(
            l2_squared_f32_le_bytes(&a, &raw_b).unwrap().to_bits(),
            l2_squared(&a, &b).to_bits()
        );

        // Non-finite component at every lane (chunk + remainder), even when query lane is 0.0.
        let zero_query = vec![0.0_f32; 19];
        for bad_val in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for pos in [0usize, 3, 7, 8, 15, 16, 18] {
                let mut corrupted = b.clone();
                corrupted[pos] = bad_val;
                let raw = encode_f32s(&corrupted);
                assert!(matches!(
                    dot_product_f32_le_bytes(&a, &raw),
                    Err(IndexError::Codec(_))
                ));
                assert!(matches!(
                    dot_product_f32_le_bytes(&zero_query, &raw),
                    Err(IndexError::Codec(_))
                ));
                assert!(matches!(
                    l2_squared_f32_le_bytes(&a, &raw),
                    Err(IndexError::Codec(_))
                ));
                let mut dst = vec![42.0_f32];
                assert!(matches!(
                    decode_fp32_slice_into(&raw, &mut dst),
                    Err(IndexError::Codec(_))
                ));
                assert_eq!(dst, vec![42.0_f32], "failed decode must roll back output");
            }
        }

        // Opposite infinities in different lanes still produce NaN -> rejected!
        let mut canceling_inf = b.clone();
        canceling_inf[0] = f32::INFINITY;
        canceling_inf[1] = f32::NEG_INFINITY;
        let ones = vec![1.0_f32; 19];
        let raw_cancel = encode_f32s(&canceling_inf);
        assert!(matches!(
            dot_product_f32_le_bytes(&ones, &raw_cancel),
            Err(IndexError::Codec(_))
        ));

        // Legitimate finite overflow returns Ok(INFINITY) just like previous validator.
        let huge = vec![1e30_f32; 11];
        let raw_huge = encode_f32s(&huge);
        assert_eq!(
            dot_product_f32_le_bytes(&huge, &raw_huge).unwrap(),
            f32::INFINITY
        );
        let neg_huge = vec![-1e30_f32; 11];
        assert_eq!(
            l2_squared_f32_le_bytes(&neg_huge, &raw_huge).unwrap(),
            f32::INFINITY
        );
    }
}
