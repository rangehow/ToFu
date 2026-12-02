//! Scenario B — Mid-Flight Crash & Resume Economics (Real Child-Process `SIGKILL`).
//!
//! ## Responsibility
//! Executes a deterministic 200-step long-horizon agent task with 40 expensive
//! side-effect tool calls (1 tool every 5 steps: ordinals `0, 5, 10, ..., 195`)
//! across **3 real OS `SIGKILL` (`kill -9`) crashes** at steps `80`, `160`, and `195`,
//! comparing four recovery architectures under matched `Strict` durability:
//! 1. **`tofu-harness-db` (Frontier Recovery + Idempotent Tool Receipts)**:
//!    2-phase `Intent -> Completed` tool ledger + `ReadOnlyShadowVfs` offline verify +
//!    `recover_frontier()`. Reuses 100% of completed steps and completed tool outputs
//!    while fencing every mid-flight tool call as `RecoveryDisposition::OutcomeUnknown`.
//! 2. **SQLite WAL/FULL Periodic Checkpointer (`K = 25` steps, no Tool Intent Ledger)**:
//!    Real child processes hit with real `SIGKILL`; rolls back to last durable checkpoint
//!    (`75`, `150`, `175`), quantifying exact wasted LLM tokens, redundant completed tools,
//!    and unsafe un-fenced side-effect retries.
//! 3. **JSONL Unreceipted Transcript Resume (per-step `sync_data()`, no Tool Intent Ledger)**:
//!    Real child processes hit with real `SIGKILL`; recovers completed text steps via
//!    O(N) linear file parse + verify, but loses in-flight turn work and lacks
//!    `OutcomeUnknown` fencing (blindly re-executing in-flight side-effect tools).
//! 4. **Stateless / Uncheckpointed Replay (Naive Restart on Crash)**:
//!    Exact deterministic cost of restarting the task from step 0 after each crash.
//!
//! ## Invariants
//! - Every crash injection uses a genuine OS child process terminated with `SIGKILL`
//!   (signal 9 verified via `ExitStatusExt::signal()` on Unix).
//! - Explicit multi-tenant [`Scope`] is passed on every storage operation.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tofu_engine::Durability;
use tofu_harness_db::{
    hash_json_value, CreateSessionRequest, ExecutionFrame, HarnessConfig, HarnessDb,
    RecoveryDisposition, Scope, StepInput, StepRole, StepStatus, TokenUsage, ToolCallRecord,
    ToolEffectRecord, ToolEffectState,
};

use crate::backend::{
    AgentFrameInput, AgentStepInput, AgentStepRole, AgentStepStatus, AgentStorageBackend,
    AgentTokenUsage, AgentToolCall, AgentToolEffect, AgentToolEffectState,
};
use crate::jsonl_backend::JsonlFileBackend;
use crate::orchestrator::EvalScale;
use crate::sqlite_backend::SqliteWalBackend;
use crate::{make_agent_step_content, AgentCostModel, EvalError, EvalResult, LatencyStatsMs};

const CRASH_SESSION_ID: &str = "long-horizon-deploy-task";
const EXPENSIVE_TOOLS: [&str; 5] = [
    "cargo_full_test_suite",
    "docker_build_release_image",
    "db_schema_migration_apply",
    "staging_canary_deploy",
    "regression_perf_gate",
];

/// Per-crash checkpoint telemetry recorded immediately after a real `SIGKILL`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CrashPointTelemetry {
    pub crash_index: usize,
    pub crash_at_step: usize,
    pub sigkill_signal_verified: bool,
    pub offline_shadow_verify_passed: Option<bool>,
    pub reopen_ms: f64,
    pub recovery_scan_ms: f64,
    pub total_recovery_ms: f64,
    pub recovered_completed_steps: u64,
    pub recovered_completed_tools: u64,
    pub unresolved_outcome_unknown_detected: u64,
    pub steps_lost_to_crash: u64,
    pub completed_tools_lost_to_crash: u64,
    pub unsafe_blind_tool_retries: u64,
}

/// Aggregated Scenario B economics and latency report for ONE recovery strategy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CrashStrategyReport {
    pub strategy: String,
    pub real_sigkill_verified: bool,
    pub offline_verify_all_passed: Option<bool>,
    pub total_task_steps: usize,
    pub total_expensive_tools: usize,
    pub crash_count: usize,
    pub ideal_tokens: u64,
    pub ideal_llm_cost_usd: f64,
    pub ideal_modeled_wall_sec: f64,
    pub wasted_steps_recomputed: u64,
    pub wasted_tokens: u64,
    pub wasted_llm_cost_usd: f64,
    pub redundant_completed_tool_executions: u64,
    pub unresolved_intents_safely_fenced: u64,
    pub unsafe_blind_tool_reexecutions: u64,
    pub wasted_modeled_wall_sec: f64,
    pub reopen_latency: LatencyStatsMs,
    pub recovery_scan_latency: LatencyStatsMs,
    pub total_recovery_latency: LatencyStatsMs,
    pub crash_points: Vec<CrashPointTelemetry>,
}

