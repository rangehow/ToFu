use serde::{Deserialize, Serialize};

use crate::IndexError;

use super::distance::{
    dot_f32_u8, dot_product, l2_norm, sq8_distance, sum_f32, sum_u8, validate_vector,
};
use super::schema::{DistanceMetric, VEC_TAG_FP32, VEC_TAG_SQ8, VEC_TAG_SQ8_RERANK};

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
    pub(super) fn from_quantized(qv: QuantizedVector) -> Self {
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

pub(super) fn encode_fp32_vector(norm: f32, values: &[f32]) -> Vec<u8> {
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
pub(super) fn decode_sq8_params(bytes: &[u8]) -> Result<Sq8Params, IndexError> {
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

pub(super) fn decode_fp32_slice(bytes: &[u8], expected_dim: usize) -> Result<Vec<f32>, IndexError> {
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

pub(super) fn encode_neighbors(neighbors: &[u64]) -> Vec<u8> {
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

pub(super) fn decode_u64_le(bytes: &[u8], label: &str) -> Result<u64, IndexError> {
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
