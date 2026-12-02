//! Shared backend-agnostic `AgentOrchestrator<B: AgentStorageBackend>` for Scenarios A and C.
//!
//! ## Responsibility
//! Executes **identical** AI Agent orchestration workflows over any [`AgentStorageBackend`]
//! implementation (`tofu-harness-db`, `sqlite-wal-full`, `jsonl-file-harness`):
//! - **Scenario A — Deep Research / SWE Tree-of-Thought Exploration**:
//!   Builds shared codebase understanding (`150` base steps + `300` embedded code/doc
//!   memories), forks `32` parallel candidate branches, executes `10` LLM+tool steps
//!   and `5` branch-local discovery memories per branch across concurrent workers,
//!   performs hybrid memory recall at every step, audits `0.0%` cross-branch leakage,
//!   diffs all `32` candidate branches against `main`, and merges the winning branch
//!   back into `main` with full post-merge integrity verification.
//! - **Scenario C — 10,000-Step Multi-Day Continuous Agent Loop**:
//!   Continuously advances a single long-horizon session through step milestones
//!   `100 -> 1,000 -> 5,000 -> 10,000` under matched `Durability::Strict`, measuring
//!   per-step commit latency, certified context-assembly latency, exact `steps_scanned`,
//!   and on-disk footprint growth.
//!
//! ## Invariants
//! - Zero backend-specific branching inside orchestration logic: every storage call
//!   dispatches strictly through [`AgentStorageBackend`].
//! - Multi-tenant [`Scope`] is passed explicitly on every operation.
//! - Every correctness invariant (exact step counts, Merkle verification, `0.0%`
//!   cross-branch contamination, post-merge winner visibility & loser exclusion)
//!   is asserted fail-closed before returning metrics.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::json;
use tofu_harness_db::{hash_json_value, Scope};

use crate::backend::{
    AgentFrameInput, AgentMemoryQuery, AgentStepInput, AgentStepRole, AgentStepStatus,
    AgentStorageBackend, AgentTokenUsage, AgentToolCall, AgentToolEffect, AgentToolEffectState,
};
use crate::{
    bytes_to_mb, make_agent_step_content, AgentCostModel, EvalError, EvalResult, LatencyStatsMs,
    SweCodebaseCorpus, SUBSYSTEM_TOPICS,
};

/// Configurable scale parameters for Scenario A (Tree-of-Thought) and Scenario C (10k Loop).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct EvalScale {
    pub scenario_a_base_steps: usize,
    pub scenario_a_base_memories: usize,
    pub scenario_a_branches: usize,
    pub scenario_a_workers: usize,
    pub scenario_a_steps_per_branch: usize,
    pub scenario_a_discoveries_per_branch: usize,
    pub scenario_b_total_steps: usize,
    pub scenario_b_crash_points: [usize; 3],
    pub scenario_c_milestones: [usize; 4],
    pub scenario_c_probe_turns: usize,
    pub scenario_c_advance_batch: usize,
}

impl EvalScale {
    /// Full publication-grade evaluation scale matching all task specifications.
    pub const FULL: Self = Self {
        scenario_a_base_steps: 150,
        scenario_a_base_memories: 300,
        scenario_a_branches: 32,
        scenario_a_workers: 8,
        scenario_a_steps_per_branch: 10,
        scenario_a_discoveries_per_branch: 5,
        scenario_b_total_steps: 200,
        scenario_b_crash_points: [80, 160, 195],
        scenario_c_milestones: [100, 1_000, 5_000, 10_000],
        scenario_c_probe_turns: 10,
        scenario_c_advance_batch: 200,
    };

    /// Compact smoke scale for automated unit/integration tests and CI.
    pub const QUICK: Self = Self {
        scenario_a_base_steps: 30,
        scenario_a_base_memories: 60,
        scenario_a_branches: 8,
        scenario_a_workers: 4,
        scenario_a_steps_per_branch: 6,
        scenario_a_discoveries_per_branch: 3,
        scenario_b_total_steps: 40,
        scenario_b_crash_points: [15, 25, 35],
        scenario_c_milestones: [50, 150, 300, 500],
        scenario_c_probe_turns: 5,
        scenario_c_advance_batch: 50,
    };
}

// ============================================================================
// Scenario A Telemetry Schema
// ============================================================================