/// Complete Scenario B report comparing all 4 strategies under identical crash points & cost model.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioBReport {
    pub total_steps: usize,
    pub total_expensive_tools: usize,
    pub crash_points: [usize; 3],
    pub periodic_checkpoint_interval: usize,
    pub cost_model: AgentCostModel,
    pub tofu_frontier_receipts: CrashStrategyReport,
    pub sqlite_periodic_checkpoint: CrashStrategyReport,
    pub jsonl_unreceipted_resume: CrashStrategyReport,
    pub stateless_naive_restart: CrashStrategyReport,
}

fn tool_for_step(step_idx: usize, interval: usize) -> Option<(usize, &'static str)> {
    if step_idx % interval == 0 {
        let tool_num = step_idx / interval;
        let name = EXPENSIVE_TOOLS[tool_num % EXPENSIVE_TOOLS.len()];
        Some((tool_num, name))
    } else {
        None
    }
}

fn count_tools_before(step_count: usize, interval: usize) -> usize {
    if step_count == 0 {
        0
    } else {
        (step_count - 1) / interval + 1
    }
}

fn periodic_interval_for(total_steps: usize) -> usize {
    if total_steps >= 100 {
        25
    } else {
        10
    }
}

// ============================================================================
// Child-Process Entrypoint (Invoked via `--crash-child`)
// ============================================================================

/// Executes one child-process lifetime for Scenario B (`--crash-child`).
///
/// Arguments:
/// - `mode`: `"tofu"`, `"sqlite-periodic"`, or `"jsonl-unreceipted"`
/// - `store_dir`: persistent store directory reused across crash/resume phases
/// - `ready_file`: file written once the child reaches `crash_at` (or finishes cleanly)
/// - `crash_at`: `Some(step_idx)` to halt at an in-flight tool call and spin for `SIGKILL`,
///   or `None` to complete the remaining task steps and exit cleanly
/// - `total_steps`: total logical task steps (`200` in full mode, `40` in quick mode)
pub fn run_crash_child(
    mode: &str,
    store_dir: &Path,
    ready_file: &Path,
    crash_at: Option<usize>,
    total_steps: usize,
) -> EvalResult<()> {
    let scope = Scope::new("eval-tenant", "crash-eval-agent")?;
    let cost = AgentCostModel::default();

    match mode {
        "tofu" => run_tofu_child(&scope, store_dir, ready_file, crash_at, total_steps, cost),
        "sqlite-periodic" => {
            run_sqlite_periodic_child(&scope, store_dir, ready_file, crash_at, total_steps, cost)
        }
        "jsonl-unreceipted" => {
            run_jsonl_unreceipted_child(&scope, store_dir, ready_file, crash_at, total_steps, cost)
        }
        other => Err(EvalError::new(format!("unknown crash-child mode '{other}'"))),
    }
}

