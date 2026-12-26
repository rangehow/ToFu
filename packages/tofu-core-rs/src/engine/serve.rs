//! Resident execution host daemon (`tofu-engine serve`).
//!
//! Responsibility: host the demand-driven `conversation-attempt` durable worker
//! loop and private loopback `command_control_v1` control server in one Rust
//! process, executing every accepted Turn on its own OS thread (Design
//! Principle 3: no thread-pool or hardware-derived concurrency caps) and
//! recovering crashed attempts fail-closed through `engine::recovery`.
//!
//! Entry points:
//! - `ServeConfig`: CLI configuration (`--storage-config`, `--data-root`,
//!   `--control-file`, optional `--provider-base-url`, `--worker-id`, `--service-id`).
//! - `run_serve(&ServeConfig)`: connects to storage.v2 authority, binds
//!   `CommandControlServer` on `127.0.0.1:0`, atomically publishes the `0600`
//!   control file, prints the single structured `execution.ready` readiness
//!   line on stdout, runs the `claim_horizon` + `worker_watch` + `claim_next`
//!   loop, and drains cleanly on `SIGTERM` / `SIGINT` using an async-signal-safe
//!   self-pipe.
//!
//! Dependencies: `tofu_storage_client::StorageV2Client`, `engine::resident`,
//! `engine::recovery`, `engine::provider_wire`, `engine::session`, and
//! `engine::storage_v2`.

