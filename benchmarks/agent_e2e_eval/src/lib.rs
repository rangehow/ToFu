//! End-to-End Long-Horizon Multi-Branch Agent Harness Evaluation Suite (`agent_e2e_eval`).
//!
//! ## Responsibility
//! Provides deterministic, reproducible end-to-end AI Agent Harness evaluation
//! infrastructure running the **exact same `AgentOrchestrator`** across three
//! pluggable `AgentStorageBackend` implementations under matched `Strict` durability:
//! 1. `tofu-harness-db` (O(1) COW branching + certified O(delta) context + idempotent
//!    tool receipts + branch-isolated BM25+HNSW hybrid memory + frontier recovery)
//! 2. Strong SQLite 3.46 (`WAL` + `synchronous=FULL` + 64 MiB page cache + cached
//!    prepared statements + FTS5 + raw `f32` BLOB cosine scan + shared-parent branches)
//! 3. JSONL File Harness (Codex / Claude Code-style append-only JSONL with `sync_data()`
//!    + file-copy branching + linear scans)
//!
//! ## Invariants
//! - `#![deny(unsafe_code)]` across the entire evaluation suite.
//! - Explicit multi-tenant `Scope` (`tenant_id`, `owner_id`) threaded through every
//!   backend API — single-user ergonomics with multi-tenant isolation preserved.
//! - Zero hardware-based work admission caps and zero hidden env-var tuning knobs.
//! - Every synthetic corpus, embedding, branch hypothesis, and query is generated
//!   deterministically from fixed `ChaCha8Rng` seeds so numbers are reproducible.

#![deny(unsafe_code)]

pub mod backend;
pub mod crash_eval;
pub mod jsonl_backend;
pub mod orchestrator;
pub mod report;
pub mod sqlite_backend;
pub mod tofu_backend;

use std::fmt;
use std::fs;
use std::path::Path;
use std::process::Command;

use rand::Rng;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::backend::AgentMemoryDoc;

/// Explicit error type for evaluation execution (zero panics on I/O, parse, or storage errors).
#[derive(Debug)]
pub struct EvalError(pub String);

impl EvalError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EvalError {}

impl From<std::io::Error> for EvalError {
    fn from(e: std::io::Error) -> Self {
        Self(format!("io error: {e}"))
    }
}

impl From<serde_json::Error> for EvalError {
    fn from(e: serde_json::Error) -> Self {
        Self(format!("json error: {e}"))
    }
}

impl From<rusqlite::Error> for EvalError {
    fn from(e: rusqlite::Error) -> Self {
        Self(format!("sqlite error: {e}"))
    }
}

impl From<tofu_harness_db::HarnessError> for EvalError {
    fn from(e: tofu_harness_db::HarnessError) -> Self {
        Self(format!("tofu-harness-db error: {e}"))
    }
}

impl From<tofu_engine::EngineError> for EvalError {
    fn from(e: tofu_engine::EngineError) -> Self {
        Self(format!("tofu-engine error: {e}"))
    }
}

/// Convenience result alias used throughout `agent_e2e_eval`.
pub type EvalResult<T> = Result<T, EvalError>;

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
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (pct / 100.0) * ((sorted.len() - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

/// Storage-tier filesystem and rotational hardware metadata captured via `df -T` and `lsblk`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageTierInfo {
    pub label: String,
    pub root_dir: String,
    pub device: String,
    pub filesystem: String,
    pub rotational: String,
}

impl StorageTierInfo {
    /// Probes filesystem type, block device, and rotational status for `root_dir`.
    pub fn probe(label: &str, root_dir: &Path) -> Self {
        let (device, filesystem) = probe_df_t(root_dir);
        let rotational = if filesystem == "tmpfs" || filesystem == "ramfs" {
            "RAM (tmpfs, zero physical disk fsync)".to_string()
        } else {
            probe_rotational(&device)
        };
        Self {
            label: label.to_string(),
            root_dir: root_dir.display().to_string(),
            device,
            filesystem,
            rotational,
        }
    }
}

/// Host hardware, OS, compiler, and SQLite environment metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnvironmentInfo {
    pub os_kernel: String,
    pub cpu_model: String,
    pub cpu_logical_cores: usize,
    pub total_memory_gb: f64,
    pub rustc_version: String,
    pub sqlite_version: String,
    pub build_profile: String,
    pub timestamp_utc: String,
}

