//! Shared telemetry, environment inspection, deterministic workload generators,
//! and backend harnesses for the `harness_db_bench` head-to-head benchmark suite.
//!
//! ## Responsibility
//! Provides deterministic, zero-strawman benchmarking primitives comparing:
//! 1. `tofu-harness-db` (`Durability::Strict` `fdatasync`, COW B+Tree + WAL + BLAKE3 + BM25/HNSW)
//! 2. Tuned SQLite 3.x (`WAL` + `synchronous=FULL` + 64 MiB cache + prepared statements + FTS5 + BLOB cosine scan)
//! 3. JSONL append-only file harness (`sync_data()` per step, file copy on fork, linear scan)
//!
//! ## Invariants
//! - All synthetic data (steps, CJK/English memory documents, 128-dim clustered
//!   embeddings, queries) is generated deterministically from fixed `ChaCha8Rng` seeds.
//! - All durability-sensitive comparisons run on the same local filesystem (`std::env::temp_dir()`)
//!   with exact filesystem (`df -T`), disk rotational status (`lsblk`), CPU, RAM,
//!   rustc, and bundled SQLite version captured into both `results.json` and `RESULTS.md`.

pub mod benches;
pub mod jsonl_harness;
pub mod report;
pub mod sqlite_harness;

use std::fs;
use std::path::Path;
use std::process::Command;

use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Summary latency statistics in milliseconds computed from raw sample durations.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LatencyStatsMs {
    pub samples: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

impl LatencyStatsMs {
    /// Computes sorted percentile statistics from raw millisecond samples.
    pub fn from_samples_ms(mut samples: Vec<f64>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let mean_ms = samples.iter().sum::<f64>() / (n as f64);
        Self {
            samples: n,
            min_ms: samples[0],
            p50_ms: percentile_sorted(&samples, 50.0),
            p95_ms: percentile_sorted(&samples, 95.0),
            p99_ms: percentile_sorted(&samples, 99.0),
            max_ms: samples[n - 1],
            mean_ms,
        }
    }
}

fn percentile_sorted(sorted: &[f64], pct: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (pct / 100.0) * ((sorted.len() - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

/// Captures exact hardware, OS, filesystem (`df -T`), compiler, and SQLite metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvironmentInfo {
    pub os_kernel: String,
    pub cpu_model: String,
    pub cpu_logical_cores: usize,
    pub total_memory_gb: f64,
    pub temp_dir: String,
    pub temp_dir_filesystem: String,
    pub temp_dir_device: String,
    pub temp_dir_rotational: String,
    pub rustc_version: String,
    pub sqlite_version: String,
    pub build_profile: String,
    pub timestamp_utc: String,
}

impl EnvironmentInfo {
    /// Collects live environment metadata for the directory `probe_dir`.
    pub fn collect(probe_dir: &Path) -> Self {
        let os_kernel = run_cmd_trimmed("uname", &["-srmo"]).unwrap_or_else(|| "unknown".into());
        let cpu_model = read_cpu_model().unwrap_or_else(|| "unknown".into());
        let cpu_logical_cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let total_memory_gb = read_total_mem_gb().unwrap_or(0.0);

        let (temp_dir_device, temp_dir_filesystem) = probe_df_t(probe_dir);
        let temp_dir_rotational = probe_rotational(&temp_dir_device);
        let rustc_version =
            run_cmd_trimmed("rustc", &["--version"]).unwrap_or_else(|| "unknown".into());
        let sqlite_version = rusqlite::version().to_string();
        let build_profile = if cfg!(debug_assertions) {
            "debug (WARNING: unoptimized!)".to_string()
        } else {
            "release (optimized)".to_string()
        };
        let timestamp_utc = run_cmd_trimmed("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"])
            .unwrap_or_else(|| "unknown".into());

        Self {
            os_kernel,
            cpu_model,
            cpu_logical_cores,
            total_memory_gb,
            temp_dir: probe_dir.display().to_string(),
            temp_dir_filesystem,
            temp_dir_device,
            temp_dir_rotational,
            rustc_version,
            sqlite_version,
            build_profile,
            timestamp_utc,
        }
    }
}

fn run_cmd_trimmed(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn read_cpu_model() -> Option<String> {
    let raw = fs::read_to_string("/proc/cpuinfo").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("model name") {
            if let Some((_, val)) = rest.split_once(':') {
                return Some(val.trim().to_string());
            }
        }
    }
    None
}

fn read_total_mem_gb() -> Option<f64> {
    let raw = fs::read_to_string("/proc/meminfo").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kb / (1024.0 * 1024.0) * 10.0).round() / 10.0);
        }
    }
    None
}