use super::cancel::CancelToken;
use super::context::{
    estimate_tool_schemas_tokens, ArtifactOffloadPort, ContextBudgetConfig,
    DEFAULT_MAX_INLINE_TOOL_CHARS,
};
use super::cost::TurnUsageTotals;
use super::ledger_runtime::{
    ClientCompactionStorage, CompactionSummarizer, LedgerStorageConfig,
    ProviderCompactionSummarizer, ResidentCompactionWorker, StorageLedgerPort,
};
use super::oauth::{
    OAuthRefreshTransport, OAuthTokenManager, RoutedOAuthRefreshTransport,
    RustlsOAuthRefreshTransport,
};
use super::ports::{ApprovalDecision, ApprovalGatePort, DurableStore, EventSink, StoreError};
use super::ports::{ProviderPort, ToolPort};
use super::provider_adapters::ProviderVendor;
use super::provider_routing::{
    CachedModelRoutingStore, ModelRoutingStore, RouteLookup, SecretKeySource,
    StorageProviderResolver,
};
use super::provider_wire::{
    HttpStreamingTransport, OwnerProviderNetwork, ProviderCircuitBreaker, QuotaExhaustedObserver,
    ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use super::recovery::{
    parse_checkpoint_messages, retire_dead_source_attempt, verify_and_adopt_checkpoint,
    AdoptRecoveryRequest, AdoptedRecoveryView, CheckpointPolicyExpectations, DeadProcessProof,
    RecoveredTimingHistory, RetireSourceRequest,
};
use super::redaction::SettlementRedactor;
use super::resident::{
    ActiveTurnRegistration, ActiveTurnRegistry, CommandControlServer, PendingHumanGateRegistry,
    ResidentControlHandler, RetainedSourceFingerprint, FORMAT as CONTROL_FORMAT,
};
use super::scratch::{ScratchBinding, ScratchRoot};
use super::session::{
    run_with_runtime, LedgerBinding, Ports, RuntimeOptions, SessionConfig, SessionOutcome,
    AUTO_TURN_RETRY_MAX,
};
use super::storage_v2::{
    claim_horizon, claim_next_worker_job, complete_worker_job, create_successor_attempt,
    dispatch_attempt_worker, heartbeat_worker_job, list_compaction_archives, read_attempt,
    read_checkpoint_archive, read_turn_record, retire_attempt_interrupted,
    start_attempt_with_project_grant, verify_worker_claim_state, worker_cancellation_requested,
    CheckpointArchive, PreparedTurnEvent, SteerRequeue, StorageCredentialRedactor, StorageIdentity,
    StorageProjection, StorageV2DurableStore, WorkerClaim,
};
use super::tools::{
    DomainCliPool, McpHostClient, ProductionToolPort, SearchProviderKind, WebToolConfig,
    ARTIFACT_NAMESPACE,
};
use super::types::{Message, MessageImage, MessageVideo, Role, ToolCall};
use crate::wire::Protocol;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_storage_client::{Cancellation, StorageBackend, StorageV2Client};
mod adapters;
#[cfg(not(test))]
mod bootstrap_turn;
#[cfg(test)]
pub(in crate::engine) mod bootstrap_turn;
pub(crate) mod coordinator_binding;
mod execute_job;
pub(crate) mod resource_context;
mod restart_forensics;
mod self_image;
mod session_boundary;
mod signals_and_leases;
mod storage_capabilities;

use adapters::{
    HeartbeatGuard, ResidentApprovalGate, ResidentDurableStore, ResidentStreamingProvider,
};
pub use adapters::{LiveProjection, StorageArtifactOffloader, StorageQueueSteerRequeue};
use bootstrap_turn::{
    attended_recovery_usage, build_lookup_from_config, build_provider_from_config,
    build_provider_with_routing_store_and_health, finish_worker_job,
    is_attended_checkpoint_recovery, load_adopted_checkpoint, load_initial_messages,
    pending_interruption_error, recover_crashed_running_attempt, str_field, ServeContext,
};
use execute_job::{execute_claimed_job, propagate_cancel_hints};
pub(crate) use signals_and_leases::signals;
pub use signals_and_leases::write_control_file_atomic;
#[cfg(windows)]
use signals_and_leases::ManagerStdinWatcher;
use signals_and_leases::{
    compute_self_binary_fingerprint, current_hostname, current_worker_process, install_redactor,
    load_storage_config, manager_process_alive, read_prepublished_state_record, ControlFileGuard,
    WatchWake,
};
#[cfg(unix)]
use signals_and_leases::{LeaseFdGuard, ManagerFdWatcher};
use storage_capabilities::{StorageCapabilityAuthority, StorageCapabilitySnapshot};

/// Minimal scalar fields required by `execute_job::settle_panicked_job` so
/// worker threads never clone the full claimed job JSON payload up front.
struct PanicJobIdentity {
    task_id: Option<String>,
    claim_owner: Option<String>,
    fencing_token: Option<u64>,
    payload_ids: Option<(String, String, String)>,
}

fn extract_panic_job_identity(job: &Value) -> PanicJobIdentity {
    let task_id = str_field(job, "taskId").map(str::to_owned);
    let claim_owner = job
        .get("claimOwner")
        .or_else(|| job.get("claim_owner"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let fencing_token = job
        .get("fencingToken")
        .or_else(|| job.get("fencing_token"))
        .and_then(Value::as_u64);
    let payload_ids = job.get("payload").and_then(Value::as_object).map(|p| {
        (
            p.get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            p.get("turnId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            p.get("attemptId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    });
    PanicJobIdentity {
        task_id,
        claim_owner,
        fencing_token,
        payload_ids,
    }
}

impl PanicJobIdentity {
    fn into_job_value(self) -> Value {
        let mut obj = Map::new();
        if let Some(task_id) = self.task_id {
            obj.insert("taskId".into(), Value::String(task_id));
        }
        if let Some(claim_owner) = self.claim_owner {
            obj.insert("claimOwner".into(), Value::String(claim_owner));
        }
        if let Some(fencing_token) = self.fencing_token {
            obj.insert("fencingToken".into(), json!(fencing_token));
        }
        if let Some((conversation_id, turn_id, attempt_id)) = self.payload_ids {
            obj.insert(
                "payload".into(),
                json!({
                    "conversationId": conversation_id,
                    "turnId": turn_id,
                    "attemptId": attempt_id,
                }),
            );
        }
        Value::Object(obj)
    }
}

/// Contract format for `tofu-manager` execution host state files (`--state-file`).
pub const EXECUTION_SERVICE_FORMAT: &str = "tofu.execution-service/v1";

/// Contract constants from `contracts/durable_worker_runtime_v1.json`.
pub const WORKER_LEASE_MS: u64 = 60_000;

pub const HEARTBEAT_INTERVAL_MS: u64 = 20_000;

pub const FAILURE_BACKOFF_MS: u64 = 1_000;

pub const ACTION_WAIT_MS: u64 = 1_000;

pub const HORIZON_REANCHOR_MS: u64 = 60_000;

use tofu_contracts::conversation_dispatch::{
    CONVERSATION_JOB_CONTRACT, CONVERSATION_JOB_KIND, PLANNER_JOB_CONTRACT, PLANNER_JOB_KIND,
};

const PROJECT_DISPATCH_ADMISSION_KEY: &str = "_projectDispatchAdmission";

const PROJECT_DISPATCH_RUNTIME_UNAVAILABLE: &str = "project_dispatch_runtime_unavailable";

pub(super) mod attended_deadline;

mod attended_limits;

mod automation;

mod assignment_delivery;

mod antigravity;
mod durable_wake;
mod external_mcp_bridge;
mod external_runtime;

mod integration;

#[path = "serve/orchestration_text_role.rs"]
mod orchestration_text_role;

mod research_review;

mod research_harvest;

mod research_discovery_search;

pub(crate) mod research_document;

mod research_ideate;

mod research_survey_map;

pub(super) mod swarm_native;

#[path = "serve/project_consultation.rs"]
mod project_consultation;

#[path = "serve/project_file_worker.rs"]
mod project_file_worker;

mod working_view;

mod scheduled_compaction;

mod trading_replay;

mod coordinator_deadline_recovery;

pub(super) use scheduled_compaction::verify_hint as verify_scheduled_compaction_hint;

mod attachment_input;

#[cfg(unix)]
pub use attachment_input::load_claimed_knowledge_image;

const WORKER_EXECUTION_CONFIG_KEY: &str = "_conversationWorkerExecution";

const MAX_HISTORY_CHAIN_STEPS: usize = 2048;
const RESTART_HISTORY_FILE: &str = "engine_restart_history.json";
const RESTART_STORM_WINDOW_MS: u64 = 120_000;
const RESTART_STORM_THRESHOLD: usize = 4;
/// How many recent run *outcomes* the history retains.
///
/// Bounded on purpose: the array is rewritten on every boot, so it must never
/// grow without limit. Old entries also fall out by the same
/// [`RESTART_STORM_WINDOW_MS`] window as `recentStartMs`.
const MAX_RECENT_RUN_OUTCOMES: usize = 8;
/// How many stops that were *asked for* may leave their drain unfinished inside
/// the window before that is a pattern instead of one slow stop.
const DRAIN_TIMEOUT_REPEAT_THRESHOLD: usize = 3;
/// Name of the second, separate pause guard: repeated orchestrated stops that
/// never finished draining.
///
/// It is deliberately *not* `restart_storm` and its reason never says "crash":
/// the honest statement is that stops keep not finishing, which is a hang, not a
/// crash loop. A drain timeout is a `clean` stop
/// ([`restart_forensics::DRAIN_TIMEOUT_REASON`]) and must never be re-labelled a
/// crash to make a detector fire.
const DRAIN_TIMEOUT_REPEAT_GUARD: &str = "drain_timeout_repeat";

/// Settle any orphaned non-worker attempts (e.g. legacy `sched-wake:*` or
/// pre-restart in-process tasks) created before this engine booted.
///
/// `tofu-db`'s `turn.recover` explicitly preserves `conversation-attempt:*`
/// jobs owned by the durable worker queue, so this never interferes with
/// worker-managed attempts.
pub(super) fn recover_orphaned_non_worker_turns(
    client: &StorageV2Client,
    owner: u64,
    created_before_ms: u64,
) -> usize {
    let mut total_recovered = 0usize;
    for batch in 0..128usize {
        let payload = json!({
            "user_id": owner,
            "max_rows": 8,
            "created_before_ms": created_before_ms,
            "exclude_task_ids": [],
        });
        let cmd_id = format!("engine-boot-turn-recover:{owner}:{created_before_ms}:{batch}");
        match client.command("turn.recover", payload.as_object(), Some(&cmd_id), None) {
            Ok(reply) => {
                let recovered = reply["recovered"].as_u64().unwrap_or(0) as usize;
                let remaining = reply["remaining"].as_u64().unwrap_or(0);
                total_recovered = total_recovered.saturating_add(recovered);
                if recovered == 0 || remaining == 0 {
                    break;
                }
            }
            Err(error) => {
                eprintln!(
                    "tofu-engine serve: startup turn.recover for owner {owner} failed: {error}"
                );
                break;
            }
        }
    }
    if total_recovered > 0 {
        eprintln!(
            "tofu-engine serve: recovered {total_recovered} orphaned non-worker turn attempt(s) for owner {owner}"
        );
    }
    total_recovered
}

/// One entry of the bounded run-*outcome* history: how a run ended, and why.
///
/// This is an outcome, never an intent: it is only produced once a verdict and a
/// reason exist for the run (exit evidence, the clean-shutdown record, or the
/// successor settlement). Recency is measured on the run's own `startedAtMs`, so
/// the same [`RESTART_STORM_WINDOW_MS`] window and the same clock as
/// `recentStartMs` apply, and the tally survives a restart instead of living in a
/// process counter.
fn run_outcome(record: &Value, verdict: &str, reason: &str) -> Option<Value> {
    let started_at_ms = record.get("startedAtMs").and_then(Value::as_u64)?;
    if verdict.is_empty() || reason.is_empty() {
        return None;
    }
    Some(json!({
        "startedAtMs": started_at_ms,
        "finishedAtMs": record.get("finishedAtMs").cloned().unwrap_or(Value::Null),
        "verdict": verdict,
        "reason": reason,
    }))
}

/// Retain the recorded run outcomes that are still inside the window.
fn recent_run_outcomes(existing: &Value, started_at_ms: u64) -> Vec<Value> {
    existing
        .get("recentRuns")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| {
                    entry
                        .get("startedAtMs")
                        .and_then(Value::as_u64)
                        .is_some_and(|ts| {
                            started_at_ms.saturating_sub(ts) <= RESTART_STORM_WINDOW_MS
                        })
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Append one outcome, keeping at most [`MAX_RECENT_RUN_OUTCOMES`] entries and
/// never counting the same run twice (the same predecessor record can be
/// evaluated by more than one boot).
fn push_run_outcome(outcomes: &mut Vec<Value>, outcome: Option<Value>) {
    let Some(outcome) = outcome else {
        return;
    };
    let already_counted = outcomes.iter().any(|existing| {
        existing.get("startedAtMs") == outcome.get("startedAtMs")
            && existing.get("verdict") == outcome.get("verdict")
            && existing.get("reason") == outcome.get("reason")
    });
    if already_counted {
        return;
    }
    outcomes.push(outcome);
    if outcomes.len() > MAX_RECENT_RUN_OUTCOMES {
        let excess = outcomes.len() - MAX_RECENT_RUN_OUTCOMES;
        outcomes.drain(0..excess);
    }
}

/// Count the *hang* signature the crash-loop gate is blind to by design: stops
/// that were asked for and did not finish draining, repeatedly.
///
/// A drain timeout is `clean`, so [`RESTART_STORM_THRESHOLD`] never sees it —
/// which is correct — but an engine that hangs on every boot would then be
/// invisible to every guard that stands automatic resume down. This counts by
/// `(reason, recency)`: `clean` + [`restart_forensics::DRAIN_TIMEOUT_REASON`]
/// among the retained, in-window outcomes.
fn drain_timeout_repeat(outcomes: &[Value]) -> bool {
    let unfinished_stops = outcomes
        .iter()
        .filter(|entry| {
            entry.get("verdict").and_then(Value::as_str) == Some("clean")
                && entry.get("reason").and_then(Value::as_str)
                    == Some(restart_forensics::DRAIN_TIMEOUT_REASON)
        })
        .count();
    unfinished_stops >= DRAIN_TIMEOUT_REPEAT_THRESHOLD
}

/// Load the previous run's shutdown/crash history, evaluate the
/// `tofu_turn_lifecycle::restart_session::pause_reason` guards (crash-loop
/// restart storms, clean manual owner shutdowns, and — separately named — stops
/// that keep not finishing their drain), and atomically record the start of the
/// current process as an in-flight run until clean exit.
pub(super) fn evaluate_and_record_boot_history(
    data_root: &Path,
    pid: u32,
    started_at_ms: u64,
) -> Option<Value> {
    let path = data_root.join(RESTART_HISTORY_FILE);
    let existing = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}));

    let mut recent_starts: Vec<u64> = existing
        .get("recentStartMs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter(|&ts| started_at_ms.saturating_sub(ts) <= RESTART_STORM_WINDOW_MS)
                .collect()
        })
        .unwrap_or_default();

    let prev_last_run = existing.get("lastRun").cloned().unwrap_or(Value::Null);
    // Prefer concrete evidence (exit code / terminating signal / captured panic)
    // over whatever verdict the dying process managed to leave behind, so the
    // restart guard and post-mortems see the real cause.
    let prev_classification = restart_forensics::classify(
        &restart_forensics::ExitObservation::from_record(&prev_last_run),
    );
    // A previous run that left only a placeholder (its boot marker, or the
    // shutdown-intent marker a SIGTERM writes while it is still draining)
    // recorded no verdict, so it must never be *read* as one. Three cases:
    //  * it declared a shutdown intent and its process is still alive (planned
    //    restart overlap: the old engine is draining while this one boots) → it
    //    stays in flight and never counts toward the crash-loop guard;
    //  * it declared a shutdown intent and its process is gone → it stopped
    //    because it was asked to, so the successor names that planned stop as
    //    clean instead of inheriting a crash;
    //  * it declared nothing and its process is gone → the successor observed
    //    the one available fact, that no exit evidence survived, and settles
    //    `crash` / `vanished_no_exit_evidence`.
    let prev_placeholder =
        prev_classification.is_none() && restart_forensics::is_boot_placeholder(&prev_last_run);
    let prev_still_alive = prev_placeholder
        && prev_last_run
            .get("pid")
            .and_then(Value::as_u64)
            .is_some_and(|pid| pid_is_live(pid as u32));
    let prev_shutting_down =
        prev_placeholder && restart_forensics::is_shutdown_intent(&prev_last_run);
    let prev_last_run = if prev_placeholder && !prev_still_alive {
        if prev_shutting_down {
            // The predecessor's own clean-shutdown record is missing, so this boot
            // is the first witness of a stop that was asked for. The one fact is
            // that it declared the stop and is gone: the drain has no budget to
            // compare against, because it ends on the observable quiescent state.
            restart_forensics::settle_shutdown_intent_run(&prev_last_run, now_unix_ms())
        } else {
            restart_forensics::settle_vanished_run(&prev_last_run, now_unix_ms())
        }
    } else {
        prev_last_run
    };
    let prev_verdict = if prev_placeholder && prev_still_alive {
        "in_flight"
    } else {
        match &prev_classification {
            Some(classification) => classification.verdict,
            None => prev_last_run
                .get("verdict")
                .and_then(Value::as_str)
                .unwrap_or(""),
        }
    };
    let prev_reason_owned;
    let prev_reason = if prev_placeholder && prev_still_alive {
        "in_flight"
    } else {
        match &prev_classification {
            Some(classification) => classification.reason.as_str(),
            None => {
                prev_reason_owned = prev_last_run
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                prev_reason_owned.as_str()
            }
        }
    };

    // A clean manual shutdown resets the crash-loop counter; otherwise keep
    // recent start timestamps so repeated SIGKILL/crash loops trip the guard.
    // The outcome history below needs no such reset: the 120 s window decays it,
    // and a manual stop already takes precedence over the drain guard.
    if prev_verdict == "clean" && prev_reason == "manual" {
        recent_starts.clear();
    }
    recent_starts.push(started_at_ms);

    // Retain how the runs inside the window actually ENDED, with their reasons.
    // `prev_verdict`/`prev_reason` are the settled verdict of the predecessor —
    // exit evidence, its own clean-shutdown record, or the successor settlement
    // above — so this records outcomes, never intents, and a run still in flight
    // contributes nothing.
    let mut run_outcomes = recent_run_outcomes(&existing, started_at_ms);
    if prev_verdict != "in_flight" {
        push_run_outcome(
            &mut run_outcomes,
            run_outcome(&prev_last_run, prev_verdict, prev_reason),
        );
    }
    // Stops that keep not finishing: a separate guard, counted from the retained
    // (reason, recency) outcomes above. It never re-labels a drain timeout as a
    // crash, and it never loosens the crash gate below.
    let drain_timeout_repeat = drain_timeout_repeat(&run_outcomes);

    // A predecessor that is still running has not crashed, so it never counts
    // toward the crash-loop guard.
    let restart_storm = prev_verdict != "clean"
        && prev_verdict != "in_flight"
        && recent_starts.len() >= RESTART_STORM_THRESHOLD;
    let previous_shutdown = json!({
        "verdict": prev_verdict,
        "reason": prev_reason,
        "restart_storm": restart_storm,
        // Named separately from `restart_storm` on purpose: a reader (guard JSON,
        // stderr line, `recentRuns` in the history file) can tell "the engine
        // keeps crashing" apart from "the engine is asked to stop and keeps not
        // finishing".
        DRAIN_TIMEOUT_REPEAT_GUARD: drain_timeout_repeat,
    });
    let pause_guard = tofu_turn_lifecycle::restart_session::pause_reason(&previous_shutdown);

    let mut next_state = Map::new();
    next_state.insert("version".into(), json!(1));
    next_state.insert("recentStartMs".into(), json!(recent_starts));
    // Bounded outcome history, written in the same atomic record write.
    next_state.insert("recentRuns".into(), Value::Array(run_outcomes));
    // Keep the previous run's record (including any exit evidence a
    // supervisor or the panic hook persisted) so forensics survive the boot
    // marker overwrite.
    next_state.insert("previousRun".into(), prev_last_run);
    next_state.insert(
        "lastRun".into(),
        json!({
            "pid": pid,
            "startedAtMs": started_at_ms,
            // This run has not ended, so it carries NO verdict and NO reason:
            // `inFlight` + `placeholder` say exactly that, and nothing else.
            // `verdict` / `reason` first appear once there is evidence about how
            // the run ended (`record_exit_evidence` from the supervisor or the
            // panic hook, the clean-shutdown record on a graceful exit, or
            // `settle_vanished_run` when a successor finds this pid gone with no
            // evidence at all). Stamping `"crash"` / `"unclear"` here made
            // every healthy, serving engine read as a crash for its whole
            // lifetime.
            "inFlight": true,
            "placeholder": true,
        }),
    );
    let _ = write_control_file_atomic(&path, &Value::Object(next_state));
    pause_guard
}

/// Supervisor-side (parent) recorder for a supervised `tofu-engine serve` child.
///
/// A supervisor that reaped the child knows its real [`std::process::ExitStatus`],
/// which is strictly better evidence than anything the dying process can leave
/// behind: exit `0` → `clean`/`clean_exit`; `SIGTERM`/`SIGINT` → the signal name;
/// `SIGKILL` → `sigkill` (with an `oom_or_external_kill` hint); a nonzero exit
/// code → `exit_code:<n>`. Evidence the child itself persisted (a captured
/// panic) is preserved and outranks the exit code.
///
/// Returns the recorded `reason`, or `None` when the status carries no evidence
/// (then the `"unclear"` placeholder stands, because the process truly vanished).
pub fn record_supervised_run_outcome(
    data_root: &Path,
    pid: u32,
    started_at_ms: u64,
    status: std::process::ExitStatus,
) -> Option<String> {
    let observation = restart_forensics::ExitObservation::from_status(status);
    restart_forensics::record_exit_evidence(
        data_root,
        pid,
        started_at_ms,
        &observation,
        "supervisor",
    )
}

pub(super) fn record_clean_shutdown_history(
    data_root: &Path,
    pid: u32,
    started_at_ms: u64,
    shutdown_reason: &str,
    drain: Option<&Value>,
) {
    let path = data_root.join(RESTART_HISTORY_FILE);
    let mut state = restart_forensics::read_history(&path);
    state.entry("recentRuns").or_insert_with(|| json!([]));
    let previous_last_run = state.get("lastRun").cloned().unwrap_or(Value::Null);
    // A successor run may already have booted and written its own in-flight
    // marker while this process was still draining. In that overlap this
    // process no longer owns `lastRun`, so it must never clobber the
    // successor's marker (or the preserved `previousRun`): it only appends its
    // own clean outcome to `recentRuns`.
    let last_run_owned_by_other = previous_last_run
        .get("pid")
        .and_then(Value::as_u64)
        .is_some()
        && !restart_forensics::same_run(&previous_last_run, pid, started_at_ms);
    let normalized_reason = match shutdown_reason {
        "manual" | "owner_stop" => "manual",
        other if !other.is_empty() => other,
        _ => "signal",
    };
    // `drain` is the drain-before-stop record this process observed before it
    // exited (`engine::restart_drain`). Its presence is what tells a successor that
    // the stop reached its quiescent end state instead of the process vanishing
    // mid-drain, which is the evidence-based form of the hang signature the
    // restart-storm guard counts — no duration decides it.
    let mut last_run = json!({
        "pid": pid,
        "startedAtMs": started_at_ms,
        "finishedAtMs": now_unix_ms(),
        "verdict": "clean",
        "reason": normalized_reason,
    });
    if let Some(drain) = drain {
        if let Some(record) = last_run.as_object_mut() {
            record.insert("drain".into(), drain.clone());
        }
    }
    if last_run_owned_by_other {
        let existing = Value::Object(state.clone());
        let mut outcomes = recent_run_outcomes(&existing, started_at_ms);
        push_run_outcome(
            &mut outcomes,
            run_outcome(&last_run, "clean", normalized_reason),
        );
        state.insert("recentRuns".into(), Value::Array(outcomes));
    } else {
        state.insert("lastRun".into(), last_run);
    }
    let _ = write_control_file_atomic(&path, &Value::Object(state));
}

/// CLI configuration for `tofu-engine serve`.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub storage_config: PathBuf,
    pub data_root: PathBuf,
    pub control_file: Option<PathBuf>,
    pub state_file: Option<PathBuf>,
    pub provider_base_url: Option<String>,
    pub proxy_url: Option<String>,
    pub mcp_host_bin: Option<PathBuf>,
    /// Deprecated no-op (`tofu-search-cli` has been retired; search runs in-process via `tofu-search-native`).
    pub search_cli_bin: Option<PathBuf>,
    pub search_endpoint: Option<String>,
    /// Deprecated no-op (`tofu-pyhost` has been retired; retained for `ServeConfig` compatibility).
    pub pyhost_bin: Option<PathBuf>,
    /// Deprecated no-op (`tofu-pyhost` has been retired; retained for `ServeConfig` compatibility).
    pub pyhost_worker: Option<PathBuf>,
    /// Deprecated no-op (`tofu-pyhost` has been retired; retained for `ServeConfig` compatibility).
    pub pyhost_python: Option<PathBuf>,
    /// Deprecated no-op (`tofu-pyhost` has been retired; retained for `ServeConfig` compatibility).
    pub allow_plugins: Vec<String>,
    pub worker_id: Option<String>,
    pub service_id: Option<String>,
    pub manager_pid: Option<u32>,
    pub manager_start: Option<u64>,
    pub manager_fd: Option<i32>,
    pub lease_fd: Option<i32>,
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

fn random_hex(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    #[cfg(unix)]
    let filled = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    #[cfg(not(unix))]
    let filled = {
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new().fill(&mut bytes).is_ok()
    };
    if !filled {
        use sha2::{Digest, Sha256};
        let seed = format!("{}-{}", std::process::id(), now_unix_ms());
        let digest = Sha256::digest(seed.as_bytes());
        for (idx, b) in bytes.iter_mut().enumerate() {
            *b = digest[idx % digest.len()];
        }
    }
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// True while `pid` is a live process, used to tell a planned-restart overlap
/// (the predecessor is still draining) from a run that vanished.
///
/// Linux checks `/proc/{pid}` and Windows queries `GetExitCodeProcess`; elsewhere
/// we cannot prove a process is gone and answer `true`, because leaving a record
/// in flight is honest while stamping a verdict on a possibly-live engine is not.
fn pid_is_live(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
        crate::engine::win32::pid_is_alive(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        true
    }
}

pub fn read_proc_start_ticks(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        proc_start_ticks(&stat)
    }
    #[cfg(windows)]
    {
        crate::engine::win32::process_start_ticks(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) fn proc_start_ticks(stat: &str) -> Option<u64> {
    let close_paren = stat.rfind(')')?;
    stat[close_paren + 1..]
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// Run the resident `tofu-engine serve` execution host until `SIGTERM`/`SIGINT`,
/// `--manager-fd` pipe EOF, or `command_control_v1` `shutdown` RPC.
pub fn run_serve(config: &ServeConfig) -> Result<(), String> {
    // 1. Validate & hold manager-inherited singleton lease fd for the ENTIRE lifetime.
    #[cfg(unix)]
    let _lease_guard = match config.lease_fd {
        Some(fd) => Some(LeaseFdGuard::acquire(fd)?),
        None => None,
    };

    fs::create_dir_all(&config.data_root).map_err(|err| {
        format!(
            "failed creating data root {}: {err}",
            config.data_root.display()
        )
    })?;
    tofu_core_utils::llm_audit::init_process_name("tofu-engine");
    tofu_core_utils::llm_audit::init_logs_dir(
        tofu_core_utils::llm_audit::resolve_logs_dir_from_data_dir(&config.data_root),
    );

    let pid = std::process::id();
    let started_at_ms = now_unix_ms();

    // Reap any orphaned foreground command process groups left behind by a
    // crashed parent before recovering or claiming any durable jobs.
    let reaped_fg = super::tools::command::sweep_orphaned_foreground_commands(&config.data_root);
    if reaped_fg > 0 {
        eprintln!(
            "tofu-engine serve: reaped {reaped_fg} orphaned foreground command process group(s)"
        );
    }
    let auto_resume_pause_guard =
        evaluate_and_record_boot_history(&config.data_root, pid, started_at_ms);
    if let Some(ref guard) = auto_resume_pause_guard {
        eprintln!("tofu-engine serve: automatic restart resume paused: {guard}");
    }
    // From here on a Rust panic must never look like an unexplained crash: the
    // hook persists the panic message + location before the process dies.
    restart_forensics::install_panic_recorder(config.data_root.clone(), pid, started_at_ms);
    let worker_id = config
        .worker_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("tofu-engine-{pid}-{}", random_hex(6)));
    let service_id = config
        .service_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("svc-engine-{pid}-{}", random_hex(6)));

    // Inspect any manager-prepublished `tofu.execution-service/v1` state file
    // so managerControl/plan/projectPath fields are verified and preserved.
    let prepublished_record = config
        .state_file
        .as_deref()
        .and_then(|p| read_prepublished_state_record(p, &service_id, pid));
    let manager_prepublished = prepublished_record
        .as_ref()
        .is_some_and(|rec| rec.get("managerControl").is_some_and(Value::is_object));

    if let Some(ref pre) = prepublished_record {
        if let Some(want_pid) = config.manager_pid {
            if pre.get("managerPid").and_then(Value::as_u64) != Some(u64::from(want_pid)) {
                return Err("published state file managerPid does not match --manager-pid".into());
            }
        }
        if let Some(want_start) = config.manager_start {
            if pre.get("managerStartTime").and_then(Value::as_u64) != Some(want_start) {
                return Err(
                    "published state file managerStartTime does not match --manager-start".into(),
                );
            }
        }
    }

    // ToFu's supervisor selects the API and execution hosts' storage owner.
    let expected_owner = if config.manager_pid.is_some()
        && matches!(
            std::env::var("TOFU_MANAGED_BY").as_deref(),
            Ok("supervisor")
        ) {
        let configured_owner = std::env::var("TOFUDB_OWNER_ID").ok();
        Some(
            tofu_storage_client::parse_configured_scope_id(configured_owner.as_deref())
                .ok_or("TOFUDB_OWNER_ID must be a positive integer")?,
        )
    } else {
        None
    };
    let admitted_scope = expected_owner
        .and_then(|_| std::env::var(tofu_storage_client::ADMITTED_STORAGE_SCOPE_ENV).ok());
    let authority = load_storage_config(
        &config.storage_config,
        expected_owner,
        admitted_scope.as_deref(),
    )?;
    let config_dir = if config.data_root.join("config").is_dir() {
        config.data_root.join("config")
    } else {
        config.data_root.clone()
    };
    let _ = super::resident::reload_persisted_catalog_overlay_from_config_dir(&config_dir);
    let (transport, engine_route_service) =
        if config.proxy_url.is_none() && authority.owner_user_id > 0 {
            let network = OwnerProviderNetwork::new(authority.owner_user_id, config_dir.clone())
                .map_err(|err| format!("failed initializing outbound route authority: {err:?}"))?;
            (network.transport, Some(network.routes))
        } else {
            let mut transport = HttpStreamingTransport::new()
                .map_err(|err| format!("failed initializing TLS transport: {err:?}"))?;
            if let Some(ref proxy_url) = config.proxy_url {
                transport = transport
                    .with_http_proxy(proxy_url)
                    .map_err(|_| "invalid --proxy-url".to_owned())?;
            }
            (Arc::new(transport), None)
        };
    let circuit_breaker = ProviderCircuitBreaker::new(3, Duration::from_secs(30));
    // Persist every future quota exhaustion to the attributed owner's durable SupplyHealthLedger,
    // and clear durable exhaustion automatically when a real HTTP 200 proves recovery.
    let obs_client = Arc::clone(&authority.client);
    circuit_breaker.set_quota_observer(Some(quota_exhausted_observer_with(
        move |owner_user_id, supply_id, detail, exact_reset_at_ms, now_ms| {
            super::tools::resource_brief::record_supply_quota_exhausted(
                &obs_client,
                owner_user_id,
                supply_id,
                detail,
                exact_reset_at_ms,
                now_ms,
            );
        },
    )));
    let recovery_client = Arc::clone(&authority.client);
    circuit_breaker.set_recovery_observer(Some(supply_recovery_observer_with(
        move |owner_user_id, supply_id, now_ms| {
            super::tools::resource_brief::record_supply_success(
                &recovery_client,
                owner_user_id,
                supply_id,
                now_ms,
            );
        },
    )));
    let failure_client = Arc::clone(&authority.client);
    circuit_breaker.set_failure_observer(Some(supply_failure_observer_with(
        move |owner_user_id, supply_id, class, detail, retry_after_ms, now_ms| {
            super::tools::resource_brief::record_supply_failure(
                &failure_client,
                owner_user_id,
                supply_id,
                class,
                detail,
                retry_after_ms,
                now_ms,
            );
        },
    )));
    let redactor = install_redactor(&authority.client, &config.data_root);
    let mcp_client =
        McpHostClient::discover_binary(config.mcp_host_bin.as_deref(), config.data_root.parent())
            .map(|binary| {
                McpHostClient::with_native_channels(
                    binary,
                    authority.owner_user_id,
                    config_dir.clone(),
                    config.storage_config.clone(),
                )
            });
    let web_config = WebToolConfig {
        search_endpoint: config.search_endpoint.clone(),
        proxy_url: config.proxy_url.clone(),
        fetch_quality_settings: Some(config_dir.join("server_config.json")),
        ..WebToolConfig::default()
    };
    let oauth_transport: Arc<dyn OAuthRefreshTransport> = match &engine_route_service {
        Some(svc) => Arc::new(RoutedOAuthRefreshTransport {
            web_config: web_config.clone(),
            owner_id: authority.owner_user_id,
            route_service: Arc::clone(svc),
        }),
        None => Arc::new(RustlsOAuthRefreshTransport {
            web_config: web_config.clone(),
        }),
    };
    let oauth_manager = OAuthTokenManager::new(
        Arc::new(Arc::clone(&authority.client)),
        oauth_transport,
        SecretKeySource::ConfigDir(config_dir),
    );
    let domain_cli = DomainCliPool::discover_default(Some(&config.data_root));

    let registry = ActiveTurnRegistry::new();
    let handler = match compute_self_binary_fingerprint() {
        Some(fp) => ResidentControlHandler::with_source_fingerprint(Arc::clone(&registry), fp),
        None => ResidentControlHandler::new(Arc::clone(&registry)),
    };
    handler.bind_storage_client(Arc::clone(&authority.client));
    handler.bind_data_root(config.data_root.clone());
    handler.bind_circuit_breaker(Arc::clone(&circuit_breaker));
    let storage_capabilities = Arc::new(StorageCapabilityAuthority::from_client(Arc::clone(
        &authority.client,
    )));
    let trading_replay = trading_replay::Runner::discover(&config.storage_config);
    let trading_replay_discovered = trading_replay.is_some();
    let kinds_authority = Arc::clone(&storage_capabilities);
    let durable_job_kinds_source: Arc<dyn Fn() -> Vec<&'static str> + Send + Sync> =
        Arc::new(move || {
            let snapshot = kinds_authority.snapshot();
            snapshot.durable_job_kinds(trading_replay_discovered && snapshot.research_harvest)
        });
    handler.bind_durable_job_kinds_source(Arc::clone(&durable_job_kinds_source));
    let browser = tofu_browser::bridge::BrowserBridge::new(config.data_root.join("config"));
    handler.bind_browser(Arc::clone(&browser));
    if let Some(ref mcp) = mcp_client {
        handler.bind_mcp_catalog(Arc::clone(mcp));
        let probe = Arc::clone(mcp);
        let bound_owner = authority.owner_user_id;
        handler.bind_github_account_probe(Arc::new(move |owner, mut params| {
            if owner != bound_owner {
                return Err("control_refused".into());
            }
            params["owner_user_id"] = json!(owner);
            probe
                .request("channel_github_account_probe", params, None)
                .map_err(|_| "control_unavailable".to_owned())
        }));
        let mcp_bg = Arc::clone(mcp);
        handler.set_mcp_reconcile_hook(Arc::new(move |owner, server, action| {
            if let Err(err) = mcp_bg.reconcile_server(owner, &server, &action) {
                eprintln!(
                    "tofu-engine serve: MCP reconcile ({action}) for server {server} (owner {owner}) failed: {err}"
                );
            }
        }));
    }

    let channel_stop = CancelToken::new();
    let first_channel_wake = mcp_client.as_ref().map(|mcp| {
        let mcp = Arc::clone(mcp);
        let owner = authority.owner_user_id;
        let stop = channel_stop.clone();
        let wake = Arc::new(move || {
            let mcp = Arc::clone(&mcp);
            let stop = stop.clone();
            if let Err(err) = thread::Builder::new()
                .name("tofu-channel-wake".into())
                .spawn(move || {
                    if let Err(err) = mcp.request(
                        "channel_outbox_wake",
                        json!({"owner_user_id": owner}),
                        Some(&stop),
                    ) {
                        if !stop.is_cancelled() {
                            eprintln!(
                                "tofu-engine serve: channel_outbox_wake for owner {owner} failed: {err}"
                            );
                        }
                    }
                })
            {
                eprintln!(
                    "tofu-engine serve: failed spawning channel wake thread for owner {owner}: {err}"
                );
            }
        });
        handler.register_channel_executor(owner, "github", wake.clone());
        wake
    });

    let control_server = CommandControlServer::start(
        service_id.clone(),
        handler.clone(),
        Some(Arc::clone(&registry)),
    )
    .map_err(|err| format!("failed starting command control server: {err}"))?;
    let endpoint = control_server.endpoint().clone();
    handler.bind_endpoint(endpoint.clone());

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_cancel = CancelToken::new();
    let shutdown_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let manager_eof = Arc::new(AtomicBool::new(false));
    let wake_state = Arc::new((Mutex::new(0u64), Condvar::new()));
    let watch_wake = WatchWake::new(Arc::clone(&wake_state), Arc::clone(&shutdown));

    // The identity of the restart this stop belongs to, read from the two records
    // the supervisor publishes: the process record it published for this engine
    // (`--state-file`, whose `managerPid`/`managerStartTime` this process verified
    // at boot) and the supervisor's own state record where a restart is minted
    // before it stops this engine — in this engine's `--data-root`, which is the
    // supervisor's data directory even when a relocated runtime root
    // (`TOFU_DATA_DIR`) keeps it away from `--state-file`. Nothing is derived
    // from process evidence: when no record names a restart, the attribution
    // prints why it does not (`restart=record-missing` / `restart=unverified`)
    // rather than borrowing an identity.
    let stop_identity: Arc<
        dyn Fn() -> crate::engine::stop_attribution::RestartLookup + Send + Sync,
    > = {
        let state_file = config.state_file.clone();
        let data_root = config.data_root.clone();
        let manager_pid = config.manager_pid;
        Arc::new(move || {
            crate::engine::stop_attribution::RestartLookup::from_paths(
                state_file.as_deref(),
                Some(&data_root),
                manager_pid,
            )
        })
    };
    #[cfg(windows)]
    let supervised = config.manager_pid.is_some();
    #[cfg(not(windows))]
    let supervised = config.manager_fd.is_some();

    let trigger_shutdown: Arc<dyn Fn(&str) + Send + Sync> = {
        let stop_flag = Arc::clone(&shutdown);
        let stop_shutdown_cancel = shutdown_cancel.clone();
        let stop_reason = Arc::clone(&shutdown_reason);
        let stop_watch = Arc::clone(&watch_wake);
        let stop_registry = Arc::clone(&registry);
        let stop_swarms = Arc::clone(&handler.swarms);
        let stop_browser = Arc::clone(&browser);
        let stop_channels = channel_stop.clone();
        Arc::new(move |reason: &str| {
            {
                let mut slot = stop_reason.lock().unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(reason.to_owned());
                }
            }
            let settles_via_drain = crate::engine::restart_drain::settles_through_the_drain(reason);
            let stop = crate::engine::restart_drain::StopKind::classify(
                signals::stop_signal(),
                Some(reason),
                supervised,
            );
            if settles_via_drain && stop == crate::engine::restart_drain::StopKind::PlannedRestart {
                // Enter quiesce before flipping `shutdown` so newly starting
                // turns observe quiesce instead of stamping `server_shutdown`,
                // and in-flight turns/polling tools immediately yield at their
                // next resumable boundary.
                stop_registry.begin_quiesce();
            }
            stop_flag.store(true, Ordering::SeqCst);
            stop_shutdown_cancel.cancel(reason);
            stop_watch.wake();
            // A planned restart is settled by the drain at the bottom of this
            // function, which stamps `planned_restart` and counts the loss. A
            // CancelToken keeps the first reason it was cancelled with, so
            // cancelling the registry here first would stamp every attempt
            // `server_shutdown` and make the drain's own cancel report `0` newly
            // cancelled: the attempts would still die, uncounted and unnamed.
            if !settles_via_drain {
                // Every other stop cancels here, and each attempt it settles must
                // still carry the stop's own cause (`engine::stop_attribution`),
                // not an anonymous cancel. This branch only runs for stops that are
                // not the drain's planned restart, so no restart may be named for
                // them: a person's stop is never credited to a restart.
                match crate::engine::stop_attribution::StopAttribution::new(
                    stop.reason(),
                    crate::engine::stop_attribution::RestartLookup::NoRestart,
                    false,
                ) {
                    Some(attribution) => {
                        stop_registry.cancel_all_for_stop(&attribution);
                    }
                    None => {
                        stop_registry.cancel_all(reason);
                    }
                }
                stop_swarms.cancel_all(reason);
                stop_channels.cancel(reason);
                stop_browser.close();
            }
        })
    };

    {
        let wake_ref = Arc::clone(&watch_wake);
        handler.bind_wake_hook(Arc::new(move || wake_ref.wake()));
    }
    handler.bind_shutdown_hook(Arc::clone(&trigger_shutdown));

    // 2. Install stop-signal handler (`SIGTERM`/`SIGINT` self-pipe on Unix;
    //    `SetConsoleCtrlHandler` on Windows).
    #[cfg(any(unix, windows))]
    let _signal_guard = {
        let stop_fn = Arc::clone(&trigger_shutdown);
        let intent_root = config.data_root.clone();
        signals::SignalGuard::install(move || {
            // Runs on the signal-watcher thread, while this process is still
            // alive and draining: record only the INTENT (which stop was
            // requested), never a verdict. The outcome is settled by the
            // clean-shutdown record when the drain finishes, by exit evidence if
            // a supervisor saw how we died, or by the successor.
            let stop_token = match signals::stop_signal() {
                Some(libc::SIGINT) => "sigint",
                Some(libc::SIGTERM) => "sigterm",
                _ => "signal",
            };
            restart_forensics::record_shutdown_intent(&intent_root, pid, started_at_ms, stop_token);
            stop_fn("server_shutdown");
        })
        .map_err(|err| format!("failed installing signal handlers: {err}"))?
    };

    // 3. Start dedicated manager-control EOF watcher thread (if supervised):
    //    `--manager-fd` pipe on Unix, or piped `stdin` when `--manager-pid` is
    //    supplied by `tofu-manager.exe` on Windows.
    #[cfg(unix)]
    let _manager_watcher = match config.manager_fd {
        Some(fd) => {
            let expected_ctrl = prepublished_record
                .as_ref()
                .and_then(|r| r.get("managerControl"))
                .and_then(Value::as_object);
            let eof_flag = Arc::clone(&manager_eof);
            let stop_fn = Arc::clone(&trigger_shutdown);
            Some(ManagerFdWatcher::start(fd, expected_ctrl, move || {
                eof_flag.store(true, Ordering::SeqCst);
                stop_fn("server_shutdown");
            })?)
        }
        None => None,
    };
    #[cfg(windows)]
    let _manager_watcher = if config.manager_pid.is_some() {
        let eof_flag = Arc::clone(&manager_eof);
        let stop_fn = Arc::clone(&trigger_shutdown);
        let intent_root = config.data_root.clone();
        Some(
            ManagerStdinWatcher::start(move || {
                eof_flag.store(true, Ordering::SeqCst);
                restart_forensics::record_shutdown_intent(
                    &intent_root,
                    pid,
                    started_at_ms,
                    "manager_stdin_eof",
                );
                stop_fn("server_shutdown");
            })
            .map_err(|err| format!("failed starting manager stdin watcher: {err}"))?,
        )
    } else {
        None
    };

    // 4. Verify live manager identity before publishing readiness / claiming work.
    if let Some(mpid) = config.manager_pid {
        if !manager_process_alive(mpid, config.manager_start) {
            manager_eof.store(true, Ordering::SeqCst);
            trigger_shutdown("server_shutdown");
        }
    }

    // 4b. Wait for the storage authority before publishing readiness, hydrating
    //     boot state or claiming durable work. A native storage start/restart
    //     opens its authority before it reports `storage.ready`; the engine
    //     must not race that window with doomed RPCs just to report ready
    //     first.
    let storage_ready = wait_until_storage_ready(
        || storage_authority_ready(&authority.client),
        &shutdown,
        |delay| watch_wake.sleep_unless_shutdown(delay),
    );
    if shutdown.load(Ordering::SeqCst) {
        if let Some(ref state_path) = config.state_file {
            let hit_eof = manager_eof.load(Ordering::SeqCst);
            let confirm_stopped = should_confirm_stopped_state(
                manager_prepublished,
                hit_eof,
                cfg!(windows),
                config.manager_pid.is_some(),
            );
            if confirm_stopped {
                if let Some(mut rec) = prepublished_record
                    .or_else(|| read_prepublished_state_record(state_path, &service_id, pid))
                {
                    rec.insert("state".into(), json!("stopped"));
                    rec.insert("error".into(), json!(""));
                    rec.insert("readiness".into(), json!({"state": "stopped", "error": ""}));
                    let _ = write_control_file_atomic(state_path, &Value::Object(rec));
                }
            } else {
                let _ = fs::remove_file(state_path);
            }
        }
        control_server.close();
        authority.client.close();
        return Ok(());
    }
    if storage_ready && authority.owner_user_id > 0 {
        // Hydrate any active exact-reset quota exhaustions persisted before restart,
        // and purge stale entries misclassified from transient rate-limit prose.
        let boot_ledger = super::tools::resource_brief::load_supply_health(
            &authority.client,
            authority.owner_user_id,
        );
        let stale_misclassified =
            hydrate_boot_supply_health(&circuit_breaker, authority.owner_user_id, &boot_ledger);
        if !stale_misclassified.is_empty() {
            let now_ms = now_unix_ms() as i64;
            for supply_id in stale_misclassified {
                super::tools::resource_brief::record_supply_success(
                    &authority.client,
                    authority.owner_user_id,
                    &supply_id,
                    now_ms,
                );
            }
        }
    }

    // 5. Atomically publish `--control-file` (if requested) and `--state-file`
    //    (`format = "tofu.execution-service/v1"`, mode `0600`).
    let _control_file_guard = if let Some(ref ctrl_path) = config.control_file {
        let control_record = json!({
            "format": CONTROL_FORMAT,
            "protocol": CONTROL_FORMAT,
            "serviceId": endpoint.service_id,
            "workerId": worker_id,
            "host": endpoint.host,
            "port": endpoint.port,
            "token": endpoint.token,
            "pid": pid,
        });
        write_control_file_atomic(ctrl_path, &control_record).map_err(|err| {
            format!(
                "failed publishing control file {}: {err}",
                ctrl_path.display()
            )
        })?;
        Some(ControlFileGuard {
            path: ctrl_path.clone(),
        })
    } else {
        None
    };

    let mut state_record: Option<Map<String, Value>> = if let Some(ref state_path) =
        config.state_file
    {
        let mut record = prepublished_record
            .or_else(|| read_prepublished_state_record(state_path, &service_id, pid))
            .unwrap_or_default();
        let ready_at_ms = now_unix_ms();
        record.insert("format".into(), json!(EXECUTION_SERVICE_FORMAT));
        record.insert("serviceId".into(), json!(service_id));
        record.insert("pid".into(), json!(pid));
        record
            .entry("host".to_owned())
            .or_insert_with(|| json!(current_hostname()));
        if let Some(ticks) = read_proc_start_ticks(pid) {
            record.insert("processStartTime".into(), json!(ticks));
        }
        if let Some(mpid) = config.manager_pid {
            record
                .entry("managerPid".to_owned())
                .or_insert_with(|| json!(mpid));
        }
        if let Some(mstart) = config.manager_start {
            record
                .entry("managerStartTime".to_owned())
                .or_insert_with(|| json!(mstart));
        }
        record.insert("startedAt".into(), json!(started_at_ms));
        record.insert("workerId".into(), json!(worker_id));
        record.insert("implementation".into(), json!("rust"));
        if cfg!(unix) {
            record.insert(
                "nativeCapabilities".into(),
                json!([
                    tofu_oauth::antigravity::RESIDENT_CAPABILITY,
                    tofu_oauth::opencode::RESIDENT_CAPABILITY
                ]),
            );
        }
        record.insert("state".into(), json!("ready"));
        record.insert("error".into(), json!(""));
        record.insert(
            "readiness".into(),
            json!({
                "state": "ready",
                "error": "",
                "readyAt": ready_at_ms,
            }),
        );
        // The image THIS process executes, measured from the kernel's link to
        // its own inode (`sha256(/proc/self/exe)`) — the same measurement the
        // server publishes as `/api/health.codeFingerprint.digest`. Both keys
        // are set (or removed) unconditionally, so a manager-prepublished
        // record can never leave behind a digest this process did not measure.
        match self_image::executable_sha256() {
            Some(digest) => {
                record.insert(self_image::EXECUTABLE_SHA256_FIELD.into(), json!(digest));
                record.insert(
                    self_image::EXECUTABLE_MEASURED_BY_FIELD.into(),
                    json!(self_image::EXECUTABLE_MEASURED_BY_SELF),
                );
            }
            None => {
                record.remove(self_image::EXECUTABLE_SHA256_FIELD);
                record.remove(self_image::EXECUTABLE_MEASURED_BY_FIELD);
            }
        }
        record.insert("commandControl".into(), endpoint.to_json());
        if let Some(owner) = current_worker_process() {
            record.insert("processOwner".into(), owner);
        }
        write_control_file_atomic(state_path, &Value::Object(record.clone())).map_err(|err| {
            format!(
                "failed publishing state file {}: {err}",
                state_path.display()
            )
        })?;
        Some(record)
    } else {
        None
    };

    // Emit single structured readiness JSON line on stdout and flush immediately.
    let mut readiness = json!({
        "event": "execution.ready",
        "pid": pid,
        "serviceId": service_id,
        "workerId": worker_id,
        "host": endpoint.host,
        "port": endpoint.port,
        "implementation": "rust",
    });
    if let Some(ref ctrl_path) = config.control_file {
        readiness["controlFile"] = json!(ctrl_path.to_string_lossy());
    }
    if let Some(ref state_path) = config.state_file {
        readiness["stateFile"] = json!(state_path.to_string_lossy());
    }
    {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        if let Err(error) = writeln!(out, "{readiness}").and_then(|()| out.flush()) {
            eprintln!("tofu-engine serve: failed writing readiness line: {error}");
        }
    }

    let wake_hook_for_ctx: Arc<dyn Fn() + Send + Sync> = {
        let wake_ref = Arc::clone(&watch_wake);
        Arc::new(move || wake_ref.wake())
    };
    let channel_outbox_wake_for_ctx: Arc<dyn Fn(u64) + Send + Sync> = {
        let handler_ref = Arc::clone(&handler);
        let client_ref = Arc::clone(&authority.client);
        Arc::new(move |owner: u64| {
            let _ = handler_ref.wake_channel_outbox_for_owner(owner);
            let now = now_unix_ms();
            let wake_payload = json!({
                "namespace": "channels.v1",
                "user_id": owner,
                "key": format!("u{owner}/outbox-wake"),
                "value": {
                    "owner": owner,
                    "updatedAtMs": now,
                },
            });
            let cmd_id = format!("channel-outbox-wake:{owner}:{now}:{}", random_hex(8));
            let _ = client_ref.command("record.put", wake_payload.as_object(), Some(&cmd_id), None);
        })
    };
    let ctx = Arc::new(ServeContext {
        client: Arc::clone(&authority.client),
        owner_user_id: authority.owner_user_id,
        data_root: config.data_root.clone(),
        provider_base_url: config.provider_base_url.clone(),
        storage_capabilities: Arc::clone(&storage_capabilities),
        trading_replay,
        worker_id: worker_id.clone(),
        registry: Arc::clone(&registry),
        swarms: Arc::clone(&handler.swarms),
        human_gates: Arc::clone(&handler.human_gates),
        transport,
        circuit_breaker,
        oauth_manager,
        redactor,
        mcp_client: mcp_client.clone(),
        web_config,
        domain_cli: Arc::clone(&domain_cli),
        browser,
        scratch: match ScratchRoot::open(&config.data_root) {
            Ok(root) => Some(ScratchBinding::Ready(Arc::new(root))),
            Err(error) => {
                eprintln!(
                    "tofu-engine serve: managed scratch unavailable at {}: {error}",
                    config.data_root.join("scratch").display()
                );
                Some(ScratchBinding::Unavailable(format!(
                    "managed scratch unavailable: {error}"
                )))
            }
        },
        #[cfg(target_os = "linux")]
        skill_transfer_scratch: std::sync::OnceLock::new(),
        compaction_pool: std::sync::OnceLock::new(),
        auto_resume_pause_guard,
        wake_hook: Some(wake_hook_for_ctx),
        channel_outbox_wake: Some(channel_outbox_wake_for_ctx),
        shutdown: Arc::clone(&shutdown),
        shutdown_cancel: shutdown_cancel.clone(),
    });

    #[cfg(target_os = "linux")]
    let background_recovery = super::tools::command_background_records::recover(
        &ctx.data_root,
        Arc::clone(&ctx.client),
        Arc::clone(&shutdown),
        Arc::clone(&registry),
    );
    if storage_capabilities
        .snapshot()
        .coordinator_deadline_recovery
        && !shutdown.load(Ordering::SeqCst)
    {
        coordinator_deadline_recovery::recover(&ctx.client, ctx.owner_user_id, &ctx.data_root);
    }
    if !shutdown.load(Ordering::SeqCst) {
        let _ = recover_orphaned_non_worker_turns(&ctx.client, ctx.owner_user_id, started_at_ms);
        let _ = super::tools::coordination_runtime::reconcile_orphaned_delegated_workers(
            &ctx.client,
            ctx.owner_user_id,
            &ctx.data_root,
            Some(&ctx.registry),
        );
        let _ = execute_job::sweep_idle_queues_and_dispatchables(&ctx);
    }
    let mut worker_threads: Vec<JoinHandle<()>> = Vec::new();
    let worker_tracker = WorkerCompletionTracker::new();
    let claim_incarnation = random_hex(16);
    let mut claim_seq: u64 = 1;
    let mut watch_cursor = Value::Null;

    if !shutdown.load(Ordering::SeqCst) {
        if let Some(wake) = first_channel_wake {
            wake();
        }
    }

    // Seed initial commit-watch cursor so no enqueue racing our first horizon probe is missed.
    if !shutdown.load(Ordering::SeqCst) {
        let seed_gen = watch_wake.snapshot_gen();
        let token = watch_wake.begin_watch(seed_gen);
        if !token.is_cancelled() {
            if let Ok(reply) = authority.client.worker_watch(
                Value::Null,
                now_unix_ms() + ACTION_WAIT_MS,
                Some(&token),
            ) {
                if let Some(cursor) = reply.get("cursor") {
                    watch_cursor = cursor.clone();
                }
            }
        }
        watch_wake.end_watch();
    }

    // Offload idle-queue / dispatchable sweeps to a dedicated wakeable thread
    // so the wake-to-claim critical path never head-of-line blocks behind
    // storage sweep scans.
    let sweeper = {
        let sweep_ctx = Arc::clone(&ctx);
        let sweep_shutdown = Arc::clone(&shutdown);
        let sweep_cancel = shutdown_cancel.clone();
        let sweep_wake = Arc::clone(&watch_wake);
        BackgroundSweeper::spawn(move || {
            if sweep_shutdown.load(Ordering::SeqCst) || sweep_cancel.is_cancelled() {
                return;
            }
            let dispatched = execute_job::sweep_idle_queues_and_dispatchables(&sweep_ctx);
            if dispatched > 0
                && !sweep_shutdown.load(Ordering::SeqCst)
                && !sweep_cancel.is_cancelled()
            {
                sweep_wake.wake();
            }
        })
    };

    // Demand-driven claim loop: read-only `claim_horizon` when probing cold/idle
    // state, direct `claim_next` when woken by a `queue` generation bump or an
    // explicit `"wake"` RPC (saving one full storage roundtrip on the submit ->
    // claim critical path), thread-per-claimed-job (`std::thread::spawn` with
    // zero concurrency caps), and event-driven `worker_watch` sleep when idle.
    let mut try_claim_directly = false;
    // Coalesce repeated transient `database_unavailable` errors from
    // `worker_job.claim_horizon` so storage restarts never flood stderr.
    let mut suppressed_claim_horizon_err: Option<(String, String, u64)> = None;
    while !shutdown.load(Ordering::SeqCst) && !registry.is_quiescing() {
        let loop_wake_gen = watch_wake.snapshot_gen();
        let kinds = durable_job_kinds_source();
        // Opportunistically reap finished worker threads.
        let mut still_running = Vec::with_capacity(worker_threads.len());
        for handle in worker_threads.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                still_running.push(handle);
            }
        }
        worker_threads = still_running;

        let speculative_claim = std::mem::take(&mut try_claim_directly);
        let ready_to_claim = if speculative_claim {
            true
        } else {
            match claim_horizon(&authority.client, &kinds) {
                Ok(Some(0)) => {
                    if let Some((code, _, suppressed)) = suppressed_claim_horizon_err.take() {
                        if suppressed > 0 {
                            eprintln!(
                                "tofu-engine serve: worker_job.claim_horizon recovered after {suppressed} repeated {code} failure(s)"
                            );
                        }
                    }
                    true
                }
                Ok(delay_opt) => {
                    if let Some((code, _, suppressed)) = suppressed_claim_horizon_err.take() {
                        if suppressed > 0 {
                            eprintln!(
                                "tofu-engine serve: worker_job.claim_horizon recovered after {suppressed} repeated {code} failure(s)"
                            );
                        }
                    }
                    let wait_ms = delay_opt
                        .map(|d| d.clamp(1, HORIZON_REANCHOR_MS))
                        .unwrap_or(HORIZON_REANCHOR_MS);
                    let deadline = now_unix_ms().saturating_add(wait_ms);
                    let token = watch_wake.begin_watch(loop_wake_gen);
                    if token.is_cancelled() {
                        watch_wake.end_watch();
                        if shutdown.load(Ordering::SeqCst) || registry.is_quiescing() {
                            break;
                        }
                        sweeper.trigger();
                        try_claim_directly = true;
                        continue;
                    }
                    let watch_res =
                        authority
                            .client
                            .worker_watch(watch_cursor.clone(), deadline, Some(&token));
                    watch_wake.end_watch();
                    match watch_res {
                        Ok(reply) => {
                            let queue_changed = reply
                                .get("cursor")
                                .map(|next| watch_cursor_queue_changed(&watch_cursor, next))
                                .unwrap_or(true);
                            if let Some(cursor) = reply.get("cursor") {
                                watch_cursor = cursor.clone();
                            }
                            propagate_cancel_hints(
                                &authority.client,
                                &registry,
                                &worker_id,
                                &reply,
                            );
                            sweeper.trigger();
                            try_claim_directly = queue_changed;
                        }
                        Err(err) => {
                            if shutdown.load(Ordering::SeqCst) || registry.is_quiescing() {
                                break;
                            }
                            // A `wake` RPC intentionally cancelled this watch; jump
                            // straight into `claim_next_worker_job` on the next pass
                            // while sweeping idle queues off the claim thread.
                            if token.is_cancelled() {
                                sweeper.trigger();
                                try_claim_directly = true;
                                continue;
                            }
                            if err.code == "database_timeout" {
                                sweeper.trigger();
                            } else {
                                watch_cursor = Value::Null;
                                watch_wake.sleep_unless_woken(
                                    loop_wake_gen,
                                    Duration::from_millis(FAILURE_BACKOFF_MS),
                                );
                            }
                        }
                    }
                    false
                }
                Err(err) => {
                    if shutdown.load(Ordering::SeqCst) || registry.is_quiescing() {
                        break;
                    }
                    if err.code == "database_unavailable" {
                        match suppressed_claim_horizon_err.as_mut() {
                            Some((prev_code, prev_msg, count))
                                if prev_code == &err.code && prev_msg == &err.message =>
                            {
                                *count = count.saturating_add(1);
                            }
                            _ => {
                                if let Some((prev_code, _, prev_count)) =
                                    suppressed_claim_horizon_err.take()
                                {
                                    if prev_count > 0 {
                                        eprintln!(
                                            "tofu-engine serve: suppressed {prev_count} repeated worker_job.claim_horizon {prev_code} failure(s)"
                                        );
                                    }
                                }
                                eprintln!(
                                    "tofu-engine serve: worker_job.claim_horizon failed: {}: {}",
                                    err.code, err.message
                                );
                                suppressed_claim_horizon_err =
                                    Some((err.code.clone(), err.message.clone(), 0));
                            }
                        }
                    } else {
                        if let Some((prev_code, _, prev_count)) =
                            suppressed_claim_horizon_err.take()
                        {
                            if prev_count > 0 {
                                eprintln!(
                                    "tofu-engine serve: suppressed {prev_count} repeated worker_job.claim_horizon {prev_code} failure(s)"
                                );
                            }
                        }
                        eprintln!(
                            "tofu-engine serve: worker_job.claim_horizon failed: {}: {}",
                            err.code, err.message
                        );
                    }
                    watch_wake.sleep_unless_woken(
                        loop_wake_gen,
                        Duration::from_millis(FAILURE_BACKOFF_MS),
                    );
                    false
                }
            }
        };

        if !ready_to_claim {
            continue;
        }
        if shutdown.load(Ordering::SeqCst) || registry.is_quiescing() {
            break;
        }
        let cmd_id = format!("claim:{claim_incarnation}:{claim_seq}");
        claim_seq += 1;
        match claim_next_worker_job(
            &authority.client,
            &worker_id,
            &kinds,
            now_unix_ms(),
            WORKER_LEASE_MS,
            &cmd_id,
        ) {
            Ok(job) if !job.is_null() => {
                let job_ctx = Arc::clone(&ctx);
                let panic_identity = extract_panic_job_identity(&job);
                let _worker_completion = worker_tracker.enter();
                let handle = thread::spawn(move || {
                    let _completion_guard = _worker_completion;
                    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        execute_claimed_job(&job_ctx, job);
                    }));
                    if let Err(payload) = panicked {
                        let detail = payload
                            .downcast_ref::<&str>()
                            .map(|s| (*s).to_owned())
                            .or_else(|| payload.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "worker thread panicked".to_owned());
                        eprintln!(
                            "tofu-engine serve: worker thread panicked during job execution: {detail}"
                        );
                        let job_snapshot = panic_identity.into_job_value();
                        execute_job::settle_panicked_job(&job_ctx, &job_snapshot, &detail);
                    }
                });
                worker_threads.push(handle);
                // Immediately check for additional queued work before waiting.
                continue;
            }
            Ok(_) => {
                // Speculative direct claim can legitimately observe no due job
                // (e.g. a future delayed job or a race with another worker);
                // fall straight back to `claim_horizon` without backoff sleep.
                if !speculative_claim {
                    watch_wake.sleep_unless_woken(
                        loop_wake_gen,
                        Duration::from_millis(FAILURE_BACKOFF_MS),
                    );
                }
            }
            Err(err) => {
                if shutdown.load(Ordering::SeqCst) || registry.is_quiescing() {
                    break;
                }
                eprintln!(
                    "tofu-engine serve: worker_job.claim_next failed: {}: {}",
                    err.code, err.message
                );
                watch_wake
                    .sleep_unless_woken(loop_wake_gen, Duration::from_millis(FAILURE_BACKOFF_MS));
            }
        }
    }

    // Graceful shutdown: drain before restart, then cancel any still-active
    // turns & swarms, join every worker thread, reap background commands, close
    // MCP host, close command control server, publish/clean state & control
    // files, close storage, then release lease fd.
    //
    // Drain-before-restart: a stop quiesces admission (the successor owns new
    // attempts) and waits for the live set to reach an observable quiescent state —
    // empty, or every remaining attempt at a resumable boundary — with no wall-clock
    // budget. Only what is truly left is force-settled, under the explicit cause of
    // the stop it observed (`planned_restart` only when a supervisor is replacing
    // this process), and by attempt id, so an in-flight attempt's settlement names
    // that stop instead of reading as an arbitrary cancellation and nothing is lost
    // silently.
    // Which stop this is, from the evidence this process recorded — never
    // assumed. The drain runs for every stop path, so a constant label made a
    // person's Ctrl-C and a loop that just ended read as a planned restart in the
    // restart record and in the settlement of every attempt they killed.
    let stop = crate::engine::restart_drain::StopKind::classify(
        signals::stop_signal(),
        shutdown_reason
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_deref(),
        supervised,
    );
    // Only a stop this process observed as a supervisor's planned restart may
    // name a restart (`engine::restart_drain::restart_identity_for_stop`): a
    // person's stop, a loop that ended, or a stop a tool asked for must never
    // borrow the identity of a restart that did not settle it — even when the
    // supervisor's record still carries the restart it performed a moment ago.
    let restart = crate::engine::restart_drain::restart_identity_for_stop(stop, || stop_identity());
    // The restart requester's own command session (e.g. `ship` running inside a
    // server-managed session attempt) is waiting on the restart answer: resolve
    // it before the drain so the stop neither settles its attempt nor reaps its
    // process group. Only a supervisor's planned restart may name one.
    let requester = if stop == crate::engine::restart_drain::StopKind::PlannedRestart {
        restart
            .identity()
            .and_then(|identity| identity.requester_pid)
            .and_then(|pid| registry.restart_requester(pid))
    } else {
        None
    };
    // Two-phase drain bounded strictly by the existing supervisor stop contract
    // (`SUPERVISOR_STOP_CONTRACT` = 100s) and durable worker contract constants:
    // one `HEARTBEAT_INTERVAL_MS` (20s) cooperative boundary wait for planned
    // restarts, plus `WORKER_LEASE_MS` (60s) unwind wait for escalated unmarked
    // attempts, leaving one `HEARTBEAT_INTERVAL_MS` (20s) for clean teardown
    // before SIGKILL.
    let cooperative_wait = if stop == crate::engine::restart_drain::StopKind::PlannedRestart {
        Duration::from_millis(HEARTBEAT_INTERVAL_MS)
    } else {
        Duration::ZERO
    };
    let unwind_wait = Duration::from_millis(WORKER_LEASE_MS);
    let stop_reason = stop.reason();
    let subsystem_shutdown = RuntimeSubsystemShutdown::default();
    let shutdown_targets = EngineShutdownSubsystems {
        shutdown_cancel: &shutdown_cancel,
        swarms: &handler.swarms,
        channel_stop: &channel_stop,
        browser: &ctx.browser,
        domain_cli: &domain_cli,
        engine_route_service: engine_route_service.as_ref(),
        compaction_pool: &ctx.compaction_pool,
        mcp_client: mcp_client.as_ref(),
    };
    let subsystem_grace = Duration::from_millis(super::tools::command::REAP_GRACE_MS);
    let cancel_runtime_subsystems = || {
        subsystem_shutdown.cancel_runtime_subsystems(
            stop_reason,
            &shutdown_targets,
            subsystem_grace,
        );
    };
    let drain = crate::engine::restart_drain::drain_for_stop_with_grace_and_hook_preserving(
        &registry,
        stop,
        restart,
        cooperative_wait,
        unwind_wait,
        requester.clone(),
        cancel_runtime_subsystems,
    );
    // The drain itself ended on the observable state: every attempt is either
    // settled (it unwound) or named in `resumableAtBoundary` for the successor. What
    // is left live is what it named as settled by this stop, so nothing here needs a
    // second decision — no timeout decided anything, and no attempt is unnamed.
    eprintln!(
        "tofu-engine serve: {} drain settlement={} verdict={} reason={} quiesced={} runningAtStart={} settledQuietly={} resumableAtBoundary={:?} forceSettled={} forceSettledAttempts={:?} stillRunning={} stillRunningAttempts={:?} cooperativeMs={} unwindMs={} waitedMs={}",
        drain.stop.noun(),
        drain.settlement(),
        drain.verdict(),
        drain.reason,
        drain.quiesced,
        drain.running_at_start,
        drain.settled_quietly,
        drain.resumable,
        drain.force_settled,
        drain.force_settled_attempts,
        drain.still_running,
        drain.still_running_attempts,
        drain.cooperative_ms,
        drain.unwind_ms,
        drain.waited_ms
    );
    // Swarms, channels, browser, domain CLI, route service, compaction pool,
    // MCP host, and specialized jobs are cancelled/closed during escalation (so
    // unmarked attempts blocked on them can unwind within `unwind_wait`), and
    // ensured closed here once the drain finishes when every attempt settled
    // cooperatively or the process was idle.
    let teardown_grace = subsystem_teardown_grace(&drain);
    let teardown_deadline = Instant::now() + teardown_grace;
    cancel_runtime_subsystems();
    sweeper.stop_and_join_bounded(teardown_deadline.saturating_duration_since(Instant::now()));
    let worker_join = join_worker_threads_for_shutdown_bounded(
        worker_threads,
        &worker_tracker,
        drain.still_running,
        teardown_deadline.saturating_duration_since(Instant::now()),
    );
    if worker_join.detached > 0 {
        eprintln!(
            "tofu-engine serve: detached {} wedged worker thread(s) after drain (joined={} stillRunning={} stillRunningAttempts={:?} threads={:?})",
            worker_join.detached,
            worker_join.joined,
            drain.still_running,
            drain.still_running_attempts,
            worker_join.detached_threads
        );
    }
    subsystem_shutdown.enqueue_late_compaction(&ctx.compaction_pool);
    // Keep background command teardown after worker join (not inside
    // `cancel_runtime_subsystems`) so handed-off background commands are not
    // terminated during cooperative drain or escalation; `ActiveTurnRegistry`
    // owns those handles privately and workers do not block on background
    // command reapers during `unwind_wait`.
    if let Some(requester) = requester.as_ref() {
        super::tools::command::release_preserved_foreground_command(
            &config.data_root,
            requester.session_id,
        );
    }
    registry.shutdown_background_commands_preserving(
        requester
            .as_ref()
            .and_then(|requester| requester.background_command_id.as_deref()),
    );
    #[cfg(target_os = "linux")]
    let _ = background_recovery.join();
    // Close the control listener before awaiting final runtime subsystem teardown
    // so in-flight control handlers are cancelled and never race torn-down state.
    control_server.close();
    let _ = subsystem_shutdown.finish(teardown_deadline.saturating_duration_since(Instant::now()));

    if let Some(ref state_path) = config.state_file {
        let hit_eof = manager_eof.load(Ordering::SeqCst);
        let confirm_stopped = should_confirm_stopped_state(
            manager_prepublished,
            hit_eof,
            cfg!(windows),
            config.manager_pid.is_some(),
        );
        if confirm_stopped {
            // Manager stopped us gracefully (SIGTERM while holding `managerControl`
            // on Unix, or stdin pipe EOF on Windows): confirm clean `stopped` state
            // so `tofu-manager`'s `stop()` verifies clean exit and unlinks the file.
            let latest = read_prepublished_state_record(state_path, &service_id, pid);
            let merged = match (latest, state_record.as_mut()) {
                (Some(mut disk), Some(mem)) => {
                    for (k, v) in mem.iter() {
                        disk.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    Some(disk)
                }
                (Some(disk), None) => Some(disk),
                (None, Some(mem)) => Some(mem.clone()),
                (None, None) => None,
            };
            if let Some(mut rec) = merged {
                rec.insert("state".into(), json!("stopped"));
                rec.insert("error".into(), json!(""));
                rec.insert(
                    "readiness".into(),
                    json!({
                        "state": "stopped",
                        "error": "",
                    }),
                );
                if let Err(err) = write_control_file_atomic(state_path, &Value::Object(rec)) {
                    eprintln!(
                        "tofu-engine serve: failed writing shutdown state file {}: {err}",
                        state_path.display()
                    );
                }
            }
        } else {
            // Manager-fd pipe EOF (Unix) or standalone shutdown: remove state file cleanly.
            let _ = fs::remove_file(state_path);
        }
    }

    let recorded_reason = shutdown_reason
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| "signal".to_owned());
    let drain_record = drain.to_json();
    record_clean_shutdown_history(
        &config.data_root,
        pid,
        started_at_ms,
        &recorded_reason,
        Some(&drain_record),
    );

    authority.client.close();
    Ok(())
}

