use serde::{Deserialize, Serialize};

use crate::{IndexError, IndexScope};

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
    pub(crate) fn validate_query(
        &self,
        expected_metric: DistanceMetric,
        query: &[f32],
    ) -> Result<(), IndexError> {
        if self.count == 0 {
            return Ok(());
        }
        if self.dim as usize != query.len() {
            return Err(IndexError::DimensionMismatch {
                expected: self.dim as usize,
                actual: query.len(),
            });
        }
        if self.metric != expected_metric {
            return Err(IndexError::MetricMismatch {
                expected: self.metric,
                actual: expected_metric,
            });
        }
        Ok(())
    }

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

/// Reusable stack-owned KV key buffers eliminating per-hop heap allocations during HNSW traversal.
pub(super) struct KeyScratch {
    vvec_buf: Vec<u8>,
    vvec_id_offset: usize,
    vnode_buf: Vec<u8>,
    vnode_id_offset: usize,
    vdoc_buf: Vec<u8>,
    vdoc_id_offset: usize,
}

impl KeyScratch {
    pub(super) fn new(scope: &IndexScope) -> Self {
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
    pub(super) fn vvec_key(&mut self, internal_id: u64) -> &[u8] {
        self.vvec_buf[self.vvec_id_offset..self.vvec_id_offset + 8]
            .copy_from_slice(&internal_id.to_be_bytes());
        &self.vvec_buf
    }

    #[inline]
    pub(super) fn vnode_key(&mut self, internal_id: u64, level: u8) -> &[u8] {
        self.vnode_buf[self.vnode_id_offset..self.vnode_id_offset + 8]
            .copy_from_slice(&internal_id.to_be_bytes());
        self.vnode_buf[self.vnode_id_offset + 9] = level;
        &self.vnode_buf
    }

    #[inline]
    pub(super) fn vdoc_key(&mut self, internal_id: u64) -> &[u8] {
        self.vdoc_buf[self.vdoc_id_offset..self.vdoc_id_offset + 8]
            .copy_from_slice(&internal_id.to_be_bytes());
        &self.vdoc_buf
    }
}