fn probe_df_t(path: &Path) -> (String, String) {
    let Some(out) = run_cmd_trimmed("df", &["-T", &path.display().to_string()]) else {
        return ("unknown".into(), "unknown".into());
    };
    let mut lines = out.lines();
    let _header = lines.next();
    if let Some(row) = lines.next() {
        let cols: Vec<&str> = row.split_whitespace().collect();
        if cols.len() >= 2 {
            return (cols[0].to_string(), cols[1].to_string());
        }
    }
    ("unknown".into(), "unknown".into())
}

fn probe_rotational(device: &str) -> String {
    if let Some(out) = run_cmd_trimmed("lsblk", &["-s", "-no", "ROTA,MODEL", device]) {
        let mut fallback: Option<String> = None;
        for line in out.lines() {
            let t = line.trim();
            let (kind, rest) = if let Some(r) = t.strip_prefix('1') {
                ("HDD (ROTA=1", r.trim())
            } else if let Some(r) = t.strip_prefix('0') {
                ("SSD/NVMe (ROTA=0", r.trim())
            } else {
                continue;
            };
            if !rest.is_empty() {
                return format!("{kind}, {rest})");
            }
            if fallback.is_none() {
                fallback = Some(format!("{kind})"));
            }
        }
        if let Some(fb) = fallback {
            return fb;
        }
    }
    "unknown".into()
}

/// Recursively computes exact total byte footprint of all regular files under `dir`.
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&path));
            }
        }
    }
    total
}

/// Generates realistic, deterministic agent step content of ~350–450 bytes for ordinal `i`.
pub fn make_step_content(ordinal: u64, branch: &str) -> String {
    const PHASES: [&str; 6] = [
        "analyze_query_plan",
        "inspect_storage_blocks",
        "verify_merkle_prefix",
        "evaluate_candidate_patch",
        "reconcile_tool_side_effect",
        "synthesize_memory_summary",
    ];
    let phase = PHASES[(ordinal as usize) % PHASES.len()];
    format!(
        "[{branch} step #{ordinal:06}] phase={phase} :: Evaluated execution frontier state, \
         verified deterministic BLAKE3 digest chain, inspected index page layout and memory \
         hit diagnostics for cluster_{:02}, prepared next action payload with token budget check.",
        ordinal % 32
    )
}

/// Deterministic hybrid memory document combining CJK + English technical text and
/// a normalized 128-dimensional clustered embedding vector.
#[derive(Clone, Debug)]
pub struct BenchMemoryDoc {
    pub id: String,
    pub namespace: String,
    pub text: String,
    pub embedding: Vec<f32>,
    pub cluster_id: usize,
    pub metadata: Value,
    pub created_at_ms: u64,
}

/// Deterministic hybrid query with both lexical (CJK/English) text and dense 128-dim embedding.
#[derive(Clone, Debug)]
pub struct BenchHybridQuery {
    pub text: String,
    pub embedding: Vec<f32>,
    pub target_cluster: usize,
}