type SubsystemCloseFn = (&'static str, Box<dyn FnOnce() + Send>);

struct EngineShutdownSubsystems<'a> {
    shutdown_cancel: &'a CancelToken,
    swarms: &'a super::resident::SwarmSessionRegistry,
    channel_stop: &'a CancelToken,
    browser: &'a Arc<tofu_browser::bridge::BrowserBridge>,
    domain_cli: &'a Arc<DomainCliPool>,
    engine_route_service:
        Option<&'a Arc<tofu_core_utils::network_auth::route_service::OutboundRouteService>>,
    compaction_pool: &'a std::sync::OnceLock<Arc<ResidentCompactionWorker>>,
    mcp_client: Option<&'a Arc<McpHostClient>>,
}

struct PendingSubsystemClose {
    label: &'static str,
    done: Arc<(Mutex<Option<()>>, Condvar)>,
    handle: JoinHandle<()>,
}

impl PendingSubsystemClose {
    fn spawn(label: &'static str, close: impl FnOnce() + Send + 'static) -> Self {
        let done = Arc::new((Mutex::new(None), Condvar::new()));
        let signal = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(close));
            let (lock, cv) = &*signal;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(());
            cv.notify_all();
        });
        Self {
            label,
            done,
            handle,
        }
    }

    fn wait_until(self, deadline: Instant) -> Option<Self> {
        let (lock, cv) = &*self.done;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, finished) =
            super::tools::command_background::wait_slot_until(cv, guard, deadline);
        drop(guard);
        if finished {
            let _ = self.handle.join();
            None
        } else {
            Some(self)
        }
    }
}

