use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde_json::json;

use tofu_harness_index::{
    cosine_distance, dot_product, l2_norm, l2_squared, Bm25Index, DistanceMetric, HybridDoc,
    HybridIndex, HybridQuery, HybridReadCache, IndexError, IndexScope, KvEntry, KvRead, KvWrite,
    MemKv, SearchFilter, TemporalBoost, VectorIndex, EXACT_SCAN_THRESHOLD,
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

/// Generates `n` clustered `dim`-dimensional embeddings around `num_clusters` unit centroids.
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

#[test]
fn hnsw_1600_clustered_128d_recall_at_10_and_latency() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x2026_0502_ABCD_1234);
    let n = 1_600;
    let dim = 128;
    let num_clusters = 20;
    let num_queries = 100;
    let k = 10;

    let (centroids, vectors) = generate_clustered_vectors(&mut rng, n, dim, num_clusters, 0.22);
    let mut kv = MemKv::new();
    let idx = VectorIndex::cosine(IndexScope::for_tenant("bench", "hnsw_128d").unwrap());

    let corpus: Vec<(String, Vec<f32>)> = vectors
        .into_iter()
        .enumerate()
        .map(|(i, v)| (format!("doc_{i:04}"), v))
        .collect();

    let build_start = Instant::now();
    for (doc_id, vec) in &corpus {
        idx.upsert_vector(&mut kv, doc_id, vec).unwrap();
    }
    let build_elapsed = build_start.elapsed();

    let meta = idx.metadata(&kv).unwrap().unwrap();
    assert_eq!(meta.count, n as u64);
    assert_eq!(meta.dim, dim as u32);
    assert!(meta.entry_point.is_some());
    assert!(
        meta.max_level >= 1,
        "expected multi-layer HNSW graph for 1,600 vectors"
    );

    // Generate 100 queries near clusters (80%) + uniform random directions (20%).
    let mut queries = Vec::with_capacity(num_queries);
    for q in 0..num_queries {
        if q < 80 {
            let centroid = &centroids[q % num_clusters];
            let mut v: Vec<f32> = centroid
                .iter()
                .map(|&c| c + rng.random_range(-0.25_f32..0.25_f32))
                .collect();
            let norm = l2_norm(&v);
            for x in &mut v {
                *x /= norm;
            }
            queries.push(v);
        } else {
            queries.push(random_unit_vec(&mut rng, dim));
        }
    }

    // Pre-compute brute-force ground truth outside the HNSW latency measurement window.
    let brute_start = Instant::now();
    let truths: Vec<HashSet<String>> = queries
        .iter()
        .map(|query| {
            brute_force_topk(&corpus, query, DistanceMetric::Cosine, k)
                .into_iter()
                .collect()
        })
        .collect();
    let brute_elapsed = brute_start.elapsed();

    let mut total_hits = 0usize;
    let search_start = Instant::now();
    for (query, truth) in queries.iter().zip(truths.iter()) {
        let ann = idx.search_vectors(&kv, query, k).unwrap();
        assert_eq!(ann.len(), k);
        let overlap = ann.iter().filter(|h| truth.contains(&h.doc_id)).count();
        total_hits += overlap;
    }
    let search_elapsed = search_start.elapsed();

    let recall_at_10 = total_hits as f64 / (num_queries * k) as f64;
    let avg_query_us = search_elapsed.as_secs_f64() * 1_000_000.0 / num_queries as f64;
    let avg_brute_us = brute_elapsed.as_secs_f64() * 1_000_000.0 / num_queries as f64;
    eprintln!(
        "[HNSW 1600x128d] build={:.2}ms | Recall@10={:.4} ({}/{}) | avg_hnsw={:.1}us | avg_brute={:.1}us | max_level={} | kv_keys={}",
        build_elapsed.as_secs_f64() * 1000.0,
        recall_at_10,
        total_hits,
        num_queries * k,
        avg_query_us,
        avg_brute_us,
        meta.max_level,
        kv.len()
    );

    assert!(
        recall_at_10 >= 0.92,
        "HNSW Recall@10 {recall_at_10:.4} fell below required 0.92 threshold"
    );
}

#[test]
fn hnsw_l2_and_dot_product_recall_above_exact_threshold() {
    for metric in [DistanceMetric::L2, DistanceMetric::DotProduct] {
        let mut rng = ChaCha8Rng::seed_from_u64(0xCAFE_BABE_0000_0001 + metric as u64);
        let n = 400;
        let dim = 64;
        let (centroids, vectors) = generate_clustered_vectors(&mut rng, n, dim, 12, 0.2);

        let mut kv = MemKv::new();
        let idx = VectorIndex::new(
            IndexScope::for_tenant("bench", "metric_check").unwrap(),
            metric,
        );

        let corpus: Vec<(String, Vec<f32>)> = vectors
            .into_iter()
            .enumerate()
            .map(|(i, v)| (format!("m_{i:04}"), v))
            .collect();

        for (doc_id, vec) in &corpus {
            idx.upsert_vector(&mut kv, doc_id, vec).unwrap();
        }

        let num_queries = 40;
        let k = 10;
        let mut total_hits = 0usize;
        for q in 0..num_queries {
            let centroid = &centroids[q % centroids.len()];
            let mut query: Vec<f32> = centroid
                .iter()
                .map(|&c| c + rng.random_range(-0.2_f32..0.2_f32))
                .collect();
            let norm = l2_norm(&query);
            for x in &mut query {
                *x /= norm;
            }
            let truth: HashSet<String> = brute_force_topk(&corpus, &query, metric, k)
                .into_iter()
                .collect();
            let ann = idx.search_vectors(&kv, &query, k).unwrap();
            total_hits += ann.iter().filter(|h| truth.contains(&h.doc_id)).count();
        }
        let recall = total_hits as f64 / (num_queries * k) as f64;
        assert!(
            recall >= 0.92,
            "HNSW Recall@10 for {metric:?} was {recall:.4}, expected >= 0.92"
        );
    }
}