/// Generates `doc_count` deterministic clustered 128-dim embeddings + bilingual English/CJK
/// technical memory documents and `query_count` matching evaluation queries.
pub fn generate_hybrid_corpus(
    seed: u64,
    doc_count: usize,
    dim: usize,
    num_clusters: usize,
    query_count: usize,
) -> (Vec<BenchMemoryDoc>, Vec<BenchHybridQuery>, Vec<Vec<f32>>) {
    const CLUSTER_TOPICS: [(&str, &str); 16] = [
        ("cow_btree", "Copy-on-Write B+Tree 分支快照 structural diff subtree skip"),
        ("wal_durability", "Write-Ahead Log 哈希链 fdatasync crash recovery torn tail"),
        ("hnsw_vector", "HNSW 层次导航小世界 dense cosine vector approximate nearest neighbor"),
        ("bm25_lexical", "Okapi BM25 倒排索引 CJK bigram tokenization reciprocal rank fusion"),
        ("occ_mvcc", "Optimistic Concurrency Control 乐观并发 MVCC snapshot phantom detection"),
        ("tool_ledger", "Idempotent Tool Ledger 工具幂等账本 OutcomeUnknown crash frontier"),
        ("merkle_cursor", "Certified Context Cursor 默克尔链 O(delta) prefix verification epoch"),
        ("blob_dedup", "Content-Addressed Chunked Blob 去重分块 SHA-256 Zstd compression"),
        ("aead_crypto", "AES-256-GCM 静态加密 envelope checksum domain separation nonce"),
        ("langgraph_cp", "Workflow Checkpoint 图状态检查点 time-travel fork parent chain"),
        ("multi_tenant", "Multi-Tenant Scope 多租户隔离 owner namespace bijective prefix"),
        ("mark_sweep_gc", "Exact Mark-and-Sweep GC 精确垃圾回收 packed segment compaction"),
        ("shadow_verify", "ReadOnlyShadowVfs 离线校验 salvage recovery zero mutation"),
        ("sse_streaming", "Server-Sent Events 实时提交推送 commit broadcast multi-agent swarm"),
        ("query_planner", "Distributed Query Planner 分布式查询优化 vectorized SIMD bloom join"),
        ("agent_memory", "Episodic Semantic Memory 代理长期记忆 temporal decay half-life boost"),
    ];

    let mut rng = ChaCha8Rng::seed_from_u64(seed);

    // Build well-separated unit-normalized cluster centroids in R^dim.
    let mut centroids: Vec<Vec<f32>> = Vec::with_capacity(num_clusters);
    for c in 0..num_clusters {
        let mut v = vec![0.0_f32; dim];
        for (j, slot) in v.iter_mut().enumerate() {
            // Structured orthogonal emphasis + seeded random projection.
            let base: f32 = rng.random_range(-0.35..0.35);
            let boost = if (j % num_clusters) == c { 1.4 } else { 0.0 };
            *slot = base + boost;
        }
        normalize_in_place(&mut v);
        centroids.push(v);
    }

    let mut docs = Vec::with_capacity(doc_count);
    for i in 0..doc_count {
        let cluster_id = i % num_clusters;
        let (ns, topic) = CLUSTER_TOPICS[cluster_id % CLUSTER_TOPICS.len()];
        let sub_tag = format!("module_{:02}", (i / num_clusters) % 25);
        let text = format!(
            "Doc {i:04} [{ns} / {sub_tag}]: {topic}. 实验记录#{i} validates latency p99, \
             durability invariant, and branch isolation under workload_group_{:02}.",
            i % 10
        );

        let mut emb = centroids[cluster_id].clone();
        for slot in &mut emb {
            *slot += rng.random_range(-0.18..0.18);
        }
        normalize_in_place(&mut emb);

        docs.push(BenchMemoryDoc {
            id: format!("mem_{i:05}"),
            namespace: ns.to_string(),
            text,
            embedding: emb,
            cluster_id,
            metadata: json!({
                "cluster": cluster_id,
                "tier": if i % 4 == 0 { "hot" } else { "warm" },
                "sub_tag": sub_tag,
            }),
            created_at_ms: 1_700_000_000_000 + (i as u64) * 1_000,
        });
    }

    let mut queries = Vec::with_capacity(query_count);
    for q in 0..query_count {
        let target_cluster = q % num_clusters;
        let (ns, topic) = CLUSTER_TOPICS[target_cluster % CLUSTER_TOPICS.len()];
        // Pick a realistic bilingual query phrase from the cluster topic + sub-tag.
        let terms: Vec<&str> = topic.split_whitespace().collect();
        let query_text = format!(
            "{} {} {} module_{:02}",
            terms.first().copied().unwrap_or(ns),
            terms.get(2).copied().unwrap_or("检索"),
            terms.last().copied().unwrap_or("invariant"),
            q % 25
        );
        let mut emb = centroids[target_cluster].clone();
        for slot in &mut emb {
            *slot += rng.random_range(-0.12..0.12);
        }
        normalize_in_place(&mut emb);

        queries.push(BenchHybridQuery {
            text: query_text,
            embedding: emb,
            target_cluster,
        });
    }

    (docs, queries, centroids)
}