fn wait_pending_subsystem_closes(
    pending: Vec<PendingSubsystemClose>,
    deadline: Instant,
) -> Vec<PendingSubsystemClose> {
    let mut still_running = Vec::new();
    for task in pending {
        if let Some(remaining) = task.wait_until(deadline) {
            still_running.push(remaining);
        }
    }
    still_running
}

/// Idempotent, non-stalling coordinator for closing runtime subsystems during
/// shutdown escalation and final teardown.
#[derive(Default)]
struct RuntimeSubsystemShutdown {
    triggered: AtomicBool,
    compaction_dispatched: AtomicBool,
    pending: Mutex<Vec<PendingSubsystemClose>>,
}

impl RuntimeSubsystemShutdown {
    fn cancel_runtime_subsystems(
        &self,
        stop_reason: &str,
        targets: &EngineShutdownSubsystems<'_>,
        grace: Duration,
    ) {
        self.trigger(
            || {
                targets.shutdown_cancel.cancel(stop_reason);
                targets.swarms.cancel_all(stop_reason);
                targets.channel_stop.cancel(stop_reason);
                targets.domain_cli.close();

                let mut blocking: Vec<SubsystemCloseFn> = Vec::with_capacity(4);
                let browser = Arc::clone(targets.browser);
                blocking.push(("browser_close", Box::new(move || browser.close())));
                if let Some(svc) = targets.engine_route_service.cloned() {
                    blocking.push(("route_service_close", Box::new(move || svc.close())));
                }
                if let Some(pool) = targets.compaction_pool.get().cloned() {
                    self.compaction_dispatched.store(true, Ordering::SeqCst);
                    blocking.push((
                        "compaction_pool_shutdown",
                        Box::new(move || pool.shutdown()),
                    ));
                }
                if let Some(mcp) = targets.mcp_client.cloned() {
                    blocking.push(("mcp_client_close", Box::new(move || mcp.close())));
                }
                blocking
            },
            grace,
        );
    }