#[test]
fn hnsw_delete_update_and_entry_point_churn_preserves_recall() {
    let mut rng = ChaCha8Rng::seed_from_u64(0xDEAD_BEEF_9988_7766);
    let dim = 64;
    let (centroids, vectors) = generate_clustered_vectors(&mut rng, 420, dim, 10, 0.2);

    let mut kv = MemKv::new();
    let idx = VectorIndex::cosine(IndexScope::for_tenant("churn", "vecs").unwrap());

    let mut live: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    for (i, vec) in vectors.into_iter().enumerate() {
        let doc_id = format!("node_{i:04}");
        idx.upsert_vector(&mut kv, &doc_id, &vec).unwrap();
        live.insert(doc_id, vec);
    }

    // Delete the active entry point 5 consecutive times!
    for _ in 0..5 {
        let meta = idx.metadata(&kv).unwrap().unwrap();
        let ep_id = meta.entry_point.unwrap();
        let vdoc_key = idx.scope().as_bytes();
        let mut full_key = Vec::new();
        full_key.extend_from_slice(vdoc_key);
        full_key.extend_from_slice(b"/vdoc/");
        full_key.extend_from_slice(&ep_id.to_be_bytes());
        let ep_doc = String::from_utf8(kv.get(&full_key).unwrap().unwrap()).unwrap();

        assert!(idx.delete_vector(&mut kv, &ep_doc).unwrap());
        live.remove(&ep_doc);
    }

    // Delete another 80 nodes across the corpus.
    let to_delete: Vec<String> = live.keys().step_by(5).take(80).cloned().collect();
    let deleted_set: HashSet<String> = to_delete.iter().cloned().collect();
    for doc_id in &to_delete {
        assert!(idx.delete_vector(&mut kv, doc_id).unwrap());
        live.remove(doc_id);
    }

    // Update 40 surviving nodes to fresh vectors.
    let to_update: Vec<String> = live.keys().step_by(7).take(40).cloned().collect();
    for (u_idx, doc_id) in to_update.iter().enumerate() {
        let centroid = &centroids[u_idx % centroids.len()];
        let mut updated: Vec<f32> = centroid
            .iter()
            .map(|&c| c + rng.random_range(-0.15_f32..0.15_f32))
            .collect();
        let norm = l2_norm(&updated);
        for x in &mut updated {
            *x /= norm;
        }
        idx.upsert_vector(&mut kv, doc_id, &updated).unwrap();
        live.insert(doc_id.clone(), updated);
    }

    // Verify metadata count matches exact surviving population (> 256, so still in HNSW mode!).
    let meta = idx.metadata(&kv).unwrap().unwrap();
    assert_eq!(meta.count as usize, live.len());
    assert!(meta.count > 256);

    // Every updated node must be rank #1 for its own exact vector, and no deleted node may appear.
    for doc_id in &to_update {
        let q = &live[doc_id];
        let hits = idx.search_vectors(&kv, q, 5).unwrap();
        assert_eq!(hits[0].doc_id, *doc_id);
        for h in &hits {
            assert!(!deleted_set.contains(&h.doc_id));
        }
    }

    // Check Recall@10 across 30 queries after heavy churn.
    let corpus: Vec<(String, Vec<f32>)> = live.into_iter().collect();
    let mut total_hits = 0usize;
    let num_queries = 30;
    let k = 10;
    for q in 0..num_queries {
        let centroid = &centroids[q % centroids.len()];
        let mut query: Vec<f32> = centroid
            .iter()
            .map(|&c| c + rng.random_range(-0.2_f32..0.2_f32))
            .collect();
        let norm = l2_norm(&query);
        for x in &mut query {
            *x /= norm;
        }
        let truth: HashSet<String> = brute_force_topk(&corpus, &query, DistanceMetric::Cosine, k)
            .into_iter()
            .collect();
        let ann = idx.search_vectors(&kv, &query, k).unwrap();
        for h in &ann {
            assert!(!deleted_set.contains(&h.doc_id));
        }
        total_hits += ann.iter().filter(|h| truth.contains(&h.doc_id)).count();
    }
    let recall = total_hits as f64 / (num_queries * k) as f64;
    assert!(
        recall >= 0.92,
        "post-churn HNSW Recall@10 was {recall:.4}, expected >= 0.92"
    );
}

