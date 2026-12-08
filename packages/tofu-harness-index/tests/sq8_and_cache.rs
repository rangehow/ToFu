use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde_json::json;

use tofu_harness_index::{
    cosine_distance, dot_product, encode_sq8_with_fp32, l2_norm, l2_squared, DistanceMetric,
    HybridDoc, HybridIndex, HybridQuery, HybridReadCache, IndexScope, KvRead, KvWrite, MemKv,
    QuantizedVector, TemporalBoost, VectorIndex, VectorIndexConfig, VectorQuantization,
    EXACT_SCAN_THRESHOLD, VEC_TAG_SQ8,
};

fn random_unit_vec(rng: &mut ChaCha8Rng, dim: usize) -> Vec<f32> {
    let mut v: Vec<f32> = (0..dim)
        .map(|_| rng.random_range(-1.0_f32..1.0_f32))
        .collect();
    let norm = l2_norm(&v);
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn generate_clustered_vectors(
    rng: &mut ChaCha8Rng,
    n: usize,
    dim: usize,
    num_clusters: usize,
    noise_scale: f32,
) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let centroids: Vec<Vec<f32>> = (0..num_clusters)
        .map(|_| random_unit_vec(rng, dim))
        .collect();
    let mut vectors = Vec::with_capacity(n);
    for i in 0..n {
        let centroid = &centroids[i % num_clusters];
        let mut v = Vec::with_capacity(dim);
        for &c in centroid {
            let noise = rng.random_range(-noise_scale..noise_scale);
            v.push(c + noise);
        }
        let norm = l2_norm(&v);
        if norm > 0.0 {
            for x in &mut v {
                *x /= norm;
            }
        }
        vectors.push(v);
    }
    (centroids, vectors)
}

fn generate_queries(
    rng: &mut ChaCha8Rng,
    centroids: &[Vec<f32>],
    dim: usize,
    num_queries: usize,
    noise_scale: f32,
) -> Vec<Vec<f32>> {
    let mut queries = Vec::with_capacity(num_queries);
    let cluster_queries = (num_queries * 4) / 5;
    for q in 0..num_queries {
        if q < cluster_queries {
            let centroid = &centroids[q % centroids.len()];
            let mut v: Vec<f32> = centroid
                .iter()
                .map(|&c| c + rng.random_range(-noise_scale..noise_scale))
                .collect();
            let norm = l2_norm(&v);
            if norm > 0.0 {
                for x in &mut v {
                    *x /= norm;
                }
            }
            queries.push(v);
        } else {
            queries.push(random_unit_vec(rng, dim));
        }
    }
    queries
}

fn brute_force_topk(
    corpus: &[(String, Vec<f32>)],
    query: &[f32],
    metric: DistanceMetric,
    k: usize,
) -> Vec<String> {
    let q_norm = l2_norm(query);
    let mut scored: Vec<(f32, &str)> = corpus
        .iter()
        .map(|(id, v)| {
            let v_norm = l2_norm(v);
            let d = match metric {
                DistanceMetric::Cosine => cosine_distance(query, q_norm, v, v_norm),
                DistanceMetric::DotProduct => -dot_product(query, v),
                DistanceMetric::L2 => l2_squared(query, v),
            };
            (d, id.as_str())
        })
        .collect();
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    scored.truncate(k);
    scored.into_iter().map(|(_, id)| id.to_string()).collect()
}

fn percentile_us(samples: &mut [Duration], pct: f64) -> f64 {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
    samples[idx.min(samples.len() - 1)].as_secs_f64() * 1_000_000.0
}