    fn trigger(&self, run: impl FnOnce() -> Vec<SubsystemCloseFn>, grace: Duration) {
        if self.triggered.swap(true, Ordering::SeqCst) {
            return;
        }
        let spawned: Vec<PendingSubsystemClose> = run()
            .into_iter()
            .map(|(label, close)| PendingSubsystemClose::spawn(label, close))
            .collect();
        if spawned.is_empty() {
            return;
        }
        let still_running = wait_pending_subsystem_closes(spawned, Instant::now() + grace);
        if !still_running.is_empty() {
            for task in &still_running {
                eprintln!(
                    "tofu-core-rs serve: subsystem close `{}` still running after {}ms; continuing drain",
                    task.label,
                    grace.as_millis()
                );
            }
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(still_running);
        }
    }

    fn enqueue_late_compaction(
        &self,
        compaction_pool: &std::sync::OnceLock<Arc<ResidentCompactionWorker>>,
    ) {
        if self.compaction_dispatched.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(pool) = compaction_pool.get().cloned() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).push(
                PendingSubsystemClose::spawn("compaction_pool_shutdown", move || pool.shutdown()),
            );
        }
    }

    fn finish(&self, grace: Duration) -> Vec<&'static str> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        if pending.is_empty() {
            return Vec::new();
        }
        let still_running = wait_pending_subsystem_closes(pending, Instant::now() + grace);
        let mut detached = Vec::with_capacity(still_running.len());
        for task in still_running {
            eprintln!(
                "tofu-core-rs serve: detached blocked subsystem close `{}` after {}ms",
                task.label,
                grace.as_millis()
            );
            detached.push(task.label);
            drop(task.handle);
        }
        detached
    }
}