/// Complete Scenario A metrics collected for ONE [`AgentStorageBackend`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioABackendResult {
    pub backend: String,
    pub total_harness_wall_ms: f64,
    pub base_ingest_ms: f64,
    pub fork_32_branches_ms: f64,
    pub fork_per_branch_ms: f64,
    pub parallel_exploration_wall_ms: f64,
    pub total_context_assembly_ms: f64,
    pub context_continuation_latency: LatencyStatsMs,
    pub context_continuation_avg_steps_scanned: f64,
    pub context_total_steps_scanned: u64,
    pub step_commit_latency: LatencyStatsMs,
    pub memory_recall_latency: LatencyStatsMs,
    pub diff_all_branches_ms: f64,
    pub diff_latency: LatencyStatsMs,
    pub diff_avg_pages_visited: f64,
    pub diff_avg_subtrees_skipped: f64,
    pub diff_avg_records_scanned: f64,
    pub winner_branch: String,
    pub winner_merge_ms: f64,
    pub fork_diff_merge_total_ms: f64,
    pub base_disk_mb: f64,
    pub post_fork_disk_mb: f64,
    pub post_explore_disk_mb: f64,
    pub final_disk_mb: f64,
    pub memory_cluster_precision_at_5: f64,
    pub self_discovery_recall_rate: f64,
    pub cross_branch_leakage_probes: usize,
    pub cross_branch_leaks_detected: usize,
    pub cross_branch_leakage_rate_pct: f64,
    pub post_merge_integrity_verified: bool,
}

// ============================================================================
// Scenario C Telemetry Schema
// ============================================================================

/// Metrics recorded at one milestone (`100`, `1,000`, `5,000`, `10,000`) of Scenario C.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioCMilestoneRow {
    pub milestone_steps: usize,
    pub probe_turns: usize,
    pub commit_latency: LatencyStatsMs,
    pub context_assembly_latency: LatencyStatsMs,
    pub combined_step_overhead_p50_ms: f64,
    pub avg_steps_scanned: f64,
    pub full_rebuilds: usize,
    pub disk_mb: f64,
}

/// Complete Scenario C growth curve for ONE [`AgentStorageBackend`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioCBackendResult {
    pub backend: String,
    pub total_elapsed_ms: f64,
    pub milestones: Vec<ScenarioCMilestoneRow>,
}

// ============================================================================
// Shared AgentOrchestrator<B>
// ============================================================================

/// Backend-agnostic AI Agent Orchestrator running Scenarios A and C identically
/// over any [`AgentStorageBackend`] implementation.
pub struct AgentOrchestrator<B: AgentStorageBackend> {
    backend: Arc<B>,
    cost_model: AgentCostModel,
}