#[test]
fn cow_branch_isolation_with_500_shared_ancestors_and_conflicting_branches() {
    let mut rng = ChaCha8Rng::seed_from_u64(0xBEEF_1234_5678_90AB);
    let dim = 64;
    let (_, ancestor_vecs) = generate_clustered_vectors(&mut rng, 500, dim, 16, 0.22);

    let mut base_kv = MemKv::new();
    let idx = HybridIndex::cosine(IndexScope::for_tenant("org_alpha", "agent_memory").unwrap());

    // Seed 500 shared ancestor memories (mix of English, code symbols, and CJK).
    for (i, vec) in ancestor_vecs.into_iter().enumerate() {
        let text = match i % 4 {
            0 => format!("Shared ancestor memory #{i}: COW B+Tree page snapshot durability protocol_{i}"),
            1 => format!("Ancestor code note #{i}: parseHttpResponse handle_branch_fork_{i} in src/engine.rs"),
            2 => format!("共享祖先记忆 #{i}: 事务性向量数据库索引与分支隔离方案_{i}"),
            _ => format!("Operational runbook #{i}: deploy_worker_{i} verifies checksum manifest"),
        };
        idx.upsert(
            &mut base_kv,
            HybridDoc {
                id: format!("ancestor_{i:04}"),
                text,
                embedding: Some(vec),
                namespace: "shared".to_string(),
                metadata: json!({"origin": "ancestor", "bucket": i % 5}),
                created_at_ms: 10_000 + i as u64,
            },
        )
        .unwrap();
    }

    assert_eq!(idx.bm25().corpus_stats(&base_kv).unwrap().doc_count, 500);
    assert_eq!(idx.vector().metadata(&base_kv).unwrap().unwrap().count, 500);

    // Fork O(1) into Branch A and Branch B!
    let mut branch_a = base_kv.fork();
    let mut branch_b = base_kv.fork();

    // Conflicting embedding direction dedicated to the "release_target" topic.
    let mut topic_vec = vec![0.0_f32; dim];
    topic_vec[0] = 0.85;
    topic_vec[1] = 0.52678; // ~unit vector

    // Branch A inserts 25 Branch-A-only memories (including conflicting fact), updates ancestor_0000,
    // and deletes ancestor_0001..0003.
    for i in 0..25 {
        let mut emb = topic_vec.clone();
        emb[2 + (i % 10)] += 0.03 * (i as f32 + 1.0);
        idx.upsert(
            &mut branch_a,
            HybridDoc {
                id: format!("branch_a_fact_{i:02}"),
                text: format!(
                    "BranchAlpha decision #{i}: release_target uses QuantumRouterAlpha with argon2id_kdf"
                ),
                embedding: Some(emb),
                namespace: "shared".to_string(),
                metadata: json!({"origin": "branch_a"}),
                created_at_ms: 50_000 + i as u64,
            },
        )
        .unwrap();
    }
    idx.upsert(
        &mut branch_a,
        HybridDoc {
            id: "ancestor_0000".to_string(),
            text: "Updated on BranchAlpha: quartzZephyr".to_string(),
            embedding: Some(topic_vec.clone()),
            namespace: "shared".to_string(),
            metadata: json!({"origin": "branch_a_override"}),
            created_at_ms: 60_000,
        },
    )
    .unwrap();
    for del in ["ancestor_0001", "ancestor_0002", "ancestor_0003"] {
        assert!(idx.delete(&mut branch_a, del).unwrap());
    }

    // Branch B inserts 25 conflicting Branch-B-only memories and overwrites ancestor_0000 differently.
    for i in 0..25 {
        let mut emb = topic_vec.clone();
        emb[12 + (i % 10)] += 0.03 * (i as f32 + 1.0);
        idx.upsert(
            &mut branch_b,
            HybridDoc {
                id: format!("branch_b_fact_{i:02}"),
                text: format!(
                    "BranchBeta decision #{i}: release_target uses NebulaProxyBeta with blake3_mac"
                ),
                embedding: Some(emb),
                namespace: "shared".to_string(),
                metadata: json!({"origin": "branch_b"}),
                created_at_ms: 50_000 + i as u64,
            },
        )
        .unwrap();
    }
    idx.upsert(
        &mut branch_b,
        HybridDoc {
            id: "ancestor_0000".to_string(),
            text: "Updated on BranchBeta: obsidianQuasar".to_string(),
            embedding: Some(topic_vec.clone()),
            namespace: "shared".to_string(),
            metadata: json!({"origin": "branch_b_override"}),
            created_at_ms: 60_000,
        },
    )
    .unwrap();

    // 1. Branch A sees Branch A memories and NEVER sees any Branch B memory.
    let a_hybrid = idx
        .search(
            &branch_a,
            &HybridQuery::hybrid(
                "release_target QuantumRouterAlpha NebulaProxyBeta",
                topic_vec.clone(),
                40,
            ),
        )
        .unwrap();
    assert!(!a_hybrid.is_empty());
    assert!(a_hybrid
        .iter()
        .any(|h| h.doc_id.starts_with("branch_a_fact_")));
    assert!(a_hybrid
        .iter()
        .all(|h| !h.doc_id.starts_with("branch_b_fact_")));
    assert!(idx
        .search(&branch_a, &HybridQuery::text("NebulaProxyBeta", 10))
        .unwrap()
        .is_empty());
    assert!(idx
        .search(&branch_a, &HybridQuery::text("obsidianQuasar", 10))
        .unwrap()
        .is_empty());
    let a_override = idx
        .search(&branch_a, &HybridQuery::text("quartzZephyr", 5))
        .unwrap();
    assert_eq!(a_override.len(), 1);
    assert_eq!(a_override[0].doc_id, "ancestor_0000");
    assert_eq!(a_override[0].metadata["origin"], json!("branch_a_override"));

    // 2. Branch B sees Branch B memories, NEVER sees Branch A memories, and STILL sees ancestor_0001..0003.
    let b_hybrid = idx
        .search(
            &branch_b,
            &HybridQuery::hybrid(
                "release_target QuantumRouterAlpha NebulaProxyBeta",
                topic_vec.clone(),
                40,
            ),
        )
        .unwrap();
    assert!(!b_hybrid.is_empty());
    assert!(b_hybrid
        .iter()
        .any(|h| h.doc_id.starts_with("branch_b_fact_")));
    assert!(b_hybrid
        .iter()
        .all(|h| !h.doc_id.starts_with("branch_a_fact_")));
    assert!(idx
        .search(&branch_b, &HybridQuery::text("QuantumRouterAlpha", 10))
        .unwrap()
        .is_empty());
    assert!(idx
        .search(&branch_b, &HybridQuery::text("quartzZephyr", 10))
        .unwrap()
        .is_empty());
    let b_override = idx
        .search(&branch_b, &HybridQuery::text("obsidianQuasar", 5))
        .unwrap();
    assert_eq!(b_override.len(), 1);
    assert_eq!(b_override[0].doc_id, "ancestor_0000");
    assert_eq!(b_override[0].metadata["origin"], json!("branch_b_override"));
    let b_ancestor_1 = idx
        .search(&branch_b, &HybridQuery::text("handle_branch_fork_1", 5))
        .unwrap();
    assert!(!b_ancestor_1.is_empty());
    assert_eq!(b_ancestor_1[0].doc_id, "ancestor_0001");
    assert!(b_ancestor_1[0]
        .matched_terms
        .contains(&"handle_branch_fork_1".to_string()));
    assert!(idx
        .bm25()
        .get_document(&branch_a, "ancestor_0001")
        .unwrap()
        .is_none());
    let a_ancestor_1 = idx
        .search(&branch_a, &HybridQuery::text("handle_branch_fork_1", 20))
        .unwrap();
    assert!(a_ancestor_1.iter().all(|h| h.doc_id != "ancestor_0001"));

    // 3. Both Branch A and Branch B still retrieve untouched shared ancestor memories (English, code, CJK).
    for (name, branch) in [("A", &branch_a), ("B", &branch_b)] {
        let hit_code = idx
            .search(branch, &HybridQuery::text("handle_branch_fork_421", 5))
            .unwrap();
        assert!(!hit_code.is_empty(), "branch {name} missed ancestor_0421");
        assert_eq!(hit_code[0].doc_id, "ancestor_0421");

        let hit_cjk = idx
            .search(branch, &HybridQuery::text("分支隔离方案_398", 5))
            .unwrap();
        assert!(
            !hit_cjk.is_empty(),
            "branch {name} missed CJK ancestor_0398"
        );
        assert_eq!(hit_cjk[0].doc_id, "ancestor_0398");
    }

    // 4. Base snapshot remains completely unmodified.
    assert_eq!(idx.bm25().corpus_stats(&base_kv).unwrap().doc_count, 500);
    assert_eq!(idx.vector().metadata(&base_kv).unwrap().unwrap().count, 500);
    assert!(idx
        .search(
            &base_kv,
            &HybridQuery::text("QuantumRouterAlpha NebulaProxyBeta", 10)
        )
        .unwrap()
        .is_empty());
}