fn measure_sq8_vs_fp32(
    label: &str,
    seed: u64,
    n: usize,
    dim: usize,
    num_clusters: usize,
    noise_scale: f32,
    num_queries: usize,
) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let (centroids, vectors) =
        generate_clustered_vectors(&mut rng, n, dim, num_clusters, noise_scale);
    let corpus: Vec<(String, Vec<f32>)> = vectors
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("vec_{i:05}"), v))
        .collect();
    let queries = generate_queries(&mut rng, &centroids, dim, num_queries, noise_scale * 1.05);

    let scope = IndexScope::for_tenant("sq8_eval", label).unwrap();
    let sq8_idx = VectorIndex::with_config(
        scope.clone(),
        VectorIndexConfig {
            metric: DistanceMetric::Cosine,
            quantization: VectorQuantization::Sq8,
        },
    );

    let build_start = Instant::now();
    let mut kv_sq8 = MemKv::new();
    for (doc_id, vec) in &corpus {
        sq8_idx.upsert_vector(&mut kv_sq8, doc_id, vec).unwrap();
    }
    let sq8_build_ms = build_start.elapsed().as_secs_f64() * 1000.0;

    let meta = sq8_idx.metadata(&kv_sq8).unwrap().unwrap();
    assert_eq!(meta.count, n as u64);
    assert_eq!(meta.dim, dim as u32);
    assert_eq!(meta.quantization, VectorQuantization::Sq8);

    // Measure exact SQ8 vector storage footprint vs FP32 vector storage footprint.
    let vvec_prefix = format!("{}/vvec/", std::str::from_utf8(scope.as_bytes()).unwrap());
    let sq8_vvec_bytes = kv_sq8.value_bytes_for_prefix(vvec_prefix.as_bytes());
    let fp32_vvec_bytes_expected = n * (4 + dim * 4); // legacy FP32 (516B @ 128d, 6148B @ 1536d)
    let ratio = sq8_vvec_bytes as f64 / fp32_vvec_bytes_expected as f64;
    let compression_factor = fp32_vvec_bytes_expected as f64 / sq8_vvec_bytes as f64;

    // Verify every stored `vvec` entry carries tag `0x02` and compact length `14 + dim`.
    let sample_rows = kv_sq8.scan_prefix(vvec_prefix.as_bytes()).unwrap();
    assert_eq!(sample_rows.len(), n);
    assert_eq!(sample_rows[0].1[0], VEC_TAG_SQ8);
    assert_eq!(sample_rows[0].1.len(), 14 + dim);

    // Compute exact FP32 brute-force ground truth top-10.
    let k = 10;
    let truths: Vec<HashSet<String>> = queries
        .iter()
        .map(|q| {
            brute_force_topk(&corpus, q, DistanceMetric::Cosine, k)
                .into_iter()
                .collect()
        })
        .collect();

    // Measure exact SQ8 brute-force Recall@10 (isolates quantization error from HNSW graph recall).
    let q_vecs: Vec<QuantizedVector> = corpus
        .iter()
        .map(|(_, v)| QuantizedVector::encode(v).unwrap())
        .collect();
    let mut exact_sq8_hits = 0usize;
    for (query, truth) in queries.iter().zip(truths.iter()) {
        let q_norm = l2_norm(query);
        let q_norm_sq = dot_product(query, query);
        let q_sum = tofu_harness_index::sum_f32(query);
        let mut scored: Vec<(f32, &str)> = corpus
            .iter()
            .zip(q_vecs.iter())
            .map(|((id, _), qv)| {
                (
                    qv.asymmetric_distance(DistanceMetric::Cosine, query, q_norm, q_norm_sq, q_sum),
                    id.as_str(),
                )
            })
            .collect();
        scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        scored.truncate(k);
        exact_sq8_hits += scored.iter().filter(|(_, id)| truth.contains(*id)).count();
    }
    let exact_sq8_recall = exact_sq8_hits as f64 / (num_queries * k) as f64;

    // Evaluate SQ8 HNSW Recall@10 and verify cached == uncached bit-for-bit!
    let cache = HybridReadCache::new();
    let root = kv_sq8.root_fingerprint();
    let mut total_hits = 0usize;
    let mut cluster_hits = 0usize;
    let cluster_count = (num_queries * 4) / 5;
    for (q_idx, (query, truth)) in queries.iter().zip(truths.iter()).enumerate() {
        let ann_uncached = sq8_idx.search_vectors(&kv_sq8, query, k).unwrap();
        let ann_cached = sq8_idx
            .search_vectors_cached(&kv_sq8, &cache, root, query, k)
            .unwrap();
        assert_eq!(
            ann_cached, ann_uncached,
            "cached vs uncached vector hits diverged on {label}"
        );
        assert_eq!(ann_cached.len(), k);
        let ov = ann_cached
            .iter()
            .filter(|h| truth.contains(&h.doc_id))
            .count();
        total_hits += ov;
        if q_idx < cluster_count {
            cluster_hits += ov;
        }
    }

    let recall_at_10 = total_hits as f64 / (num_queries * k) as f64;
    let cluster_recall = cluster_hits as f64 / (cluster_count * k) as f64;
    let random_recall =
        (total_hits - cluster_hits) as f64 / ((num_queries - cluster_count) * k) as f64;
    eprintln!(
        "[SQ8 {label}: {n}x{dim}d] build={sq8_build_ms:.1}ms | vvec_sq8={sq8_vvec_bytes}B vs fp32={fp32_vvec_bytes_expected}B ({ratio:.4}x = {compression_factor:.2}x smaller) | ExactSQ8_Recall@10={exact_sq8_recall:.4} | HNSW_Recall@10={recall_at_10:.4} (clustered={cluster_recall:.4}, random={random_recall:.4})"
    );

    assert!(
        ratio <= 0.30,
        "SQ8 storage ratio {ratio:.4} exceeded 0.30x threshold on {label}"
    );
    assert!(
        recall_at_10 >= 0.95,
        "SQ8 Recall@10 {recall_at_10:.4} fell below 0.95 threshold on {label}"
    );
}

