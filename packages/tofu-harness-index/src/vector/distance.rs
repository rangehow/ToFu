use crate::IndexError;

use super::quantization::{
    parse_raw_vvec_header, DecodedRawVvec, QueryVector, Sq8Params, StoredVector,
};
use super::schema::{DistanceMetric, VectorHit};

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
pub(super) fn dot_u8_u8(a: &[u8], b: &[u8]) -> u64 {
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
/// only when `dot_product(v, v)` overflows `f32` or underflows into subnormals / `0.0`.
#[inline]
pub fn l2_norm(v: &[f32]) -> f32 {
    let sum_sq = dot_product(v, v);
    if sum_sq.is_finite() && sum_sq >= f32::MIN_POSITIVE {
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

#[cold]
#[inline(never)]
fn cosine_distance_f64(a: &[f32], norm_a: f32, b: &[f32], norm_b: f32) -> f32 {
    let dot = a
        .iter()
        .zip(b.iter())
        .fold(0.0_f64, |acc, (&x, &y)| acc + f64::from(x) * f64::from(y));
    let denom = if norm_a == f32::MAX || norm_b == f32::MAX {
        let na_sq = a.iter().fold(0.0_f64, |acc, &x| {
            let fx = f64::from(x);
            acc + fx * fx
        });
        let nb_sq = b.iter().fold(0.0_f64, |acc, &x| {
            let fx = f64::from(x);
            acc + fx * fx
        });
        na_sq.sqrt() * nb_sq.sqrt()
    } else {
        f64::from(norm_a) * f64::from(norm_b)
    };
    if denom == 0.0 || !denom.is_finite() {
        1.0
    } else {
        (1.0 - (dot / denom).clamp(-1.0, 1.0)) as f32
    }
}

#[cold]
#[inline(never)]
fn cosine_distance_f32_le_bytes_f64(a: &[f32], norm_a: f32, raw_b: &[u8], norm_b: f32) -> f32 {
    let dot = a
        .iter()
        .zip(raw_b.chunks_exact(4))
        .fold(0.0_f64, |acc, (&x, cb)| {
            let y = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
            acc + f64::from(x) * f64::from(y)
        });
    let denom = if norm_a == f32::MAX || norm_b == f32::MAX {
        let na_sq = a.iter().fold(0.0_f64, |acc, &x| {
            let fx = f64::from(x);
            acc + fx * fx
        });
        let nb_sq = raw_b.chunks_exact(4).fold(0.0_f64, |acc, cb| {
            let fy = f64::from(f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]));
            acc + fy * fy
        });
        na_sq.sqrt() * nb_sq.sqrt()
    } else {
        f64::from(norm_a) * f64::from(norm_b)
    };
    if denom == 0.0 || !denom.is_finite() {
        1.0
    } else {
        (1.0 - (dot / denom).clamp(-1.0, 1.0)) as f32
    }
}

#[cold]
#[inline(never)]
fn sq8_approx_dot_f64(query: &[f32], params: Sq8Params, codes: &[u8]) -> f64 {
    let min_val = f64::from(params.min_val);
    let scale = f64::from(params.scale);
    query
        .iter()
        .zip(codes.iter())
        .fold(0.0_f64, |acc, (&q, &c)| {
            acc + f64::from(q) * (min_val + scale * f64::from(c))
        })
}

/// Computes cosine distance (`1.0 - cosine_similarity`) in `[0.0, 2.0]` using cached L2 norms.
///
/// Zero-norm vectors cleanly yield distance `1.0` (similarity `0.0`) without `NaN`.
/// Extreme finite vectors whose `f32` dot product or norm product would overflow or underflow
/// automatically fall back to exact `f64` evaluation.
#[inline]
pub fn cosine_distance(a: &[f32], norm_a: f32, b: &[f32], norm_b: f32) -> f32 {
    let denom = f64::from(norm_a) * f64::from(norm_b);
    if denom == 0.0 || !denom.is_finite() {
        return 1.0;
    }
    let dot = dot_product(a, b);
    let subnormal_bound = (a.len().max(1) as f64) * f64::from(f32::MIN_POSITIVE);
    if dot.is_finite() && denom >= subnormal_bound && norm_a < f32::MAX && norm_b < f32::MAX {
        (1.0 - (f64::from(dot) / denom).clamp(-1.0, 1.0)) as f32
    } else {
        cosine_distance_f64(a, norm_a, b, norm_b)
    }
}

/// Exact, division-free-on-fast-path evaluation of `cosine_distance(a, na, b, nb) < threshold`.
///
/// For any finite positive norms, `1.0 - clamp(dot / (na * nb), -1, 1) < threshold` is
/// equivalent to `dot > (1.0 - threshold) * (na * nb)` outside an 8-ULP rounding band
/// around the boundary; inside that band (or on degenerate/zero norms) it evaluates the
/// exact [`cosine_distance`] formula so results are 100% bit-for-bit identical.
#[inline]
pub(super) fn cosine_distance_lt_exact(
    a: &[f32],
    na: f32,
    b: &[f32],
    nb: f32,
    threshold: f32,
) -> bool {
    let denom = na * nb;
    let subnormal_bound = (a.len().max(1) as f64) * f64::from(f32::MIN_POSITIVE);
    if denom > 0.0
        && denom.is_finite()
        && f64::from(denom) >= subnormal_bound
        && na < f32::MAX
        && nb < f32::MAX
        && threshold > 0.0
        && threshold < 2.0
    {
        let dot = dot_product(a, b);
        if dot.is_finite() {
            let target = (1.0_f32 - threshold) * denom;
            let band = 8.0_f32 * f32::EPSILON * denom;
            if dot > target + band {
                return true;
            }
            if dot < target - band {
                return false;
            }
            return ((1.0 - (f64::from(dot) / f64::from(denom)).clamp(-1.0, 1.0)) as f32)
                < threshold;
        }
    }
    cosine_distance(a, na, b, nb) < threshold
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
    let raw_dot = dot_f32_u8(query.values, codes);
    let q_norm = f64::from(query.norm);
    let p_norm = f64::from(params.norm);
    let denom = q_norm * p_norm;
    let subnormal_bound = (query.values.len().max(1) as f64) * f64::from(f32::MIN_POSITIVE);
    let mut approx_dot = f64::from(params.min_val) * f64::from(query.sum)
        + f64::from(params.scale) * f64::from(raw_dot);
    if !approx_dot.is_finite()
        || !raw_dot.is_finite()
        || !query.sum.is_finite()
        || (denom > 0.0 && denom < subnormal_bound)
    {
        approx_dot = sq8_approx_dot_f64(query.values, params, codes);
    }
    match metric {
        DistanceMetric::Cosine => {
            if denom == 0.0 || !denom.is_finite() {
                1.0
            } else {
                (1.0 - (approx_dot / denom).clamp(-1.0, 1.0)) as f32
            }
        }
        DistanceMetric::DotProduct => -(approx_dot as f32),
        DistanceMetric::L2 => {
            let d2 = (q_norm.powi(2) + p_norm.powi(2) - 2.0 * approx_dot).max(0.0);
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
pub(super) fn sq8_pair_distance(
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
pub(super) fn stored_pair_distance(
    metric: DistanceMetric,
    a: &StoredVector,
    b: &StoredVector,
) -> f32 {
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
pub(super) fn dot_product_f32_le_bytes(a: &[f32], raw_b: &[u8]) -> Result<f32, IndexError> {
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
pub(super) fn l2_squared_f32_le_bytes(a: &[f32], raw_b: &[u8]) -> Result<f32, IndexError> {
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
pub(super) fn distance_from_fp32_bytes(
    metric: DistanceMetric,
    qv: &QueryVector<'_>,
    norm: f32,
    raw_f32: &[u8],
) -> Result<f32, IndexError> {
    match metric {
        DistanceMetric::Cosine => {
            let dot = dot_product_f32_le_bytes(qv.values, raw_f32)?;
            let denom = f64::from(qv.norm) * f64::from(norm);
            if denom == 0.0 || !denom.is_finite() {
                return Ok(1.0);
            }
            let subnormal_bound = (qv.values.len().max(1) as f64) * f64::from(f32::MIN_POSITIVE);
            if dot.is_finite() && denom >= subnormal_bound && qv.norm < f32::MAX && norm < f32::MAX
            {
                Ok((1.0 - (f64::from(dot) / denom).clamp(-1.0, 1.0)) as f32)
            } else {
                Ok(cosine_distance_f32_le_bytes_f64(
                    qv.values, qv.norm, raw_f32, norm,
                ))
            }
        }
        DistanceMetric::DotProduct => Ok(-dot_product_f32_le_bytes(qv.values, raw_f32)?),
        DistanceMetric::L2 => l2_squared_f32_le_bytes(qv.values, raw_f32),
    }
}

/// Evaluates vector distance directly from raw KV `vvec` bytes with zero heap allocation.
///
/// Produces bit-for-bit identical IEEE-754 distances to [`decode_stored_vector`] + [`stored_distance`].
pub(super) fn distance_from_raw_vvec(
    bytes: &[u8],
    expected_dim: usize,
    metric: DistanceMetric,
    qv: &QueryVector<'_>,
) -> Result<f32, IndexError> {
    match parse_raw_vvec_header(bytes, expected_dim)? {
        DecodedRawVvec::Fp32 { norm, raw_f32 } => {
            distance_from_fp32_bytes(metric, qv, norm, raw_f32)
        }
        DecodedRawVvec::Sq8 { params, codes } => Ok(sq8_distance(metric, qv, params, codes)),
        DecodedRawVvec::Sq8WithFp32 { params, raw_f32 } => {
            distance_from_fp32_bytes(metric, qv, params.norm, raw_f32)
        }
    }
}