#[test]
fn deterministic_replay_produces_bit_identical_kv_and_search_results() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x55AA_55AA_1122_3344);
    let dim = 32;
    let (_, vecs) = generate_clustered_vectors(&mut rng, 350, dim, 10, 0.25);

    let docs: Vec<HybridDoc> = vecs
        .into_iter()
        .enumerate()
        .map(|(i, emb)| HybridDoc {
            id: format!("replay_doc_{i:04}"),
            text: format!(
                "Replay event #{i}: commit_tx_{} 事务日志 checkpoint {}",
                i % 17,
                i
            ),
            embedding: Some(emb),
            namespace: format!("ns_{}", i % 3),
            metadata: json!({"step": i, "group": i % 4}),
            created_at_ms: 1_000_000 + i as u64 * 10,
        })
        .collect();

    let scope = IndexScope::for_tenant("deterministic", "replay").unwrap();
    let idx = HybridIndex::cosine(scope);

    let mut kv1 = MemKv::new();
    let mut kv2 = MemKv::new();
    for doc in &docs {
        idx.upsert(&mut kv1, doc.clone()).unwrap();
        idx.upsert(&mut kv2, doc.clone()).unwrap();
    }

    // Exact bit-for-bit equality of EVERY KV entry (BM25 postings + df + HNSW levels & edges)!
    assert_eq!(kv1.as_btree(), kv2.as_btree());

    // Exact identical search rankings across 20 hybrid queries.
    for q_idx in 0..20 {
        let query = HybridQuery {
            text: Some(format!("commit_tx_{} 事务日志", q_idx % 17)),
            embedding: docs[q_idx * 15].embedding.clone(),
            namespace: None,
            metadata_eq: BTreeMap::new(),
            limit: 10,
            rrf_k: 60.0,
            temporal_boost: Some(TemporalBoost {
                reference_time_ms: 2_000_000,
                half_life_ms: 5_000,
                weight: 0.2,
            }),
        };
        let hits1 = idx.search(&kv1, &query).unwrap();
        let hits2 = idx.search(&kv2, &query).unwrap();
        assert_eq!(hits1, hits2);
        assert!(!hits1.is_empty());
    }
}