/// Normalizes a float vector in-place to unit L2 norm.
pub fn normalize_in_place(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Computes exact cosine similarity between two equal-length vectors.
#[inline]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0_f32;
    let mut na = 0.0_f32;
    let mut nb = 0.0_f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom == 0.0 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

/// Computes exact cosine similarity using precomputed L2 norms.
#[inline]
pub fn cosine_similarity_with_norms(a: &[f32], norm_a: f32, b: &[f32], norm_b: f32) -> f32 {
    let denom = norm_a * norm_b;
    if denom == 0.0 {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
    }
    (dot / denom).clamp(-1.0, 1.0)
}

/// Encodes `f32` slice as compact little-endian bytes for SQLite BLOB vector storage.
pub fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decodes little-endian `f32` bytes into `dst` (reusing allocation across rows).
pub fn decode_f32_le_into(bytes: &[u8], dst: &mut Vec<f32>) {
    dst.clear();
    let count = bytes.len() / 4;
    dst.reserve(count);
    for chunk in bytes.chunks_exact(4) {
        dst.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
}

/// Computes canonical BLAKE3 Merkle step hash & chain digest matching `tofu-harness-db`
/// complexity so SQLite & JSONL execute identical cryptographic work when verifying context.
pub fn compute_bench_merkle_step(
    prev_content_hash: &[u8; 32],
    prev_chain_digest: &[u8; 32],
    step_id: &str,
    ordinal: u64,
    content: &str,
) -> ([u8; 32], [u8; 32]) {
    let mut ch = blake3::Hasher::new();
    ch.update(b"bench:step-content:v1\0");
    ch.update(prev_content_hash);
    ch.update(&ordinal.to_be_bytes());
    ch.update(step_id.as_bytes());
    ch.update(content.as_bytes());
    let content_hash = *ch.finalize().as_bytes();

    let mut cd = blake3::Hasher::new();
    cd.update(b"bench:step-chain:v1\0");
    cd.update(prev_chain_digest);
    cd.update(&content_hash);
    let chain_digest = *cd.finalize().as_bytes();
    (content_hash, chain_digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_stats_percentiles_are_exact() {
        let stats = LatencyStatsMs::from_samples_ms(vec![10.0, 20.0, 30.0, 40.0, 50.0]);
        assert_eq!(stats.samples, 5);
        assert_eq!(stats.min_ms, 10.0);
        assert_eq!(stats.p50_ms, 30.0);
        assert_eq!(stats.max_ms, 50.0);
        assert!((stats.mean_ms - 30.0).abs() < 1e-9);
    }

    #[test]
    fn hybrid_corpus_generation_is_deterministic_and_normalized() {
        let (d1, q1, _) = generate_hybrid_corpus(42, 64, 128, 16, 8);
        let (d2, q2, _) = generate_hybrid_corpus(42, 64, 128, 16, 8);
        assert_eq!(d1.len(), 64);
        assert_eq!(q1.len(), 8);
        assert_eq!(d1[0].text, d2[0].text);
        assert_eq!(d1[0].embedding, d2[0].embedding);
        assert_eq!(q1[0].embedding, q2[0].embedding);
        let norm: f32 = d1[0].embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
    }
}
