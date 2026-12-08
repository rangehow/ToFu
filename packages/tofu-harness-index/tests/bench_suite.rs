//! Pure-Rust reproducible benchmark probe for `tofu-harness-index`.
//! Emits a structured `TOFU_BENCH_JSON:{...}` line when run with `--nocapture`.

#![forbid(unsafe_code)]

use std::time::Instant;

use serde_json::json;
use tofu_harness_index::{HybridDoc, HybridIndex, HybridQuery, IndexScope, MemKv, TemporalBoost};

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

    let mut kv = MemKv::new();
    let index = HybridIndex::cosine(IndexScope::for_tenant("bench", "memory").unwrap());

    let t_index = Instant::now();
    for i in 0..n_docs {
        let domain = match i % 5 {
            0 => "Rust TofuDB WAL 增量复制 BLAKE3 分段同步",
            1 => "OpenAI Responses prompt_cache_key KV 缓存命中优化",
            2 => "Git worktree Green Spine 二分回滚与 IntegrationRadar 冲突检测",
            3 => "Chrome MV3 WebSocket SoM 视觉标注坐标点击浏览器自动化",
            _ => "SSH ControlMaster ProxyJump 显存调度多设备集群控制",
        };
        let doc = HybridDoc {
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
        };
        index.upsert(&mut kv, doc).unwrap();
    }
    let index_ms = t_index.elapsed().as_secs_f64() * 1_000.0;

    let branch = kv.fork();
    let mut latencies_ns = Vec::with_capacity(n_queries);
    let mut total_hits = 0usize;
    for q in 0..n_queries {
        let query_text = match q % 4 {
            0 => "TofuDB WAL BLAKE3 增量复制",
            1 => "prompt_cache_key KV 缓存",
            2 => "Green Spine IntegrationRadar 二分回滚",
            _ => "WebSocket SoM 视觉标注",
        };
        let mut hq = HybridQuery::hybrid(query_text, deterministic_vec(q * 5, dim), 10);
        hq.temporal_boost = Some(TemporalBoost {
            reference_time_ms: now_ms,
            half_life_ms: 30 * 86_400_000,
            weight: 0.25,
        });
        let t0 = Instant::now();
        let hits = index.search(&branch, &hq).unwrap();
        latencies_ns.push(t0.elapsed().as_nanos());
        total_hits += hits.len();
    }
    latencies_ns.sort_unstable();
    assert!(total_hits >= n_queries);

    let report = json!({
        "suite": "tofu-harness-index",
        "bench": "hybrid_cjk_code_bm25_hnsw_rrf_1k",
        "docs": n_docs,
        "dim": dim,
        "queries": n_queries,
        "index_ms": (index_ms * 100.0).round() / 100.0,
        "query_p50_us": (percentile_us(&latencies_ns, 0.50) * 100.0).round() / 100.0,
        "query_p99_us": (percentile_us(&latencies_ns, 0.99) * 100.0).round() / 100.0,
    });
    println!("TOFU_BENCH_JSON:{report}");
}