#[test]
fn multi_tenant_scope_isolation_and_selective_filtered_hnsw_search() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x9876_5432_10FE_DCBA);
    let dim = 32;
    let (_, vecs) = generate_clustered_vectors(&mut rng, 380, dim, 8, 0.2);
    let doc_count = vecs.len();

    // Share ONE underlying KV store across two different tenants.
    let mut kv = MemKv::new();
    let tenant_a = HybridIndex::cosine(IndexScope::for_tenant("tenant_a", "idx").unwrap());
    let tenant_b = HybridIndex::cosine(IndexScope::for_tenant("tenant_b", "idx").unwrap());

    for (i, emb) in vecs.into_iter().enumerate() {
        let is_vip = i % 38 == 0; // 10 VIP docs out of 380 (< 3% selectivity in HNSW regime!)
        tenant_a
            .upsert(
                &mut kv,
                HybridDoc {
                    id: format!("a_{i:04}"),
                    text: format!("memory item {i} vector search engine"),
                    embedding: Some(emb),
                    namespace: if is_vip { "vip" } else { "standard" }.to_string(),
                    metadata: json!({"priority": if is_vip { "critical" } else { "normal" }}),
                    created_at_ms: i as u64,
                },
            )
            .unwrap();
    }

    tenant_b
        .upsert(
            &mut kv,
            HybridDoc {
                id: "b_only".to_string(),
                text: "memory item vector search engine secret_tenant_b".to_string(),
                embedding: Some(vec![1.0; dim]),
                namespace: "vip".to_string(),
                metadata: json!({"priority": "critical"}),
                created_at_ms: 999,
            },
        )
        .unwrap();

    // Selective hybrid search on tenant_a (> 256 vectors -> HNSW filtered traversal).
    let mut filter_meta = BTreeMap::new();
    filter_meta.insert("priority".to_string(), json!("critical"));

    let query = HybridQuery {
        text: Some("vector search engine".to_string()),
        embedding: Some(vec![0.5; dim]),
        namespace: Some("vip".to_string()),
        metadata_eq: filter_meta,
        limit: 10,
        rrf_k: 60.0,
        temporal_boost: None,
    };

    struct CountIndexReads<'a> {
        kv: &'a MemKv,
        doc_prefix: Vec<u8>,
        doc_reads: Cell<usize>,
        vector_prefix: Vec<u8>,
        vector_reads: std::cell::RefCell<Vec<Vec<u8>>>,
    }

    impl KvRead for CountIndexReads<'_> {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            if key.starts_with(&self.doc_prefix) {
                self.doc_reads.set(self.doc_reads.get() + 1);
            } else if key.starts_with(&self.vector_prefix) {
                self.vector_reads.borrow_mut().push(key.to_vec());
            }
            self.kv.get(key)
        }

        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
            self.kv.scan_prefix(prefix)
        }
    }

    let counted = CountIndexReads {
        kv: &kv,
        doc_prefix: [tenant_a.scope().as_bytes(), b"/doc/"].concat(),
        doc_reads: Cell::new(0),
        vector_prefix: [tenant_a.scope().as_bytes(), b"/vvec/"].concat(),
        vector_reads: Default::default(),
    };
    // A neighbor scored during descent can be reached again at layer zero.
    let check_vector_reads = || {
        let reads = counted.vector_reads.take();
        let distinct = reads.iter().collect::<HashSet<_>>().len();
        assert!(distinct >= query.limit);
        assert_eq!(reads.len(), distinct, "repeated HNSW vector reads");
    };
    let a_hits = tenant_a.search(&counted, &query).unwrap();
    check_vector_reads();
    assert_eq!(
        a_hits.len(),
        10,
        "expected all 10 VIP docs inside 380-node HNSW"
    );
    for hit in &a_hits {
        assert!(hit.doc_id.starts_with("a_"));
        assert_eq!(hit.namespace, "vip");
        assert_eq!(hit.metadata["priority"], json!("critical"));
    }
    // Every document matches the text, but too few pass to fill the candidate set.
    // Filter each once across both legs, then hydrate only the final hits.
    assert_eq!(counted.doc_reads.replace(0), doc_count + a_hits.len());

    let cache = HybridReadCache::new();
    let root = kv.root_fingerprint();
    assert_eq!(
        tenant_a.search_cached(&kv, &cache, root, &query).unwrap(),
        a_hits
    );
    assert_eq!(
        tenant_a
            .search_cached(&counted, &cache, root, &query)
            .unwrap(),
        a_hits
    );
    assert_eq!(counted.doc_reads.get(), 0);
    assert!(counted.vector_reads.borrow().is_empty());

    let embedding = query.embedding.as_deref().unwrap();
    let vectors = tenant_a.vector();
    let nearest = vectors
        .search_vectors(&counted, embedding, query.limit)
        .unwrap();
    check_vector_reads();
    assert_eq!(
        nearest,
        vectors
            .search_vectors_cached(&kv, &cache, root, embedding, query.limit)
            .unwrap()
    );

    // Asking for every hit must preserve the ranking and the tenant's filters
    // even when hybrid candidate expansion saturates the requested limit.
    let all = vectors.search_vectors(&kv, embedding, doc_count).unwrap();
    assert_eq!(all.len(), doc_count);
    assert_eq!(
        vectors.search_vectors(&kv, embedding, usize::MAX).unwrap(),
        all
    );
    assert_eq!(
        vectors
            .search_vectors_cached(&kv, &cache, root, embedding, usize::MAX)
            .unwrap(),
        all
    );
    let all_vip = HybridQuery {
        limit: usize::MAX,
        ..query.clone()
    };
    assert_eq!(tenant_a.search(&kv, &all_vip).unwrap(), a_hits);
    assert_eq!(
        tenant_a.search_cached(&kv, &cache, root, &all_vip).unwrap(),
        a_hits
    );

    // Tenant B only sees its own single doc, never tenant A's 380 docs.
    let b_hits = tenant_b.search(&kv, &query).unwrap();
    assert_eq!(b_hits.len(), 1);
    assert_eq!(b_hits[0].doc_id, "b_only");

    // Verify Bm25Index independently confirms tenant isolation.
    let bm25_b = Bm25Index::new(IndexScope::for_tenant("tenant_b", "idx").unwrap());
    assert_eq!(bm25_b.corpus_stats(&kv).unwrap().doc_count, 1);
    assert!(
        bm25_b
            .search_bm25(&kv, "secret_tenant_b", &SearchFilter::default(), 5)
            .unwrap()
            .len()
            == 1
    );
}