impl EnvironmentInfo {
    /// Collects live host environment metadata.
    pub fn collect() -> Self {
        let os_kernel = run_cmd_trimmed("uname", &["-srmo"])
            .or_else(|| run_cmd_trimmed("uname", &["-srm"]))
            .unwrap_or_else(|| "unknown".into());
        let cpu_model = read_cpu_model().unwrap_or_else(|| "unknown".into());
        let cpu_logical_cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let total_memory_gb = read_total_mem_gb().unwrap_or(0.0);
        let rustc_version =
            run_cmd_trimmed("rustc", &["--version"]).unwrap_or_else(|| "unknown".into());
        let sqlite_version = rusqlite::version().to_string();
        let build_profile = if cfg!(debug_assertions) {
            "debug (unoptimized)".to_string()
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
    if let Ok(raw) = fs::read_to_string("/proc/cpuinfo") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                if let Some((_, val)) = rest.split_once(':') {
                    return Some(val.trim().to_string());
                }
            }
        }
    }
    run_cmd_trimmed("sysctl", &["-n", "machdep.cpu.brand_string"])
}

fn read_total_mem_gb() -> Option<f64> {
    if let Ok(raw) = fs::read_to_string("/proc/meminfo") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some((kb / (1024.0 * 1024.0) * 10.0).round() / 10.0);
            }
        }
    }
    if let Some(bytes_str) = run_cmd_trimmed("sysctl", &["-n", "hw.memsize"]) {
        if let Ok(bytes) = bytes_str.parse::<f64>() {
            return Some((bytes / (1024.0 * 1024.0 * 1024.0) * 10.0).round() / 10.0);
        }
    }
    None
}

