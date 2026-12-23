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
fn filtered_exact_scan_resolves_all_document_ids_in_one_scan() {
    use crate::kv::{KvEntry, KvRead};
    use std::cell::Cell;

    #[derive(Default)]
    struct CountingKv {
        inner: MemKv,
        gets: Cell<usize>,
        scans: Cell<usize>,
    }
    impl KvRead for CountingKv {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            self.gets.set(self.gets.get() + 1);
            self.inner.get(key)
        }
        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
            self.scans.set(self.scans.get() + 1);
            self.inner.scan_prefix(prefix)
        }
    }

    let mut kv = CountingKv::default();
    let idx = test_vec_index(DistanceMetric::Cosine);
    for i in (0..EXACT_SCAN_THRESHOLD).rev() {
        idx.upsert_vector(&mut kv.inner, &format!("d{i:03}"), &[1.0, 0.0])
            .unwrap();
    }
    let mut checked = 0;
    let hits = idx
        .search_vectors_filtered(&kv, &[1.0, 0.0], 2, |id| {
            checked += 1;
            Ok(id != "d000")
        })
        .unwrap();
    assert_eq!(checked, EXACT_SCAN_THRESHOLD);
    assert_eq!([&hits[0].doc_id, &hits[1].doc_id], ["d001", "d002"]);
    // One vmeta get and one ordered scan each for vvec and vdoc.
    assert_eq!((kv.gets.get(), kv.scans.get()), (1, 2));
}