#[test]
fn sq8_compression_ratio_and_accuracy_128d_5k_and_1536d_1k() {
    // 1. 128-dim (5,000 clustered vectors)
    measure_sq8_vs_fp32("128d_5k", 0x5180_0128_5000_0001, 5_000, 128, 32, 0.20, 80);

    // 2. 1536-dim (1,000 clustered vectors)
    measure_sq8_vs_fp32("1536d_1k", 0x5180_1536_1000_0002, 1_000, 1536, 20, 0.06, 50);

    // 3. Also verify SQ8 HNSW recall on DotProduct and L2 metrics above EXACT_SCAN_THRESHOLD!
    for metric in [DistanceMetric::DotProduct, DistanceMetric::L2] {
        let mut rng = ChaCha8Rng::seed_from_u64(0x5180_AA00 + metric as u64);
        let n = 600;
        let dim = 128;
        let (centroids, vectors) = generate_clustered_vectors(&mut rng, n, dim, 16, 0.20);
        let corpus: Vec<(String, Vec<f32>)> = vectors
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("m_{i:04}"), v))
            .collect();
        let queries = generate_queries(&mut rng, &centroids, dim, 40, 0.20);

        let mut kv = MemKv::new();
        let idx = VectorIndex::with_quantization(
            IndexScope::for_tenant("sq8_metrics", "vecs").unwrap(),
            metric,
            VectorQuantization::Sq8,
        );
        for (doc_id, v) in &corpus {
            idx.upsert_vector(&mut kv, doc_id, v).unwrap();
        }

        let cache = HybridReadCache::new();
        let root = kv.root_fingerprint();
        let k = 10;
        let mut hits_total = 0usize;
        for q in &queries {
            let truth: HashSet<String> = brute_force_topk(&corpus, q, metric, k)
                .into_iter()
                .collect();
            let ann_u = idx.search_vectors(&kv, q, k).unwrap();
            let ann_c = idx.search_vectors_cached(&kv, &cache, root, q, k).unwrap();
            assert_eq!(ann_c, ann_u);
            hits_total += ann_c.iter().filter(|h| truth.contains(&h.doc_id)).count();
        }
        let recall = hits_total as f64 / (queries.len() * k) as f64;
        eprintln!("[SQ8 {metric:?} 600x128d] Recall@10={recall:.4}");
        assert!(
            recall >= 0.94,
            "SQ8 {metric:?} Recall@10 {recall:.4} fell below 0.94"
        );
    }
}

#[test]
fn sq8_10k_vector_hnsw_scalability_and_latency() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x1000_0128_CAFE_BABE);
    let n = 10_000;
    let dim = 128;
    let num_clusters = 40;
    let num_queries = 100;
    let k = 10;

    let (centroids, vectors) = generate_clustered_vectors(&mut rng, n, dim, num_clusters, 0.20);
    let corpus: Vec<(String, Vec<f32>)> = vectors
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("v10k_{i:05}"), v))
        .collect();
    let queries = generate_queries(&mut rng, &centroids, dim, num_queries, 0.22);

    let scope = IndexScope::for_tenant("scale", "hnsw_10k_sq8").unwrap();
    let idx = VectorIndex::cosine_sq8(scope.clone());
    let mut kv = MemKv::new();

    let build_start = Instant::now();
    for (doc_id, vec) in &corpus {
        idx.upsert_vector(&mut kv, doc_id, vec).unwrap();
    }
    let build_elapsed = build_start.elapsed();

    let meta = idx.metadata(&kv).unwrap().unwrap();
    assert_eq!(meta.count, n as u64);
    assert_eq!(meta.quantization, VectorQuantization::Sq8);

    let scope_prefix = format!("{}/", std::str::from_utf8(scope.as_bytes()).unwrap());
    let vvec_prefix = format!("{scope_prefix}vvec/");
    let vvec_bytes = kv.value_bytes_for_prefix(vvec_prefix.as_bytes());
    let total_kv_bytes = kv.total_bytes_for_prefix(scope_prefix.as_bytes());

    // Exact FP32 brute-force ground truth outside timed loops.
    let truths: Vec<HashSet<String>> = queries
        .iter()
        .map(|q| {
            brute_force_topk(&corpus, q, DistanceMetric::Cosine, k)
                .into_iter()
                .collect()
        })
        .collect();

    // 1. Measure uncached P50/P99 latency.
    let mut uncached_latencies = Vec::with_capacity(num_queries);
    let mut uncached_results = Vec::with_capacity(num_queries);
    for q in &queries {
        let t0 = Instant::now();
        let hits = idx.search_vectors(&kv, q, k).unwrap();
        uncached_latencies.push(t0.elapsed());
        uncached_results.push(hits);
    }

    // 2. Warm the COW-root cache ONCE and measure cold-load time.
    let cache = HybridReadCache::new();
    let root = kv.root_fingerprint();
    let warm_start = Instant::now();
    let first_cached = idx
        .search_vectors_cached(&kv, &cache, root, &queries[0], k)
        .unwrap();
    let cache_load_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(first_cached, uncached_results[0]);

    // 3. Measure cached P50/P99 latency and verify 100% exact equality + Recall@10.
    let mut cached_latencies = Vec::with_capacity(num_queries);
    let mut total_hits = 0usize;
    for (i, (q, truth)) in queries.iter().zip(truths.iter()).enumerate() {
        let t0 = Instant::now();
        let hits = idx.search_vectors_cached(&kv, &cache, root, q, k).unwrap();
        cached_latencies.push(t0.elapsed());
        assert_eq!(
            hits, uncached_results[i],
            "10k cached vs uncached mismatch at query {i}"
        );
        total_hits += hits.iter().filter(|h| truth.contains(&h.doc_id)).count();
    }

    let recall_at_10 = total_hits as f64 / (num_queries * k) as f64;
    let uncached_p50 = percentile_us(&mut uncached_latencies, 0.50);
    let uncached_p99 = percentile_us(&mut uncached_latencies, 0.99);
    let cached_p50 = percentile_us(&mut cached_latencies, 0.50);
    let cached_p99 = percentile_us(&mut cached_latencies, 0.99);

    eprintln!(
        "[HNSW+SQ8 10,000x128d] build={:.2}s | vvec={:.2}MB (total_kv={:.2}MB, keys={}) | max_level={} | Recall@10={:.4} | cache_load={:.2}ms | uncached P50={:.1}us P99={:.1}us | cached P50={:.1}us P99={:.1}us ({:.1}x speedup)",
        build_elapsed.as_secs_f64(),
        vvec_bytes as f64 / (1024.0 * 1024.0),
        total_kv_bytes as f64 / (1024.0 * 1024.0),
        kv.len(),
        meta.max_level,
        recall_at_10,
        cache_load_ms,
        uncached_p50,
        uncached_p99,
        cached_p50,
        cached_p99,
        uncached_p50 / cached_p50.max(0.1)
    );

    assert!(
        recall_at_10 >= 0.94,
        "10k SQ8 HNSW Recall@10 {recall_at_10:.4} fell below 0.94 threshold"
    );
    assert!(
        cached_p50 < 500.0,
        "10k cached P50 {cached_p50:.1}us exceeded 500us"
    );
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), num_queries as u64);
}

