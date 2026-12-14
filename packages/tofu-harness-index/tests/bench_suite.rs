//! Pure-Rust reproducible benchmark probe for `tofu-harness-index`.
//! Emits a structured `TOFU_BENCH_JSON:{...}` line when run with `--nocapture`.

#![forbid(unsafe_code)]

use std::time::Instant;

use serde_json::json;
use tofu_harness_index::{
    HybridDoc, HybridIndex, HybridQuery, HybridReadCache, IndexScope, MemKv, TemporalBoost,
};

fn deterministic_vec(seed: usize, dim: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(dim);
    let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
    let mut norm_sq = 0.0_f32;
    for i in 0..dim {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 ^ (i as u64));
        let val = (((x >> 33) as f32) / (u32::MAX as f32)) * 2.0 - 1.0;
        norm_sq += val * val;
        out.push(val);
    }
    let inv = norm_sq.sqrt().max(1e-6);
    for v in &mut out {
        *v /= inv;
    }
    out
}

fn percentile_us(sorted_ns: &[u128], p: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (((sorted_ns.len() - 1) as f64) * p).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000.0
}

#[test]
fn bench_hybrid_index_1000_docs_cjk_code_rrf() {
    let n_docs = 1_000usize;
    let n_queries = 200usize;
    let dim = 64usize;
    let now_ms = 1_770_000_000_000_u64;

    let docs: Vec<HybridDoc> = (0..n_docs)
        .map(|i| {
            let domain = match i % 5 {
                0 => "Rust TofuDB WAL 增量复制 BLAKE3 分段同步",
                1 => "OpenAI Responses prompt_cache_key KV 缓存命中优化",
                2 => "Git worktree Green Spine 二分回滚与 IntegrationRadar 冲突检测",
                3 => "Chrome MV3 WebSocket SoM 视觉标注坐标点击浏览器自动化",
                _ => "SSH ControlMaster ProxyJump 显存调度多设备集群控制",
            };
            HybridDoc {
                id: format!("doc_{i:04}"),
                text: format!(
                    "{domain} module_{} parseHttpResponse_v{} latency_p99_{i}",
                    i % 37,
                    i % 11
                ),
                embedding: Some(deterministic_vec(i, dim)),
                namespace: if i % 2 == 0 {
                    "work".into()
                } else {
                    "infra".into()
                },
                metadata: json!({"rank": i}),
                created_at_ms: now_ms - ((i as u64) % 90) * 86_400_000,
            }
        })
        .collect();

    let mut kv = MemKv::new();
    let index = HybridIndex::cosine(IndexScope::for_tenant("bench", "memory").unwrap());

    let t_index = Instant::now();
    for doc in &docs {
        index.upsert(&mut kv, doc.clone()).unwrap();
    }
    let index_ms = t_index.elapsed().as_secs_f64() * 1_000.0;

    let mut kv_batch = MemKv::new();
    let t_batch = Instant::now();
    index.upsert_batch(&mut kv_batch, &docs).unwrap();
    let batch_index_ms = t_batch.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        kv_batch.as_btree(),
        kv.as_btree(),
        "upsert_batch must produce bit-for-bit identical KV entries to sequential upsert"
    );

    let branch = kv.fork();
    let cache = HybridReadCache::new();
    let root_fp = branch.root_fingerprint();
    let mut latencies_ns = Vec::with_capacity(n_queries);
    let mut cached_latencies_ns = Vec::with_capacity(n_queries);
    let mut uncached_results = Vec::with_capacity(n_queries);
    let mut queries = Vec::with_capacity(n_queries);
    let mut dual_modality_fusions = 0usize;
    let mut total_cluster_matches = 0usize;
    let mut total_hits = 0usize;
    let limit = 10usize;
    let boost_weight = 0.25_f64;

    for q in 0..n_queries {
        let target_cluster = q % 4;
        let query_text = match target_cluster {
            0 => "TofuDB WAL BLAKE3 增量复制",
            1 => "prompt_cache_key KV 缓存",
            2 => "Green Spine IntegrationRadar 二分回滚",
            _ => "WebSocket SoM 视觉标注",
        };
        let mut hq = HybridQuery::hybrid(query_text, deterministic_vec(q * 5, dim), limit);
        let rrf_k = f64::from(hq.rrf_k);
        hq.temporal_boost = Some(TemporalBoost {
            reference_time_ms: now_ms,
            half_life_ms: 30 * 86_400_000,
            weight: boost_weight,
        });
        let t0 = Instant::now();
        let hits = index.search(&branch, &hq).unwrap();
        latencies_ns.push(t0.elapsed().as_nanos());

        assert_eq!(
            hits.len(),
            limit,
            "query {q} should return full top-{limit} hits from 1,000-doc corpus"
        );
        total_hits += hits.len();

        // Ordering, deduplication, RRF fusion formula, and temporal-boost bounds.
        let mut seen_ids = std::collections::HashSet::with_capacity(hits.len());
        let mut cluster_hits = 0usize;
        let mut bm25_hits = 0usize;
        let mut vector_hits = 0usize;
        for (idx, hit) in hits.iter().enumerate() {
            assert!(
                seen_ids.insert(hit.doc_id.as_str()),
                "duplicate doc_id {} in query {q}",
                hit.doc_id
            );
            assert!(hit.score.is_finite() && hit.score > 0.0);
            assert!(hit.rrf_score.is_finite() && hit.rrf_score > 0.0);
            assert!(
                hit.bm25_rank.is_some() || hit.vector_rank.is_some(),
                "hit {} must carry at least one modality rank",
                hit.doc_id
            );
            let expected_rrf = hit.bm25_rank.map_or(0.0, |r| {
                assert!(r >= 1);
                1.0 / (rrf_k + r as f64)
            }) + hit.vector_rank.map_or(0.0, |r| {
                assert!(r >= 1);
                1.0 / (rrf_k + r as f64)
            });
            assert!(
                (hit.rrf_score - expected_rrf).abs() < 1e-9,
                "RRF mismatch for {} (got {}, expected {})",
                hit.doc_id,
                hit.rrf_score,
                expected_rrf
            );
            assert!(
                hit.score >= hit.rrf_score - 1e-12
                    && hit.score <= hit.rrf_score * (1.0 + boost_weight) + 1e-9,
                "temporal boost out of range for {}: score={} rrf={}",
                hit.doc_id,
                hit.score,
                hit.rrf_score
            );
            if idx > 0 {
                assert!(
                    hits[idx - 1].score >= hit.score,
                    "scores not monotonically non-increasing at query {q} idx {idx}: {} < {}",
                    hits[idx - 1].score,
                    hit.score
                );
            }
            let rank = hit.metadata["rank"].as_u64().expect("rank metadata") as usize;
            if hit.bm25_rank.is_some() {
                bm25_hits += 1;
                assert_eq!(
                    rank % 5,
                    target_cluster,
                    "BM25 hit {} in query {q} must belong to disjoint target cluster {target_cluster}",
                    hit.doc_id
                );
            }
            if hit.vector_rank.is_some() {
                vector_hits += 1;
            }
            if rank % 5 == target_cluster {
                cluster_hits += 1;
            }
        }
        assert!(
            bm25_hits > 0 && vector_hits > 0,
            "hybrid query {q} must fuse both BM25 ({bm25_hits}) and vector ({vector_hits}) hits"
        );
        assert!(
            cluster_hits >= limit / 2,
            "query {q} (cluster {target_cluster}) matched only {cluster_hits}/{limit} in target topic cluster"
        );
        total_cluster_matches += cluster_hits;

        // When target_cluster == 0 and doc_{q*5:04} falls within the BM25 candidate window,
        // RRF must fuse both BM25 and vector ranks above any single-modality rank-1 score.
        let expected_vec_doc = format!("doc_{:04}", q * 5);
        if let Some(vec_hit) = hits.iter().find(|h| h.doc_id == expected_vec_doc) {
            if target_cluster == 0 && vec_hit.bm25_rank.is_some() && vec_hit.vector_rank.is_some() {
                assert!(
                    !vec_hit.matched_terms.is_empty(),
                    "dual-modality doc {expected_vec_doc} must report matched BM25 terms"
                );
                assert!(
                    vec_hit.rrf_score > 1.0 / (rrf_k + 1.0),
                    "dual-modality RRF score must exceed any single-modality rank-1 score"
                );
                dual_modality_fusions += 1;
            }
        }
        if q == 0 {
            assert_eq!(
                hits[0].doc_id, "doc_0000",
                "doc_0000 is rank #1 in both BM25 and vector and newest in cluster 0"
            );
            assert!(hits[0].bm25_rank.is_some() && hits[0].vector_rank == Some(1));
        }

        uncached_results.push(hits);
        queries.push(hq);
    }

    // Warm the read cache once, then measure warm cached P50/P99 latency and assert exact parity!
    let warm_hits = index
        .search_cached(&branch, &cache, root_fp, &queries[0])
        .unwrap();
    assert_eq!(warm_hits, uncached_results[0]);
    for (q, hq) in queries.iter().enumerate() {
        let t0 = Instant::now();
        let chits = index.search_cached(&branch, &cache, root_fp, hq).unwrap();
        cached_latencies_ns.push(t0.elapsed().as_nanos());
        assert_eq!(
            chits, uncached_results[q],
            "cached vs uncached parity mismatch at query {q}"
        );
    }

    latencies_ns.sort_unstable();
    cached_latencies_ns.sort_unstable();
    assert_eq!(total_hits, n_queries * limit);
    assert!(
        total_cluster_matches * 2 >= total_hits,
        "overall topic-cluster precision@10 below 50%: {total_cluster_matches}/{total_hits}"
    );
    assert!(
        dual_modality_fusions >= 10,
        "expected >= 10 dual-modality BM25+vector RRF fusions across cluster-0 queries, got {dual_modality_fusions}"
    );

    // Pure vector-only recall@1 check (without temporal-boost confounding): HNSW must
    // recall exact indexed embeddings at rank #1 across sampled queries.
    let mut vec_top1 = 0usize;
    let vec_probes = 50usize;
    for p in 0..vec_probes {
        let target_idx = p * 20;
        let expected_id = format!("doc_{target_idx:04}");
        let vhits = index
            .search(
                &branch,
                &HybridQuery::vector(deterministic_vec(target_idx, dim), 1),
            )
            .unwrap();
        assert_eq!(vhits.len(), 1);
        if vhits[0].doc_id == expected_id && vhits[0].vector_rank == Some(1) {
            vec_top1 += 1;
        }
    }
    assert!(
        vec_top1 * 100 >= vec_probes * 95,
        "HNSW exact-vector recall@1 below 95%: {vec_top1}/{vec_probes}"
    );

    let report = json!({
        "suite": "tofu-harness-index",
        "bench": "hybrid_cjk_code_bm25_hnsw_rrf_1k",
        "docs": n_docs,
        "dim": dim,
        "queries": n_queries,
        "index_ms": (index_ms * 100.0).round() / 100.0,
        "batch_index_ms": (batch_index_ms * 100.0).round() / 100.0,
        "query_p50_us": (percentile_us(&latencies_ns, 0.50) * 100.0).round() / 100.0,
        "query_p99_us": (percentile_us(&latencies_ns, 0.99) * 100.0).round() / 100.0,
        "cached_query_p50_us": (percentile_us(&cached_latencies_ns, 0.50) * 100.0).round() / 100.0,
        "cached_query_p99_us": (percentile_us(&cached_latencies_ns, 0.99) * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}