fn subsystem_teardown_grace(drain: &crate::engine::restart_drain::RestartDrainReport) -> Duration {
    if drain.still_running > 0 && (drain.force_settled > 0 || drain.unwind_ms >= WORKER_LEASE_MS) {
        Duration::from_millis(super::tools::command::REAP_GRACE_MS)
    } else {
        Duration::from_millis(HEARTBEAT_INTERVAL_MS)
    }
}

struct WorkerCompletionTracker {
    state: Arc<(Mutex<usize>, Condvar)>,
}

struct WorkerThreadTrackerGuard {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl WorkerCompletionTracker {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    fn enter(&self) -> WorkerThreadTrackerGuard {
        let (lock, _) = &*self.state;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_add(1);
        WorkerThreadTrackerGuard {
            state: Arc::clone(&self.state),
        }
    }

    fn active(&self) -> usize {
        let (lock, _) = &*self.state;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_until_zero(&self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *guard > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
        true
    }
}

impl Drop for WorkerThreadTrackerGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.state;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        if *active == 0 {
            cv.notify_all();
        }
    }
}

struct WorkerJoinSummary {
    joined: usize,
    detached: usize,
    detached_threads: Vec<String>,
}

/// Join engine worker threads during shutdown bounded by `budget` across ALL
/// spawned worker threads (including non-Turn jobs such as `swarm_native`,
/// `research_document`, `automation`, and `integration` that are not tracked by
/// `ActiveTurnRegistry`).
fn join_worker_threads_for_shutdown_bounded(
    worker_threads: Vec<JoinHandle<()>>,
    tracker: &WorkerCompletionTracker,
    still_running: usize,
    budget: Duration,
) -> WorkerJoinSummary {
    let all_done = if still_running == 0 {
        tracker.wait_until_zero(budget)
    } else {
        tracker.active() == 0
    };
    let mut joined = 0usize;
    let mut detached_threads = Vec::new();
    for handle in worker_threads {
        if (all_done && still_running == 0) || handle.is_finished() {
            let _ = handle.join();
            joined += 1;
        } else {
            let current = handle.thread();
            let detail = match current.name() {
                Some(name) if !name.is_empty() => format!("{name}({:?})", current.id()),
                _ => format!("{:?}", current.id()),
            };
            detached_threads.push(detail);
            drop(handle);
        }
    }
    WorkerJoinSummary {
        joined,
        detached: detached_threads.len(),
        detached_threads,
    }
}