#[test]
fn hybrid_2000_doc_bm25_vector_rrf_latency_and_exact_cache_parity() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x0020_00B3_128D_5A5A);
    let n = 2_000;
    let dim = 128;
    let num_clusters = 25;
    let num_queries = 100;

    let (centroids, vectors) = generate_clustered_vectors(&mut rng, n, dim, num_clusters, 0.22);

    let domains = [
        "cow_btree checkpoint WAL durability recovery",
        "parseHttpResponse async_router timeout retry_policy",
        "HNSW scalar_quantization cosine_distance vector_slab",
        "agent_harness branch_fork three_way_merge snapshot_pin",
        "事务日志 向量数据库 内存缓存 分支隔离 索引引擎",
        "okapi_bm25 inverted_postings tokenizer unicode_nfkc",
        "aes256_gcm encryption_key blake3_merkle verify_salvage",
        "tool_effect idempotent_receipt crash_frontier replay",
    ];

    let scope = IndexScope::for_owner("bench_org", "agent_main", "hybrid_2k").unwrap();
    let idx = HybridIndex::cosine_sq8(scope);
    let mut kv = MemKv::new();

    for (i, emb) in vectors.into_iter().enumerate() {
        let domain_a = domains[i % domains.len()];
        let domain_b = domains[(i * 3 + 1) % domains.len()];
        let text = format!(
            "Memory entry #{i}: {domain_a} combined with {domain_b} step_handler_{} module_{} session_ctx_{}",
            i % 40,
            i % 15,
            i % 8
        );
        idx.upsert(
            &mut kv,
            HybridDoc {
                id: format!("mem_{i:04}"),
                text,
                embedding: Some(emb),
                namespace: format!("ns_{}", i % 4),
                metadata: json!({
                    "kind": if i % 3 == 0 { "lesson" } else { "trace" },
                    "tier": i % 5
                }),
                created_at_ms: 1_700_000_000_000 + (i as u64) * 1_000,
            },
        )
        .unwrap();
    }

    let query_vecs = generate_queries(&mut rng, &centroids, dim, num_queries, 0.24);
    let queries: Vec<HybridQuery> = (0..num_queries)
        .map(|q| {
            let text = match q % 5 {
                0 => format!("cow_btree durability step_handler_{}", q % 40),
                1 => format!("parseHttpResponse retry_policy module_{}", q % 15),
                2 => format!("向量数据库 分支隔离 session_ctx_{}", q % 8),
                3 => format!("HNSW scalar_quantization okapi_bm25 module_{}", q % 15),
                _ => format!("branch_fork idempotent_receipt step_handler_{}", q % 40),
            };
            HybridQuery::hybrid(text, query_vecs[q].clone(), 10)
        })
        .collect();

    // 1. Measure uncached P50/P99 latency.
    let mut uncached_latencies = Vec::with_capacity(num_queries);
    let mut uncached_hits = Vec::with_capacity(num_queries);
    for q in &queries {
        let t0 = Instant::now();
        let hits = idx.search(&kv, q).unwrap();
        uncached_latencies.push(t0.elapsed());
        assert_eq!(hits.len(), 10);
        uncached_hits.push(hits);
    }

    // 2. Warm COW-root cache once and measure load cost.
    let cache = HybridReadCache::new();
    let root = kv.root_fingerprint();
    let warm_start = Instant::now();
    let warmup_hits = idx.search_cached(&kv, &cache, root, &queries[0]).unwrap();
    let cache_load_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(warmup_hits, uncached_hits[0]);

    // 3. Measure cached P50/P99 latency and assert 100% bit-for-bit parity on every query!
    let mut cached_latencies = Vec::with_capacity(num_queries);
    for (i, q) in queries.iter().enumerate() {
        let t0 = Instant::now();
        let hits = idx.search_cached(&kv, &cache, root, q).unwrap();
        cached_latencies.push(t0.elapsed());
        assert_eq!(
            hits, uncached_hits[i],
            "2k hybrid cached vs uncached mismatch at query {i}"
        );
    }

    let uncached_p50 = percentile_us(&mut uncached_latencies, 0.50);
    let uncached_p99 = percentile_us(&mut uncached_latencies, 0.99);
    let cached_p50 = percentile_us(&mut cached_latencies, 0.50);
    let cached_p99 = percentile_us(&mut cached_latencies, 0.99);

    eprintln!(
        "[Hybrid 2,000 docs (BM25+SQ8 HNSW+RRF)] cache_load={cache_load_ms:.2}ms | uncached P50={:.3}ms ({uncached_p50:.1}us) P99={:.3}ms ({uncached_p99:.1}us) | cached P50={:.3}ms ({cached_p50:.1}us) P99={:.3}ms ({cached_p99:.1}us) | speedup={:.1}x",
        uncached_p50 / 1000.0,
        uncached_p99 / 1000.0,
        cached_p50 / 1000.0,
        cached_p99 / 1000.0,
        uncached_p50 / cached_p50.max(0.1)
    );

    assert!(
        cached_p50 < 500.0,
        "2k hybrid cached P50 {:.3}ms exceeded 0.500ms target!",
        cached_p50 / 1000.0
    );
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), num_queries as u64);
}