impl<B: AgentStorageBackend + 'static> AgentOrchestrator<B> {
    /// Creates an orchestrator bound to `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            cost_model: AgentCostModel::default(),
        }
    }

    /// Runs Scenario A (Deep Research / SWE Tree-of-Thought Exploration) end-to-end.
    pub fn run_scenario_a(
        &self,
        scope: &Scope,
        corpus: &SweCodebaseCorpus,
        scale: EvalScale,
    ) -> EvalResult<ScenarioABackendResult> {
        let session_id = "swe-tot-session";
        let t_total = Instant::now();

        self.backend
            .create_session(scope, session_id, "SWE Tree-of-Thought Exploration")?;

        // ---- Phase 1: Base Codebase Understanding (150 steps + 300 embedded code/doc memories) ----
        let t_base = Instant::now();
        let ingest_frames = 15usize.min(scale.scenario_a_base_steps.max(1));
        let steps_per_frame = scale.scenario_a_base_steps / ingest_frames;
        let rem_steps = scale.scenario_a_base_steps % ingest_frames;
        let mems_per_frame = scale.scenario_a_base_memories / ingest_frames;
        let rem_mems = scale.scenario_a_base_memories % ingest_frames;

        let mut step_cursor = 0usize;
        let mut mem_cursor = 0usize;
        for f_idx in 0..ingest_frames {
            let take_steps = steps_per_frame + usize::from(f_idx < rem_steps);
            let take_mems = mems_per_frame + usize::from(f_idx < rem_mems);

            let mut steps = Vec::with_capacity(take_steps);
            for _ in 0..take_steps {
                let ord = step_cursor as u64;
                steps.push(AgentStepInput {
                    step_id: format!("base-step-{step_cursor:04}"),
                    role: if step_cursor % 2 == 0 {
                        AgentStepRole::User
                    } else {
                        AgentStepRole::Assistant
                    },
                    content: make_agent_step_content("main", ord, "codebase_analysis"),
                    tool_calls: Vec::new(),
                    token_usage: AgentTokenUsage {
                        input_tokens: self.cost_model.input_tokens_per_step,
                        output_tokens: self.cost_model.output_tokens_per_step,
                        cost_micro_usd: self.cost_model.micro_usd_per_step(),
                    },
                    status: AgentStepStatus::Completed,
                });
                step_cursor += 1;
            }

            let mem_end = (mem_cursor + take_mems).min(corpus.base_memories.len());
            let memory_upserts = corpus.base_memories[mem_cursor..mem_end].to_vec();
            mem_cursor = mem_end;

            self.backend.commit_frame(
                scope,
                session_id,
                "main",
                AgentFrameInput {
                    command_id: Some(format!("base-ingest-{f_idx:03}")),
                    steps,
                    memory_upserts,
                    kv_puts: BTreeMap::from([(
                        "base_phase".into(),
                        json!({"frame": f_idx, "steps_loaded": step_cursor}),
                    )]),
                    ..AgentFrameInput::default()
                },
            )?;
        }
        let base_ingest_ms = t_base.elapsed().as_secs_f64() * 1000.0;
        let base_disk_mb = bytes_to_mb(self.backend.disk_footprint_bytes());

        // ---- Phase 2: Fork 32 Parallel Candidate Fix Branches from `main` ----
        let branch_names: Vec<String> = (0..scale.scenario_a_branches)
            .map(|b| format!("cand-{b:02}"))
            .collect();

        let t_fork = Instant::now();
        for bname in &branch_names {
            self.backend.fork_branch(scope, session_id, "main", bname)?;
        }
        let fork_32_branches_ms = t_fork.elapsed().as_secs_f64() * 1000.0;
        let fork_per_branch_ms = fork_32_branches_ms / (scale.scenario_a_branches as f64);
        let post_fork_disk_mb = bytes_to_mb(self.backend.disk_footprint_bytes());

        // Coordinator records dispatch step on `main` AFTER forking so `main` diverges
        // cleanly and the final winner merge exercises true 3-way semantic merge!
        self.backend.commit_frame(
            scope,
            session_id,
            "main",
            AgentFrameInput {
                command_id: Some("coord-dispatch-candidates".into()),
                steps: vec![AgentStepInput {
                    step_id: "coord-dispatch-000".into(),
                    role: AgentStepRole::System,
                    content: format!(
                        "Coordinator dispatched {} parallel candidate fix branches for Tree-of-Thought evaluation.",
                        scale.scenario_a_branches
                    ),
                    tool_calls: Vec::new(),
                    token_usage: AgentTokenUsage::default(),
                    status: AgentStepStatus::Completed,
                }],
                kv_puts: BTreeMap::from([(
                    "dispatch_state".into(),
                    json!({"active_candidates": scale.scenario_a_branches}),
                )]),
                ..AgentFrameInput::default()
            },
        )?;

        // ---- Phase 3: Parallel Multi-Branch Exploration (8 Workers × 32 Branches) ----
        // Deterministic winner index (`cand-07` in full 32-branch mode, or `cand-03` in quick 8-branch mode).
        let expected_winner_idx = if scale.scenario_a_branches > 7 { 7 } else { 3 };
        let t_explore = Instant::now();

        let worker_count = scale.scenario_a_workers.min(scale.scenario_a_branches).max(1);
        let mut branch_chunks: Vec<Vec<usize>> = vec![Vec::new(); worker_count];
        for b in 0..scale.scenario_a_branches {
            branch_chunks[b % worker_count].push(b);
        }

        #[derive(Default)]
        struct WorkerMetrics {
            bootstrap_context_ms: f64,
            continuation_context_ms: Vec<f64>,
            continuation_steps_scanned: u64,
            total_steps_scanned: u64,
            step_commit_ms: Vec<f64>,
            memory_recall_ms: Vec<f64>,
            cluster_hits: usize,
            cluster_total_evaluated: usize,
            inline_leaks: usize,
            inline_checks: usize,
        }

        let corpus_arc = Arc::new(corpus.clone());
        let mut handles = Vec::with_capacity(worker_count);
        for assigned in branch_chunks {
            let backend = Arc::clone(&self.backend);
            let scope_cl = scope.clone();
            let corpus_cl = Arc::clone(&corpus_arc);
            let cost_model = self.cost_model;

            handles.push(thread::spawn(move || -> EvalResult<WorkerMetrics> {
                let mut wm = WorkerMetrics::default();
                let is_tofu = backend.backend_name() == "tofu-harness-db";

                for b_idx in assigned {
                    let bname = format!("cand-{b_idx:02}");
                    let cluster = b_idx % SUBSYSTEM_TOPICS.len();
                    let (subsystem, topic) = SUBSYSTEM_TOPICS[cluster];
                    let own_prefix = format!("disc_br{b_idx:02}_");
                    let mut ctx_cursor = None;
                    let mut disc_written = 0usize;

                    for s in 0..scale.scenario_a_steps_per_branch {
                        // 1. Certified Context Assembly before executing step `s`.
                        let t_ctx = Instant::now();
                        let delta = backend.read_context_since(
                            &scope_cl,
                            session_id,
                            &bname,
                            ctx_cursor.as_ref(),
                        )?;
                        let ctx_ms = t_ctx.elapsed().as_secs_f64() * 1000.0;
                        wm.total_steps_scanned += delta.steps_scanned;

                        if s == 0 {
                            wm.bootstrap_context_ms += ctx_ms;
                            if delta.total_steps != scale.scenario_a_base_steps as u64 {
                                return Err(EvalError::new(format!(
                                    "{} branch {bname} expected {} base steps, got {}",
                                    backend.backend_name(),
                                    scale.scenario_a_base_steps,
                                    delta.total_steps
                                )));
                            }
                        } else {
                            wm.continuation_context_ms.push(ctx_ms);
                            wm.continuation_steps_scanned += delta.steps_scanned;
                            if delta.steps.len() != 1 {
                                return Err(EvalError::new(format!(
                                    "{} branch {bname} step {s} expected delta=1, got {}",
                                    backend.backend_name(),
                                    delta.steps.len()
                                )));
                            }
                            if is_tofu && (delta.full_rebuild || delta.steps_scanned != 1) {
                                return Err(EvalError::new(format!(
                                    "tofu-harness-db violated O(delta) continuation on {bname} step {s}: full_rebuild={}, scanned={}",
                                    delta.full_rebuild, delta.steps_scanned
                                )));
                            }
                        }
                        ctx_cursor = Some(delta.cursor);

                        // 2. Branch-Isolated Hybrid Memory Recall (BM25/FTS + Dense Vector + RRF).
                        let q_vec = corpus_cl
                            .make_cluster_query_vector(cluster, (b_idx * 100 + s) as u64);
                        let q_text = if disc_written > 0 {
                            let latest_tok =
                                SweCodebaseCorpus::branch_unique_token(b_idx, disc_written - 1);
                            format!("{subsystem} {latest_tok} {}", topic.split_whitespace().next().unwrap_or(subsystem))
                        } else {
                            format!("{subsystem} {topic}")
                        };
                        let hq = AgentMemoryQuery {
                            text: Some(q_text),
                            embedding: Some(q_vec),
                            top_k: 5,
                        };
                        let t_mem = Instant::now();
                        let hits = backend.search_memory(&scope_cl, session_id, &bname, &hq)?;
                        wm.memory_recall_ms
                            .push(t_mem.elapsed().as_secs_f64() * 1000.0);

                        // Verify 0% inline cross-branch contamination & measure cluster precision@5.
                        wm.inline_checks += 1;
                        for hit in &hits {
                            if hit.doc_id.starts_with("disc_br")
                                && !hit.doc_id.starts_with(&own_prefix)
                            {
                                wm.inline_leaks += 1;
                            }
                            if let Some(num_str) = hit.doc_id.strip_prefix("base_mem_") {
                                if let Ok(doc_num) = num_str.parse::<usize>() {
                                    wm.cluster_total_evaluated += 1;
                                    if doc_num % SUBSYSTEM_TOPICS.len() == cluster {
                                        wm.cluster_hits += 1;
                                    }
                                }
                            } else if hit.doc_id.starts_with(&own_prefix) {
                                wm.cluster_total_evaluated += 1;
                                wm.cluster_hits += 1;
                            }
                        }

                        // 3. Commit atomic step + tool receipt + branch-local discovery memory + KV.
                        let mut memory_upserts = Vec::new();
                        let should_add_discovery = s % 2 == 0
                            && disc_written < scale.scenario_a_discoveries_per_branch;
                        if should_add_discovery {
                            memory_upserts
                                .push(corpus_cl.make_branch_discovery(b_idx, disc_written));
                            disc_written += 1;
                        }

                        let mut tool_calls = Vec::new();
                        let mut tool_effects = Vec::new();
                        if s % 2 == 1 {
                            let call_id = format!("call-{bname}-{s:02}");
                            let args = json!({"branch": bname, "subsystem": subsystem, "step": s});
                            let args_hash = hash_json_value(&args);
                            tool_calls.push(AgentToolCall {
                                call_id: call_id.clone(),
                                tool_name: "run_targeted_unit_tests".into(),
                                arguments: args,
                            });
                            tool_effects.push(AgentToolEffect {
                                call_id,
                                tool_name: "run_targeted_unit_tests".into(),
                                args_hash,
                                state: AgentToolEffectState::Completed {
                                    output: json!({"passed": true, "cases": 42 + b_idx}),
                                },
                                idempotency_key: Some(format!("idem-{bname}-{s:02}")),
                            });
                        }

                        let mut kv_puts = BTreeMap::new();
                        if s + 1 == scale.scenario_a_steps_per_branch {
                            let score = if b_idx == expected_winner_idx {
                                0.97_f64
                            } else {
                                0.45 + ((b_idx % 10) as f64) * 0.04
                            };
                            kv_puts.insert("hypothesis_score".into(), json!(score));
                            kv_puts.insert("candidate_verdict".into(), json!(format!("patch_ready_{bname}")));
                        }

                        let ord_hint = (scale.scenario_a_base_steps + s) as u64;
                        let frame = AgentFrameInput {
                            command_id: Some(format!("cmd-{bname}-step-{s:02}")),
                            steps: vec![AgentStepInput {
                                step_id: format!("{bname}-step-{s:02}"),
                                role: if s % 2 == 0 {
                                    AgentStepRole::Assistant
                                } else {
                                    AgentStepRole::Tool
                                },
                                content: make_agent_step_content(&bname, ord_hint, "hypothesis_explore"),
                                tool_calls,
                                token_usage: AgentTokenUsage {
                                    input_tokens: cost_model.input_tokens_per_step,
                                    output_tokens: cost_model.output_tokens_per_step,
                                    cost_micro_usd: cost_model.micro_usd_per_step(),
                                },
                                status: AgentStepStatus::Completed,
                            }],
                            tool_effects,
                            memory_upserts,
                            kv_puts,
                        };

                        let t_commit = Instant::now();
                        let _receipt = backend.commit_frame(&scope_cl, session_id, &bname, frame)?;
                        wm.step_commit_ms
                            .push(t_commit.elapsed().as_secs_f64() * 1000.0);
                        // Intentionally keep `ctx_cursor` pointing BEFORE this committed step so
                        // the next iteration's `read_context_since` fetches and certifies `delta = 1`!
                    }
                }
                Ok(wm)
            }));
        }

        let mut bootstrap_context_ms = 0.0_f64;
        let mut all_cont_ctx_ms = Vec::new();
        let mut total_cont_steps_scanned = 0u64;
        let mut total_ctx_steps_scanned = 0u64;
        let mut all_commit_ms = Vec::new();
        let mut all_recall_ms = Vec::new();
        let mut cluster_hits = 0usize;
        let mut cluster_eval = 0usize;
        let mut leakage_probes = 0usize;
        let mut leaks_detected = 0usize;

        for h in handles {
            let wm = h
                .join()
                .map_err(|_| EvalError::new("exploration worker thread panicked"))??;
            bootstrap_context_ms += wm.bootstrap_context_ms;
            all_cont_ctx_ms.extend(wm.continuation_context_ms);
            total_cont_steps_scanned += wm.continuation_steps_scanned;
            total_ctx_steps_scanned += wm.total_steps_scanned;
            all_commit_ms.extend(wm.step_commit_ms);
            all_recall_ms.extend(wm.memory_recall_ms);
            cluster_hits += wm.cluster_hits;
            cluster_eval += wm.cluster_total_evaluated;
            leakage_probes += wm.inline_checks;
            leaks_detected += wm.inline_leaks;
        }
        let parallel_exploration_wall_ms = t_explore.elapsed().as_secs_f64() * 1000.0;
        let post_explore_disk_mb = bytes_to_mb(self.backend.disk_footprint_bytes());

        // ---- Phase 3b: Deterministic Post-Exploration Isolation & Self-Discovery Audit ----
        // Now that ALL 32 branches have durably committed ALL discovery memories, rigorously
        // verify:
        //   (1) Each branch retrieves its own unique discovery token (`self_discovery_recall_rate`),
        //   (2) Every branch returns 0 hits for sibling branches' unique discovery tokens,
        //   (3) `main` returns 0 hits for ANY unmerged candidate branch's discovery tokens!
        let mut self_found = 0usize;
        for b_idx in 0..scale.scenario_a_branches {
            let bname = format!("cand-{b_idx:02}");
            let own_tok = SweCodebaseCorpus::branch_unique_token(b_idx, 0);
            let own_hits = self.backend.search_memory(
                scope,
                session_id,
                &bname,
                &AgentMemoryQuery {
                    text: Some(own_tok),
                    embedding: None,
                    top_k: 5,
                },
            )?;
            if own_hits
                .iter()
                .any(|h| h.doc_id == format!("disc_br{b_idx:02}_00"))
            {
                self_found += 1;
            }

            // Probe 4 distinct sibling branches' tokens against `bname` -> MUST be 0 hits!
            for offset in 1..=4usize.min(scale.scenario_a_branches - 1) {
                let sib_idx = (b_idx + offset) % scale.scenario_a_branches;
                let sib_tok = SweCodebaseCorpus::branch_unique_token(sib_idx, 0);
                let sib_hits = self.backend.search_memory(
                    scope,
                    session_id,
                    &bname,
                    &AgentMemoryQuery {
                        text: Some(sib_tok),
                        embedding: None,
                        top_k: 5,
                    },
                )?;
                leakage_probes += 1;
                if !sib_hits.is_empty() {
                    leaks_detected += sib_hits.len();
                }
            }
        }
        // Probe `main` for unmerged candidate tokens -> MUST be 0 hits!
        for b_idx in 0..scale.scenario_a_branches.min(8) {
            let cand_tok = SweCodebaseCorpus::branch_unique_token(b_idx, 0);
            let main_hits = self.backend.search_memory(
                scope,
                session_id,
                "main",
                &AgentMemoryQuery {
                    text: Some(cand_tok),
                    embedding: None,
                    top_k: 5,
                },
            )?;
            leakage_probes += 1;
            if !main_hits.is_empty() {
                leaks_detected += main_hits.len();
            }
        }
        if leaks_detected > 0 {
            return Err(EvalError::new(format!(
                "{} FAILED 0.0% cross-branch contamination invariant: detected {leaks_detected} leaks across {leakage_probes} probes",
                self.backend.backend_name()
            )));
        }

        // ---- Phase 4: Structural Diff of ALL 32 Candidate Branches against `main` ----
        let t_diff_all = Instant::now();
        let mut diff_samples_ms = Vec::with_capacity(scale.scenario_a_branches);
        let mut diff_pages_sum = 0u64;
        let mut diff_skips_sum = 0u64;
        let mut diff_records_sum = 0u64;

        let mut best_branch = String::new();
        let mut best_score = f64::NEG_INFINITY;

        for bname in &branch_names {
            let t_d = Instant::now();
            let d = self
                .backend
                .diff_branches(scope, session_id, "main", bname)?;
            diff_samples_ms.push(t_d.elapsed().as_secs_f64() * 1000.0);

            if d.steps_diverged != scale.scenario_a_steps_per_branch {
                return Err(EvalError::new(format!(
                    "{} diff(main, {bname}) expected {} diverged steps, got {}",
                    self.backend.backend_name(),
                    scale.scenario_a_steps_per_branch,
                    d.steps_diverged
                )));
            }
            if d.memories_added != scale.scenario_a_discoveries_per_branch {
                return Err(EvalError::new(format!(
                    "{} diff(main, {bname}) expected {} added memories, got {}",
                    self.backend.backend_name(),
                    scale.scenario_a_discoveries_per_branch,
                    d.memories_added
                )));
            }
            diff_pages_sum += d.pages_visited;
            diff_skips_sum += d.subtrees_skipped;
            diff_records_sum += d.records_scanned;

            let score = self
                .backend
                .get_kv(scope, session_id, bname, "hypothesis_score")?
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if score > best_score {
                best_score = score;
                best_branch = bname.clone();
            }
        }
        let diff_all_branches_ms = t_diff_all.elapsed().as_secs_f64() * 1000.0;
        let expected_winner_name = format!("cand-{expected_winner_idx:02}");
        if best_branch != expected_winner_name {
            return Err(EvalError::new(format!(
                "{} selected wrong winner '{best_branch}' (expected '{expected_winner_name}')",
                self.backend.backend_name()
            )));
        }

        // ---- Phase 5: Merge Winning Branch back to `main` & Post-Merge Verification ----
        let t_merge = Instant::now();
        let merge_out = self
            .backend
            .merge_branch(scope, session_id, &best_branch, "main")?;
        let winner_merge_ms = t_merge.elapsed().as_secs_f64() * 1000.0;

        if !merge_out.merged || merge_out.steps_merged != scale.scenario_a_steps_per_branch {
            return Err(EvalError::new(format!(
                "{} merge({best_branch} -> main) failed or wrong step count: merged={}, steps={}",
                self.backend.backend_name(),
                merge_out.merged,
                merge_out.steps_merged
            )));
        }

        let total_harness_wall_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let final_disk_mb = bytes_to_mb(self.backend.disk_footprint_bytes());

        // Post-merge integrity verification:
        //   1. `main` has full verified chain of `base + 1 (coord) + winner_steps`
        //   2. `main` hybrid memory now retrieves winner's discovery token
        //   3. `main` hybrid memory STILL excludes losing sibling branch's token!
        let main_after = self
            .backend
            .read_context_since(scope, session_id, "main", None)?;
        let expected_main_steps =
            (scale.scenario_a_base_steps + 1 + scale.scenario_a_steps_per_branch) as u64;
        let winner_tok = SweCodebaseCorpus::branch_unique_token(expected_winner_idx, 0);
        let loser_idx = (expected_winner_idx + 1) % scale.scenario_a_branches;
        let loser_tok = SweCodebaseCorpus::branch_unique_token(loser_idx, 0);

        let win_hits = self.backend.search_memory(
            scope,
            session_id,
            "main",
            &AgentMemoryQuery {
                text: Some(winner_tok),
                embedding: None,
                top_k: 5,
            },
        )?;
        let lose_hits = self.backend.search_memory(
            scope,
            session_id,
            "main",
            &AgentMemoryQuery {
                text: Some(loser_tok),
                embedding: None,
                top_k: 5,
            },
        )?;
        let post_merge_ok = main_after.total_steps == expected_main_steps
            && win_hits
                .iter()
                .any(|h| h.doc_id == format!("disc_br{expected_winner_idx:02}_00"))
            && lose_hits.is_empty();
        if !post_merge_ok {
            return Err(EvalError::new(format!(
                "{} post-merge verification failed: main_steps={} (exp {}), win_hits={}, lose_hits={}",
                self.backend.backend_name(),
                main_after.total_steps,
                expected_main_steps,
                win_hits.len(),
                lose_hits.len()
            )));
        }

        let total_context_assembly_ms =
            bootstrap_context_ms + all_cont_ctx_ms.iter().sum::<f64>();
        let cont_avg_scanned = if all_cont_ctx_ms.is_empty() {
            0.0
        } else {
            (total_cont_steps_scanned as f64) / (all_cont_ctx_ms.len() as f64)
        };
        let n_branches_f = scale.scenario_a_branches as f64;

        Ok(ScenarioABackendResult {
            backend: self.backend.backend_name().to_string(),
            total_harness_wall_ms,
            base_ingest_ms,
            fork_32_branches_ms,
            fork_per_branch_ms,
            parallel_exploration_wall_ms,
            total_context_assembly_ms,
            context_continuation_latency: LatencyStatsMs::from_samples_ms(all_cont_ctx_ms),
            context_continuation_avg_steps_scanned: cont_avg_scanned,
            context_total_steps_scanned: total_ctx_steps_scanned,
            step_commit_latency: LatencyStatsMs::from_samples_ms(all_commit_ms),
            memory_recall_latency: LatencyStatsMs::from_samples_ms(all_recall_ms),
            diff_all_branches_ms,
            diff_latency: LatencyStatsMs::from_samples_ms(diff_samples_ms),
            diff_avg_pages_visited: (diff_pages_sum as f64) / n_branches_f,
            diff_avg_subtrees_skipped: (diff_skips_sum as f64) / n_branches_f,
            diff_avg_records_scanned: (diff_records_sum as f64) / n_branches_f,
            winner_branch: best_branch,
            winner_merge_ms,
            fork_diff_merge_total_ms: fork_32_branches_ms + diff_all_branches_ms + winner_merge_ms,
            base_disk_mb,
            post_fork_disk_mb,
            post_explore_disk_mb,
            final_disk_mb,
            memory_cluster_precision_at_5: if cluster_eval == 0 {
                0.0
            } else {
                (cluster_hits as f64) / (cluster_eval as f64)
            },
            self_discovery_recall_rate: (self_found as f64) / n_branches_f,
            cross_branch_leakage_probes: leakage_probes,
            cross_branch_leaks_detected: leaks_detected,
            cross_branch_leakage_rate_pct: if leakage_probes == 0 {
                0.0
            } else {
                (leaks_detected as f64) * 100.0 / (leakage_probes as f64)
            },
            post_merge_integrity_verified: post_merge_ok,
        })
    }

    /// Runs Scenario C (10,000-Step Multi-Day Continuous Agent Loop — Context Growth Curve).
    pub fn run_scenario_c(
        &self,
        scope: &Scope,
        scale: EvalScale,
    ) -> EvalResult<ScenarioCBackendResult> {
        let session_id = "multi-day-continuous-loop";
        let t_total = Instant::now();
        let is_tofu = self.backend.backend_name() == "tofu-harness-db";

        self.backend
            .create_session(scope, session_id, "10,000-Step Continuous Agent Loop")?;

        let mut committed_steps = 0usize;
        let mut certified_cursor = None;
        let mut milestone_rows = Vec::with_capacity(scale.scenario_c_milestones.len());

        for &milestone in &scale.scenario_c_milestones {
            let probe_turns = scale.scenario_c_probe_turns.min(milestone);
            let pre_target = milestone.saturating_sub(probe_turns);

            // Fast-forward durable session history to `pre_target` in `Strict` multi-step batches
            // so all 10,000 steps are genuinely persisted with an unbroken BLAKE3 Merkle chain.
            while committed_steps < pre_target {
                let take = (pre_target - committed_steps).min(scale.scenario_c_advance_batch);
                let mut steps = Vec::with_capacity(take);
                for _ in 0..take {
                    let ord = committed_steps as u64;
                    steps.push(AgentStepInput {
                        step_id: format!("loop-step-{committed_steps:06}"),
                        role: if committed_steps % 2 == 0 {
                            AgentStepRole::User
                        } else {
                            AgentStepRole::Assistant
                        },
                        content: make_agent_step_content("main", ord, "continuous_session"),
                        tool_calls: Vec::new(),
                        token_usage: AgentTokenUsage {
                            input_tokens: self.cost_model.input_tokens_per_step,
                            output_tokens: self.cost_model.output_tokens_per_step,
                            cost_micro_usd: self.cost_model.micro_usd_per_step(),
                        },
                        status: AgentStepStatus::Completed,
                    });
                    committed_steps += 1;
                }
                let rec = self.backend.commit_frame(
                    scope,
                    session_id,
                    "main",
                    AgentFrameInput {
                        steps,
                        ..AgentFrameInput::default()
                    },
                )?;
                certified_cursor = Some(rec.cursor);
            }

            // Warm 1 context read before probe window so OS page cache is warm and fair across backends.
            if committed_steps > 0 {
                let warm = self.backend.read_context_since(
                    scope,
                    session_id,
                    "main",
                    certified_cursor.as_ref(),
                )?;
                certified_cursor = Some(warm.cursor);
            }

            // Execute `probe_turns` live single-step continuous agent turns at this milestone!
            let mut commit_ms_samples = Vec::with_capacity(probe_turns);
            let mut ctx_ms_samples = Vec::with_capacity(probe_turns);
            let mut scanned_sum = 0u64;
            let mut full_rebuilds = 0usize;

            for _ in 0..probe_turns {
                let ord = committed_steps as u64;
                let step = AgentStepInput {
                    step_id: format!("loop-step-{committed_steps:06}"),
                    role: if committed_steps % 2 == 0 {
                        AgentStepRole::Assistant
                    } else {
                        AgentStepRole::Tool
                    },
                    content: make_agent_step_content("main", ord, "live_milestone_turn"),
                    tool_calls: Vec::new(),
                    token_usage: AgentTokenUsage {
                        input_tokens: self.cost_model.input_tokens_per_step,
                        output_tokens: self.cost_model.output_tokens_per_step,
                        cost_micro_usd: self.cost_model.micro_usd_per_step(),
                    },
                    status: AgentStepStatus::Completed,
                };
                committed_steps += 1;

                // 1. Single-step durable `Strict` commit.
                let t_c = Instant::now();
                let _rec = self.backend.commit_frame(
                    scope,
                    session_id,
                    "main",
                    AgentFrameInput {
                        command_id: Some(format!("loop-cmd-{ord:06}")),
                        steps: vec![step],
                        ..AgentFrameInput::default()
                    },
                )?;
                commit_ms_samples.push(t_c.elapsed().as_secs_f64() * 1000.0);

                // 2. Cryptographically certified context continuation from prior turn's cursor!
                let t_r = Instant::now();
                let delta = self.backend.read_context_since(
                    scope,
                    session_id,
                    "main",
                    certified_cursor.as_ref(),
                )?;
                ctx_ms_samples.push(t_r.elapsed().as_secs_f64() * 1000.0);

                if delta.steps.len() != 1 {
                    return Err(EvalError::new(format!(
                        "{} Scenario C milestone {milestone} expected delta=1 step, got {}",
                        self.backend.backend_name(),
                        delta.steps.len()
                    )));
                }
                if is_tofu && (delta.full_rebuild || delta.steps_scanned != 1) {
                    return Err(EvalError::new(format!(
                        "tofu-harness-db Scenario C milestone {milestone} violated O(1) scan: full_rebuild={}, scanned={}",
                        delta.full_rebuild, delta.steps_scanned
                    )));
                }
                if delta.full_rebuild {
                    full_rebuilds += 1;
                }
                scanned_sum += delta.steps_scanned;
                certified_cursor = Some(delta.cursor);
            }

            let commit_latency = LatencyStatsMs::from_samples_ms(commit_ms_samples);
            let context_assembly_latency = LatencyStatsMs::from_samples_ms(ctx_ms_samples);
            let disk_mb = bytes_to_mb(self.backend.disk_footprint_bytes());

            milestone_rows.push(ScenarioCMilestoneRow {
                milestone_steps: milestone,
                probe_turns,
                combined_step_overhead_p50_ms: commit_latency.p50_ms
                    + context_assembly_latency.p50_ms,
                commit_latency,
                context_assembly_latency,
                avg_steps_scanned: (scanned_sum as f64) / (probe_turns as f64),
                full_rebuilds,
                disk_mb,
            });
        }

        Ok(ScenarioCBackendResult {
            backend: self.backend.backend_name().to_string(),
            total_elapsed_ms: t_total.elapsed().as_secs_f64() * 1000.0,
            milestones: milestone_rows,
        })
    }
}