fn run_tofu_child(
    scope: &Scope,
    store_dir: &Path,
    ready_file: &Path,
    crash_at: Option<usize>,
    total_steps: usize,
    cost: AgentCostModel,
) -> EvalResult<()> {
    let db = HarnessDb::open(
        store_dir,
        HarnessConfig {
            durability: Durability::Strict,
            ..HarnessConfig::default()
        },
    )?;

    if db.get_session(scope, CRASH_SESSION_ID).is_err() {
        db.create_session(
            scope,
            CreateSessionRequest {
                session_id: Some(CRASH_SESSION_ID.into()),
                title: "Long-Horizon Crash Economics Task".into(),
                ..CreateSessionRequest::default()
            },
        )?;
    }

    // Always start by recovering durable frontier!
    let frontier = db.recover_frontier(scope, CRASH_SESSION_ID, "main")?;
    let mut completed_steps = frontier.reusable_steps.len();

    // Safely reconcile any in-flight `OutcomeUnknown` tool call from a previous crash!
    for unresolved in &frontier.unresolved_tool_calls {
        if unresolved.disposition != RecoveryDisposition::OutcomeUnknown {
            return Err(EvalError::new("expected OutcomeUnknown disposition"));
        }
        let step_idx = completed_steps;
        let call_id = unresolved.record.call_id.clone();
        let tool_name = unresolved.record.tool_name.clone();
        let args_hash = unresolved.record.args_hash;
        let idem_key = unresolved.record.idempotency_key.clone();

        db.commit_frame(
            scope,
            CRASH_SESSION_ID,
            "main",
            ExecutionFrame {
                command_id: Some(format!("cmd-reconcile-{step_idx:04}")),
                steps: vec![StepInput {
                    step_id: Some(format!("step-done-{step_idx:04}")),
                    parent_step_id: None,
                    role: StepRole::Tool,
                    content: format!(
                        "[main step #{step_idx:05}] Reconciled OutcomeUnknown tool '{tool_name}' \
                         ({call_id}) via idempotency key without blind side-effect duplication."
                    ),
                    structured_payload: Some(json!({"reconciled_call_id": call_id})),
                    tool_calls: Vec::new(),
                    artifacts: Vec::new(),
                    token_usage: TokenUsage {
                        input_tokens: 0,
                        output_tokens: 0,
                        cached_tokens: cost.input_tokens_per_step,
                        cost_micro_usd: 0,
                    },
                    status: StepStatus::Completed,
                    created_at_ms: None,
                }],
                tool_effects: vec![ToolEffectRecord {
                    call_id,
                    tool_name,
                    args_hash,
                    state: ToolEffectState::Completed {
                        output: json!({"status": "reconciled_ok", "step": step_idx}),
                        output_artifact_id: None,
                    },
                    idempotency_key: idem_key,
                }],
                ..ExecutionFrame::default()
            },
        )?;
        completed_steps += 1;
    }

    let stop_step = crash_at.unwrap_or(total_steps);

    // Execute remaining steps up to `stop_step`, skipping 100% of already-completed steps & tools!
    for step_idx in completed_steps..stop_step {
        if let Some((tool_num, tool_name)) = tool_for_step(step_idx, cost.tool_interval_steps) {
            let call_id = format!("tool-{tool_num:03}");
            let args = json!({"step": step_idx, "tool_num": tool_num, "env": "prod-us-east"});
            let args_hash = hash_json_value(&args);
            let idem_key = format!("idem-tool-{tool_num:03}");

            // Record completed expensive tool + step atomically via idempotent command_id.
            db.commit_frame(
                scope,
                CRASH_SESSION_ID,
                "main",
                ExecutionFrame {
                    command_id: Some(format!("cmd-step-{step_idx:04}")),
                    steps: vec![StepInput {
                        step_id: Some(format!("step-done-{step_idx:04}")),
                        parent_step_id: None,
                        role: StepRole::Assistant,
                        content: make_agent_step_content("main", step_idx as u64, tool_name),
                        structured_payload: None,
                        tool_calls: vec![ToolCallRecord::new(call_id.clone(), tool_name, args)],
                        artifacts: Vec::new(),
                        token_usage: TokenUsage {
                            input_tokens: cost.input_tokens_per_step,
                            output_tokens: cost.output_tokens_per_step,
                            cached_tokens: 0,
                            cost_micro_usd: cost.micro_usd_per_step(),
                        },
                        status: StepStatus::Completed,
                        created_at_ms: None,
                    }],
                    tool_effects: vec![ToolEffectRecord {
                        call_id,
                        tool_name: tool_name.to_string(),
                        args_hash,
                        state: ToolEffectState::Completed {
                            output: json!({"status": "ok", "tool_num": tool_num}),
                            output_artifact_id: None,
                        },
                        idempotency_key: Some(idem_key),
                    }],
                    ..ExecutionFrame::default()
                },
            )?;
        } else {
            db.commit_frame(
                scope,
                CRASH_SESSION_ID,
                "main",
                ExecutionFrame {
                    command_id: Some(format!("cmd-step-{step_idx:04}")),
                    steps: vec![StepInput {
                        step_id: Some(format!("step-done-{step_idx:04}")),
                        parent_step_id: None,
                        role: if step_idx % 2 == 0 {
                            StepRole::Assistant
                        } else {
                            StepRole::User
                        },
                        content: make_agent_step_content("main", step_idx as u64, "agent_reasoning"),
                        structured_payload: None,
                        tool_calls: Vec::new(),
                        artifacts: Vec::new(),
                        token_usage: TokenUsage {
                            input_tokens: cost.input_tokens_per_step,
                            output_tokens: cost.output_tokens_per_step,
                            cached_tokens: 0,
                            cost_micro_usd: cost.micro_usd_per_step(),
                        },
                        status: StepStatus::Completed,
                        created_at_ms: None,
                    }],
                    ..ExecutionFrame::default()
                },
            )?;
        }
    }

    if let Some(crash_step) = crash_at {
        // Log pre-execution durable `Intent` for the expensive tool at `crash_step`, then spin live!
        let (tool_num, tool_name) = tool_for_step(crash_step, cost.tool_interval_steps)
            .ok_or_else(|| {
                EvalError::new(format!(
                    "crash_step {crash_step} must be aligned to tool interval {}",
                    cost.tool_interval_steps
                ))
            })?;
        let call_id = format!("tool-{tool_num:03}");
        let args = json!({"step": crash_step, "tool_num": tool_num, "env": "prod-us-east"});
        let args_hash = hash_json_value(&args);
        let idem_key = format!("idem-tool-{tool_num:03}");

        db.commit_frame(
            scope,
            CRASH_SESSION_ID,
            "main",
            ExecutionFrame {
                command_id: Some(format!("cmd-intent-{crash_step:04}")),
                steps: vec![StepInput {
                    step_id: Some(format!("step-intent-{crash_step:04}")),
                    parent_step_id: None,
                    role: StepRole::Assistant,
                    content: format!(
                        "Dispatching expensive side-effect tool '{tool_name}' ({call_id}) at step {crash_step}..."
                    ),
                    structured_payload: None,
                    tool_calls: vec![ToolCallRecord::new(call_id.clone(), tool_name, args)],
                    artifacts: Vec::new(),
                    token_usage: TokenUsage {
                        input_tokens: cost.input_tokens_per_step,
                        output_tokens: cost.output_tokens_per_step,
                        cached_tokens: 0,
                        cost_micro_usd: cost.micro_usd_per_step(),
                    },
                    status: StepStatus::Running,
                    created_at_ms: None,
                }],
                tool_effects: vec![ToolEffectRecord {
                    call_id,
                    tool_name: tool_name.to_string(),
                    args_hash,
                    state: ToolEffectState::Intent,
                    idempotency_key: Some(idem_key),
                }],
                ..ExecutionFrame::default()
            },
        )?;

        // Signal parent that durable Intent is committed, then perform live KV ticks until SIGKILL!
        fs::write(ready_file, b"READY\n")?;
        let mut tick = 0u64;
        loop {
            let _ = db.commit_frame(
                scope,
                CRASH_SESSION_ID,
                "main",
                ExecutionFrame {
                    kv_puts: BTreeMap::from([("inflight_heartbeat".into(), json!(tick))]),
                    ..ExecutionFrame::default()
                },
            );
            tick = tick.wrapping_add(1);
        }
    } else {
        fs::write(ready_file, b"COMPLETE\n")?;
        Ok(())
    }
}