/// Join engine worker threads during shutdown (test-facing wrapper preserving
/// legacy signature).
#[cfg(test)]
fn join_worker_threads_for_shutdown(
    worker_threads: Vec<JoinHandle<()>>,
    still_running: usize,
) -> WorkerJoinSummary {
    let mut joined = 0usize;
    let mut detached_threads = Vec::new();
    for handle in worker_threads {
        if still_running == 0 || handle.is_finished() {
            let _ = handle.join();
            joined += 1;
        } else {
            let current = handle.thread();
            let detail = match current.name() {
                Some(name) if !name.is_empty() => format!("{name}({:?})", current.id()),
                _ => format!("{:?}", current.id()),
            };
            detached_threads.push(detail);
            drop(handle);
        }
    }
    WorkerJoinSummary {
        joined,
        detached: detached_threads.len(),
        detached_threads,
    }
}

struct SweepSignal {
    pending: bool,
    closed: bool,
    exited: bool,
}

/// Coalescing off-thread sweeper for `sweep_idle_queues_and_dispatchables` so
/// periodic/event-triggered storage sweeps never head-of-line block the engine
/// claim loop.
struct BackgroundSweeper {
    state: Arc<(Mutex<SweepSignal>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundSweeper {
    fn spawn<F>(mut run_sweep: F) -> Self
    where
        F: FnMut() + Send + 'static,
    {
        let state = Arc::new((
            Mutex::new(SweepSignal {
                pending: false,
                closed: false,
                exited: false,
            }),
            Condvar::new(),
        ));
        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("tofu-engine-sweeper".to_owned())
            .spawn(move || {
                struct ExitGuard(Arc<(Mutex<SweepSignal>, Condvar)>);
                impl Drop for ExitGuard {
                    fn drop(&mut self) {
                        let (lock, cvar) = &*self.0;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        guard.exited = true;
                        cvar.notify_all();
                    }
                }
                let _exit_guard = ExitGuard(Arc::clone(&thread_state));
                loop {
                    let (lock, cvar) = &*thread_state;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !guard.pending && !guard.closed {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.closed {
                        break;
                    }
                    guard.pending = false;
                    drop(guard);
                    run_sweep();
                }
            })
            .expect("spawn tofu-engine sweeper thread");
        Self {
            state,
            handle: Some(handle),
        }
    }

    fn trigger(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.closed && !guard.pending {
            guard.pending = true;
            cvar.notify_one();
        }
    }

    #[cfg(test)]
    fn stop_and_join(self) {
        self.stop_and_join_bounded(Duration::from_millis(HEARTBEAT_INTERVAL_MS));
    }

    fn stop_and_join_bounded(mut self, grace: Duration) {
        let (lock, cvar) = &*self.state;
        let deadline = Instant::now() + grace;
        let exited = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            cvar.notify_all();
            while !guard.exited {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (next, _) = cvar
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
            guard.exited
        };
        if let Some(handle) = self.handle.take() {
            if exited || handle.is_finished() {
                let _ = handle.join();
            } else {
                eprintln!(
                    "tofu-engine serve: detaching wedged background sweeper after {}ms grace",
                    grace.as_millis()
                );
                drop(handle);
            }
        }
    }
}

fn should_confirm_stopped_state(
    manager_prepublished: bool,
    hit_eof: bool,
    is_windows: bool,
    has_manager_pid: bool,
) -> bool {
    (manager_prepublished && !hit_eof) || (is_windows && has_manager_pid)
}

fn watch_cursor_queue_changed(prev: &Value, next: &Value) -> bool {
    if prev.is_null() {
        return true;
    }
    prev.get("epoch") != next.get("epoch") || prev.get("queue") != next.get("queue")
}

/// Public tool specifications for `report_to_user` and `update_task_progress`,
/// shared by `tofu-server`'s embedded execution host for parity with `serve`.
pub fn coordinator_report_specifications() -> Vec<Value> {
    vec![
        super::tools::coordinator_report::specification(false).clone(),
        super::tools::coordinator_board::specification().clone(),
    ]
}

/// Public tool specification for background `poll`, shared by embedded host.
pub fn background_poll_specification() -> Value {
    super::tools::command_background::poll_specification()
}

/// Bind `report_to_user` / `update_task_progress` on an embedded
/// `ProductionToolPort` when the Turn carries a matching Coordinator report
/// scope (or can resolve the bound project coordinator scope from storage).
pub fn attach_embedded_coordinator_report(
    tools: ProductionToolPort,
    client: Option<&StorageV2Client>,
    config: &Map<String, Value>,
    owner: u64,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
) -> ProductionToolPort {
    // Same resolution as `serve`'s own Turn path: the Turn's explicit scope, else the
    // project's bound-Coordinator record, else a refusal — never a caller-crafted value.
    let Some(client) = client else {
        return tools;
    };
    let Ok(scope) = coordinator_binding::resolve_scope(
        client,
        owner,
        conversation_id,
        turn_id,
        attempt_id,
        config,
    ) else {
        return tools;
    };
    tools.with_coordinator_report(super::tools::coordinator_report::Binding {
        accepts_files: false,
        accepts_board_updates: true,
        accepts_board_deadlines: true,
        scope,
        turn_id: turn_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        worker_claim: tofu_contracts::coordinator_report::WorkerClaim {
            worker_id: format!("embedded-host-{}", std::process::id()),
            fencing_token: 1,
        },
    })
}

/// Bind owner background-command / worker `poll` support on an embedded
/// `ProductionToolPort`.
pub fn attach_embedded_background_poll(
    tools: ProductionToolPort,
    config: &Map<String, Value>,
    data_root: &Path,
    attempt_id: &str,
) -> ProductionToolPort {
    tools.with_owner_command_background(
        config,
        data_root,
        attempt_id,
        Arc::new(AtomicBool::new(false)),
    )
}

/// Drain pending `watchdog_message` advisories for `conversation_id` (Layer 4
/// tail injection), shared by embedded `NativeExecutionHost`.
pub fn drain_pending_watchdog_messages(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
) -> Option<String> {
    super::tools::router_channel_watchdog::drain_pending_watchdog_messages(
        client,
        owner,
        conversation_id,
    )
}

/// Drain unread `project.conversation_messages.v1` mailbox items addressed to
/// `recipient_conv_id` in `project_path` (Layer 4 nonhuman tail injection),
/// shared by `tofu-engine serve` and embedded `NativeExecutionHost`.
pub fn drain_pending_project_mailbox(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
) -> Vec<String> {
    super::tools::coordination_runtime::drain_pending_project_mailbox(
        client,
        owner,
        project_path,
        recipient_conv_id,
    )
}

/// Emit a structured Watchdog fault signal into `watchdog.signals.v1`, shared
/// by embedded `NativeExecutionHost`.
pub fn emit_watchdog_fault_signal(
    client: &StorageV2Client,
    owner: u64,
    kind: &str,
    conversation_id: &str,
    code: &str,
    detail: &str,
) {
    super::tools::router_channel_watchdog::emit_watchdog_fault_signal(
        client,
        owner,
        kind,
        conversation_id,
        code,
        detail,
    );
}

/// Emit a structured Watchdog fault signal enriched with optional `role` and
/// `project_path` context, shared by embedded `NativeExecutionHost`.
#[allow(clippy::too_many_arguments)]
pub fn emit_watchdog_fault_signal_with_context(
    client: &StorageV2Client,
    owner: u64,
    kind: &str,
    conversation_id: &str,
    code: &str,
    detail: &str,
    role: Option<&str>,
    project_path: Option<&str>,
) {
    super::tools::router_channel_watchdog::emit_watchdog_fault_signal_with_context(
        client,
        owner,
        kind,
        conversation_id,
        code,
        detail,
        role,
        project_path,
    );
}

/// Auto-resolve open turn/attempt fault signals for `conversation_id` once a
/// subsequent Turn succeeds on that conversation (shared by embedded host).
pub fn auto_resolve_conversation_fault_signals(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    resolution: &str,
) -> usize {
    super::tools::router_channel_watchdog::auto_resolve_conversation_fault_signals(
        client,
        owner,
        conversation_id,
        resolution,
    )
}

/// Record the latest completed Watchdog review watermark in `watchdog.meta.v1`
/// (shared by embedded host).
pub fn record_watchdog_review_watermark(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    turn_id: &str,
) {
    super::tools::router_channel_watchdog::record_watchdog_review_watermark(
        client,
        owner,
        conversation_id,
        turn_id,
    );
}

/// Reconstruct prior conversation history turns for `turn_id` (works across
/// TofuDB, SQLite, and Postgres so embedded wakes never run with zero history).
pub fn load_turn_history_messages(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    config: &Map<String, Value>,
) -> Result<Vec<Message>, String> {
    let turn = read_turn_record(client, owner_user_id, conversation_id, turn_id)
        .map_err(|err| format!("read turn {turn_id}: {}", err.message))?;
    load_initial_messages(client, owner_user_id, conversation_id, &turn, config)
}

/// Derive the durable worker job kinds advertised by `tofu-engine serve` from
/// declarative [`StorageCapabilities`] and the authority's probed `health()`
/// payload — uniform across TofuDB, SQLite, and PostgreSQL.
#[cfg(test)]
fn advertised_durable_job_kinds(
    storage_caps: tofu_storage_client::StorageCapabilities,
    storage_health: &Value,
    trading_replay_available: bool,
) -> Vec<&'static str> {
    StorageCapabilitySnapshot::resolve(storage_caps, storage_health)
        .durable_job_kinds(trading_replay_available)
}

fn quota_exhausted_observer_with<F>(persist: F) -> QuotaExhaustedObserver
where
    F: Fn(u64, &str, &str, Option<i64>, i64) + Send + Sync + 'static,
{
    Arc::new(move |owner_user_id, target, reset_until_ms, detail| {
        if owner_user_id == 0 {
            return;
        }
        let supply_id = target.credential_scope_key();
        if supply_id.is_empty() {
            return;
        }
        let now_ms = now_unix_ms() as i64;
        let reset_i64 = i64::try_from(reset_until_ms).ok();
        persist(owner_user_id, &supply_id, detail, reset_i64, now_ms);
    })
}

fn supply_recovery_observer_with<F>(clear: F) -> super::provider_wire::SupplyRecoveryObserver
where
    F: Fn(u64, &str, i64) + Send + Sync + 'static,
{
    Arc::new(move |owner_user_id, target| {
        if owner_user_id == 0 {
            return;
        }
        let now_ms = now_unix_ms() as i64;
        let cred_key = target.credential_scope_key();
        if !cred_key.is_empty() {
            clear(owner_user_id, &cred_key, now_ms);
        } else if !target.provider_id.trim().is_empty() {
            clear(
                owner_user_id,
                &format!("provider:{}", target.provider_id.trim()),
                now_ms,
            );
        }
    })
}

fn supply_failure_observer_with<F>(persist: F) -> super::provider_wire::SupplyFailureObserver
where
    F: Fn(u64, &str, tofu_resource_fabric::supply::SupplyFailureClass, &str, Option<i64>, i64)
        + Send
        + Sync
        + 'static,
{
    Arc::new(move |owner_user_id, target, verdict| {
        if owner_user_id == 0 {
            return;
        }
        use tofu_model_routing::resilience::{FailureClass, SupplyScope};
        use tofu_resource_fabric::supply::SupplyFailureClass;
        // Only persist provider/credential/connection-wide supply outages to
        // `SupplyHealthLedger` (used by `plan_supply` at provider granularity):
        // single-model deployment 403/404 stays isolated in `SupplyHealthAuthority`
        // so healthy sibling models on the same provider stay admissible.
        let supply_id = match &verdict.scope {
            SupplyScope::Credential { .. } | SupplyScope::Connection { .. } => {
                let cred_key = target.credential_scope_key();
                if !cred_key.is_empty() {
                    cred_key
                } else if !target.provider_id.trim().is_empty() {
                    format!("provider:{}", target.provider_id.trim())
                } else {
                    return;
                }
            }
            _ => return,
        };
        let class = match verdict.class {
            FailureClass::AuthInvalid | FailureClass::PermissionOrRegion => {
                SupplyFailureClass::AuthOrPolicy
            }
            FailureClass::ModelUnsupported => SupplyFailureClass::ModelRemoved,
            FailureClass::TransportOrUpstream => SupplyFailureClass::TransportOrProcess,
            FailureClass::RateLimitBurst => SupplyFailureClass::RateLimited,
            _ => return,
        };
        let now_ms = now_unix_ms() as i64;
        let retry_after_ms = verdict
            .reset_at_ms
            .and_then(|reset| i64::try_from(reset).ok())
            .map(|reset| reset.saturating_sub(now_ms))
            .filter(|&delta| delta > 0);
        persist(
            owner_user_id,
            &supply_id,
            class,
            &verdict.detail,
            retry_after_ms,
            now_ms,
        );
    })
}

fn hydrate_boot_supply_health(
    circuit_breaker: &ProviderCircuitBreaker,
    owner_user_id: u64,
    ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
) -> Vec<String> {
    let mut stale_misclassified = Vec::new();
    for (supply_id, rec) in &ledger.entries {
        if supply_id.starts_with("cred:")
            && rec.status == tofu_resource_fabric::supply::SupplyHealthStatus::Exhausted
        {
            let detail = rec.detail.as_deref().unwrap_or("");
            if tofu_model_routing::health::is_misclassified_transient_rate_limit_detail(detail) {
                stale_misclassified.push(supply_id.clone());
                continue;
            }
            if let Some(until) = rec.cooled_until_ms.and_then(|ms| u64::try_from(ms).ok()) {
                circuit_breaker.hydrate_quota_exhausted_for_owner(
                    owner_user_id,
                    supply_id,
                    until,
                    detail,
                );
            }
        }
    }
    stale_misclassified
}

/// One `system.health` verdict from the storage client's dedicated health lane.
fn storage_authority_ready(client: &StorageV2Client) -> Result<bool, String> {
    let health = client.health(None);
    if health.get("ready").and_then(Value::as_bool) == Some(true) {
        return Ok(true);
    }
    let detail = health
        .get("probe_error")
        .and_then(Value::as_str)
        .filter(|detail| !detail.is_empty())
        .unwrap_or("authority reported ready=false");
    Err(detail.to_owned())
}

/// Wait for the storage authority before publishing engine readiness or
/// starting durable recovery/claims. Retries use the storage client's
/// availability schedule; a shutdown request stops the wait promptly.
fn wait_until_storage_ready(
    mut probe: impl FnMut() -> Result<bool, String>,
    shutdown: &AtomicBool,
    mut sleep: impl FnMut(Duration),
) -> bool {
    let mut attempt: u32 = 0;
    let mut announced = false;
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return false;
        }
        match probe() {
            Ok(true) => return true,
            Ok(false) => {
                if !announced {
                    eprintln!(
                        "tofu-engine serve: waiting for storage authority readiness (ready=false)"
                    );
                    announced = true;
                }
            }
            Err(detail) => {
                if !announced {
                    eprintln!(
                        "tofu-engine serve: waiting for storage authority readiness ({detail})"
                    );
                    announced = true;
                }
            }
        }
        let delay = tofu_storage_client::policy::availability_delay(attempt, None);
        sleep(Duration::from_secs_f64(delay));
        attempt = attempt.saturating_add(1);
    }
}

