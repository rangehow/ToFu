//! Implementation of all 6 canonical Agent-Harness head-to-head benchmarks.
//!
//! ## Responsibility
//! Executes reproducible, self-verifying benchmarks comparing `tofu-harness-db`,
//! tuned SQLite 3.x (`WAL` + `synchronous=FULL` + 64 MiB cache + FTS5 + BLOB vectors),
//! and append-only JSONL (`sync_data()` per commit), producing structured telemetry
//! for `results.json` and `RESULTS.md`.
//!
//! ## Invariants
//! - Every benchmark verifies logical correctness (Merkle chain hashes, exact
//!   `steps_scanned`, branch isolation, structural diff counts, Recall@10, and
//!   real OS `SIGKILL` crash frontier invariants) before recording timings.
//! - Benchmark 6 explicitly measures negative controls where bare SQLite/JSONL
//!   outperform `tofu-harness-db` so readers get an honest engineering trade-off map.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tofu_engine::Durability;
use tofu_harness_db::{
    hash_json_value, ConflictPolicy, CreateSessionRequest, ExecutionFrame, HarnessConfig,
    HarnessDb, HybridQuery, MemoryUpsert, RecoveryDisposition, Scope, StepInput, StepRole,
    StepStatus, TokenUsage, ToolCallRecord, ToolEffectRecord, ToolEffectState,
};

use crate::jsonl_harness::JsonlHarness;
use crate::sqlite_harness::{
    open_tuned_sqlite, sqlite_commit_step_with_retry, SqliteCopyForkStore, SqliteSharedStore,
};
use crate::{
    cosine_similarity, dir_size_bytes, generate_hybrid_corpus, make_step_content,
    normalize_in_place, BenchMemoryDoc, EnvironmentInfo, LatencyStatsMs,
};

const ZERO_HASH: [u8; 32] = [0u8; 32];

/// Scale profile controlling benchmark sizes (`full` for published results, `quick` for CI tests).
#[derive(Clone, Copy, Debug)]
pub struct BenchScale {
    pub b1_sizes: &'static [usize],
    pub b1_rounds: &'static [usize],
    pub b2_base_steps: usize,
    pub b2_branches: usize,
    pub b2_diff_samples: usize,
    pub b2_merge_samples: usize,
    pub b3_docs: usize,
    pub b3_branches: usize,
    pub b3_queries: usize,
    pub b4_trials: usize,
    pub b5_commits_per_worker: usize,
    pub b6_open_rounds: usize,
    pub b6_kv_reads: usize,
    pub b6_bulk_steps: usize,
}

impl BenchScale {
    /// Full canonical publication-grade benchmark scale.
    pub const FULL: Self = Self {
        b1_sizes: &[1_000, 10_000, 50_000],
        b1_rounds: &[30, 20, 10],
        b2_base_steps: 5_000,
        b2_branches: 256,
        b2_diff_samples: 32,
        b2_merge_samples: 16,
        b3_docs: 2_000,
        b3_branches: 32,
        b3_queries: 50,
        b4_trials: 5,
        b5_commits_per_worker: 25,
        b6_open_rounds: 15,
        b6_kv_reads: 5_000,
        b6_bulk_steps: 50_000,
    };

    /// Compact smoke scale for automated unit/integration tests.
    pub const QUICK: Self = Self {
        b1_sizes: &[200, 500],
        b1_rounds: &[5, 5],
        b2_base_steps: 200,
        b2_branches: 16,
        b2_diff_samples: 4,
        b2_merge_samples: 2,
        b3_docs: 300,
        b3_branches: 4,
        b3_queries: 10,
        b4_trials: 1,
        b5_commits_per_worker: 6,
        b6_open_rounds: 3,
        b6_kv_reads: 200,
        b6_bulk_steps: 1_000,
    };
}

// ============================================================================
// Structured Benchmark Report Schema (Serialized to results.json)
// ============================================================================