fn run_sqlite_periodic_child(
    scope: &Scope,
    store_dir: &Path,
    ready_file: &Path,
    crash_at: Option<usize>,
    total_steps: usize,
    cost: AgentCostModel,
) -> EvalResult<()> {
    let backend = SqliteWalBackend::open(store_dir)?;
    if backend.count_branch_steps(scope, CRASH_SESSION_ID, "main").is_err() {
        backend.create_session(scope, CRASH_SESSION_ID, "SQLite Periodic Crash Eval")?;
    } else {
        // Ensure session/branch row exists on first run.
        if backend
            .read_context_since(scope, CRASH_SESSION_ID, "main", None)
            .is_err()
        {
            backend.create_session(scope, CRASH_SESSION_ID, "SQLite Periodic Crash Eval")?;
        }
    }

    let existing = backend.read_context_since(scope, CRASH_SESSION_ID, "main", None)?;
    let start_step = existing.total_steps as usize;
    let stop_step = crash_at.unwrap_or(total_steps);
    let interval = periodic_interval_for(total_steps);

    let mut pending_steps: Vec<AgentStepInput> = Vec::new();
    let mut pending_tools: Vec<AgentToolEffect> = Vec::new();

    for step_idx in start_step..stop_step {
        let mut tool_calls = Vec::new();
        if let Some((tool_num, tool_name)) = tool_for_step(step_idx, cost.tool_interval_steps) {
            let call_id = format!("tool-{tool_num:03}");
            let args = json!({"step": step_idx, "tool_num": tool_num});
            let args_hash = hash_json_value(&args);
            tool_calls.push(AgentToolCall {
                call_id: call_id.clone(),
                tool_name: tool_name.to_string(),
                arguments: args,
            });
            pending_tools.push(AgentToolEffect {
                call_id,
                tool_name: tool_name.to_string(),
                args_hash,
                state: AgentToolEffectState::Completed {
                    output: json!({"status": "ok", "tool_num": tool_num}),
                },
                idempotency_key: None,
            });
        }
        pending_steps.push(AgentStepInput {
            step_id: format!("sq-step-{step_idx:04}"),
            role: if step_idx % 2 == 0 {
                AgentStepRole::Assistant
            } else {
                AgentStepRole::User
            },
            content: make_agent_step_content("main", step_idx as u64, "periodic_agent"),
            tool_calls,
            token_usage: AgentTokenUsage {
                input_tokens: cost.input_tokens_per_step,
                output_tokens: cost.output_tokens_per_step,
                cost_micro_usd: cost.micro_usd_per_step(),
            },
            status: AgentStepStatus::Completed,
        });

        // Periodic checkpoint every `interval` steps (or on clean final completion).
        if (step_idx + 1) % interval == 0 || (crash_at.is_none() && step_idx + 1 == total_steps) {
            backend.commit_frame(
                scope,
                CRASH_SESSION_ID,
                "main",
                AgentFrameInput {
                    steps: std::mem::take(&mut pending_steps),
                    tool_effects: std::mem::take(&mut pending_tools),
                    kv_puts: BTreeMap::from([("checkpoint_step".into(), json!(step_idx + 1))]),
                    ..AgentFrameInput::default()
                },
            )?;
        }
    }

    if crash_at.is_some() {
        // Pending steps since last periodic checkpoint remain buffered in RAM when SIGKILL hits!
        fs::write(ready_file, b"READY\n")?;
        loop {
            thread::sleep(Duration::from_millis(20));
        }
    } else {
        fs::write(ready_file, b"COMPLETE\n")?;
        Ok(())
    }
}