// Like TofuDB, the transaction lends its bytes exclusively to a streaming visitor.
fn streaming_transaction(kv: MemKv, doc_reads: &RefCell<Vec<String>>) -> impl KvRead + '_ {
    use tofu_harness_index::KvScanVisitor;

    struct Transaction<'a> {
        kv: RefCell<MemKv>,
        doc_reads: &'a RefCell<Vec<String>>,
    }
    impl KvRead for Transaction<'_> {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, IndexError> {
            if let Some(id) = key.strip_prefix(b"t/acme/docs/doc/") {
                self.doc_reads
                    .borrow_mut()
                    .push(std::str::from_utf8(id).unwrap().to_owned());
            }
            self.kv
                .try_borrow_mut()
                .map_err(|_| IndexError::Storage("nested transaction read".into()))?
                .get(key)
        }

        fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<KvEntry>, IndexError> {
            self.kv.borrow_mut().scan_prefix(prefix)
        }

        fn scan_prefix_each(&self, prefix: &[u8], f: KvScanVisitor<'_>) -> Result<(), IndexError> {
            self.kv.borrow_mut().scan_prefix_each(prefix, f)
        }
    }
    Transaction {
        kv: RefCell::new(kv),
        doc_reads,
    }
}

#[test]
fn legacy_bm25_postings_resolve_each_document_once_after_the_scan() {
    let index = HybridIndex::cosine(IndexScope::for_tenant("acme", "docs").unwrap());
    let mut kv = MemKv::new();
    for (id, visible) in [("0", false), ("a", true), ("b", true), ("z", true)] {
        index
            .bm25()
            .upsert_document(
                &mut kv,
                id,
                "alpha beta beta",
                json!({"visible": visible}),
                10,
            )
            .unwrap();
    }
    let mut query = HybridQuery::text("alpha beta", 2);
    query.metadata_eq.insert("visible".into(), json!(true));
    let expected = index.search(&kv, &query).unwrap();
    assert_eq!([&expected[0].doc_id, &expected[1].doc_id], ["a", "b"]);

    // Mix legacy tf-only rows with current postings in the same scan.
    for (key, mut value) in kv.scan_prefix(b"t/acme/docs/post/").unwrap() {
        if !key.ends_with(b"\0z") {
            value.truncate(4);
            kv.put(key, value).unwrap();
        }
    }
    assert_eq!(
        index
            .search_cached(&kv, &HybridReadCache::new(), kv.root_fingerprint(), &query)
            .unwrap(),
        expected
    );
    let reads = RefCell::default();
    let tx = streaming_transaction(kv.fork(), &reads);
    assert_eq!(index.search(&tx, &query).unwrap(), expected);
    // One read per legacy ID across both terms, including rejected 0. No read for z.
    assert_eq!(reads.take(), ["0", "a", "b"]);

    // Even rejected legacy records must pass the full term-list validation.
    let key = b"t/acme/docs/doc/0";
    let mut truncated = kv.get(key).unwrap().unwrap();
    truncated.pop();
    kv.put(key.to_vec(), truncated).unwrap();
    assert!(matches!(
        index.search(&streaming_transaction(kv.fork(), &reads), &query),
        Err(IndexError::Codec(_))
    ));
    kv.delete(key).unwrap();
    assert!(matches!(
        index.search(&streaming_transaction(kv, &reads), &query),
        Err(IndexError::Codec(_))
    ));
}