#[cfg(test)]
#[path = "serve/restart_guard_tests.rs"]
mod restart_guard_tests;

#[cfg(test)]
mod storage_readiness_tests {
    use super::*;

    #[test]
    fn storage_readiness_wait_retries_on_availability_schedule_and_stops_on_shutdown() {
        let shutdown = AtomicBool::new(false);
        let mut outcomes =
            [Err("database_unavailable".to_owned()), Ok(false), Ok(true)].into_iter();
        let mut sleeps = Vec::new();
        let ready = wait_until_storage_ready(
            || outcomes.next().unwrap_or(Ok(true)),
            &shutdown,
            |delay| sleeps.push(delay),
        );
        assert!(ready);
        assert_eq!(sleeps.len(), 2);
        assert_eq!(
            sleeps[0],
            Duration::from_secs_f64(tofu_storage_client::policy::availability_delay(0, None))
        );
        assert_eq!(
            sleeps[1],
            Duration::from_secs_f64(tofu_storage_client::policy::availability_delay(1, None))
        );

        let shutdown = AtomicBool::new(true);
        let mut probes = 0;
        let ready = wait_until_storage_ready(
            || {
                probes += 1;
                Ok(false)
            },
            &shutdown,
            |_| {},
        );
        assert!(!ready);
        assert_eq!(probes, 0, "shutdown must stop the wait before probing");
    }
}