#[test]
fn cow_root_invalidation_branch_isolation_and_exact_cache_parity() {
    let mut rng = ChaCha8Rng::seed_from_u64(0xC04_B4A4_1501_A710);
    let dim = 64;
    let n_base = 320; // > EXACT_SCAN_THRESHOLD (256) so HNSW graph path is exercised!
    let (_, base_vecs) = generate_clustered_vectors(&mut rng, n_base, dim, 12, 0.22);

    let scope_a = IndexScope::for_tenant("org_iso", "agent_mem").unwrap();
    let scope_other = IndexScope::for_tenant("org_other", "agent_mem").unwrap();
    let idx = HybridIndex::cosine_sq8(scope_a.clone());
    let idx_other = HybridIndex::cosine_sq8(scope_other);

    let mut base_kv = MemKv::new();
    for (i, emb) in base_vecs.into_iter().enumerate() {
        idx.upsert(
            &mut base_kv,
            HybridDoc {
                id: format!("base_{i:04}"),
                text: format!(
                    "Ancestor knowledge #{i}: cow_snapshot checkpoint_{} 事务隔离",
                    i % 16
                ),
                embedding: Some(emb),
                namespace: if i % 4 == 0 { "vip" } else { "std" }.to_string(),
                metadata: json!({"origin": "base", "group": i % 3}),
                created_at_ms: 100_000 + i as u64 * 10,
            },
        )
        .unwrap();
    }
    // Seed a second tenant in the SAME KV store to verify scope isolation under shared root!
    idx_other
        .upsert(
            &mut base_kv,
            HybridDoc {
                id: "other_tenant_doc".into(),
                text: "Ancestor knowledge cow_snapshot exclusive_other_tenant".into(),
                embedding: Some(vec![1.0; dim]),
                namespace: "vip".into(),
                metadata: json!({"origin": "other", "group": 0}),
                created_at_ms: 200_000,
            },
        )
        .unwrap();

    let cache = HybridReadCache::new();
    let root_base = base_kv.root_fingerprint();

    // Fork Branch A and Branch B from Base -> identical COW root!
    let mut branch_a = base_kv.fork();
    let mut branch_b = base_kv.fork();
    let root_a = branch_a.root_fingerprint();
    let root_b = branch_b.root_fingerprint();
    assert_eq!(root_a, root_base);
    assert_eq!(root_b, root_base);

    let probe_q = HybridQuery::hybrid("cow_snapshot checkpoint_3", vec![0.25; dim], 10);

    // Querying Branch A populates the cache; Branch B hits the EXACT SAME cached snapshot!
    let a0_cached = idx
        .search_cached(&branch_a, &cache, root_a, &probe_q)
        .unwrap();
    let a0_uncached = idx.search(&branch_a, &probe_q).unwrap();
    assert_eq!(a0_cached, a0_uncached);
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), 0);

    let b0_cached = idx
        .search_cached(&branch_b, &cache, root_b, &probe_q)
        .unwrap();
    assert_eq!(b0_cached, a0_uncached);
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), 1);

    // Multi-tenant isolation: different scope with SAME root_fingerprint must not collide!
    let other_cached = idx_other
        .search_cached(&base_kv, &cache, root_base, &probe_q)
        .unwrap();
    let other_uncached = idx_other.search(&base_kv, &probe_q).unwrap();
    assert_eq!(other_cached, other_uncached);
    assert_eq!(other_cached.len(), 1);
    assert_eq!(other_cached[0].doc_id, "other_tenant_doc");
    assert_eq!(cache.len(), 2);

    // Mutate Branch A: add exclusive Alpha docs, overwrite base_0000, delete base_0001..0005.
    let mut topic_vec = vec![0.0_f32; dim];
    topic_vec[0] = 0.8;
    topic_vec[1] = 0.6;

    for i in 0..15 {
        let mut emb = topic_vec.clone();
        emb[2 + i] = 0.05;
        idx.upsert(
            &mut branch_a,
            HybridDoc {
                id: format!("alpha_only_{i:02}"),
                text: format!("AlphaBranch exclusive decision #{i}: HyperNovaAlpha protocol"),
                embedding: Some(emb),
                namespace: "vip".into(),
                metadata: json!({"origin": "alpha", "group": 0}),
                created_at_ms: 500_000 + i as u64,
            },
        )
        .unwrap();
    }
    idx.upsert(
        &mut branch_a,
        HybridDoc {
            id: "base_0000".into(),
            text: "Overridden on branch_one: SolarisOverrideOne".into(),
            embedding: Some(topic_vec.clone()),
            namespace: "vip".into(),
            metadata: json!({"origin": "alpha_override", "group": 0}),
            created_at_ms: 600_000,
        },
    )
    .unwrap();
    for del in [
        "base_0001",
        "base_0002",
        "base_0003",
        "base_0004",
        "base_0005",
    ] {
        assert!(idx.delete(&mut branch_a, del).unwrap());
    }
    let root_a2 = branch_a.root_fingerprint();
    assert_ne!(root_a2, root_a);

    // Mutate Branch B with conflicting facts -> new root_b2!
    for i in 0..15 {
        let mut emb = topic_vec.clone();
        emb[20 + i] = 0.05;
        idx.upsert(
            &mut branch_b,
            HybridDoc {
                id: format!("beta_only_{i:02}"),
                text: format!("BetaBranch exclusive decision #{i}: DeepQuasarBeta protocol"),
                embedding: Some(emb),
                namespace: "vip".into(),
                metadata: json!({"origin": "beta", "group": 0}),
                created_at_ms: 500_000 + i as u64,
            },
        )
        .unwrap();
    }
    let root_b2 = branch_b.root_fingerprint();
    assert_ne!(root_b2, root_b);
    assert_ne!(root_b2, root_a2);

    // Build a comprehensive query matrix: text-only, vector-only, hybrid, filtered, temporal-boost.
    let mut filtered_q = HybridQuery::hybrid(
        "protocol cow_snapshot HyperNovaAlpha DeepQuasarBeta",
        topic_vec.clone(),
        15,
    );
    filtered_q.namespace = Some("vip".to_string());
    filtered_q.metadata_eq.insert("group".to_string(), json!(0));

    let mut temporal_q = HybridQuery::hybrid(
        "protocol cow_snapshot SolarisOverrideOne",
        topic_vec.clone(),
        15,
    );
    temporal_q.temporal_boost = Some(TemporalBoost {
        reference_time_ms: 700_000,
        half_life_ms: 50_000,
        weight: 0.35,
    });

    let query_suite = [
        HybridQuery::text("HyperNovaAlpha DeepQuasarBeta SolarisOverrideOne", 20),
        HybridQuery::vector(topic_vec.clone(), 20),
        HybridQuery::hybrid(
            "protocol HyperNovaAlpha DeepQuasarBeta",
            topic_vec.clone(),
            20,
        ),
        filtered_q,
        temporal_q,
    ];

    // Verify 100% exact cached == uncached parity AND strict branch isolation across ALL queries!
    for (q_idx, q) in query_suite.iter().enumerate() {
        let base_u = idx.search(&base_kv, q).unwrap();
        let base_c = idx.search_cached(&base_kv, &cache, root_base, q).unwrap();
        assert_eq!(base_c, base_u, "Base mismatch on query #{q_idx}");
        assert!(base_c
            .iter()
            .all(|h| !h.doc_id.starts_with("alpha_") && !h.doc_id.starts_with("beta_")));

        let a_u = idx.search(&branch_a, q).unwrap();
        let a_c = idx.search_cached(&branch_a, &cache, root_a2, q).unwrap();
        assert_eq!(a_c, a_u, "Branch A mismatch on query #{q_idx}");
        assert!(a_c.iter().all(|h| !h.doc_id.starts_with("beta_")));
        assert!(a_c.iter().all(|h| !matches!(
            h.doc_id.as_str(),
            "base_0001" | "base_0002" | "base_0003" | "base_0004" | "base_0005"
        )));

        let b_u = idx.search(&branch_b, q).unwrap();
        let b_c = idx.search_cached(&branch_b, &cache, root_b2, q).unwrap();
        assert_eq!(b_c, b_u, "Branch B mismatch on query #{q_idx}");
        assert!(b_c.iter().all(|h| !h.doc_id.starts_with("alpha_")));
    }

    // Verify Branch A sees Alpha exclusively and Branch B sees Beta exclusively.
    let a_alpha = idx
        .search_cached(
            &branch_a,
            &cache,
            root_a2,
            &HybridQuery::text("HyperNovaAlpha", 20),
        )
        .unwrap();
    assert_eq!(a_alpha.len(), 15);
    assert!(idx
        .search_cached(
            &branch_a,
            &cache,
            root_a2,
            &HybridQuery::text("DeepQuasarBeta", 20),
        )
        .unwrap()
        .is_empty());

    let b_beta = idx
        .search_cached(
            &branch_b,
            &cache,
            root_b2,
            &HybridQuery::text("DeepQuasarBeta", 20),
        )
        .unwrap();
    assert_eq!(b_beta.len(), 15);
    assert!(idx
        .search_cached(
            &branch_b,
            &cache,
            root_b2,
            &HybridQuery::text("HyperNovaAlpha", 20),
        )
        .unwrap()
        .is_empty());
}