#[test]
fn filtered_exact_scan_releases_the_transaction_before_metadata_reads() {
    let index = HybridIndex::cosine(IndexScope::for_tenant("acme", "docs").unwrap());
    let mut kv = MemKv::new();
    for (id, visible) in [("b", true), ("a", true), ("0", false)] {
        index
            .upsert(
                &mut kv,
                HybridDoc {
                    id: id.into(),
                    embedding: Some(vec![1.0, 0.0]),
                    text: "shared".into(),
                    metadata: json!({"visible": visible}),
                    namespace: "notes".into(),
                    created_at_ms: 0,
                },
            )
            .unwrap();
    }
    let mut query = HybridQuery::vector(vec![1.0, 0.0], 2);
    query.metadata_eq.insert("visible".into(), json!(true));
    let expected = index
        .search_cached(&kv, &HybridReadCache::new(), kv.root_fingerprint(), &query)
        .unwrap();
    let hits = index
        .search(&streaming_transaction(kv, &RefCell::default()), &query)
        .unwrap();
    assert_eq!(hits, expected);
    assert_eq!([&hits[0].doc_id, &hits[1].doc_id], ["a", "b"]);
}

#[test]
fn filtered_exact_scan_checks_unexamined_candidates_and_preserves_rrf_ties() {
    let index = HybridIndex::cosine(IndexScope::for_tenant("acme", "filtered").unwrap());
    let mut kv = MemKv::new();
    let doc = |id: &str, embedding, allowed, created_at_ms| HybridDoc {
        id: id.into(),
        text: "shared".into(),
        namespace: "notes".into(),
        metadata: json!({"allowed": allowed}),
        embedding,
        created_at_ms,
    };
    let mut docs = vec![
        doc("b", Some(vec![1.0, 0.0]), true, 0),
        doc("a", Some(vec![0.8, 0.6]), true, 0),
        doc("0", Some(vec![1.0, 0.0]), false, 100),
        doc("y", Some(vec![1.0, 0.0]), false, 100),
        doc("z", Some(vec![0.0, 1.0]), true, 100),
    ];
    // Fill the text candidate list before BM25 checks y or z. Both still need
    // a predicate check in the vector scan, unlike the already rejected 0.
    docs.extend((0..64).map(|i| doc(&format!("m{i}"), None, true, 0)));
    index.upsert_batch(&mut kv, &docs).unwrap();

    let mut query = HybridQuery::hybrid("shared", vec![1.0, 0.0], 3);
    query.metadata_eq.insert("allowed".into(), json!(true));
    query.temporal_boost = Some(TemporalBoost {
        reference_time_ms: 100,
        half_life_ms: 1,
        weight: 3.0,
    });
    let cache = HybridReadCache::new();
    let root = kv.root_fingerprint();
    let hits = index.search(&kv, &query).unwrap();
    assert_eq!(
        index.search_cached(&kv, &cache, root, &query).unwrap(),
        hits
    );
    assert_eq!(
        hits.iter()
            .map(|hit| hit.doc_id.as_str())
            .collect::<Vec<_>>(),
        ["z", "a", "b"]
    );
    assert_eq!(hits[0].bm25_rank, None);
    assert_eq!(hits[0].vector_rank, Some(3));
    assert_eq!(hits[1].score.to_bits(), hits[2].score.to_bits());

    // The vector leg must still surface corrupt metadata outside the BM25 cutoff.
    let mut corrupt = kv.fork();
    corrupt
        .put(b"t/acme/filtered/doc/y".to_vec(), b"{".to_vec())
        .unwrap();
    assert!(matches!(
        index.search(&corrupt, &query),
        Err(IndexError::Codec(_))
    ));

    // Changing the predicate on the same snapshot must reconsider prior rejections.
    query.metadata_eq.insert("allowed".into(), json!(false));
    let hits = index.search(&kv, &query).unwrap();
    assert_eq!(
        index.search_cached(&kv, &cache, root, &query).unwrap(),
        hits
    );
    assert_eq!(
        hits.iter()
            .map(|hit| hit.doc_id.as_str())
            .collect::<Vec<_>>(),
        ["0", "y"]
    );
}

#[test]
fn exact_scan_to_hnsw_threshold_transition_and_back() {
    let mut rng = ChaCha8Rng::seed_from_u64(0x1357_2468_ABCD_EF01);
    let dim = 32;
    let (_, vecs) = generate_clustered_vectors(&mut rng, 270, dim, 6, 0.2);

    let mut kv = MemKv::new();
    let idx = VectorIndex::cosine(IndexScope::for_tenant("thresh", "vecs").unwrap());

    // Insert up to EXACT_SCAN_THRESHOLD (256) -> exact scan path.
    for (i, v) in vecs.iter().enumerate().take(EXACT_SCAN_THRESHOLD as usize) {
        idx.upsert_vector(&mut kv, &format!("v_{i:03}"), v).unwrap();
    }
    assert_eq!(
        idx.metadata(&kv).unwrap().unwrap().count,
        EXACT_SCAN_THRESHOLD
    );
    let exact_hit = idx.search_vectors(&kv, &vecs[42], 1).unwrap();
    assert_eq!(exact_hit[0].doc_id, "v_042");

    // Cross into HNSW path (257..=270).
    for (i, v) in vecs.iter().enumerate().skip(EXACT_SCAN_THRESHOLD as usize) {
        idx.upsert_vector(&mut kv, &format!("v_{i:03}"), v).unwrap();
    }
    assert_eq!(idx.metadata(&kv).unwrap().unwrap().count, 270);
    let hnsw_hit = idx.search_vectors(&kv, &vecs[42], 1).unwrap();
    assert_eq!(hnsw_hit[0].doc_id, "v_042");
    let hnsw_new_hit = idx.search_vectors(&kv, &vecs[269], 1).unwrap();
    assert_eq!(hnsw_new_hit[0].doc_id, "v_269");

    // Delete back down to EXACT_SCAN_THRESHOLD (256) -> seamlessly returns to exact scan.
    for i in (EXACT_SCAN_THRESHOLD as usize)..270 {
        assert!(idx.delete_vector(&mut kv, &format!("v_{i:03}")).unwrap());
    }
    assert_eq!(
        idx.metadata(&kv).unwrap().unwrap().count,
        EXACT_SCAN_THRESHOLD
    );
    let back_exact = idx.search_vectors(&kv, &vecs[42], 1).unwrap();
    assert_eq!(back_exact[0].doc_id, "v_042");
}