fn probe_df_t(path: &Path) -> (String, String) {
    if let Some(out) = run_cmd_trimmed("df", &["-T", &path.display().to_string()]) {
        let mut lines = out.lines();
        let _header = lines.next();
        if let Some(row) = lines.next() {
            let cols: Vec<&str> = row.split_whitespace().collect();
            if cols.len() >= 2 {
                return (cols[0].to_string(), cols[1].to_string());
            }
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

/// Converts bytes to mebibytes (`MiB`) as `f64`.
#[inline]
pub fn bytes_to_mb(bytes: u64) -> f64 {
    (bytes as f64) / (1024.0 * 1024.0)
}

// ============================================================================
// Transparent LLM Token Pricing & Tool Latency Cost Model (Scenario B)
// ============================================================================

/// Explicit, deterministic LLM pricing & latency cost model for Crash Economics (Scenario B).
///
/// Modeled on frontier coding-model pricing (e.g., Claude Sonnet / GPT-4o class)
/// and realistic SWE tool calls (test suite / Docker build / migration / API deploy).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct AgentCostModel {
    pub input_tokens_per_step: u64,
    pub output_tokens_per_step: u64,
    pub input_usd_per_1m_tokens: f64,
    pub output_usd_per_1m_tokens: f64,
    pub modeled_llm_latency_sec_per_step: f64,
    pub modeled_tool_latency_sec_per_call: f64,
    pub tool_interval_steps: usize,
}

impl Default for AgentCostModel {
    fn default() -> Self {
        Self {
            input_tokens_per_step: 4_000,
            output_tokens_per_step: 600,
            input_usd_per_1m_tokens: 3.0,
            output_usd_per_1m_tokens: 15.0,
            modeled_llm_latency_sec_per_step: 2.5,
            modeled_tool_latency_sec_per_call: 12.0,
            tool_interval_steps: 5,
        }
    }
}

impl AgentCostModel {
    /// Total tokens (input + output) consumed per LLM step.
    pub fn tokens_per_step(&self) -> u64 {
        self.input_tokens_per_step + self.output_tokens_per_step
    }

    /// Exact USD cost of a single LLM step.
    pub fn usd_per_step(&self) -> f64 {
        (self.input_tokens_per_step as f64) * self.input_usd_per_1m_tokens / 1_000_000.0
            + (self.output_tokens_per_step as f64) * self.output_usd_per_1m_tokens / 1_000_000.0
    }

    /// Exact micro-USD integer cost of a single LLM step (for `TokenUsage::cost_micro_usd`).
    pub fn micro_usd_per_step(&self) -> u64 {
        (self.usd_per_step() * 1_000_000.0).round() as u64
    }

    /// Exact USD cost for `steps` LLM steps.
    pub fn usd_for_steps(&self, steps: u64) -> f64 {
        (steps as f64) * self.usd_per_step()
    }

    /// Exact modeled wall-clock seconds for `steps` LLM steps + `tools` expensive tool calls.
    pub fn modeled_wall_sec(&self, steps: u64, tools: u64) -> f64 {
        (steps as f64) * self.modeled_llm_latency_sec_per_step
            + (tools as f64) * self.modeled_tool_latency_sec_per_call
    }
}

// ============================================================================
// Deterministic SWE Codebase Corpus & Vector / Merkle Utilities
// ============================================================================

/// Subsystem topics defining the synthetic SWE codebase corpus for Scenario A.
pub const SUBSYSTEM_TOPICS: [(&str, &str); 16] = [
    (
        "cow_btree",
        "Copy-on-Write B+Tree split merge subtree skip page checksum invariant",
    ),
    (
        "wal_recovery",
        "Write-Ahead Log hash chain fdatasync torn tail crash replay durability",
    ),
    (
        "hnsw_vector",
        "HNSW hierarchical navigable small world cosine dense vector recall graph",
    ),
    (
        "bm25_lexical",
        "Okapi BM25 inverted postings CJK bigram tokenization reciprocal rank fusion",
    ),
    (
        "occ_mvcc",
        "Optimistic Concurrency Control MVCC snapshot isolation phantom range fence",
    ),
    (
        "tool_ledger",
        "Idempotent Tool Ledger OutcomeUnknown intent receipt reconciliation fence",
    ),
    (
        "merkle_cursor",
        "Certified Context Cursor BLAKE3 Merkle chain O(delta) prefix verification",
    ),
    (
        "blob_chunker",
        "Content-Addressed Chunked Blob SHA-256 deduplication Zstd block compression",
    ),
    (
        "aead_crypto",
        "AES-256-GCM at-rest encryption nonce domain separation envelope tag",
    ),
    (
        "checkpoint_pin",
        "Durable Workflow Checkpoint snapshot pin O(1) time-travel branch fork",
    ),
    (
        "tenant_scope",
        "Multi-Tenant Scope isolation owner namespace bijective prefix authorization",
    ),
    (
        "gc_compactor",
        "Exact Mark-and-Sweep GC packed segment compaction zero-bloat reclamation",
    ),
    (
        "shadow_vfs",
        "ReadOnlyShadowVfs offline store verification salvage zero-mutation audit",
    ),
    (
        "sse_streaming",
        "Server-Sent Events commit broadcast stream multi-agent swarm notification",
    ),
    (
        "query_planner",
        "Vectorized Query Planner bloom join selectivity predicate pushdown cache",
    ),
    (
        "hybrid_reranker",
        "Episodic Semantic Memory temporal decay half-life boost hybrid reranking",
    ),
];

/// Deterministic SWE codebase corpus with base memories, subsystem centroids, and helpers.
#[derive(Clone, Debug)]
pub struct SweCodebaseCorpus {
    pub embedding_dim: usize,
    pub base_memories: Vec<AgentMemoryDoc>,
    pub centroids: Vec<Vec<f32>>,
}

impl SweCodebaseCorpus {
    /// Generates `doc_count` deterministic SWE code/doc memories across 16 subsystems.
    pub fn generate(seed: u64, doc_count: usize, embedding_dim: usize) -> Self {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let num_clusters = SUBSYSTEM_TOPICS.len();

        let mut centroids: Vec<Vec<f32>> = Vec::with_capacity(num_clusters);
        for c in 0..num_clusters {
            let mut v = vec![0.0_f32; embedding_dim];
            for (j, slot) in v.iter_mut().enumerate() {
                let base: f32 = rng.random_range(-0.30..0.30);
                let boost = if (j % num_clusters) == c { 1.5 } else { 0.0 };
                *slot = base + boost;
            }
            normalize_in_place(&mut v);
            centroids.push(v);
        }

        let mut base_memories = Vec::with_capacity(doc_count);
        for i in 0..doc_count {
            let cluster = i % num_clusters;
            let (subsystem, topic) = SUBSYSTEM_TOPICS[cluster];
            let file_idx = i / num_clusters;
            let text = format!(
                "CodebaseDoc {i:04} [src/{subsystem}/mod_{file_idx:02}.rs]: {topic}. \
                 Static analysis note #{i}: verified invariant boundary, lock ordering, \
                 error propagation, and regression test coverage for subsystem_{subsystem}."
            );
            let mut emb = centroids[cluster].clone();
            for slot in &mut emb {
                *slot += rng.random_range(-0.16..0.16);
            }
            normalize_in_place(&mut emb);

            base_memories.push(AgentMemoryDoc {
                id: format!("base_mem_{i:04}"),
                namespace: subsystem.to_string(),
                text,
                embedding: Some(emb),
                metadata: json!({
                    "origin": "base",
                    "subsystem": subsystem,
                    "cluster": cluster,
                    "file_idx": file_idx,
                }),
                created_at_ms: 1_700_000_000_000 + (i as u64) * 100,
            });
        }

        Self {
            embedding_dim,
            base_memories,
            centroids,
        }
    }

    /// Generates a branch-unique atomic alphanumeric token that MUST NEVER leak into sibling branches.
    pub fn branch_unique_token(branch_idx: usize, disc_idx: usize) -> String {
        format!("brdisc{branch_idx:02}d{disc_idx:02}z7q")
    }

    /// Generates a deterministic branch-local discovery memory for candidate `branch_idx`.
    pub fn make_branch_discovery(
        &self,
        branch_idx: usize,
        disc_idx: usize,
    ) -> AgentMemoryDoc {
        let cluster = branch_idx % self.centroids.len();
        let (subsystem, topic) = SUBSYSTEM_TOPICS[cluster];
        let token = Self::branch_unique_token(branch_idx, disc_idx);
        let mut rng = ChaCha8Rng::seed_from_u64(
            0x5EED_B000_u64
                .wrapping_add((branch_idx as u64) * 1_009)
                .wrapping_add((disc_idx as u64) * 97),
        );
        let mut emb = self.centroids[cluster].clone();
        for slot in &mut emb {
            *slot += rng.random_range(-0.08..0.08);
        }
        normalize_in_place(&mut emb);

        AgentMemoryDoc {
            id: format!("disc_br{branch_idx:02}_{disc_idx:02}"),
            namespace: subsystem.to_string(),
            text: format!(
                "Hypothesis cand-{branch_idx:02} discovery #{disc_idx} {token} in {subsystem}: \
                 {topic}. Candidate fix isolates root cause with zero regression across edge cases."
            ),
            embedding: Some(emb),
            metadata: json!({
                "origin": "branch_local",
                "branch_idx": branch_idx,
                "disc_idx": disc_idx,
                "subsystem": subsystem,
                "cluster": cluster,
            }),
            created_at_ms: 1_700_001_000_000
                + (branch_idx as u64) * 10_000
                + (disc_idx as u64) * 500,
        }
    }

    /// Generates a deterministic hybrid query vector for a target subsystem cluster.
    pub fn make_cluster_query_vector(&self, cluster: usize, salt: u64) -> Vec<f32> {
        let mut rng = ChaCha8Rng::seed_from_u64(0x9100_0000_u64.wrapping_add(salt * 31));
        let mut emb = self.centroids[cluster % self.centroids.len()].clone();
        for slot in &mut emb {
            *slot += rng.random_range(-0.10..0.10);
        }
        normalize_in_place(&mut emb);
        emb
    }
}

/// Generates realistic, deterministic agent step content (~360 bytes) for any scenario.
pub fn make_agent_step_content(branch: &str, ordinal: u64, phase: &str) -> String {
    let (subsystem, _) = SUBSYSTEM_TOPICS[(ordinal as usize) % SUBSYSTEM_TOPICS.len()];
    format!(
        "[{branch} step #{ordinal:05}] phase={phase} subsystem={subsystem} :: \
         Assembled certified execution context, inspected candidate patch diff & hybrid \
         codebase memories, validated invariant assertions and token budget before committing \
         next deterministic agent action frame."
    )
}

/// Normalizes an `f32` slice in-place to unit L2 norm.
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

/// Computes L2 norm of an `f32` vector.
#[inline]
pub fn l2_norm(v: &[f32]) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

/// Encodes an `f32` slice into compact little-endian bytes for SQLite BLOB storage.
pub fn encode_f32_le(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for &x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

/// Decodes little-endian `f32` bytes into `dst`, reusing allocation across rows.
pub fn decode_f32_le_into(bytes: &[u8], dst: &mut Vec<f32>) {
    dst.clear();
    let count = bytes.len() / 4;
    dst.reserve(count);
    for chunk in bytes.chunks_exact(4) {
        dst.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
}

/// Canonical BLAKE3 Merkle step hash & running chain digest used by SQLite & JSONL
/// backends to match `tofu-harness-db`'s cryptographic verification work per step.
pub fn compute_eval_merkle_step(
    prev_content_hash: &[u8; 32],
    prev_chain_digest: &[u8; 32],
    step_id: &str,
    ordinal: u64,
    role: &str,
    content: &str,
) -> ([u8; 32], [u8; 32]) {
    let mut ch = blake3::Hasher::new();
    ch.update(b"agent-e2e-eval:step-content:v1\0");
    ch.update(prev_content_hash);
    ch.update(&ordinal.to_be_bytes());
    ch.update(&(step_id.len() as u64).to_be_bytes());
    ch.update(step_id.as_bytes());
    ch.update(&(role.len() as u64).to_be_bytes());
    ch.update(role.as_bytes());
    ch.update(&(content.len() as u64).to_be_bytes());
    ch.update(content.as_bytes());
    let content_hash = *ch.finalize().as_bytes();

    let mut cd = blake3::Hasher::new();
    cd.update(b"agent-e2e-eval:step-chain:v1\0");
    cd.update(prev_chain_digest);
    cd.update(&content_hash);
    let chain_digest = *cd.finalize().as_bytes();

    (content_hash, chain_digest)
}