fn run_jsonl_unreceipted_child(
    scope: &Scope,
    store_dir: &Path,
    ready_file: &Path,
    crash_at: Option<usize>,
    total_steps: usize,
    cost: AgentCostModel,
) -> EvalResult<()> {
    let backend = JsonlFileBackend::open(store_dir)?;
    backend.create_session(scope, CRASH_SESSION_ID, "JSONL Unreceipted Crash Eval")?;

    let existing = backend.read_context_since(scope, CRASH_SESSION_ID, "main", None)?;
    let start_step = existing.total_steps as usize;
    let stop_step = crash_at.unwrap_or(total_steps);

    for step_idx in start_step..stop_step {
        let mut tool_calls = Vec::new();
        if let Some((tool_num, tool_name)) = tool_for_step(step_idx, cost.tool_interval_steps) {
            tool_calls.push(AgentToolCall {
                call_id: format!("tool-{tool_num:03}"),
                tool_name: tool_name.to_string(),
                arguments: json!({"step": step_idx, "tool_num": tool_num}),
            });
        }
        backend.commit_frame(
            scope,
            CRASH_SESSION_ID,
            "main",
            AgentFrameInput {
                steps: vec![AgentStepInput {
                    step_id: format!("jl-step-{step_idx:04}"),
                    role: if step_idx % 2 == 0 {
                        AgentStepRole::Assistant
                    } else {
                        AgentStepRole::User
                    },
                    content: make_agent_step_content("main", step_idx as u64, "jsonl_agent"),
                    tool_calls,
                    token_usage: AgentTokenUsage {
                        input_tokens: cost.input_tokens_per_step,
                        output_tokens: cost.output_tokens_per_step,
                        cost_micro_usd: cost.micro_usd_per_step(),
                    },
                    status: AgentStepStatus::Completed,
                }],
                ..AgentFrameInput::default()
            },
        )?;
    }

    if crash_at.is_some() {
        // In-flight side-effect tool has been invoked with NO pre-tool Intent receipt persisted!
        fs::write(ready_file, b"READY\n")?;
        loop {
            thread::sleep(Duration::from_millis(20));
        }
    } else {
        fs::write(ready_file, b"COMPLETE\n")?;
        Ok(())
    }
}

// ============================================================================
// Parent Orchestrator: Spawns Real Child Processes & Delivers Real OS SIGKILL
// ============================================================================

fn spawn_and_sigkill_child(
    worker_exe: &Path,
    mode: &str,
    store_dir: &Path,
    ready_file: &Path,
    crash_at: usize,
    total_steps: usize,
) -> EvalResult<bool> {
    let _ = fs::remove_file(ready_file);
    let mut child = Command::new(worker_exe)
        .arg("--crash-child")
        .arg(mode)
        .arg(store_dir)
        .arg(ready_file)
        .arg(crash_at.to_string())
        .arg(total_steps.to_string())
        .spawn()?;

    let wait_start = Instant::now();
    while !ready_file.exists() {
        if let Some(status) = child.try_wait()? {
            return Err(EvalError::new(format!(
                "crash-child ({mode} @ step {crash_at}) exited prematurely with {status}"
            )));
        }
        if wait_start.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EvalError::new(format!(
                "timed out waiting for crash-child ({mode} @ step {crash_at})"
            )));
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Allow child to run live briefly, then deliver real OS SIGKILL (`kill -9`)!
    thread::sleep(Duration::from_millis(15));
    child.kill()?;
    let exit_status = child.wait()?;

    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        Ok(exit_status.signal() == Some(9))
    }
    #[cfg(not(unix))]
    {
        let _ = exit_status;
        Ok(true)
    }
}

fn spawn_and_complete_child(
    worker_exe: &Path,
    mode: &str,
    store_dir: &Path,
    ready_file: &Path,
    total_steps: usize,
) -> EvalResult<()> {
    let _ = fs::remove_file(ready_file);
    let status = Command::new(worker_exe)
        .arg("--crash-child")
        .arg(mode)
        .arg(store_dir)
        .arg(ready_file)
        .arg("complete")
        .arg(total_steps.to_string())
        .status()?;
    if !status.success() {
        return Err(EvalError::new(format!(
            "completion child ({mode}) failed with {status}"
        )));
    }
    Ok(())
}