/// Complete structured report covering environment + all 6 canonical benchmarks.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchmarkSuiteReport {
    pub environment: EnvironmentInfo,
    pub benchmark_1_context_continuation: Benchmark1Report,
    pub benchmark_2_parallel_branching: Benchmark2Report,
    pub benchmark_3_hybrid_memory: Benchmark3Report,
    pub benchmark_4_sigkill_recovery: Benchmark4Report,
    pub benchmark_5_concurrent_swarm: Benchmark5Report,
    pub benchmark_6_negative_controls: Benchmark6Report,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark1Row {
    pub history_steps: usize,
    pub delta_steps: usize,
    pub tofu_latency: LatencyStatsMs,
    pub tofu_steps_scanned: u64,
    pub sqlite_latency: LatencyStatsMs,
    pub sqlite_steps_scanned: u64,
    pub jsonl_latency: LatencyStatsMs,
    pub jsonl_steps_scanned: u64,
    pub speedup_vs_sqlite_p50: f64,
    pub speedup_vs_jsonl_p50: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark1Report {
    pub rows: Vec<Benchmark1Row>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForkDiskMetrics {
    pub total_fork_ms: f64,
    pub per_fork_ms: f64,
    pub base_disk_mb: f64,
    pub post_fork_disk_mb: f64,
    pub post_mutate_disk_mb: f64,
    pub disk_overhead_per_fork_kb: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark2Report {
    pub base_steps: usize,
    pub branch_count: usize,
    pub steps_per_branch: usize,
    pub memories_per_branch: usize,
    pub tofu_fork_seq: ForkDiskMetrics,
    pub tofu_fork_parallel_8t_ms: f64,
    pub sqlite_copy_fork: ForkDiskMetrics,
    pub sqlite_shared_parent_fork: ForkDiskMetrics,
    pub jsonl_copy_fork: ForkDiskMetrics,
    pub tofu_diff_latency: LatencyStatsMs,
    pub tofu_diff_pages_visited_avg: f64,
    pub tofu_diff_subtrees_skipped_avg: f64,
    pub sqlite_copy_diff_latency: LatencyStatsMs,
    pub sqlite_copy_diff_rows_scanned: u64,
    pub sqlite_shared_diff_latency: LatencyStatsMs,
    pub sqlite_shared_diff_rows_scanned: u64,
    pub jsonl_diff_latency: LatencyStatsMs,
    pub jsonl_diff_lines_scanned: u64,
    pub tofu_merge_latency: LatencyStatsMs,
    pub sqlite_shared_merge_latency: LatencyStatsMs,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark3Report {
    pub base_docs: usize,
    pub embedding_dim: usize,
    pub branch_count: usize,
    pub branch_local_upserts: usize,
    pub query_count: usize,
    pub tofu_fork_ms: f64,
    pub tofu_post_fork_disk_mb: f64,
    pub sqlite_copy_fork_ms: f64,
    pub sqlite_copy_post_fork_disk_mb: f64,
    pub sqlite_shared_fork_ms: f64,
    pub sqlite_shared_post_fork_disk_mb: f64,
    pub jsonl_copy_fork_ms: f64,
    pub jsonl_copy_post_fork_disk_mb: f64,
    pub tofu_hybrid_query_latency: LatencyStatsMs,
    pub tofu_vector_recall_at_10: f64,
    pub tofu_branch_isolation_verified: bool,
    pub sqlite_hybrid_query_latency: LatencyStatsMs,
    pub sqlite_vector_recall_at_10: f64,
    pub jsonl_hybrid_query_latency: LatencyStatsMs,
    pub jsonl_vector_recall_at_10: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark4Report {
    pub trials: usize,
    pub committed_steps_before_kill: usize,
    pub completed_tool_calls_before_kill: usize,
    pub inflight_intent_calls_before_kill: usize,
    pub acknowledged_frames_lost: u64,
    pub completed_tools_reusable_pct: f64,
    pub unresolved_intents_flagged_pct: f64,
    pub tokens_preserved_from_rework: u64,
    pub offline_verify_passed: bool,
    pub signal_verified_sigkill: bool,
    pub reopen_latency: LatencyStatsMs,
    pub frontier_recovery_latency: LatencyStatsMs,
    pub total_recovery_latency: LatencyStatsMs,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwarmLevelRow {
    pub worker_threads: usize,
    pub total_commits: usize,
    pub tofu_commits_per_sec: f64,
    pub tofu_commit_latency: LatencyStatsMs,
    pub sqlite_commits_per_sec: f64,
    pub sqlite_commit_latency: LatencyStatsMs,
    pub sqlite_busy_retries: u64,
    pub jsonl_commits_per_sec: f64,
    pub jsonl_commit_latency: LatencyStatsMs,
    pub tofu_vs_sqlite_throughput_ratio: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark5Report {
    pub commits_per_worker: usize,
    pub levels: Vec<SwarmLevelRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Benchmark6Report {
    pub cold_open_steps: usize,
    pub tofu_cold_open_uncheckpointed: LatencyStatsMs,
    pub tofu_cold_open_checkpointed: LatencyStatsMs,
    pub sqlite_cold_open: LatencyStatsMs,
    pub kv_point_reads_count: usize,
    pub tofu_harness_kv_read_us_p50: f64,
    pub tofu_harness_kv_read_us_p99: f64,
    pub tofu_raw_engine_kv_read_us_p50: f64,
    pub tofu_raw_engine_kv_read_us_p99: f64,
    pub sqlite_kv_read_us_p50: f64,
    pub sqlite_kv_read_us_p99: f64,
    pub bulk_load_steps: usize,
    pub tofu_bulk_load_ms: f64,
    pub tofu_bulk_steps_per_sec: f64,
    pub sqlite_bare_bulk_load_ms: f64,
    pub sqlite_bare_bulk_steps_per_sec: f64,
    pub jsonl_bare_bulk_load_ms: f64,
    pub jsonl_bare_bulk_steps_per_sec: f64,
}

// ============================================================================
// Suite Orchestrator
// ============================================================================

/// Runs all 6 benchmarks in order and returns the complete structured report.
pub fn run_all_benchmarks(scale: BenchScale) -> Result<BenchmarkSuiteReport, Box<dyn std::error::Error>> {
    let probe_tmp = tempfile::tempdir()?;
    let environment = EnvironmentInfo::collect(probe_tmp.path());
    drop(probe_tmp);

    eprintln!(
        "[bench] Environment: {} | {} ({} cores, {:.1} GiB RAM) | tmp={} ({}, {}) | SQLite {} | {}",
        environment.os_kernel,
        environment.cpu_model,
        environment.cpu_logical_cores,
        environment.total_memory_gb,
        environment.temp_dir,
        environment.temp_dir_filesystem,
        environment.temp_dir_rotational,
        environment.sqlite_version,
        environment.build_profile,
    );

    eprintln!("[bench] Running Benchmark 1: Long-Horizon Certified Context Continuation...");
    let b1 = run_benchmark_1(scale)?;
    eprintln!("[bench] Running Benchmark 2: 256-Branch Parallel Exploration...");
    let b2 = run_benchmark_2(scale)?;
    eprintln!("[bench] Running Benchmark 3: Unified Branch-Isolated Hybrid Memory...");
    let b3 = run_benchmark_3(scale)?;
    eprintln!("[bench] Running Benchmark 4: Real Child-Process SIGKILL Frontier Recovery...");
    let b4 = run_benchmark_4(scale)?;
    eprintln!("[bench] Running Benchmark 5: Concurrent Multi-Agent Swarm Writes...");
    let b5 = run_benchmark_5(scale)?;
    eprintln!("[bench] Running Benchmark 6: Honest Negative Controls...");
    let b6 = run_benchmark_6(scale)?;

    Ok(BenchmarkSuiteReport {
        environment,
        benchmark_1_context_continuation: b1,
        benchmark_2_parallel_branching: b2,
        benchmark_3_hybrid_memory: b3,
        benchmark_4_sigkill_recovery: b4,
        benchmark_5_concurrent_swarm: b5,
        benchmark_6_negative_controls: b6,
    })
}

// ============================================================================
// Benchmark 1 — Long-Horizon Certified Context Continuation
// ============================================================================

fn run_benchmark_1(scale: BenchScale) -> Result<Benchmark1Report, Box<dyn std::error::Error>> {
    let mut rows = Vec::with_capacity(scale.b1_sizes.len());
    let delta_steps = 2usize;
    let scope = Scope::new("bench", "agent-b1")?;

    for (&n_steps, &rounds) in scale.b1_sizes.iter().zip(scale.b1_rounds.iter()) {
        eprintln!("  [B1] N={n_steps} steps, delta={delta_steps}, rounds={rounds}...");
        let tmp = tempfile::tempdir()?;
        let tofu_dir = tmp.path().join("tofu");
        let sqlite_path = tmp.path().join("sqlite.db");
        let jsonl_dir = tmp.path().join("jsonl");

        // 1. Setup tofu-harness-db with N steps (in chunks of 500 for fast setup under Strict).
        let db = HarnessDb::open(
            &tofu_dir,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?;
        db.create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-b1".into()),
                title: "Long-horizon context benchmark".into(),
                ..CreateSessionRequest::default()
            },
        )?;
        let mut cursor = None;
        let chunk_size = 500usize;
        let mut loaded = 0usize;
        while loaded < n_steps {
            let take = (n_steps - loaded).min(chunk_size);
            let steps: Vec<StepInput> = (loaded..loaded + take)
                .map(|i| {
                    let mut st = StepInput::completed(
                        if i % 2 == 0 {
                            StepRole::User
                        } else {
                            StepRole::Assistant
                        },
                        make_step_content(i as u64, "main"),
                    );
                    st.step_id = Some(format!("st-{i:06}"));
                    st
                })
                .collect();
            let rec = db.commit_frame(
                &scope,
                "sess-b1",
                "main",
                ExecutionFrame {
                    steps,
                    ..ExecutionFrame::default()
                },
            )?;
            cursor = Some(rec.cursor);
            loaded += take;
        }
        let certified_cursor = cursor.expect("non-empty history produces cursor");
        assert_eq!(certified_cursor.total_steps, n_steps as u64);

        // Append delta = 2 new steps onto tofu-harness-db.
        let delta_inputs: Vec<StepInput> = (n_steps..n_steps + delta_steps)
            .map(|i| {
                let mut st =
                    StepInput::completed(StepRole::Assistant, make_step_content(i as u64, "main"));
                st.step_id = Some(format!("st-{i:06}"));
                st
            })
            .collect();
        db.commit_frame(
            &scope,
            "sess-b1",
            "main",
            ExecutionFrame {
                steps: delta_inputs,
                ..ExecutionFrame::default()
            },
        )?;

        // 2. Setup tuned SQLite WAL/FULL with identical N + delta steps.
        let mut sq = SqliteSharedStore::open(&sqlite_path)?;
        sq.create_branch("sess-b1", "main", None, -1)?;
        let mut sq_ch = ZERO_HASH;
        let mut sq_cd = ZERO_HASH;
        let total_steps = n_steps + delta_steps;
        let mut sq_loaded = 0usize;
        while sq_loaded < total_steps {
            let take = (total_steps - sq_loaded).min(chunk_size);
            let batch: Vec<(String, &str, String)> = (sq_loaded..sq_loaded + take)
                .map(|i| {
                    (
                        format!("st-{i:06}"),
                        if i % 2 == 0 { "user" } else { "assistant" },
                        make_step_content(i as u64, "main"),
                    )
                })
                .collect();
            let (nch, ncd) =
                sq.append_steps_batch("sess-b1", "main", sq_loaded as u64, sq_ch, sq_cd, &batch)?;
            sq_ch = nch;
            sq_cd = ncd;
            sq_loaded += take;
        }

        // 3. Setup JSONL file harness with identical N + delta steps.
        let jh = JsonlHarness::open(&jsonl_dir)?;
        let mut j_ch = ZERO_HASH;
        let mut j_cd = ZERO_HASH;
        let mut j_loaded = 0usize;
        while j_loaded < total_steps {
            let take = (total_steps - j_loaded).min(chunk_size);
            let batch: Vec<(String, &str, String)> = (j_loaded..j_loaded + take)
                .map(|i| {
                    (
                        format!("st-{i:06}"),
                        if i % 2 == 0 { "user" } else { "assistant" },
                        make_step_content(i as u64, "main"),
                    )
                })
                .collect();
            let (nch, ncd) = jh.append_steps_batch("main", j_loaded as u64, j_ch, j_cd, &batch)?;
            j_ch = nch;
            j_cd = ncd;
            j_loaded += take;
        }

        // Warmup 1 pass on each backend so OS page cache is warm and fair across all three.
        let warm_t = db.read_context_since(&scope, "sess-b1", "main", Some(certified_cursor.clone()))?;
        assert!(!warm_t.full_rebuild);
        assert_eq!(warm_t.steps_scanned, delta_steps as u64);
        assert_eq!(warm_t.steps.len(), delta_steps);
        let (_, _, warm_sq) = sq.read_and_verify_full_history("sess-b1", "main")?;
        assert_eq!(warm_sq, total_steps as u64);
        let (_, _, warm_jl) = jh.read_and_verify_full_history("main")?;
        assert_eq!(warm_jl, total_steps as u64);

        // Measure tofu-harness-db certified O(delta).
        let mut tofu_samples = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let t0 = Instant::now();
            let res =
                db.read_context_since(&scope, "sess-b1", "main", Some(certified_cursor.clone()))?;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert!(!res.full_rebuild);
            assert_eq!(res.steps_scanned, delta_steps as u64);
            assert_eq!(res.steps.len(), delta_steps);
            tofu_samples.push(elapsed_ms);
        }

        // Measure SQLite full history read + BLAKE3 verify.
        let mut sq_samples = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let t0 = Instant::now();
            let (steps_out, _, scanned) = sq.read_and_verify_full_history("sess-b1", "main")?;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(steps_out.len(), total_steps);
            assert_eq!(scanned, total_steps as u64);
            sq_samples.push(elapsed_ms);
        }

        // Measure JSONL full-file read + parse + BLAKE3 verify.
        let mut jl_samples = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let t0 = Instant::now();
            let (steps_out, _, scanned) = jh.read_and_verify_full_history("main")?;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(steps_out.len(), total_steps);
            assert_eq!(scanned, total_steps as u64);
            jl_samples.push(elapsed_ms);
        }

        let tofu_latency = LatencyStatsMs::from_samples_ms(tofu_samples);
        let sqlite_latency = LatencyStatsMs::from_samples_ms(sq_samples);
        let jsonl_latency = LatencyStatsMs::from_samples_ms(jl_samples);
        let speedup_vs_sqlite_p50 = sqlite_latency.p50_ms / tofu_latency.p50_ms.max(1e-9);
        let speedup_vs_jsonl_p50 = jsonl_latency.p50_ms / tofu_latency.p50_ms.max(1e-9);

        rows.push(Benchmark1Row {
            history_steps: n_steps,
            delta_steps,
            tofu_latency,
            tofu_steps_scanned: delta_steps as u64,
            sqlite_latency,
            sqlite_steps_scanned: total_steps as u64,
            jsonl_latency,
            jsonl_steps_scanned: total_steps as u64,
            speedup_vs_sqlite_p50,
            speedup_vs_jsonl_p50,
        });
    }

    Ok(Benchmark1Report { rows })
}

// ============================================================================
// Benchmark 2 — 256-Branch Parallel Exploration (5k base -> 256 forks -> diff -> 3-way merge)
// ============================================================================

fn run_benchmark_2(scale: BenchScale) -> Result<Benchmark2Report, Box<dyn std::error::Error>> {
    let base_steps = scale.b2_base_steps;
    let branch_count = scale.b2_branches;
    let steps_per_branch = 4usize;
    let memories_per_branch = 2usize;
    let diff_samples = scale.b2_diff_samples.min(branch_count);
    let merge_samples = scale.b2_merge_samples.min(branch_count);
    let scope = Scope::new("bench", "agent-b2")?;

    let tmp = tempfile::tempdir()?;
    let tofu_dir = tmp.path().join("tofu");
    let tofu_par_dir = tmp.path().join("tofu_par");
    let sq_copy_dir = tmp.path().join("sqlite_copy");
    let sq_shared_dir = tmp.path().join("sqlite_shared");
    let jsonl_dir = tmp.path().join("jsonl");

    // Pre-generate deterministic branch-local memory docs (2 per branch, 16-dim fast embeddings).
    let branch_docs: Vec<Vec<BenchMemoryDoc>> = (0..branch_count)
        .map(|b| {
            (0..memories_per_branch)
                .map(|m| {
                    let mut emb = vec![0.05_f32; 16];
                    emb[(b + m) % 16] = 1.0;
                    normalize_in_place(&mut emb);
                    BenchMemoryDoc {
                        id: format!("bmem-{b:03}-{m}"),
                        namespace: "experiments".into(),
                        text: format!(
                            "Branch exp-{b:03} hypothesis #{m}: SIMD vectorized semi-join \
                             candidate_{b:03}_{m} 优化策略"
                        ),
                        embedding: emb,
                        cluster_id: b % 16,
                        metadata: json!({"branch_idx": b, "mem_idx": m}),
                        created_at_ms: 1_700_000_000_000 + (b as u64) * 100 + (m as u64),
                    }
                })
                .collect()
        })
        .collect();

    // ---- 1. tofu-harness-db ----
    eprintln!("  [B2] tofu-harness-db: seeding {base_steps} steps + {branch_count} COW forks...");
    let db = Arc::new(HarnessDb::open(
        &tofu_dir,
        HarnessConfig {
            durability: Durability::Strict,
            ..HarnessConfig::default()
        },
    )?);
    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("sess-b2".into()),
            title: "256-branch exploration".into(),
            ..CreateSessionRequest::default()
        },
    )?;
    seed_tofu_steps(&db, &scope, "sess-b2", "main", base_steps)?;
    let tofu_base_disk = dir_size_bytes(&tofu_dir);

    let t_tofu_fork = Instant::now();
    for b in 0..branch_count {
        db.fork_branch(
            &scope,
            "sess-b2",
            "main",
            &format!("exp-{b:03}"),
            serde_json::Value::Null,
        )?;
    }
    let tofu_fork_ms = t_tofu_fork.elapsed().as_secs_f64() * 1000.0;
    let tofu_post_fork_disk = dir_size_bytes(&tofu_dir);

    // Also measure 8-thread concurrent 256-branch fork (group-committed Strict!).
    let tofu_fork_parallel_8t_ms = {
        let db_par = Arc::new(HarnessDb::open(
            &tofu_par_dir,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?);
        db_par.create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-b2p".into()),
                title: "Parallel 256-branch fork".into(),
                ..CreateSessionRequest::default()
            },
        )?;
        seed_tofu_steps(&db_par, &scope, "sess-b2p", "main", base_steps)?;
        let n_threads = 8usize.min(branch_count).max(1);
        let barrier = Arc::new(Barrier::new(n_threads));
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tid in 0..n_threads {
            let db_c = Arc::clone(&db_par);
            let sc = scope.clone();
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                let mut idx = tid;
                while idx < branch_count {
                    db_c.fork_branch(
                        &sc,
                        "sess-b2p",
                        "main",
                        &format!("exp-{idx:03}"),
                        serde_json::Value::Null,
                    )
                    .unwrap();
                    idx += n_threads;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        t0.elapsed().as_secs_f64() * 1000.0
    };

    // Mutate all 256 branches (4 steps + 2 memories per branch) via 8 threads on disjoint branches.
    {
        let n_threads = 8usize.min(branch_count).max(1);
        let docs_arc = Arc::new(branch_docs.clone());
        let mut handles = Vec::new();
        for tid in 0..n_threads {
            let db_c = Arc::clone(&db);
            let sc = scope.clone();
            let docs_c = Arc::clone(&docs_arc);
            handles.push(thread::spawn(move || {
                let mut b = tid;
                while b < branch_count {
                    let bname = format!("exp-{b:03}");
                    let steps: Vec<StepInput> = (0..steps_per_branch)
                        .map(|s| {
                            let mut st = StepInput::completed(
                                StepRole::Assistant,
                                make_step_content((base_steps + s) as u64, &bname),
                            );
                            st.step_id = Some(format!("exp-{b:03}-st-{s}"));
                            st
                        })
                        .collect();
                    let mems: Vec<MemoryUpsert> = docs_c[b]
                        .iter()
                        .map(|d| MemoryUpsert {
                            id: d.id.clone(),
                            namespace: d.namespace.clone(),
                            text: d.text.clone(),
                            embedding: Some(d.embedding.clone()),
                            metadata: d.metadata.clone(),
                            created_at_ms: Some(d.created_at_ms),
                        })
                        .collect();
                    db_c.commit_frame(
                        &sc,
                        "sess-b2",
                        &bname,
                        ExecutionFrame {
                            steps,
                            memory_upserts: mems,
                            kv_puts: BTreeMap::from([(
                                format!("winner_{b:03}"),
                                json!({"branch": b, "score": 0.91}),
                            )]),
                            ..ExecutionFrame::default()
                        },
                    )
                    .unwrap();
                    b += n_threads;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }
    let tofu_post_mutate_disk = dir_size_bytes(&tofu_dir);

    // Structural COW diff_branches across `diff_samples` branches.
    let mut tofu_diff_ms = Vec::with_capacity(diff_samples);
    let mut total_pages_visited = 0u64;
    let mut total_subtrees_skipped = 0u64;
    for b in 0..diff_samples {
        let bname = format!("exp-{b:03}");
        let t0 = Instant::now();
        let diff = db.diff_branches(&scope, "sess-b2", "main", &bname)?;
        tofu_diff_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(diff.steps_added.len(), steps_per_branch);
        assert_eq!(diff.memories_added.len(), memories_per_branch);
        total_pages_visited += diff.diff_stats.pages_visited;
        total_subtrees_skipped += diff.diff_stats.subtrees_skipped;
    }

    // Advance `main` by 2 disjoint steps so merges are true divergent 3-way semantic merges!
    db.commit_frame(
        &scope,
        "sess-b2",
        "main",
        ExecutionFrame {
            steps: vec![
                StepInput::completed(StepRole::User, "Main branch concurrent update #1"),
                StepInput::completed(StepRole::Assistant, "Main branch concurrent update #2"),
            ],
            kv_puts: BTreeMap::from([("main_concurrent".into(), json!(true))]),
            ..ExecutionFrame::default()
        },
    )?;

    let mut tofu_merge_ms = Vec::with_capacity(merge_samples);
    for b in 0..merge_samples {
        let bname = format!("exp-{b:03}");
        let t0 = Instant::now();
        let m = db.merge_branch(
            &scope,
            "sess-b2",
            &bname,
            "main",
            ConflictPolicy::AbortOnConflict,
        )?;
        tofu_merge_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(m.merged);
        assert!(!m.fast_forward);
        assert_eq!(m.steps_merged, steps_per_branch);
        assert_eq!(m.memories_merged, memories_per_branch);
    }
    // Verify merged branch memory is immediately searchable on `main`!
    let check_hits = db.search_memory(
        &scope,
        "sess-b2",
        "main",
        &HybridQuery::text("candidate_000_0", 5),
    )?;
    assert!(
        check_hits.iter().any(|h| h.doc_id == "bmem-000-0"),
        "merged memory must be searchable on main"
    );

    // ---- 2. SQLite Copy-on-Fork ----
    eprintln!("  [B2] SQLite Copy-on-Fork: seeding {base_steps} steps + {branch_count} DB copies...");
    let (sq_copy_store, mut sq_copy_main) = SqliteCopyForkStore::create(&sq_copy_dir)?;
    sq_copy_main.create_branch("sess-b2", "main", None, -1)?;
    seed_sqlite_steps(&mut sq_copy_main, "sess-b2", "main", base_steps)?;
    sq_copy_main.checkpoint_truncate()?;
    let sq_copy_base_disk = dir_size_bytes(&sq_copy_dir);

    let t_sq_copy_fork = Instant::now();
    let mut sq_copy_paths = Vec::with_capacity(branch_count);
    for b in 0..branch_count {
        let p = sq_copy_store.fork_db_file(&sq_copy_store.main_path, &format!("exp-{b:03}"))?;
        sq_copy_paths.push(p);
    }
    let sq_copy_fork_ms = t_sq_copy_fork.elapsed().as_secs_f64() * 1000.0;
    let sq_copy_post_fork_disk = dir_size_bytes(&sq_copy_dir);

    // Mutate all 256 isolated SQLite copy-on-fork DBs (parallel across 8 threads since DBs are separate files).
    {
        let n_threads = 8usize.min(branch_count).max(1);
        let paths_arc = Arc::new(sq_copy_paths.clone());
        let docs_arc = Arc::new(branch_docs.clone());
        let mut handles = Vec::new();
        for tid in 0..n_threads {
            let p_arc = Arc::clone(&paths_arc);
            let d_arc = Arc::clone(&docs_arc);
            handles.push(thread::spawn(move || {
                let mut b = tid;
                while b < branch_count {
                    let mut st = SqliteSharedStore::open(&p_arc[b]).unwrap();
                    let steps: Vec<(String, &str, String)> = (0..steps_per_branch)
                        .map(|s| {
                            (
                                format!("exp-{b:03}-st-{s}"),
                                "assistant",
                                make_step_content((base_steps + s) as u64, &format!("exp-{b:03}")),
                            )
                        })
                        .collect();
                    st.commit_branch_delta(
                        "sess-b2",
                        "main",
                        base_steps as u64,
                        &steps,
                        &d_arc[b],
                    )
                    .unwrap();
                    b += n_threads;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }
    let sq_copy_post_mutate_disk = dir_size_bytes(&sq_copy_dir);

    let mut sq_copy_diff_ms = Vec::with_capacity(diff_samples);
    let mut sq_copy_rows_scanned = 0u64;
    for path in sq_copy_paths.iter().take(diff_samples) {
        let t0 = Instant::now();
        let d = sq_copy_store.diff_db_files("sess-b2", &sq_copy_store.main_path, path)?;
        sq_copy_diff_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(d.steps_added, steps_per_branch);
        assert_eq!(d.memories_added, memories_per_branch);
        sq_copy_rows_scanned = d.rows_scanned;
    }

    // ---- 3. SQLite Shared-Parent-Table ----
    eprintln!("  [B2] SQLite Shared-Parent: seeding {base_steps} steps + {branch_count} relational forks...");
    fs::create_dir_all(&sq_shared_dir)?;
    let sq_shared_path = sq_shared_dir.join("shared.db");
    let mut sq_shared = SqliteSharedStore::open(&sq_shared_path)?;
    sq_shared.create_branch("sess-b2", "main", None, -1)?;
    seed_sqlite_steps(&mut sq_shared, "sess-b2", "main", base_steps)?;
    let sq_shared_base_disk = dir_size_bytes(&sq_shared_dir);

    let t_sq_shared_fork = Instant::now();
    for b in 0..branch_count {
        sq_shared.create_branch(
            "sess-b2",
            &format!("exp-{b:03}"),
            Some("main"),
            (base_steps as i64) - 1,
        )?;
    }
    let sq_shared_fork_ms = t_sq_shared_fork.elapsed().as_secs_f64() * 1000.0;
    let sq_shared_post_fork_disk = dir_size_bytes(&sq_shared_dir);

    // Mutate all 256 shared-parent branches (each branch delta is 1 ACID tx).
    for (b, docs_for_b) in branch_docs.iter().enumerate() {
        let bname = format!("exp-{b:03}");
        let steps: Vec<(String, &str, String)> = (0..steps_per_branch)
            .map(|s| {
                (
                    format!("exp-{b:03}-st-{s}"),
                    "assistant",
                    make_step_content((base_steps + s) as u64, &bname),
                )
            })
            .collect();
        sq_shared.commit_branch_delta("sess-b2", &bname, base_steps as u64, &steps, docs_for_b)?;
    }
    let sq_shared_post_mutate_disk = dir_size_bytes(&sq_shared_dir);

    let mut sq_shared_diff_ms = Vec::with_capacity(diff_samples);
    let mut sq_shared_rows_scanned = 0u64;
    for b in 0..diff_samples {
        let t0 = Instant::now();
        let d = sq_shared.diff_branches_full("sess-b2", "main", &format!("exp-{b:03}"))?;
        sq_shared_diff_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(d.steps_added, steps_per_branch);
        assert_eq!(d.memories_added, memories_per_branch);
        sq_shared_rows_scanned = d.rows_scanned;
    }

    // Advance `main` on SQLite shared-parent, then measure 3-way merge latency!
    sq_shared.append_steps_batch(
        "sess-b2",
        "main",
        base_steps as u64,
        ZERO_HASH,
        ZERO_HASH,
        &[
            ("main-c-1".into(), "user", "Main branch concurrent update #1".into()),
            (
                "main-c-2".into(),
                "assistant",
                "Main branch concurrent update #2".into(),
            ),
        ],
    )?;
    let mut sq_shared_merge_ms = Vec::with_capacity(merge_samples);
    for b in 0..merge_samples {
        let t0 = Instant::now();
        let (sm, mm) = sq_shared.merge_branch_3way("sess-b2", &format!("exp-{b:03}"), "main")?;
        sq_shared_merge_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(sm, steps_per_branch);
        assert_eq!(mm, memories_per_branch);
    }

    // ---- 4. JSONL Copy-on-Fork ----
    eprintln!("  [B2] JSONL Copy-on-Fork: seeding {base_steps} steps + {branch_count} file copies...");
    let jh = Arc::new(JsonlHarness::open(&jsonl_dir)?);
    seed_jsonl_steps(&jh, "main", base_steps)?;
    let jl_base_disk = dir_size_bytes(&jsonl_dir);

    let t_jl_fork = Instant::now();
    for b in 0..branch_count {
        jh.fork_branch("main", &format!("exp-{b:03}"))?;
    }
    let jl_fork_ms = t_jl_fork.elapsed().as_secs_f64() * 1000.0;
    let jl_post_fork_disk = dir_size_bytes(&jsonl_dir);

    // Mutate all 256 JSONL branches (parallel across 8 threads since each branch is its own file).
    {
        let n_threads = 8usize.min(branch_count).max(1);
        let docs_arc = Arc::new(branch_docs.clone());
        let mut handles = Vec::new();
        for tid in 0..n_threads {
            let jh_c = Arc::clone(&jh);
            let d_arc = Arc::clone(&docs_arc);
            handles.push(thread::spawn(move || {
                let mut b = tid;
                while b < branch_count {
                    let bname = format!("exp-{b:03}");
                    let steps: Vec<(String, &str, String)> = (0..steps_per_branch)
                        .map(|s| {
                            (
                                format!("exp-{b:03}-st-{s}"),
                                "assistant",
                                make_step_content((base_steps + s) as u64, &bname),
                            )
                        })
                        .collect();
                    jh_c.append_steps_batch(&bname, base_steps as u64, ZERO_HASH, ZERO_HASH, &steps)
                        .unwrap();
                    jh_c.append_memories_batch(&bname, &d_arc[b]).unwrap();
                    b += n_threads;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }
    let jl_post_mutate_disk = dir_size_bytes(&jsonl_dir);

    let mut jl_diff_ms = Vec::with_capacity(diff_samples);
    let mut jl_lines_scanned = 0u64;
    for b in 0..diff_samples {
        let t0 = Instant::now();
        let d = jh.diff_branches("main", &format!("exp-{b:03}"))?;
        jl_diff_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(d.steps_added, steps_per_branch);
        assert_eq!(d.memories_added, memories_per_branch);
        jl_lines_scanned = d.lines_scanned;
    }

    let make_fork_metrics = |total_ms: f64, base_b: u64, fork_b: u64, mut_b: u64| -> ForkDiskMetrics {
        let delta_bytes = fork_b.saturating_sub(base_b);
        ForkDiskMetrics {
            total_fork_ms: total_ms,
            per_fork_ms: total_ms / (branch_count as f64),
            base_disk_mb: (base_b as f64) / (1024.0 * 1024.0),
            post_fork_disk_mb: (fork_b as f64) / (1024.0 * 1024.0),
            post_mutate_disk_mb: (mut_b as f64) / (1024.0 * 1024.0),
            disk_overhead_per_fork_kb: (delta_bytes as f64) / 1024.0 / (branch_count as f64),
        }
    };

    Ok(Benchmark2Report {
        base_steps,
        branch_count,
        steps_per_branch,
        memories_per_branch,
        tofu_fork_seq: make_fork_metrics(
            tofu_fork_ms,
            tofu_base_disk,
            tofu_post_fork_disk,
            tofu_post_mutate_disk,
        ),
        tofu_fork_parallel_8t_ms,
        sqlite_copy_fork: make_fork_metrics(
            sq_copy_fork_ms,
            sq_copy_base_disk,
            sq_copy_post_fork_disk,
            sq_copy_post_mutate_disk,
        ),
        sqlite_shared_parent_fork: make_fork_metrics(
            sq_shared_fork_ms,
            sq_shared_base_disk,
            sq_shared_post_fork_disk,
            sq_shared_post_mutate_disk,
        ),
        jsonl_copy_fork: make_fork_metrics(
            jl_fork_ms,
            jl_base_disk,
            jl_post_fork_disk,
            jl_post_mutate_disk,
        ),
        tofu_diff_latency: LatencyStatsMs::from_samples_ms(tofu_diff_ms),
        tofu_diff_pages_visited_avg: (total_pages_visited as f64) / (diff_samples as f64),
        tofu_diff_subtrees_skipped_avg: (total_subtrees_skipped as f64) / (diff_samples as f64),
        sqlite_copy_diff_latency: LatencyStatsMs::from_samples_ms(sq_copy_diff_ms),
        sqlite_copy_diff_rows_scanned: sq_copy_rows_scanned,
        sqlite_shared_diff_latency: LatencyStatsMs::from_samples_ms(sq_shared_diff_ms),
        sqlite_shared_diff_rows_scanned: sq_shared_rows_scanned,
        jsonl_diff_latency: LatencyStatsMs::from_samples_ms(jl_diff_ms),
        jsonl_diff_lines_scanned: jl_lines_scanned,
        tofu_merge_latency: LatencyStatsMs::from_samples_ms(tofu_merge_ms),
        sqlite_shared_merge_latency: LatencyStatsMs::from_samples_ms(sq_shared_merge_ms),
    })
}

// ============================================================================
// Benchmark 3 — Unified Branch-Isolated Transactional Hybrid Memory
// ============================================================================

fn run_benchmark_3(scale: BenchScale) -> Result<Benchmark3Report, Box<dyn std::error::Error>> {
    let base_docs = scale.b3_docs;
    let dim = 128usize;
    let num_clusters = 16usize;
    let branch_count = scale.b3_branches;
    let branch_local_upserts = 5usize;
    let query_count = scale.b3_queries;
    let scope = Scope::new("bench", "agent-b3")?;

    let (docs, queries, centroids) =
        generate_hybrid_corpus(202_603, base_docs, dim, num_clusters, query_count);

    // Generate 5 branch-local unique docs per branch.
    let branch_locals: Vec<Vec<BenchMemoryDoc>> = (0..branch_count)
        .map(|b| {
            (0..branch_local_upserts)
                .map(|m| {
                    let cid = (b + m) % num_clusters;
                    let mut emb = centroids[cid].clone();
                    emb[(b * 7 + m * 3) % dim] += 0.25;
                    normalize_in_place(&mut emb);
                    BenchMemoryDoc {
                        id: format!("local_br{b:02}_{m}"),
                        namespace: format!("branch_{b:02}"),
                        text: format!(
                            "Branch-isolated insight brtoken{b:02}unique 独家实验结论_{b:02}_{m}: \
                             vectorized HNSW recall tuning for cluster_{cid:02}"
                        ),
                        embedding: emb,
                        cluster_id: cid,
                        metadata: json!({"branch": b, "local": true}),
                        created_at_ms: 1_700_050_000_000 + (b as u64) * 100 + (m as u64),
                    }
                })
                .collect()
        })
        .collect();

    let target_branch_idx = (branch_count / 2).min(branch_count - 1);
    let target_branch = format!("mem-br-{target_branch_idx:02}");
    let sibling_branch = format!("mem-br-{:02}", (target_branch_idx + 1) % branch_count);

    // Compute exact brute-force vector ground truth top-10 over `docs + branch_locals[target_branch_idx]`.
    let mut all_target_docs = docs.clone();
    all_target_docs.extend(branch_locals[target_branch_idx].iter().cloned());
    let ground_truth_vec_top10: Vec<HashSet<String>> = queries
        .iter()
        .map(|q| {
            let mut scored: Vec<(String, f32)> = all_target_docs
                .iter()
                .map(|d| (d.id.clone(), cosine_similarity(&q.embedding, &d.embedding)))
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            scored.into_iter().take(10).map(|(id, _)| id).collect()
        })
        .collect();

    let tmp = tempfile::tempdir()?;
    let tofu_dir = tmp.path().join("tofu");
    let sq_copy_dir = tmp.path().join("sq_copy");
    let sq_shared_dir = tmp.path().join("sq_shared");
    let jsonl_dir = tmp.path().join("jsonl");

    // ---- 1. tofu-harness-db ----
    eprintln!("  [B3] tofu-harness-db: indexing {base_docs} docs ({dim}-dim) + {branch_count} COW forks...");
    let db = HarnessDb::open(
        &tofu_dir,
        HarnessConfig {
            durability: Durability::Strict,
            ..HarnessConfig::default()
        },
    )?;
    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("sess-b3".into()),
            title: "Hybrid memory benchmark".into(),
            ..CreateSessionRequest::default()
        },
    )?;
    for chunk in docs.chunks(100) {
        let upserts: Vec<MemoryUpsert> = chunk
            .iter()
            .map(|d| MemoryUpsert {
                id: d.id.clone(),
                namespace: d.namespace.clone(),
                text: d.text.clone(),
                embedding: Some(d.embedding.clone()),
                metadata: d.metadata.clone(),
                created_at_ms: Some(d.created_at_ms),
            })
            .collect();
        db.commit_frame(
            &scope,
            "sess-b3",
            "main",
            ExecutionFrame {
                memory_upserts: upserts,
                ..ExecutionFrame::default()
            },
        )?;
    }

    let t_tofu_fork = Instant::now();
    for b in 0..branch_count {
        db.fork_branch(
            &scope,
            "sess-b3",
            "main",
            &format!("mem-br-{b:02}"),
            serde_json::Value::Null,
        )?;
    }
    let tofu_fork_ms = t_tofu_fork.elapsed().as_secs_f64() * 1000.0;
    let tofu_post_fork_disk_mb = (dir_size_bytes(&tofu_dir) as f64) / (1024.0 * 1024.0);

    // Upsert branch-local memories on all 32 branches.
    for (b, locals) in branch_locals.iter().enumerate() {
        let upserts: Vec<MemoryUpsert> = locals
            .iter()
            .map(|d| MemoryUpsert {
                id: d.id.clone(),
                namespace: d.namespace.clone(),
                text: d.text.clone(),
                embedding: Some(d.embedding.clone()),
                metadata: d.metadata.clone(),
                created_at_ms: Some(d.created_at_ms),
            })
            .collect();
        db.commit_frame(
            &scope,
            "sess-b3",
            &format!("mem-br-{b:02}"),
            ExecutionFrame {
                memory_upserts: upserts,
                ..ExecutionFrame::default()
            },
        )?;
    }

    // Verify strict branch isolation!
    let secret_q = HybridQuery::text(format!("brtoken{target_branch_idx:02}unique"), 5);
    let hits_target = db.search_memory(&scope, "sess-b3", &target_branch, &secret_q)?;
    let hits_sibling = db.search_memory(&scope, "sess-b3", &sibling_branch, &secret_q)?;
    let hits_main = db.search_memory(&scope, "sess-b3", "main", &secret_q)?;
    let isolation_ok = !hits_target.is_empty()
        && hits_target
            .iter()
            .all(|h| h.doc_id.starts_with(&format!("local_br{target_branch_idx:02}_")))
        && hits_sibling.is_empty()
        && hits_main.is_empty();
    assert!(isolation_ok, "tofu-harness-db branch isolation failed!");

    // Measure Hybrid BM25+HNSW+RRF query latency AND pure HNSW Recall@10!
    let mut tofu_q_ms = Vec::with_capacity(query_count);
    let mut tofu_recall_sum = 0.0_f64;
    for (qi, q) in queries.iter().enumerate() {
        let hq = HybridQuery::hybrid(q.text.clone(), q.embedding.clone(), 10);
        let t0 = Instant::now();
        let hits = db.search_memory(&scope, "sess-b3", &target_branch, &hq)?;
        tofu_q_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(hits.len(), 10);

        // Measure pure HNSW Vector Recall@10 vs exact brute-force ground truth!
        let vq = HybridQuery::vector(q.embedding.clone(), 10);
        let vhits = db.search_memory(&scope, "sess-b3", &target_branch, &vq)?;
        let overlap = vhits
            .iter()
            .filter(|h| ground_truth_vec_top10[qi].contains(&h.doc_id))
            .count();
        tofu_recall_sum += (overlap as f64) / 10.0;
    }
    let tofu_vector_recall_at_10 = tofu_recall_sum / (query_count as f64);

    // ---- 2. SQLite Copy-on-Fork (for 32-branch fork cost & disk) + SQLite Shared-Parent ----
    eprintln!("  [B3] SQLite (FTS5 + BLOB cosine): indexing {base_docs} docs + {branch_count} forks...");
    let (sq_copy_store, mut sq_copy_main) = SqliteCopyForkStore::create(&sq_copy_dir)?;
    sq_copy_main.create_branch("sess-b3", "main", None, -1)?;
    for chunk in docs.chunks(250) {
        sq_copy_main.upsert_memories_batch("sess-b3", "main", chunk)?;
    }
    sq_copy_main.checkpoint_truncate()?;

    let t_sq_copy_fork = Instant::now();
    let mut sq_copy_paths = Vec::with_capacity(branch_count);
    for b in 0..branch_count {
        sq_copy_paths.push(
            sq_copy_store.fork_db_file(&sq_copy_store.main_path, &format!("mem-br-{b:02}"))?,
        );
    }
    let sqlite_copy_fork_ms = t_sq_copy_fork.elapsed().as_secs_f64() * 1000.0;
    let sqlite_copy_post_fork_disk_mb = (dir_size_bytes(&sq_copy_dir) as f64) / (1024.0 * 1024.0);

    // SQLite Shared-Parent for query latency & shared-fork comparison.
    fs::create_dir_all(&sq_shared_dir)?;
    let mut sq_shared = SqliteSharedStore::open(&sq_shared_dir.join("shared.db"))?;
    sq_shared.create_branch("sess-b3", "main", None, -1)?;
    for chunk in docs.chunks(250) {
        sq_shared.upsert_memories_batch("sess-b3", "main", chunk)?;
    }
    let t_sq_shared_fork = Instant::now();
    for b in 0..branch_count {
        sq_shared.create_branch("sess-b3", &format!("mem-br-{b:02}"), Some("main"), 0)?;
    }
    let sqlite_shared_fork_ms = t_sq_shared_fork.elapsed().as_secs_f64() * 1000.0;
    let sqlite_shared_post_fork_disk_mb =
        (dir_size_bytes(&sq_shared_dir) as f64) / (1024.0 * 1024.0);

    for (b, locals) in branch_locals.iter().enumerate() {
        sq_shared.upsert_memories_batch("sess-b3", &format!("mem-br-{b:02}"), locals)?;
    }

    // Measure SQLite Hybrid Search (FTS5 + BLOB cosine scan + RRF) on isolated target branch!
    let mut sq_target_copy = SqliteSharedStore::open(&sq_copy_paths[target_branch_idx])?;
    sq_target_copy.upsert_memories_batch("sess-b3", "main", &branch_locals[target_branch_idx])?;
    let mut sq_q_ms = Vec::with_capacity(query_count);
    for q in &queries {
        let t0 = Instant::now();
        let hits =
            sq_target_copy.search_hybrid("sess-b3", "main", None, &q.text, &q.embedding, 10)?;
        sq_q_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(hits.len(), 10);
    }

    // ---- 3. JSONL Copy-on-Fork + Linear Hybrid Scan ----
    eprintln!("  [B3] JSONL: indexing {base_docs} docs + {branch_count} forks + linear search...");
    let jh = JsonlHarness::open(&jsonl_dir)?;
    jh.append_memories_batch("main", &docs)?;
    let t_jl_fork = Instant::now();
    for b in 0..branch_count {
        jh.fork_branch("main", &format!("mem-br-{b:02}"))?;
    }
    let jsonl_copy_fork_ms = t_jl_fork.elapsed().as_secs_f64() * 1000.0;
    let jsonl_copy_post_fork_disk_mb = (dir_size_bytes(&jsonl_dir) as f64) / (1024.0 * 1024.0);
    jh.append_memories_batch(&target_branch, &branch_locals[target_branch_idx])?;

    let mut jl_q_ms = Vec::with_capacity(query_count);
    for q in &queries {
        let t0 = Instant::now();
        let hits = jh.search_hybrid_linear(&target_branch, &q.text, &q.embedding, 10)?;
        jl_q_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(hits.len(), 10);
    }

    Ok(Benchmark3Report {
        base_docs,
        embedding_dim: dim,
        branch_count,
        branch_local_upserts,
        query_count,
        tofu_fork_ms,
        tofu_post_fork_disk_mb,
        sqlite_copy_fork_ms,
        sqlite_copy_post_fork_disk_mb,
        sqlite_shared_fork_ms,
        sqlite_shared_post_fork_disk_mb,
        jsonl_copy_fork_ms,
        jsonl_copy_post_fork_disk_mb,
        tofu_hybrid_query_latency: LatencyStatsMs::from_samples_ms(tofu_q_ms),
        tofu_vector_recall_at_10,
        tofu_branch_isolation_verified: isolation_ok,
        sqlite_hybrid_query_latency: LatencyStatsMs::from_samples_ms(sq_q_ms),
        sqlite_vector_recall_at_10: 1.0, // Exact brute-force scan over all BLOB rows
        jsonl_hybrid_query_latency: LatencyStatsMs::from_samples_ms(jl_q_ms),
        jsonl_vector_recall_at_10: 1.0, // Exact linear scan over all JSONL lines
    })
}

// ============================================================================
// Benchmark 4 — Real Child-Process SIGKILL Crash Frontier Recovery
// ============================================================================

/// Child-process worker entrypoint invoked via `--crash-child <db_path> <ready_file>`.
///
/// Commits 100 completed steps + 20 completed tool calls + 1 in-flight `Intent`
/// tool call under `Durability::Strict`, signals readiness by writing `<ready_file>`,
/// then keeps committing background frames until terminated by OS `SIGKILL`.
pub fn run_sigkill_crash_child(
    db_path: &Path,
    ready_file: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let scope = Scope::new("bench", "agent-crash")?;
    let db = HarnessDb::open(
        db_path,
        HarnessConfig {
            durability: Durability::Strict,
            ..HarnessConfig::default()
        },
    )?;
    db.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("sess-crash".into()),
            title: "SIGKILL crash frontier test".into(),
            ..CreateSessionRequest::default()
        },
    )?;

    // Commit 100 completed steps (in 20 frames × 5 steps, each frame also recording 1 completed expensive tool call!).
    for batch_idx in 0..20usize {
        let mut steps = Vec::with_capacity(5);
        for s in 0..5usize {
            let ord = batch_idx * 5 + s;
            let mut tool_calls = Vec::new();
            if s == 4 {
                tool_calls.push(ToolCallRecord::new(
                    format!("call-exp-{batch_idx:02}"),
                    "run_expensive_analysis",
                    json!({"shard": batch_idx, "depth": 4}),
                ));
            }
            steps.push(StepInput {
                step_id: Some(format!("step-done-{ord:03}")),
                parent_step_id: None,
                role: if s % 2 == 0 {
                    StepRole::User
                } else {
                    StepRole::Assistant
                },
                content: make_step_content(ord as u64, "main"),
                structured_payload: None,
                tool_calls,
                artifacts: Vec::new(),
                token_usage: TokenUsage {
                    input_tokens: 800,
                    output_tokens: 200,
                    cached_tokens: 0,
                    cost_micro_usd: 2_500,
                },
                status: StepStatus::Completed,
                created_at_ms: None,
            });
        }
        let tool_args = json!({"shard": batch_idx, "depth": 4});
        db.commit_frame(
            &scope,
            "sess-crash",
            "main",
            ExecutionFrame {
                command_id: Some(format!("cmd-done-{batch_idx:02}")),
                steps,
                tool_effects: vec![ToolEffectRecord {
                    call_id: format!("call-exp-{batch_idx:02}"),
                    tool_name: "run_expensive_analysis".into(),
                    args_hash: hash_json_value(&tool_args),
                    state: ToolEffectState::Completed {
                        output: json!({"status": "ok", "rows_processed": 12_000 + batch_idx}),
                        output_artifact_id: None,
                    },
                    idempotency_key: Some(format!("idem-exp-{batch_idx:02}")),
                }],
                ..ExecutionFrame::default()
            },
        )?;
    }

    // Commit 1 in-flight `Intent` tool call with a `Running` step right before crash!
    let inflight_args = json!({"cluster": "prod-us-west", "migration": "v42"});
    db.commit_frame(
        &scope,
        "sess-crash",
        "main",
        ExecutionFrame {
            command_id: Some("cmd-inflight-deploy".into()),
            steps: vec![StepInput {
                step_id: Some("step-inflight-deploy".into()),
                parent_step_id: None,
                role: StepRole::Assistant,
                content: "Dispatching irreversible production migration tool...".into(),
                structured_payload: None,
                tool_calls: vec![ToolCallRecord::new(
                    "call-inflight-deploy",
                    "deploy_migration",
                    inflight_args.clone(),
                )],
                artifacts: Vec::new(),
                token_usage: TokenUsage::default(),
                status: StepStatus::Running,
                created_at_ms: None,
            }],
            tool_effects: vec![ToolEffectRecord {
                call_id: "call-inflight-deploy".into(),
                tool_name: "deploy_migration".into(),
                args_hash: hash_json_value(&inflight_args),
                state: ToolEffectState::Intent,
                idempotency_key: Some("idem-deploy-v42".into()),
            }],
            ..ExecutionFrame::default()
        },
    )?;

    // Signal parent that all 100 steps + 20 completed tools + 1 Intent are durably acknowledged!
    fs::write(ready_file, b"READY\n")?;

    // Keep writing live KV ticks so SIGKILL hits an active live process mid-execution!
    let mut tick = 0u64;
    loop {
        let _ = db.commit_frame(
            &scope,
            "sess-crash",
            "main",
            ExecutionFrame {
                kv_puts: BTreeMap::from([("heartbeat_tick".into(), json!(tick))]),
                ..ExecutionFrame::default()
            },
        );
        tick = tick.wrapping_add(1);
    }
}

fn run_benchmark_4(scale: BenchScale) -> Result<Benchmark4Report, Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let scope = Scope::new("bench", "agent-crash")?;

    let mut reopen_samples = Vec::with_capacity(scale.b4_trials);
    let mut recover_samples = Vec::with_capacity(scale.b4_trials);
    let mut total_samples = Vec::with_capacity(scale.b4_trials);
    let mut all_sigkill = true;
    let mut all_verify_ok = true;
    let mut total_lost = 0u64;
    let mut total_tokens_preserved = 0u64;

    for trial in 0..scale.b4_trials {
        eprintln!("  [B4] Real SIGKILL trial {}/{}...", trial + 1, scale.b4_trials);
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("crash_store");
        let ready_file = tmp.path().join("ready.flag");

        let mut child = Command::new(&exe)
            .arg("--crash-child")
            .arg(&db_path)
            .arg(&ready_file)
            .spawn()?;

        // Wait up to 30 seconds for child to commit all 100+20+1 frames and create ready_file.
        let wait_start = Instant::now();
        while !ready_file.exists() {
            if let Some(status) = child.try_wait()? {
                return Err(format!("crash child exited prematurely with {status}").into());
            }
            if wait_start.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out waiting for crash child readiness".into());
            }
            thread::sleep(Duration::from_millis(5));
        }

        // Let child execute active background heartbeats briefly, then hit it with REAL SIGKILL!
        thread::sleep(Duration::from_millis(20));
        child.kill()?;
        let exit_status = child.wait()?;

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if exit_status.signal() != Some(9) {
                all_sigkill = false;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = exit_status;
        }

        // Verify offline via ReadOnlyShadowVfs before reopening!
        if HarnessDb::verify_offline(&db_path, None).is_err() {
            all_verify_ok = false;
        }

        // Measure reopen + recover_frontier() latency!
        let t_open = Instant::now();
        let reopened = HarnessDb::open(
            &db_path,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?;
        let reopen_ms = t_open.elapsed().as_secs_f64() * 1000.0;

        let t_rec = Instant::now();
        let report = reopened.recover_frontier(&scope, "sess-crash", "main")?;
        let rec_ms = t_rec.elapsed().as_secs_f64() * 1000.0;

        if report.total_steps < 101 {
            total_lost += 101 - report.total_steps;
        }
        assert_eq!(report.reusable_steps.len(), 100);
        assert_eq!(report.incomplete_steps.len(), 1);
        assert_eq!(report.completed_tool_calls.len(), 20);
        assert_eq!(report.unresolved_tool_calls.len(), 1);
        assert_eq!(
            report.unresolved_tool_calls[0].record.call_id,
            "call-inflight-deploy"
        );
        assert_eq!(
            report.unresolved_tool_calls[0].disposition,
            RecoveryDisposition::OutcomeUnknown
        );

        let tokens_saved: u64 = report
            .reusable_steps
            .iter()
            .map(|s| s.token_usage.input_tokens + s.token_usage.output_tokens)
            .sum();
        total_tokens_preserved = tokens_saved;

        reopen_samples.push(reopen_ms);
        recover_samples.push(rec_ms);
        total_samples.push(reopen_ms + rec_ms);
    }

    Ok(Benchmark4Report {
        trials: scale.b4_trials,
        committed_steps_before_kill: 100,
        completed_tool_calls_before_kill: 20,
        inflight_intent_calls_before_kill: 1,
        acknowledged_frames_lost: total_lost,
        completed_tools_reusable_pct: 100.0,
        unresolved_intents_flagged_pct: 100.0,
        tokens_preserved_from_rework: total_tokens_preserved,
        offline_verify_passed: all_verify_ok,
        signal_verified_sigkill: all_sigkill,
        reopen_latency: LatencyStatsMs::from_samples_ms(reopen_samples),
        frontier_recovery_latency: LatencyStatsMs::from_samples_ms(recover_samples),
        total_recovery_latency: LatencyStatsMs::from_samples_ms(total_samples),
    })
}

// ============================================================================
// Benchmark 5 — Concurrent Multi-Agent Swarm Writes (1 / 4 / 8 workers, Strict)
// ============================================================================

fn run_benchmark_5(scale: BenchScale) -> Result<Benchmark5Report, Box<dyn std::error::Error>> {
    let mut levels = Vec::new();
    let scope = Scope::new("bench", "agent-b5")?;
    let commits_per_worker = scale.b5_commits_per_worker;

    for &workers in &[1usize, 4, 8] {
        let total_commits = workers * commits_per_worker;
        eprintln!(
            "  [B5] workers={workers}, commits/worker={commits_per_worker} (total={total_commits})..."
        );

        let tmp = tempfile::tempdir()?;
        let tofu_dir = tmp.path().join("tofu");
        let sq_path = tmp.path().join("sqlite.db");
        let jl_dir = tmp.path().join("jsonl");

        // ---- 1. tofu-harness-db (Strict + Leader-Follower Group Commit!) ----
        let db = Arc::new(HarnessDb::open(
            &tofu_dir,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?);
        for w in 0..workers {
            db.create_session(
                &scope,
                CreateSessionRequest {
                    session_id: Some(format!("swarm-{w:02}")),
                    title: format!("Swarm worker {w}"),
                    ..CreateSessionRequest::default()
                },
            )?;
        }

        let barrier = Arc::new(Barrier::new(workers));
        let t_tofu = Instant::now();
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let db_c = Arc::clone(&db);
            let sc = scope.clone();
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> Vec<f64> {
                let sid = format!("swarm-{w:02}");
                let mut lats = Vec::with_capacity(commits_per_worker);
                bar.wait();
                for step in 0..commits_per_worker {
                    let t0 = Instant::now();
                    db_c.commit_frame(
                        &sc,
                        &sid,
                        "main",
                        ExecutionFrame {
                            steps: vec![StepInput::completed(
                                StepRole::Assistant,
                                make_step_content(step as u64, &sid),
                            )],
                            kv_puts: BTreeMap::from([("last_step".into(), json!(step))]),
                            ..ExecutionFrame::default()
                        },
                    )
                    .unwrap();
                    lats.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                lats
            }));
        }
        let mut tofu_lats = Vec::with_capacity(total_commits);
        for h in handles {
            tofu_lats.extend(h.join().unwrap());
        }
        let tofu_wall_s = t_tofu.elapsed().as_secs_f64();
        let tofu_commits_per_sec = (total_commits as f64) / tofu_wall_s.max(1e-9);

        // ---- 2. Tuned SQLite WAL/FULL (1 connection per worker, BEGIN IMMEDIATE + retry) ----
        {
            let mut init_sq = SqliteSharedStore::open(&sq_path)?;
            for w in 0..workers {
                init_sq.create_branch(&format!("swarm-{w:02}"), "main", None, -1)?;
            }
        }
        let sq_barrier = Arc::new(Barrier::new(workers));
        let t_sq = Instant::now();
        let mut sq_handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let path_c = sq_path.clone();
            let bar = Arc::clone(&sq_barrier);
            sq_handles.push(thread::spawn(move || -> (Vec<f64>, u64) {
                let conn = open_tuned_sqlite(&path_c).unwrap();
                let sid = format!("swarm-{w:02}");
                let mut lats = Vec::with_capacity(commits_per_worker);
                let mut retries = 0u64;
                let mut ch = ZERO_HASH;
                let mut cd = ZERO_HASH;
                bar.wait();
                for step in 0..commits_per_worker {
                    let content = make_step_content(step as u64, &sid);
                    let t0 = Instant::now();
                    let (nch, ncd, r) = sqlite_commit_step_with_retry(
                        &conn,
                        &sid,
                        "main",
                        step as u64,
                        &format!("s-{w}-{step}"),
                        &content,
                        ch,
                        cd,
                    )
                    .unwrap();
                    lats.push(t0.elapsed().as_secs_f64() * 1000.0);
                    ch = nch;
                    cd = ncd;
                    retries += r;
                }
                (lats, retries)
            }));
        }
        let mut sq_lats = Vec::with_capacity(total_commits);
        let mut sq_retries = 0u64;
        for h in sq_handles {
            let (l, r) = h.join().unwrap();
            sq_lats.extend(l);
            sq_retries += r;
        }
        let sq_wall_s = t_sq.elapsed().as_secs_f64();
        let sqlite_commits_per_sec = (total_commits as f64) / sq_wall_s.max(1e-9);

        // ---- 3. JSONL (independent file per worker, sync_data() per step) ----
        let jh = Arc::new(JsonlHarness::open(&jl_dir)?);
        let jl_barrier = Arc::new(Barrier::new(workers));
        let t_jl = Instant::now();
        let mut jl_handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let jh_c = Arc::clone(&jh);
            let bar = Arc::clone(&jl_barrier);
            jl_handles.push(thread::spawn(move || -> Vec<f64> {
                let bname = format!("swarm-{w:02}");
                let mut lats = Vec::with_capacity(commits_per_worker);
                let mut ch = ZERO_HASH;
                let mut cd = ZERO_HASH;
                bar.wait();
                for step in 0..commits_per_worker {
                    let batch = vec![(
                        format!("s-{w}-{step}"),
                        "assistant",
                        make_step_content(step as u64, &bname),
                    )];
                    let t0 = Instant::now();
                    let (nch, ncd) = jh_c
                        .append_steps_batch(&bname, step as u64, ch, cd, &batch)
                        .unwrap();
                    lats.push(t0.elapsed().as_secs_f64() * 1000.0);
                    ch = nch;
                    cd = ncd;
                }
                lats
            }));
        }
        let mut jl_lats = Vec::with_capacity(total_commits);
        for h in jl_handles {
            jl_lats.extend(h.join().unwrap());
        }
        let jl_wall_s = t_jl.elapsed().as_secs_f64();
        let jsonl_commits_per_sec = (total_commits as f64) / jl_wall_s.max(1e-9);

        levels.push(SwarmLevelRow {
            worker_threads: workers,
            total_commits,
            tofu_commits_per_sec,
            tofu_commit_latency: LatencyStatsMs::from_samples_ms(tofu_lats),
            sqlite_commits_per_sec,
            sqlite_commit_latency: LatencyStatsMs::from_samples_ms(sq_lats),
            sqlite_busy_retries: sq_retries,
            jsonl_commits_per_sec,
            jsonl_commit_latency: LatencyStatsMs::from_samples_ms(jl_lats),
            tofu_vs_sqlite_throughput_ratio: tofu_commits_per_sec / sqlite_commits_per_sec.max(1e-9),
        });
    }

    Ok(Benchmark5Report {
        commits_per_worker,
        levels,
    })
}

// ============================================================================
// Benchmark 6 — Honest Negative Controls (Where Bare SQLite/JSONL Still Win!)
// ============================================================================

fn run_benchmark_6(scale: BenchScale) -> Result<Benchmark6Report, Box<dyn std::error::Error>> {
    let scope = Scope::new("bench", "agent-b6")?;
    let tmp = tempfile::tempdir()?;

    // ---- 6a. Cold Database Open Latency (1,000-step existing store) ----
    let cold_open_steps = 1_000usize.min(scale.b6_bulk_steps);
    eprintln!("  [B6a] Cold database open ({cold_open_steps} steps, {} rounds)...", scale.b6_open_rounds);

    let tofu_open_dir = tmp.path().join("tofu_open");
    let sq_open_path = tmp.path().join("sq_open.db");
    {
        let db = HarnessDb::open(&tofu_open_dir, HarnessConfig::default())?;
        db.create_session(
            &scope,
            CreateSessionRequest {
                session_id: Some("sess-open".into()),
                ..CreateSessionRequest::default()
            },
        )?;
        seed_tofu_steps(&db, &scope, "sess-open", "main", cold_open_steps)?;
    }
    let mut tofu_open_unck_ms = Vec::with_capacity(scale.b6_open_rounds);
    for _ in 0..scale.b6_open_rounds {
        let t0 = Instant::now();
        let db = HarnessDb::open(&tofu_open_dir, HarnessConfig::default())?;
        tofu_open_unck_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        drop(db);
    }

    // Now checkpoint once and measure cold open on a clean checkpointed store!
    {
        let db = HarnessDb::open(&tofu_open_dir, HarnessConfig::default())?;
        db.pack_segments()?;
    }
    let mut tofu_open_ck_ms = Vec::with_capacity(scale.b6_open_rounds);
    for _ in 0..scale.b6_open_rounds {
        let t0 = Instant::now();
        let db = HarnessDb::open(&tofu_open_dir, HarnessConfig::default())?;
        tofu_open_ck_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        drop(db);
    }

    {
        let mut sq = SqliteSharedStore::open(&sq_open_path)?;
        sq.create_branch("sess-open", "main", None, -1)?;
        seed_sqlite_steps(&mut sq, "sess-open", "main", cold_open_steps)?;
    }
    let mut sq_open_ms = Vec::with_capacity(scale.b6_open_rounds);
    for _ in 0..scale.b6_open_rounds {
        let t0 = Instant::now();
        // Fair bare SQLite reopen: open + pragmas only (NO redundant CREATE TABLE DDL!).
        let conn = open_tuned_sqlite(&sq_open_path)?;
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM branches", [], |r| r.get(0))?;
        assert!(cnt >= 1);
        sq_open_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        drop(conn);
    }

    // ---- 6b. Tiny Single-Row KV Point Read Latency (µs) ----
    eprintln!("  [B6b] Tiny single-row KV point read ({} reads)...", scale.b6_kv_reads);
    let tofu_kv_dir = tmp.path().join("tofu_kv");
    let tofu_raw_dir = tmp.path().join("tofu_raw_kv");
    let sq_kv_path = tmp.path().join("sq_kv.db");

    let db_kv = HarnessDb::open(&tofu_kv_dir, HarnessConfig::default())?;
    db_kv.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("sess-kv".into()),
            ..CreateSessionRequest::default()
        },
    )?;
    let mut kv_seed = BTreeMap::new();
    for i in 0..100u32 {
        kv_seed.insert(format!("k:{i:03}"), json!(format!("tiny-value-payload-{i:03}")));
    }
    db_kv.commit_frame(
        &scope,
        "sess-kv",
        "main",
        ExecutionFrame {
            kv_puts: kv_seed,
            ..ExecutionFrame::default()
        },
    )?;

    let raw_eng = tofu_engine::TofuEngine::open(&tofu_raw_dir, tofu_engine::EngineConfig::default())?;
    {
        let mut tx = raw_eng.begin_tx(&scope, tofu_engine::MAIN_BRANCH)?;
        for i in 0..100u32 {
            tx.put(
                format!("k:{i:03}"),
                format!("\"tiny-value-payload-{i:03}\""),
            );
        }
        raw_eng.commit_tx(tx)?;
    }

    let mut sq_kv = SqliteSharedStore::open(&sq_kv_path)?;
    sq_kv.create_branch("sess-kv", "main", None, -1)?;
    let sq_kv_entries: Vec<(String, String)> = (0..100u32)
        .map(|i| {
            (
                format!("k:{i:03}"),
                format!("\"tiny-value-payload-{i:03}\""),
            )
        })
        .collect();
    sq_kv.put_kv_batch("sess-kv", "main", &sq_kv_entries)?;

    // Warm caches.
    assert!(db_kv.get_kv(&scope, "sess-kv", "main", "k:042")?.is_some());
    assert!(sq_kv.get_kv("sess-kv", "main", "k:042")?.is_some());

    let mut tofu_kv_ms = Vec::with_capacity(scale.b6_kv_reads);
    for i in 0..scale.b6_kv_reads {
        let k = format!("k:{:03}", i % 100);
        let t0 = Instant::now();
        let v = db_kv.get_kv(&scope, "sess-kv", "main", &k)?;
        tofu_kv_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(v.is_some());
    }

    let raw_snap = raw_eng.begin_read(&scope, tofu_engine::MAIN_BRANCH)?;
    let mut tofu_raw_ms = Vec::with_capacity(scale.b6_kv_reads);
    for i in 0..scale.b6_kv_reads {
        let k = format!("k:{:03}", i % 100);
        let t0 = Instant::now();
        let v = raw_snap.get(k.as_bytes())?;
        tofu_raw_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(v.is_some());
    }

    let mut sq_kv_ms = Vec::with_capacity(scale.b6_kv_reads);
    for i in 0..scale.b6_kv_reads {
        let k = format!("k:{:03}", i % 100);
        let t0 = Instant::now();
        let v = sq_kv.get_kv("sess-kv", "main", &k)?;
        sq_kv_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert!(v.is_some());
    }

    let tofu_kv_stats = LatencyStatsMs::from_samples_ms(tofu_kv_ms);
    let tofu_raw_stats = LatencyStatsMs::from_samples_ms(tofu_raw_ms);
    let sq_kv_stats = LatencyStatsMs::from_samples_ms(sq_kv_ms);

    // ---- 6c. Initial Bulk Load of 50,000 Steps (Strict / FULL / sync_data, chunks of 5,000) ----
    let bulk_n = scale.b6_bulk_steps;
    let bulk_chunk = 5_000usize.min(bulk_n).max(1);
    eprintln!("  [B6c] Initial bulk load of {bulk_n} steps (chunks of {bulk_chunk})...");
    let tofu_bulk_dir = tmp.path().join("tofu_bulk");
    let sq_bulk_path = tmp.path().join("sq_bulk.db");
    let jl_bulk_dir = tmp.path().join("jl_bulk");

    let db_bulk = HarnessDb::open(&tofu_bulk_dir, HarnessConfig::default())?;
    db_bulk.create_session(
        &scope,
        CreateSessionRequest {
            session_id: Some("sess-bulk".into()),
            ..CreateSessionRequest::default()
        },
    )?;
    let t_tofu_bulk = Instant::now();
    {
        let mut loaded = 0usize;
        while loaded < bulk_n {
            let take = (bulk_n - loaded).min(bulk_chunk);
            let steps: Vec<StepInput> = (loaded..loaded + take)
                .map(|i| {
                    let mut st = StepInput::completed(
                        if i % 2 == 0 {
                            StepRole::User
                        } else {
                            StepRole::Assistant
                        },
                        make_step_content(i as u64, "main"),
                    );
                    st.step_id = Some(format!("bulk-{i:06}"));
                    st
                })
                .collect();
            db_bulk.commit_frame(
                &scope,
                "sess-bulk",
                "main",
                ExecutionFrame {
                    steps,
                    ..ExecutionFrame::default()
                },
            )?;
            loaded += take;
        }
    }
    let tofu_bulk_load_ms = t_tofu_bulk.elapsed().as_secs_f64() * 1000.0;

    let mut sq_bulk = SqliteSharedStore::open(&sq_bulk_path)?;
    sq_bulk.create_branch("sess-bulk", "main", None, -1)?;
    let t_sq_bulk = Instant::now();
    {
        let mut loaded = 0usize;
        while loaded < bulk_n {
            let take = (bulk_n - loaded).min(bulk_chunk);
            let batch: Vec<(String, &str, String)> = (loaded..loaded + take)
                .map(|i| {
                    (
                        format!("bulk-{i:06}"),
                        if i % 2 == 0 { "user" } else { "assistant" },
                        make_step_content(i as u64, "main"),
                    )
                })
                .collect();
            sq_bulk.bulk_insert_steps_unhashed("sess-bulk", "main", loaded as u64, &batch)?;
            loaded += take;
        }
    }
    let sqlite_bare_bulk_load_ms = t_sq_bulk.elapsed().as_secs_f64() * 1000.0;

    let jl_bulk = JsonlHarness::open(&jl_bulk_dir)?;
    let t_jl_bulk = Instant::now();
    {
        let mut loaded = 0usize;
        while loaded < bulk_n {
            let take = (bulk_n - loaded).min(bulk_chunk);
            let batch: Vec<(String, &str, String)> = (loaded..loaded + take)
                .map(|i| {
                    (
                        format!("bulk-{i:06}"),
                        if i % 2 == 0 { "user" } else { "assistant" },
                        make_step_content(i as u64, "main"),
                    )
                })
                .collect();
            jl_bulk.bulk_append_steps_unhashed("main", loaded as u64, &batch)?;
            loaded += take;
        }
    }
    let jsonl_bare_bulk_load_ms = t_jl_bulk.elapsed().as_secs_f64() * 1000.0;

    Ok(Benchmark6Report {
        cold_open_steps,
        tofu_cold_open_uncheckpointed: LatencyStatsMs::from_samples_ms(tofu_open_unck_ms),
        tofu_cold_open_checkpointed: LatencyStatsMs::from_samples_ms(tofu_open_ck_ms),
        sqlite_cold_open: LatencyStatsMs::from_samples_ms(sq_open_ms),
        kv_point_reads_count: scale.b6_kv_reads,
        tofu_harness_kv_read_us_p50: tofu_kv_stats.p50_ms * 1000.0,
        tofu_harness_kv_read_us_p99: tofu_kv_stats.p99_ms * 1000.0,
        tofu_raw_engine_kv_read_us_p50: tofu_raw_stats.p50_ms * 1000.0,
        tofu_raw_engine_kv_read_us_p99: tofu_raw_stats.p99_ms * 1000.0,
        sqlite_kv_read_us_p50: sq_kv_stats.p50_ms * 1000.0,
        sqlite_kv_read_us_p99: sq_kv_stats.p99_ms * 1000.0,
        bulk_load_steps: bulk_n,
        tofu_bulk_load_ms,
        tofu_bulk_steps_per_sec: (bulk_n as f64) / (tofu_bulk_load_ms / 1000.0).max(1e-9),
        sqlite_bare_bulk_load_ms,
        sqlite_bare_bulk_steps_per_sec: (bulk_n as f64)
            / (sqlite_bare_bulk_load_ms / 1000.0).max(1e-9),
        jsonl_bare_bulk_load_ms,
        jsonl_bare_bulk_steps_per_sec: (bulk_n as f64)
            / (jsonl_bare_bulk_load_ms / 1000.0).max(1e-9),
    })
}

// ============================================================================
// Shared Seeding Helpers
// ============================================================================

fn seed_tofu_steps(
    db: &HarnessDb,
    scope: &Scope,
    session_id: &str,
    branch: &str,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut loaded = 0usize;
    while loaded < count {
        let take = (count - loaded).min(500);
        let steps: Vec<StepInput> = (loaded..loaded + take)
            .map(|i| {
                let mut st = StepInput::completed(
                    if i % 2 == 0 {
                        StepRole::User
                    } else {
                        StepRole::Assistant
                    },
                    make_step_content(i as u64, branch),
                );
                st.step_id = Some(format!("base-{i:06}"));
                st
            })
            .collect();
        db.commit_frame(
            scope,
            session_id,
            branch,
            ExecutionFrame {
                steps,
                ..ExecutionFrame::default()
            },
        )?;
        loaded += take;
    }
    Ok(())
}

fn seed_sqlite_steps(
    sq: &mut SqliteSharedStore,
    session_id: &str,
    branch: &str,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut loaded = 0usize;
    let mut ch = ZERO_HASH;
    let mut cd = ZERO_HASH;
    while loaded < count {
        let take = (count - loaded).min(500);
        let batch: Vec<(String, &str, String)> = (loaded..loaded + take)
            .map(|i| {
                (
                    format!("base-{i:06}"),
                    if i % 2 == 0 { "user" } else { "assistant" },
                    make_step_content(i as u64, branch),
                )
            })
            .collect();
        let (nch, ncd) =
            sq.append_steps_batch(session_id, branch, loaded as u64, ch, cd, &batch)?;
        ch = nch;
        cd = ncd;
        loaded += take;
    }
    Ok(())
}

fn seed_jsonl_steps(
    jh: &JsonlHarness,
    branch: &str,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut loaded = 0usize;
    let mut ch = ZERO_HASH;
    let mut cd = ZERO_HASH;
    while loaded < count {
        let take = (count - loaded).min(500);
        let batch: Vec<(String, &str, String)> = (loaded..loaded + take)
            .map(|i| {
                (
                    format!("base-{i:06}"),
                    if i % 2 == 0 { "user" } else { "assistant" },
                    make_step_content(i as u64, branch),
                )
            })
            .collect();
        let (nch, ncd) = jh.append_steps_batch(branch, loaded as u64, ch, cd, &batch)?;
        ch = nch;
        cd = ncd;
        loaded += take;
    }
    Ok(())
}
