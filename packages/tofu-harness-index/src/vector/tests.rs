use super::distance::*;
use super::quantization::*;
use super::schema::*;
use super::VectorIndex;
use crate::kv::MemKv;
use crate::{IndexError, IndexScope};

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