#[test]
fn filtered_exact_scan_never_substitutes_a_different_document_for_a_missing_id() {
    use crate::kv::KvWrite;

    let idx = test_vec_index(DistanceMetric::Cosine);
    let mut kv = MemKv::new();
    for id in ["hidden", "removed", "visible", "later"] {
        idx.upsert_vector(&mut kv, id, &[1.0, 0.0]).unwrap();
    }
    idx.delete_vector(&mut kv, "removed").unwrap();
    let mut keys = KeyScratch::new(idx.scope());
    // An orphan mapping in the gap is never decoded. A rejected vector's
    // distance error must remain deferred until after its predicate.
    kv.put(keys.vdoc_key(2).to_vec(), vec![0xff]).unwrap();
    kv.put(keys.vvec_key(1).to_vec(), Vec::new()).unwrap();
    let search =
        |kv: &MemKv| idx.search_vectors_filtered(kv, &[1.0, 0.0], 2, |id| Ok(id != "hidden"));
    let hits = search(&kv).unwrap();
    assert_eq!([&hits[0].doc_id, &hits[1].doc_id], ["later", "visible"]);

    kv.put(keys.vdoc_key(3).to_vec(), vec![0xff]).unwrap();
    assert!(
        matches!(search(&kv), Err(IndexError::Codec(e)) if e.contains("non-UTF8 vdoc for id 3"))
    );
    kv.delete(keys.vdoc_key(3)).unwrap();
    let mut other = KeyScratch::new(&IndexScope::for_tenant("other", "vecs").unwrap());
    kv.put(other.vdoc_key(3).to_vec(), b"private".to_vec())
        .unwrap();
    assert_eq!(
        search(&kv),
        Err(IndexError::Codec(
            "missing vdoc entry for internal vector id 3".into()
        ))
    );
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

#[test]
fn extreme_magnitude_vectors_avoid_nan_inf_and_false_distances() {
    let encode_raw_fp32 = |v: &[f32]| -> Vec<u8> {
        let mut out = Vec::with_capacity(v.len() * 4);
        for &x in v {
            out.extend_from_slice(&x.to_le_bytes());
        }
        out
    };

    for scale in [1e20_f32, 1e-25_f32] {
        let same = [scale, scale];
        let ortho = [scale, -scale];
        let opp = [-scale, -scale];
        let norm_same = l2_norm(&same);
        let norm_ortho = l2_norm(&ortho);
        let norm_opp = l2_norm(&opp);
        assert!(norm_same.is_finite() && norm_same > 0.0);

        // FP32 cosine_distance
        let d_same = cosine_distance(&same, norm_same, &same, norm_same);
        let d_ortho = cosine_distance(&same, norm_same, &ortho, norm_ortho);
        let d_opp = cosine_distance(&same, norm_same, &opp, norm_opp);
        assert!(
            d_same.is_finite() && d_same.abs() < 1e-5,
            "scale={scale} d_same={d_same}"
        );
        assert!(
            d_ortho.is_finite() && (d_ortho - 1.0).abs() < 1e-5,
            "scale={scale} d_ortho={d_ortho}"
        );
        assert!(
            d_opp.is_finite() && (d_opp - 2.0).abs() < 1e-5,
            "scale={scale} d_opp={d_opp}"
        );

        // FP32 L2 (self-distance must be finite 0.0)
        let l2_self = l2_squared(&same, &same);
        assert_eq!(l2_self, 0.0);

        // Raw FP32 bytes path
        let qv = QueryVector::new(&same);
        assert!(qv.norm.is_finite() && qv.norm > 0.0);
        let raw_same = encode_raw_fp32(&same);
        let raw_ortho = encode_raw_fp32(&ortho);
        let raw_opp = encode_raw_fp32(&opp);
        let raw_cos_same =
            distance_from_fp32_bytes(DistanceMetric::Cosine, &qv, norm_same, &raw_same).unwrap();
        let raw_cos_ortho =
            distance_from_fp32_bytes(DistanceMetric::Cosine, &qv, norm_ortho, &raw_ortho).unwrap();
        let raw_cos_opp =
            distance_from_fp32_bytes(DistanceMetric::Cosine, &qv, norm_opp, &raw_opp).unwrap();
        assert!(raw_cos_same.is_finite() && raw_cos_same.abs() < 1e-5);
        assert!(raw_cos_ortho.is_finite() && (raw_cos_ortho - 1.0).abs() < 1e-5);
        assert!(raw_cos_opp.is_finite() && (raw_cos_opp - 2.0).abs() < 1e-5);
        let raw_l2_self =
            distance_from_fp32_bytes(DistanceMetric::L2, &qv, norm_same, &raw_same).unwrap();
        assert_eq!(raw_l2_self, 0.0);

        // SQ8 cosine and L2
        let q_same = QuantizedVector::encode(&same).unwrap();
        let q_ortho = QuantizedVector::encode(&ortho).unwrap();
        let q_opp = QuantizedVector::encode(&opp).unwrap();
        let p_same = Sq8Params {
            min_val: q_same.min_val,
            scale: q_same.scale,
            norm: q_same.norm,
        };
        let p_ortho = Sq8Params {
            min_val: q_ortho.min_val,
            scale: q_ortho.scale,
            norm: q_ortho.norm,
        };
        let p_opp = Sq8Params {
            min_val: q_opp.min_val,
            scale: q_opp.scale,
            norm: q_opp.norm,
        };
        let sq8_cos_same = sq8_distance(DistanceMetric::Cosine, &qv, p_same, &q_same.codes);
        let sq8_cos_ortho = sq8_distance(DistanceMetric::Cosine, &qv, p_ortho, &q_ortho.codes);
        let sq8_cos_opp = sq8_distance(DistanceMetric::Cosine, &qv, p_opp, &q_opp.codes);
        assert!(
            sq8_cos_same.is_finite() && sq8_cos_same.abs() < 1e-5,
            "scale={scale} sq8_cos_same={sq8_cos_same}"
        );
        assert!(
            sq8_cos_ortho.is_finite() && (sq8_cos_ortho - 1.0).abs() < 1e-5,
            "scale={scale} sq8_cos_ortho={sq8_cos_ortho}"
        );
        assert!(
            sq8_cos_opp.is_finite() && (sq8_cos_opp - 2.0).abs() < 1e-5,
            "scale={scale} sq8_cos_opp={sq8_cos_opp}"
        );
        let sq8_l2_self = sq8_distance(DistanceMetric::L2, &qv, p_same, &q_same.codes);
        assert!(
            sq8_l2_self.is_finite() && sq8_l2_self >= 0.0,
            "scale={scale} sq8_l2_self={sq8_l2_self}"
        );

        // End-to-end index search for both FP32 and SQ8 under Cosine and L2
        for quantization in [VectorQuantization::Fp32, VectorQuantization::Sq8] {
            for metric in [DistanceMetric::Cosine, DistanceMetric::L2] {
                let mut kv = MemKv::new();
                let idx = VectorIndex::with_quantization(
                    IndexScope::for_tenant("acme", "extreme").unwrap(),
                    metric,
                    quantization,
                );
                idx.upsert_vector(&mut kv, "same", &same).unwrap();
                idx.upsert_vector(&mut kv, "ortho", &ortho).unwrap();
                idx.upsert_vector(&mut kv, "opp", &opp).unwrap();
                let hits = idx.search_vectors(&kv, &same, 3).unwrap();
                assert_eq!(hits.len(), 3);
                assert!(hits
                    .iter()
                    .all(|h| !h.score.is_nan() && !h.distance.is_nan()));
                if metric == DistanceMetric::Cosine {
                    assert_eq!(hits[0].doc_id, "same");
                    assert_eq!(hits[1].doc_id, "ortho");
                    assert_eq!(hits[2].doc_id, "opp");
                    assert!(hits[0].distance.abs() < 1e-5);
                    assert!((hits[1].distance - 1.0).abs() < 1e-5);
                    assert!((hits[2].distance - 2.0).abs() < 1e-5);
                } else if scale >= 1.0 {
                    // For [1e20, 1e20] under L2, self-distance is finite (never NaN/Inf)
                    // so `same` ranks strictly ahead of `ortho`/`opp`.
                    assert_eq!(hits[0].doc_id, "same");
                    assert!(hits[0].distance.is_finite());
                } else {
                    // For [1e-25, 1e-25] under L2, squared distances (~1e-50) underflow f32
                    // cleanly to 0.0 without NaN or Inf.
                    assert!(hits
                        .iter()
                        .all(|h| h.distance.is_finite() && h.distance == 0.0));
                }
            }
        }
    }
}