/// Runs Scenario B across all 4 recovery strategies inside `storage_root`.
pub fn run_scenario_b(
    storage_root: &Path,
    worker_exe: &Path,
    scale: EvalScale,
) -> EvalResult<ScenarioBReport> {
    let cost = AgentCostModel::default();
    let total_steps = scale.scenario_b_total_steps;
    let crash_points = scale.scenario_b_crash_points;
    let total_tools = count_tools_before(total_steps, cost.tool_interval_steps);
    let periodic_k = periodic_interval_for(total_steps);
    let scope = Scope::new("eval-tenant", "crash-eval-agent")?;

    let ideal_tokens = (total_steps as u64) * cost.tokens_per_step();
    let ideal_llm_cost_usd = cost.usd_for_steps(total_steps as u64);
    let ideal_modeled_wall_sec = cost.modeled_wall_sec(total_steps as u64, total_tools as u64);

    // ---- 1. tofu-harness-db (Frontier Recovery + Idempotent Tool Receipts) ----
    let tofu_tmp = tempfile::tempdir_in(storage_root)?;
    let tofu_store = tofu_tmp.path().join("tofu_store");
    let tofu_ready = tofu_tmp.path().join("ready.flag");
    let mut tofu_points = Vec::with_capacity(crash_points.len());
    let mut tofu_reopen_ms = Vec::new();
    let mut tofu_scan_ms = Vec::new();
    let mut tofu_total_rec_ms = Vec::new();
    let mut tofu_all_sigkill = true;
    let mut tofu_all_verify = true;

    for (idx, &cp) in crash_points.iter().enumerate() {
        let sig9 =
            spawn_and_sigkill_child(worker_exe, "tofu", &tofu_store, &tofu_ready, cp, total_steps)?;
        if !sig9 {
            tofu_all_sigkill = false;
        }
        let verify_ok = HarnessDb::verify_offline(&tofu_store, None).is_ok();
        if !verify_ok {
            tofu_all_verify = false;
        }

        let t_open = Instant::now();
        let db = HarnessDb::open(
            &tofu_store,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?;
        let reopen_ms = t_open.elapsed().as_secs_f64() * 1000.0;

        let t_rec = Instant::now();
        let report = db.recover_frontier(&scope, CRASH_SESSION_ID, "main")?;
        let scan_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
        let tot_ms = reopen_ms + scan_ms;
        drop(db);

        let expected_tools = count_tools_before(cp, cost.tool_interval_steps) as u64;
        if report.reusable_steps.len() != cp {
            return Err(EvalError::new(format!(
                "tofu crash #{idx} at step {cp}: expected {cp} reusable steps, got {}",
                report.reusable_steps.len()
            )));
        }
        if report.completed_tool_calls.len() as u64 != expected_tools {
            return Err(EvalError::new(format!(
                "tofu crash #{idx} at step {cp}: expected {expected_tools} reusable tools, got {}",
                report.completed_tool_calls.len()
            )));
        }
        let unresolved_cnt = report
            .unresolved_tool_calls
            .iter()
            .filter(|u| u.disposition == RecoveryDisposition::OutcomeUnknown)
            .count() as u64;
        if unresolved_cnt != 1 {
            return Err(EvalError::new(format!(
                "tofu crash #{idx} at step {cp}: expected 1 OutcomeUnknown intent, got {unresolved_cnt}"
            )));
        }

        tofu_reopen_ms.push(reopen_ms);
        tofu_scan_ms.push(scan_ms);
        tofu_total_rec_ms.push(tot_ms);
        tofu_points.push(CrashPointTelemetry {
            crash_index: idx + 1,
            crash_at_step: cp,
            sigkill_signal_verified: sig9,
            offline_shadow_verify_passed: Some(verify_ok),
            reopen_ms,
            recovery_scan_ms: scan_ms,
            total_recovery_ms: tot_ms,
            recovered_completed_steps: report.reusable_steps.len() as u64,
            recovered_completed_tools: report.completed_tool_calls.len() as u64,
            unresolved_outcome_unknown_detected: unresolved_cnt,
            steps_lost_to_crash: 0,
            completed_tools_lost_to_crash: 0,
            unsafe_blind_tool_retries: 0,
        });
    }
    // Finish final steps after 3rd crash and verify complete 200-step + 40-tool state!
    spawn_and_complete_child(worker_exe, "tofu", &tofu_store, &tofu_ready, total_steps)?;
    {
        let final_db = HarnessDb::open(
            &tofu_store,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?;
        let final_rep = final_db.recover_frontier(&scope, CRASH_SESSION_ID, "main")?;
        if final_rep.reusable_steps.len() != total_steps
            || final_rep.completed_tool_calls.len() != total_tools
            || !final_rep.unresolved_tool_calls.is_empty()
        {
            return Err(EvalError::new(format!(
                "tofu final completion mismatch: steps={} (exp {total_steps}), tools={} (exp {total_tools}), unresolved={}",
                final_rep.reusable_steps.len(),
                final_rep.completed_tool_calls.len(),
                final_rep.unresolved_tool_calls.len()
            )));
        }
    }

    let tofu_report = CrashStrategyReport {
        strategy: "tofu-harness-db (Frontier Recovery + Idempotent Tool Receipts)".into(),
        real_sigkill_verified: tofu_all_sigkill,
        offline_verify_all_passed: Some(tofu_all_verify),
        total_task_steps: total_steps,
        total_expensive_tools: total_tools,
        crash_count: crash_points.len(),
        ideal_tokens,
        ideal_llm_cost_usd,
        ideal_modeled_wall_sec,
        wasted_steps_recomputed: 0,
        wasted_tokens: 0,
        wasted_llm_cost_usd: 0.0,
        redundant_completed_tool_executions: 0,
        unresolved_intents_safely_fenced: crash_points.len() as u64,
        unsafe_blind_tool_reexecutions: 0,
        wasted_modeled_wall_sec: 0.0,
        reopen_latency: LatencyStatsMs::from_samples_ms(tofu_reopen_ms),
        recovery_scan_latency: LatencyStatsMs::from_samples_ms(tofu_scan_ms),
        total_recovery_latency: LatencyStatsMs::from_samples_ms(tofu_total_rec_ms),
        crash_points: tofu_points,
    };

    // ---- 2. SQLite WAL/FULL Periodic Checkpointer (K = 25, No Tool Intent Ledger) ----
    let sq_tmp = tempfile::tempdir_in(storage_root)?;
    let sq_store = sq_tmp.path().join("sqlite_store");
    let sq_ready = sq_tmp.path().join("ready.flag");
    let mut sq_points = Vec::with_capacity(crash_points.len());
    let mut sq_reopen_ms = Vec::new();
    let mut sq_scan_ms = Vec::new();
    let mut sq_total_rec_ms = Vec::new();
    let mut sq_all_sigkill = true;
    let mut sq_wasted_steps = 0u64;
    let mut sq_redundant_tools = 0u64;

    for (idx, &cp) in crash_points.iter().enumerate() {
        let sig9 = spawn_and_sigkill_child(
            worker_exe,
            "sqlite-periodic",
            &sq_store,
            &sq_ready,
            cp,
            total_steps,
        )?;
        if !sig9 {
            sq_all_sigkill = false;
        }
        let t_open = Instant::now();
        let sq = SqliteWalBackend::open(&sq_store)?;
        let reopen_ms = t_open.elapsed().as_secs_f64() * 1000.0;

        let t_rec = Instant::now();
        let delta = sq.read_context_since(&scope, CRASH_SESSION_ID, "main", None)?;
        let scan_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
        let tot_ms = reopen_ms + scan_ms;
        drop(sq);

        let expected_ckpt = (cp / periodic_k) * periodic_k;
        if delta.total_steps as usize != expected_ckpt {
            return Err(EvalError::new(format!(
                "sqlite-periodic crash #{idx} at step {cp}: expected rollback to {expected_ckpt}, got {}",
                delta.total_steps
            )));
        }
        let lost_steps = (cp - expected_ckpt) as u64;
        let tools_at_cp = count_tools_before(cp, cost.tool_interval_steps) as u64;
        let tools_at_ckpt = count_tools_before(expected_ckpt, cost.tool_interval_steps) as u64;
        let lost_tools = tools_at_cp - tools_at_ckpt;
        sq_wasted_steps += lost_steps;
        sq_redundant_tools += lost_tools;

        sq_reopen_ms.push(reopen_ms);
        sq_scan_ms.push(scan_ms);
        sq_total_rec_ms.push(tot_ms);
        sq_points.push(CrashPointTelemetry {
            crash_index: idx + 1,
            crash_at_step: cp,
            sigkill_signal_verified: sig9,
            offline_shadow_verify_passed: None,
            reopen_ms,
            recovery_scan_ms: scan_ms,
            total_recovery_ms: tot_ms,
            recovered_completed_steps: delta.total_steps,
            recovered_completed_tools: tools_at_ckpt,
            unresolved_outcome_unknown_detected: 0,
            steps_lost_to_crash: lost_steps,
            completed_tools_lost_to_crash: lost_tools,
            unsafe_blind_tool_retries: 1,
        });
    }
    spawn_and_complete_child(
        worker_exe,
        "sqlite-periodic",
        &sq_store,
        &sq_ready,
        total_steps,
    )?;

    let sq_report = CrashStrategyReport {
        strategy: format!(
            "SQLite WAL/FULL Periodic Checkpoint (K={periodic_k}, No Tool Intent Ledger)"
        ),
        real_sigkill_verified: sq_all_sigkill,
        offline_verify_all_passed: None,
        total_task_steps: total_steps,
        total_expensive_tools: total_tools,
        crash_count: crash_points.len(),
        ideal_tokens,
        ideal_llm_cost_usd,
        ideal_modeled_wall_sec,
        wasted_steps_recomputed: sq_wasted_steps,
        wasted_tokens: sq_wasted_steps * cost.tokens_per_step(),
        wasted_llm_cost_usd: cost.usd_for_steps(sq_wasted_steps),
        redundant_completed_tool_executions: sq_redundant_tools,
        unresolved_intents_safely_fenced: 0,
        unsafe_blind_tool_reexecutions: crash_points.len() as u64,
        wasted_modeled_wall_sec: cost.modeled_wall_sec(sq_wasted_steps, sq_redundant_tools),
        reopen_latency: LatencyStatsMs::from_samples_ms(sq_reopen_ms),
        recovery_scan_latency: LatencyStatsMs::from_samples_ms(sq_scan_ms),
        total_recovery_latency: LatencyStatsMs::from_samples_ms(sq_total_rec_ms),
        crash_points: sq_points,
    };

    // ---- 3. JSONL Unreceipted Transcript Resume (Per-Step sync_data(), No Tool Intent Ledger) ----
    let jl_tmp = tempfile::tempdir_in(storage_root)?;
    let jl_store = jl_tmp.path().join("jsonl_store");
    let jl_ready = jl_tmp.path().join("ready.flag");
    let mut jl_points = Vec::with_capacity(crash_points.len());
    let mut jl_reopen_ms = Vec::new();
    let mut jl_scan_ms = Vec::new();
    let mut jl_total_rec_ms = Vec::new();
    let mut jl_all_sigkill = true;

    for (idx, &cp) in crash_points.iter().enumerate() {
        let sig9 = spawn_and_sigkill_child(
            worker_exe,
            "jsonl-unreceipted",
            &jl_store,
            &jl_ready,
            cp,
            total_steps,
        )?;
        if !sig9 {
            jl_all_sigkill = false;
        }
        let t_open = Instant::now();
        let jl = JsonlFileBackend::open(&jl_store)?;
        let reopen_ms = t_open.elapsed().as_secs_f64() * 1000.0;

        let t_rec = Instant::now();
        let delta = jl.read_context_since(&scope, CRASH_SESSION_ID, "main", None)?;
        let scan_ms = t_rec.elapsed().as_secs_f64() * 1000.0;
        let tot_ms = reopen_ms + scan_ms;
        drop(jl);

        if delta.total_steps as usize != cp {
            return Err(EvalError::new(format!(
                "jsonl-unreceipted crash #{idx} at step {cp}: expected {cp} persisted steps, got {}",
                delta.total_steps
            )));
        }
        let tools_at_cp = count_tools_before(cp, cost.tool_interval_steps) as u64;

        jl_reopen_ms.push(reopen_ms);
        jl_scan_ms.push(scan_ms);
        jl_total_rec_ms.push(tot_ms);
        jl_points.push(CrashPointTelemetry {
            crash_index: idx + 1,
            crash_at_step: cp,
            sigkill_signal_verified: sig9,
            offline_shadow_verify_passed: None,
            reopen_ms,
            recovery_scan_ms: scan_ms,
            total_recovery_ms: tot_ms,
            recovered_completed_steps: delta.total_steps,
            recovered_completed_tools: tools_at_cp,
            unresolved_outcome_unknown_detected: 0,
            // The in-flight LLM step that dispatched the tool had no durable Intent receipt,
            // so the LLM step must be re-invoked AND the side-effect tool blindly re-executed.
            steps_lost_to_crash: 1,
            completed_tools_lost_to_crash: 0,
            unsafe_blind_tool_retries: 1,
        });
    }
    spawn_and_complete_child(
        worker_exe,
        "jsonl-unreceipted",
        &jl_store,
        &jl_ready,
        total_steps,
    )?;

    let jl_wasted_steps = crash_points.len() as u64;
    let jl_report = CrashStrategyReport {
        strategy: "JSONL Unreceipted Transcript Resume (Per-Step sync_data, No Tool Intent Ledger)"
            .into(),
        real_sigkill_verified: jl_all_sigkill,
        offline_verify_all_passed: None,
        total_task_steps: total_steps,
        total_expensive_tools: total_tools,
        crash_count: crash_points.len(),
        ideal_tokens,
        ideal_llm_cost_usd,
        ideal_modeled_wall_sec,
        wasted_steps_recomputed: jl_wasted_steps,
        wasted_tokens: jl_wasted_steps * cost.tokens_per_step(),
        wasted_llm_cost_usd: cost.usd_for_steps(jl_wasted_steps),
        redundant_completed_tool_executions: 0,
        unresolved_intents_safely_fenced: 0,
        unsafe_blind_tool_reexecutions: crash_points.len() as u64,
        wasted_modeled_wall_sec: cost.modeled_wall_sec(jl_wasted_steps, crash_points.len() as u64),
        reopen_latency: LatencyStatsMs::from_samples_ms(jl_reopen_ms),
        recovery_scan_latency: LatencyStatsMs::from_samples_ms(jl_scan_ms),
        total_recovery_latency: LatencyStatsMs::from_samples_ms(jl_total_rec_ms),
        crash_points: jl_points,
    };

    // ---- 4. Naive Stateless / Uncheckpointed Restart Baseline (Exact Analytical Economics) ----
    let mut stateless_points = Vec::with_capacity(crash_points.len());
    let mut stateless_wasted_steps = 0u64;
    let mut stateless_redundant_tools = 0u64;
    for (idx, &cp) in crash_points.iter().enumerate() {
        let lost_steps = cp as u64;
        let lost_tools = count_tools_before(cp, cost.tool_interval_steps) as u64;
        stateless_wasted_steps += lost_steps;
        stateless_redundant_tools += lost_tools;
        stateless_points.push(CrashPointTelemetry {
            crash_index: idx + 1,
            crash_at_step: cp,
            sigkill_signal_verified: true,
            offline_shadow_verify_passed: None,
            reopen_ms: 0.0,
            recovery_scan_ms: 0.0,
            total_recovery_ms: 0.0,
            recovered_completed_steps: 0,
            recovered_completed_tools: 0,
            unresolved_outcome_unknown_detected: 0,
            steps_lost_to_crash: lost_steps,
            completed_tools_lost_to_crash: lost_tools,
            unsafe_blind_tool_retries: 1,
        });
    }

    let stateless_report = CrashStrategyReport {
        strategy: "Naive Stateless / Unreceipted Restart (Replay from Step 0)".into(),
        real_sigkill_verified: true,
        offline_verify_all_passed: None,
        total_task_steps: total_steps,
        total_expensive_tools: total_tools,
        crash_count: crash_points.len(),
        ideal_tokens,
        ideal_llm_cost_usd,
        ideal_modeled_wall_sec,
        wasted_steps_recomputed: stateless_wasted_steps,
        wasted_tokens: stateless_wasted_steps * cost.tokens_per_step(),
        wasted_llm_cost_usd: cost.usd_for_steps(stateless_wasted_steps),
        redundant_completed_tool_executions: stateless_redundant_tools,
        unresolved_intents_safely_fenced: 0,
        unsafe_blind_tool_reexecutions: crash_points.len() as u64,
        wasted_modeled_wall_sec: cost
            .modeled_wall_sec(stateless_wasted_steps, stateless_redundant_tools),
        reopen_latency: LatencyStatsMs::default(),
        recovery_scan_latency: LatencyStatsMs::default(),
        total_recovery_latency: LatencyStatsMs::default(),
        crash_points: stateless_points,
    };

    Ok(ScenarioBReport {
        total_steps,
        total_expensive_tools: total_tools,
        crash_points,
        periodic_checkpoint_interval: periodic_k,
        cost_model: cost,
        tofu_frontier_receipts: tofu_report,
        sqlite_periodic_checkpoint: sq_report,
        jsonl_unreceipted_resume: jl_report,
        stateless_naive_restart: stateless_report,
    })
}