#[test]
fn corrupt_kv_and_invalid_inputs_return_explicit_errors_without_panicking() {
    // 1. Scope & argument validation + disjointness between for_tenant and for_owner.
    assert!(matches!(
        IndexScope::for_tenant("", "idx"),
        Err(IndexError::InvalidArgument(_))
    ));
    assert!(matches!(
        IndexScope::for_tenant("a/b", "idx"),
        Err(IndexError::InvalidArgument(_))
    ));
    assert!(matches!(
        IndexScope::for_owner("acme", "bad\0id", "idx"),
        Err(IndexError::InvalidArgument(_))
    ));
    assert!(matches!(
        IndexScope::from_prefix(b"///".to_vec()),
        Err(IndexError::InvalidArgument(_))
    ));

    let s_tenant = IndexScope::for_tenant("acme", "o").unwrap();
    let s_owner = IndexScope::for_owner("acme", "doc", "idx").unwrap();
    assert_ne!(s_tenant.as_bytes(), s_owner.as_bytes());
    assert!(!s_owner.as_bytes().starts_with(s_tenant.as_bytes()));

    // 2. Invalid query parameters on HybridIndex.
    let kv_empty = MemKv::new();
    let hybrid = HybridIndex::cosine(IndexScope::for_tenant("err", "test").unwrap());
    for bad_k in [0.0_f32, -5.0, f32::NAN, f32::INFINITY] {
        let mut q = HybridQuery::text("hello", 5);
        q.rrf_k = bad_k;
        assert!(matches!(
            hybrid.search(&kv_empty, &q),
            Err(IndexError::InvalidArgument(_))
        ));
    }
    let mut bad_tb = HybridQuery::text("hello", 5);
    bad_tb.temporal_boost = Some(TemporalBoost {
        reference_time_ms: 100,
        half_life_ms: 10,
        weight: -0.1,
    });
    assert!(matches!(
        hybrid.search(&kv_empty, &bad_tb),
        Err(IndexError::InvalidArgument(_))
    ));

    // 3. Corrupted vector KV payloads produce Codec errors, never panics.
    let scope = IndexScope::for_tenant("corrupt", "vec").unwrap();
    let vidx = VectorIndex::cosine(scope.clone());

    let mut kv = MemKv::new();
    kv.put(b"t/corrupt/vec/vmeta".to_vec(), vec![0u8; 5])
        .unwrap();
    assert!(matches!(vidx.metadata(&kv), Err(IndexError::Codec(_))));

    // Unknown metric tag in valid-length 31-byte vmeta.
    let mut bad_metric_meta = vec![0u8; 31];
    bad_metric_meta[0] = 4; // dim = 4
    bad_metric_meta[4] = 99; // invalid metric tag
    kv.put(b"t/corrupt/vec/vmeta".to_vec(), bad_metric_meta)
        .unwrap();
    assert!(matches!(vidx.metadata(&kv), Err(IndexError::Codec(_))));

    // Corrupted vector payload containing NaN.
    let mut kv2 = MemKv::new();
    vidx.upsert_vector(&mut kv2, "ok", &[1.0, 0.0, 0.0, 0.0])
        .unwrap();
    let mut nan_payload = Vec::new();
    nan_payload.extend_from_slice(&1.0_f32.to_le_bytes());
    nan_payload.extend_from_slice(&f32::NAN.to_le_bytes());
    nan_payload.extend_from_slice(&0.0_f32.to_le_bytes());
    nan_payload.extend_from_slice(&0.0_f32.to_le_bytes());
    nan_payload.extend_from_slice(&0.0_f32.to_le_bytes());
    let mut vvec_key = b"t/corrupt/vec/vvec/".to_vec();
    vvec_key.extend_from_slice(&1u64.to_be_bytes());
    kv2.put(vvec_key, nan_payload).unwrap();
    assert!(matches!(
        vidx.search_vectors(&kv2, &[1.0, 0.0, 0.0, 0.0], 5),
        Err(IndexError::Codec(_))
    ));

    // Corrupted BM25 DocMeta JSON & non-UTF8 posting key.
    let mut kv3 = MemKv::new();
    let bm25 = Bm25Index::new(IndexScope::for_tenant("corrupt", "bm25").unwrap());
    bm25.upsert_document(&mut kv3, "d1", "hello", json!({}), 1)
        .unwrap();
    kv3.put(
        b"t/corrupt/bm25/doc/d1".to_vec(),
        b"{not valid json".to_vec(),
    )
    .unwrap();
    assert!(matches!(
        bm25.search_bm25(&kv3, "hello", &SearchFilter::default(), 5),
        Err(IndexError::Codec(_))
    ));
}