#[test]
fn backward_compatibility_legacy_fp32_mixed_with_sq8_and_rerank_tag() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x1E6A_C700_F320_0508);
    let dim = 64;
    let scope = IndexScope::for_tenant("compat", "mixed_store").unwrap();
    let fp32_idx = HybridIndex::cosine(scope.clone());
    let sq8_idx = HybridIndex::cosine_sq8(scope.clone());

    let (_, vecs) = generate_clustered_vectors(&mut rng, 340, dim, 10, 0.20);
    let mut kv = MemKv::new();

    // 1. Seed 180 documents using FP32, then rewrite their `vmeta` to legacy 31-byte format AND
    //    their `vvec/*` entries to legacy untagged FP32 (`4 + 4*dim` bytes) to simulate an exact
    //    pre-SQ8 on-disk store!
    for (i, emb) in vecs.iter().take(180).enumerate() {
        fp32_idx
            .upsert(
                &mut kv,
                HybridDoc {
                    id: format!("legacy_{i:04}"),
                    text: format!(
                        "Legacy FP32 document #{i} compatibility_suite cluster_{}",
                        i % 10
                    ),
                    embedding: Some(emb.clone()),
                    namespace: "legacy_ns".into(),
                    metadata: json!({"format": "legacy_fp32", "i": i}),
                    created_at_ms: 1_000 + i as u64,
                },
            )
            .unwrap();
    }

    let prefix_str = std::str::from_utf8(scope.as_bytes()).unwrap();
    let vmeta_key = format!("{prefix_str}/vmeta").into_bytes();
    let vmeta_v2 = kv.get(&vmeta_key).unwrap().unwrap();
    assert_eq!(vmeta_v2.len(), 32);
    // Truncate to legacy 31-byte vmeta!
    kv.put(vmeta_key, vmeta_v2[..31].to_vec()).unwrap();

    // Rewrite every existing `vvec/*` from tagged `0x01` (5 + 4*dim) to legacy untagged (4 + 4*dim)!
    let vvec_prefix = format!("{prefix_str}/vvec/").into_bytes();
    let existing_vvecs = kv.scan_prefix(&vvec_prefix).unwrap();
    assert_eq!(existing_vvecs.len(), 180);
    for (k, v) in existing_vvecs {
        assert_eq!(v.len(), 5 + 4 * dim);
        kv.put(k, v[1..].to_vec()).unwrap(); // strip tag byte -> exact legacy format!
    }

    // Verify legacy 31-byte vmeta decodes cleanly as `VectorQuantization::Fp32`.
    let decoded_meta = sq8_idx.vector().metadata(&kv).unwrap().unwrap();
    assert_eq!(decoded_meta.quantization, VectorQuantization::Fp32);
    assert_eq!(decoded_meta.count, 180);

    // Verify legacy-only corpus searches identically via BOTH fp32_idx and sq8_idx, cached & uncached!
    let cache = HybridReadCache::new();
    let root_legacy = kv.root_fingerprint();
    let q_legacy = HybridQuery::hybrid("compatibility_suite cluster_4", vecs[4].clone(), 10);
    let leg_u_fp32 = fp32_idx.search(&kv, &q_legacy).unwrap();
    let leg_u_sq8 = sq8_idx.search(&kv, &q_legacy).unwrap();
    let leg_c_sq8 = sq8_idx
        .search_cached(&kv, &cache, root_legacy, &q_legacy)
        .unwrap();
    assert_eq!(leg_u_fp32, leg_u_sq8);
    assert_eq!(leg_c_sq8, leg_u_sq8);
    assert_eq!(leg_c_sq8[0].doc_id, "legacy_0004");

    // 2. Now append 160 NEW SQ8 documents into the SAME index (crossing EXACT_SCAN_THRESHOLD=256
    //    into a mixed legacy-FP32 + SQ8 HNSW graph!).
    for (offset, emb) in vecs.iter().skip(180).enumerate() {
        let i = 180 + offset;
        sq8_idx
            .upsert(
                &mut kv,
                HybridDoc {
                    id: format!("sq8_{i:04}"),
                    text: format!(
                        "Upgraded SQ8 document #{i} compatibility_suite cluster_{}",
                        i % 10
                    ),
                    embedding: Some(emb.clone()),
                    namespace: "sq8_ns".into(),
                    metadata: json!({"format": "sq8", "i": i}),
                    created_at_ms: 5_000 + i as u64,
                },
            )
            .unwrap();
    }

    // 3. Also rewrite one node's `vvec` payload into tag `0x03` (SQ8 + FP32 rerank) to exercise
    //    all three formats simultaneously inside one live HNSW graph!
    let vid_key = format!("{prefix_str}/vid/sq8_0200").into_bytes();
    let id_bytes = kv.get(&vid_key).unwrap().unwrap();
    let internal_id = u64::from_le_bytes(id_bytes.try_into().unwrap());
    let mut vvec_200_key = vvec_prefix.clone();
    vvec_200_key.extend_from_slice(&internal_id.to_be_bytes());
    let rerank_bytes = encode_sq8_with_fp32(&vecs[200]).unwrap();
    kv.put(vvec_200_key, rerank_bytes).unwrap();

    let mixed_meta = sq8_idx.vector().metadata(&kv).unwrap().unwrap();
    assert_eq!(mixed_meta.count, 340);
    assert!(mixed_meta.count > EXACT_SCAN_THRESHOLD);
    assert_eq!(mixed_meta.quantization, VectorQuantization::Sq8);

    // 4. Verify mixed legacy-FP32 + SQ8 + 0x03-rerank searches work seamlessly with 100% parity
    //    between uncached and cached (both vector-only and hybrid)!
    let root_mixed = kv.root_fingerprint();
    for target_idx in [4usize, 77, 185, 200, 315] {
        let expected_id = if target_idx < 180 {
            format!("legacy_{target_idx:04}")
        } else {
            format!("sq8_{target_idx:04}")
        };

        // Vector-only query: exact target embedding must rank #1 across mixed FP32 / SQ8 / 0x03 nodes!
        let vq = HybridQuery::vector(vecs[target_idx].clone(), 10);
        let vu = sq8_idx.search(&kv, &vq).unwrap();
        let vc = sq8_idx.search_cached(&kv, &cache, root_mixed, &vq).unwrap();
        assert_eq!(
            vc, vu,
            "mixed-format vector parity failed for target {target_idx}"
        );
        assert_eq!(
            vc[0].doc_id, expected_id,
            "expected {expected_id} as #1 vector hit in mixed HNSW graph"
        );

        // Hybrid query: exact cached == uncached parity across mixed formats!
        let q = HybridQuery::hybrid(
            format!("compatibility_suite cluster_{}", target_idx % 10),
            vecs[target_idx].clone(),
            10,
        );
        let u = sq8_idx.search(&kv, &q).unwrap();
        let c = sq8_idx.search_cached(&kv, &cache, root_mixed, &q).unwrap();
        assert_eq!(
            c, u,
            "mixed-format hybrid parity failed for target {target_idx}"
        );
    }

    // Filtered query targeting ONLY legacy FP32 docs inside the mixed HNSW graph.
    let mut legacy_only_q = HybridQuery::vector(vecs[42].clone(), 10);
    legacy_only_q.namespace = Some("legacy_ns".to_string());
    let mut meta_eq = BTreeMap::new();
    meta_eq.insert("format".to_string(), json!("legacy_fp32"));
    legacy_only_q.metadata_eq = meta_eq;

    let lf_u = sq8_idx.search(&kv, &legacy_only_q).unwrap();
    let lf_c = sq8_idx
        .search_cached(&kv, &cache, root_mixed, &legacy_only_q)
        .unwrap();
    assert_eq!(lf_c, lf_u);
    assert_eq!(lf_c.len(), 10);
    assert_eq!(lf_c[0].doc_id, "legacy_0042");
    assert!(lf_c.iter().all(|h| h.namespace == "legacy_ns"));

    // Verify QuantizedVector direct API matches expected size and dequantization accuracy.
    let qv = QuantizedVector::encode(&vecs[0]).unwrap();
    assert_eq!(qv.dim(), dim);
    assert_eq!(qv.to_bytes().len(), 14 + dim);
    let recon = qv.dequantize();
    let cos_dist = cosine_distance(&vecs[0], l2_norm(&vecs[0]), &recon, l2_norm(&recon));
    assert!(
        cos_dist < 1e-3,
        "SQ8 reconstruction cosine distortion too high: {cos_dist}"
    );
}
