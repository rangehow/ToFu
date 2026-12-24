//! Fail-closed crash-recovery protocol and checkpoint view adoption for the
//! Phase 4 execution engine.
//!
//! Responsibility: retire or verify a proven-dead source Attempt through the
//! storage.v2 authority, validate the storage-issued accepted successor
//! lineage (`_resumeSource`) and live worker publication fence
//! (`worker_job.claim_state`), validate the completed checkpoint archive
//! against authenticated source policy/history digests and durable tool &
//! presentation prefixes, and return an `AdoptedRecoveryView` that a successor
//! session can continue without re-entering already-settled tool calls or
//! duplicating committed presentation text.
//!
//! Pure validation entry points (`parse_checkpoint_messages`,
//! `validate_accepted_successor_lineage`, `summarize_source_task_log`,
//! `validate_checkpoint_view`) perform no I/O and fail closed with exact
//! `RecoveryRefusalCode` values. Storage-backed orchestration
//! (`retire_dead_source_attempt`, `open_accepted_successor`,
//! `verify_and_adopt_checkpoint`) talks exclusively through
//! `tofu_storage_client::StorageV2Client` via `engine::storage_v2`.
//!
//! # A mutating call a restart cut
//!
//! An Attempt killed inside a mutating handler leaves its `tool_effect` at
//! `entered`: the handler's outcome is unknown, not failed. When the source's
//! durable interruption record names a restart (`server_restart`,
//! `planned_restart`) and the call carries its own durable identity (`tool_effect`
//! call/operation id plus the `tool_start` arguments),
//! [`attribute_interrupted_effects`] settles it `unknown` under that named cause
//! and the committed prefix continues on the successor. A person's Stop, an
//! unregistered reason, or a call with no durable identity still refuses
//! adoption ([`RecoveryRefusalCode::UncertainToolEffect`]): there nothing names
//! the interruption and the outcome really is traceless.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use serde_json::{json, Map, Value};
use tofu_storage_client::StorageV2Client;

use super::checkpoint::{
    is_protocol_valid_boundary, resume_execution_digest, CHECKPOINT_IMPLEMENTATION,
    MAX_CHECKPOINT_MESSAGES, MAX_CHECKPOINT_VIEW_BYTES,
};
use super::cost::TurnUsageTotals;
use super::ports::{DurableStore, StoreError};
use super::storage_v2::{
    claim_next_worker_job, create_successor_attempt, dispatch_attempt_worker,
    list_compaction_archives, read_all_task_events, read_attempt, read_checkpoint_archive,
    read_resume_source_plan, read_turn_record, retire_attempt_interrupted_with_options,
    start_attempt, verify_worker_claim_state, worker_cancellation_requested, StorageIdentity,
    WorkerClaim,
};
use super::types::{Message, Role, ToolCall};
use crate::pyjson::byte_len_spaced;

/// Machine-readable fail-closed refusal codes for recovery validation and adoption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryRefusalCode {
    InvalidIdentity,
    SourceAttemptNotFound,
    SourceProcessNotDead,
    SourceAttemptStillActive,
    SourceRetirementRefused,
    SourcePlanStaleOrUnavailable,
    SuccessorNotAccepted,
    SuccessorSuperseded,
    SuccessorLineageMismatch,
    PublicationFenceMissing,
    PublicationFenceMismatch,
    CheckpointNotFound,
    CheckpointNotCompleted,
    CheckpointIdentityMismatch,
    CheckpointPolicyMismatch,
    CheckpointHistoryMismatch,
    CheckpointBoundaryInvalid,
    CheckpointToolPrefixMismatch,
    CheckpointPresentationMismatch,
    UncertainToolEffect,
    StorageFailure,
}

impl RecoveryRefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidIdentity => "invalid_identity",
            Self::SourceAttemptNotFound => "source_attempt_not_found",
            Self::SourceProcessNotDead => "source_process_not_dead",
            Self::SourceAttemptStillActive => "source_attempt_still_active",
            Self::SourceRetirementRefused => "source_retirement_refused",
            Self::SourcePlanStaleOrUnavailable => "source_plan_stale_or_unavailable",
            Self::SuccessorNotAccepted => "successor_not_accepted",
            Self::SuccessorSuperseded => "successor_superseded",
            Self::SuccessorLineageMismatch => "successor_lineage_mismatch",
            Self::PublicationFenceMissing => "publication_fence_missing",
            Self::PublicationFenceMismatch => "publication_fence_mismatch",
            Self::CheckpointNotFound => "checkpoint_not_found",
            Self::CheckpointNotCompleted => "checkpoint_not_completed",
            Self::CheckpointIdentityMismatch => "checkpoint_identity_mismatch",
            Self::CheckpointPolicyMismatch => "checkpoint_policy_mismatch",
            Self::CheckpointHistoryMismatch => "checkpoint_history_mismatch",
            Self::CheckpointBoundaryInvalid => "checkpoint_boundary_invalid",
            Self::CheckpointToolPrefixMismatch => "checkpoint_tool_prefix_mismatch",
            Self::CheckpointPresentationMismatch => "checkpoint_presentation_mismatch",
            Self::UncertainToolEffect => "uncertain_tool_effect",
            Self::StorageFailure => "storage_failure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryError {
    pub code: RecoveryRefusalCode,
    pub detail: String,
}

impl RecoveryError {
    pub fn new(code: RecoveryRefusalCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.detail)
    }
}

impl std::error::Error for RecoveryError {}

impl From<StoreError> for RecoveryError {
    fn from(error: StoreError) -> Self {
        Self::new(
            RecoveryRefusalCode::StorageFailure,
            format!("{}: {}", error.code, error.message),
        )
    }
}

/// Physical-exit evidence required before retiring a live source Attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadProcessProof {
    /// The source Attempt is already settled in storage (`interrupted`/`truncated`/`failed`).
    AlreadyRetired,
    /// OS PID of the dead initial worker; verified non-existent via `kill(pid, 0) == ESRCH`.
    ExitedPid(u32),
    /// A storage-issued takeover claim for a worker-owned source job (`fencing_token` > entry token).
    WorkerTakeoverClaim(WorkerClaim),
}

/// Verified physical-exit check for a Unix PID.
pub fn verify_process_dead(pid: u32) -> Result<(), RecoveryError> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourceProcessNotDead,
            "invalid source process pid",
        ));
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` sends no signal; it only probes process existence.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::SourceProcessNotDead,
                format!("source process pid {pid} is still alive"),
            ));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(RecoveryError::new(
            RecoveryRefusalCode::SourceProcessNotDead,
            format!("cannot prove source process pid {pid} exited: {err}"),
        ))
    }
    #[cfg(not(unix))]
    {
        Err(RecoveryError::new(
            RecoveryRefusalCode::SourceProcessNotDead,
            "OS process-exit proof is unsupported on this platform",
        ))
    }
}

/// Checked storage-issued successor relation (`dispatch_contract::AcceptedResumeLineage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedRecoveryLineage {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub turn_id: String,
    pub successor_attempt_id: String,
    pub successor_task_id: String,
    pub successor_operation: String,
    pub source_attempt_id: String,
    pub source_task_id: String,
    pub source_status: String,
    pub source_cause: String,
    /// True when the source Attempt was itself a successor (its own
    /// `_resumeSource` receipt is present). It then resumed with the messages and
    /// presentation its predecessor committed, so its working view holds tool
    /// rounds and prose that its own task log never recorded: the view is a
    /// superset of the log, and the log's rounds are that view's tail.
    pub source_inherits_working_view: bool,
}

/// Settled tool evidence reconstructed from the authoritative source task log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledToolEvidence {
    pub call_id: String,
    pub tool_name: String,
    pub effect_state: String,
    pub is_error: bool,
    pub result: String,
    pub operation_id: Option<String>,
}

/// An `entered` mutating `tool_effect` intent with no durable settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsettledEffect {
    pub call_id: String,
    pub tool_name: String,
    pub operation_id: String,
    /// The `tool_start.toolArgs` the source committed before entry, when it
    /// committed one: the arguments the lost response belongs to.
    pub arguments: String,
    /// The `tool_start.tStart` (unix ms) of the call, when the source wrote it.
    pub started_at_ms: Option<i64>,
}

/// A mutating `tool_effect` that entered and never returned, attributed to the
/// restart that cut it. The outcome stays **unknown**; only the cause is named,
/// so no reader mistakes a killed call for one that landed or one that did not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedEffect {
    pub call_id: String,
    pub tool_name: String,
    pub operation_id: String,
    /// The registered restart reason that cut the source Attempt
    /// (`planned_restart`, `server_restart`, ...).
    pub cause: String,
    pub arguments: String,
    pub started_at_ms: Option<i64>,
}

impl InterruptedEffect {
    /// The settled `tool_effect_unknown` result recorded in place of the
    /// response the restart destroyed: never success, never silence.
    pub fn receipt(&self) -> String {
        let started = match self.started_at_ms {
            Some(at) => format!(" started at {at}ms"),
            None => String::new(),
        };
        serde_json::json!({
            "code": "tool_effect_unknown",
            "status": "error",
            "cause": self.cause,
            "operationId": self.operation_id,
            "message": format!(
                "The {} restarted while {} (call {}) was inside this tool call{}; \
                 whether it took effect is unknown. Verify its outcome before repeating it.",
                interruption_label(&self.cause),
                self.tool_name,
                self.call_id,
                started,
            ),
            "nextAction": "verify_effect_before_retry",
            "retryable": false,
        })
        .to_string()
    }

    /// The transcript pair a successor replays for this effect: the assistant
    /// `tool_call` the source announced and the settled `tool_effect_unknown`
    /// receipt standing in for the response the restart destroyed. A lone tool
    /// message would be an orphan result (not
    /// [`super::checkpoint::is_protocol_valid_boundary`]), so the announcement
    /// travels with its receipt.
    pub fn receipt_transcript(&self) -> [Message; 2] {
        let mut announcement = Message::text(Role::Assistant, "");
        announcement.tool_calls.push(ToolCall {
            id: self.call_id.clone(),
            name: self.tool_name.clone(),
            arguments: self.arguments.clone(),
        });
        [
            announcement,
            Message::tool_result(&self.call_id, self.receipt()),
        ]
    }

    /// The settled `tool_effect` event carrying this interruption.
    pub fn settlement_event(&self, round_num: i64) -> Value {
        serde_json::json!({
            "type": "tool_effect",
            "roundNum": round_num,
            "toolName": self.tool_name,
            "toolCallId": self.call_id,
            "toolArgs": self.arguments,
            "executionEffect": {
                "operationId": self.operation_id,
                "state": "unknown",
                "recovery": "reconcile",
                "scope": "attempt",
            },
            "toolContent": self.receipt(),
            "isError": true,
        })
    }
}

/// True when `reason` is a registered restart that stops work resumably
/// (`engine::abort`): the one interruption that may cut a mutating effect and
/// still let the committed work continue.
pub fn is_restart_interruption(reason: &str) -> bool {
    crate::engine::abort::names_restart(reason)
}

/// How a named interruption reads in a settlement: `planned_restart` is a plan,
/// `server_restart` a restart whose plan the dying process never recorded.
fn interruption_label(cause: &str) -> &'static str {
    match cause {
        crate::engine::abort::PLANNED_RESTART => "planned restart",
        _ => "server restart",
    }
}

/// The source round a restart cut: one past the checkpoint's committed
/// tool-round boundary, which is where the source announced the call that the
/// restart killed. Used as the `roundNum` of its `unknown` settlement.
pub fn interrupted_round(checkpoint_receipt: &Value) -> i64 {
    let committed = checkpoint_receipt["resumeWitness"]["toolRoundCount"]
        .as_u64()
        .unwrap_or(0);
    i64::try_from(committed).unwrap_or(i64::MAX - 1) + 1
}

/// Settle every interrupted effect into the successor Attempt's durable record
/// and transcript: the one place `InterruptedEffect::receipt()` and
/// `settlement_event()` are consumed.
///
/// Attribution alone only proves the outcome unknown; this writes it down. For
/// each effect the successor task log gains one `tool_effect` row at
/// `state: unknown` (`recovery: reconcile`, `isError: true`) naming the restart
/// that cut the call, and `transcript` gains the announcement plus the
/// non-retryable `verify_effect_before_retry` receipt, so neither a later
/// reader nor a later model round can mistake the killed call for one that
/// landed. The row is committed before the successor's first model round: a
/// crash after this point resumes with the unknown already recorded instead of
/// silently forgetting it.
///
/// `round_num` is [`interrupted_round`] of the adopted checkpoint receipt.
pub fn settle_interrupted_effects(
    store: &dyn DurableStore,
    effects: &[InterruptedEffect],
    round_num: i64,
    transcript: &mut Vec<Message>,
) -> Result<(), RecoveryError> {
    for effect in effects {
        let settlement = effect.settlement_event(round_num);
        store.commit_tool_settlement(&settlement).map_err(|error| {
            RecoveryError::new(
                RecoveryRefusalCode::UncertainToolEffect,
                format!(
                    "interrupted effect {} ({}) could not be recorded unknown: {}: {}",
                    effect.call_id, effect.tool_name, error.code, error.message
                ),
            )
        })?;
        transcript.extend(effect.receipt_transcript());
    }
    Ok(())
}

/// Attribute every unsettled `entered` effect of the source Attempt to the
/// interruption that cut it.
///
/// A mutating call killed inside its handler is never evidence that it took
/// effect — but it is also not evidence that the Attempt's committed work is
/// invalid. When the durable interruption record names a restart and the effect
/// carries its own identity (call id + operation id + committed `tool_start`
/// arguments), each effect settles `unknown` with that named cause and the
/// committed prefix continues. Anything less — a person's stop, an unregistered
/// reason, or an effect with no durable identity — stays a refusal, because
/// there the outcome is genuinely traceless.
pub fn attribute_interrupted_effects(
    source_cause: &str,
    unsettled: &[UnsettledEffect],
) -> Result<Vec<InterruptedEffect>, RecoveryError> {
    if unsettled.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<&str> = unsettled.iter().map(|e| e.call_id.as_str()).collect();
    if !is_restart_interruption(source_cause) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::UncertainToolEffect,
            format!(
                "source attempt has unsettled entered mutating tool effects: {} \
                 (no restart names this interruption: cause={:?})",
                ids.join(", "),
                source_cause
            ),
        ));
    }
    let traceless: Vec<&str> = unsettled
        .iter()
        .filter(|e| e.call_id.trim().is_empty() || e.operation_id.trim().is_empty())
        .map(|e| {
            if e.call_id.trim().is_empty() {
                e.tool_name.as_str()
            } else {
                e.call_id.as_str()
            }
        })
        .collect();
    if !traceless.is_empty() {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::UncertainToolEffect,
            format!(
                "source attempt has unsettled entered mutating tool effects with no durable \
                 call/operation identity: {} (interrupted by {source_cause}); \
                 the outcome of these effects is unknown",
                traceless.join(", ")
            ),
        ));
    }
    Ok(unsettled
        .iter()
        .map(|effect| InterruptedEffect {
            call_id: effect.call_id.clone(),
            tool_name: effect.tool_name.clone(),
            operation_id: effect.operation_id.clone(),
            cause: source_cause.to_owned(),
            arguments: effect.arguments.clone(),
            started_at_ms: effect.started_at_ms,
        })
        .collect())
}

/// A tool call announced in a cut round (`tool_start`) without an `entered` intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncedTool {
    pub round_num: u64,
    pub tool_name: String,
    pub query: String,
}

/// Authoritative summary folded from the source Attempt's committed task event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLogSummary {
    pub settled_tools: Vec<SettledToolEvidence>,
    pub unsettled_entered_effects: Vec<UnsettledEffect>,
    pub announced_without_entry: Vec<AnnouncedTool>,
    pub committed_content: String,
    pub committed_thinking: String,
    pub saw_deltas: bool,
    /// All folded `(content, thinking)` snapshots observed at each committed
    /// `round_end` for a given settled tool-round count, so a later aborted or
    /// vetoed `round_end` never overwrites an earlier clean round boundary.
    pub presentation_at_tool_round: HashMap<usize, BTreeSet<(String, String)>>,
    empty_checkpoint_boundaries: BTreeSet<usize>,
}

/// Authenticated expectations supplied by the host/policy authority when
/// validating a candidate checkpoint archive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckpointPolicyExpectations {
    pub policy_digest: Option<String>,
    pub history_digest: Option<String>,
    pub tool_prefix_digest: Option<String>,
    /// Refuse adoption when a mutating `tool_effect` entered without settling and
    /// its outcome cannot be attributed to a restart that cut it. A restart-named
    /// interruption settles the effect `unknown` instead (`interrupted_effects`).
    pub forbid_uncertain_effects: bool,
}

/// Verified checkpoint view returned by pure validation before adoption.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedCheckpointView {
    pub archive_id: String,
    pub receipt: Value,
    pub messages: Vec<Message>,
    pub tool_round_count: usize,
    /// Tool rounds owned by the immediate source Attempt (`tool_round_count -
    /// inherited_tool_rounds`), matching the domain of `settled_tools`.
    pub attempt_tool_rounds: usize,
    pub execution_digest: String,
    pub committed_content: String,
    pub committed_thinking: String,
    pub settled_tools: Vec<SettledToolEvidence>,
    pub announced_without_entry: Vec<AnnouncedTool>,
    /// Entered mutating effects the source's restart cut, settled `unknown`
    /// under that named cause. Empty unless the interruption was a restart.
    pub interrupted_effects: Vec<InterruptedEffect>,
}

/// An owner-approved original question and the source model round's actual bill.
#[derive(Debug, Clone, PartialEq)]
pub struct AdoptedGuidance {
    pub round: Value,
    pub paid_usage: Value,
}

/// Turn-level execution timing history preserved across checkpoint resumes so a
/// successor Attempt reports the Turn's true start timestamp, cumulative
/// duration, prior compaction spans, and inter-attempt restart gaps instead of
/// resetting the clock to the final Attempt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecoveredTimingHistory {
    /// Original Turn execution start timestamp (unix ms), preserved across hops.
    pub turn_started_at_ms: Option<u64>,
    /// Prior settled/recorded `tEnd` (unix ms) from an earlier `timingTrace`, if any.
    pub prior_t_end_ms: Option<u64>,
    pub prior_admission_wait_ms: u64,
    pub prior_retry_wait_ms: u64,
    pub prior_compaction_ms: u64,
    pub prior_approval_wait_ms: u64,
    pub prior_orchestration_ms: u64,
    pub prior_startup_ms: u64,
    pub prior_ttft_ms: Option<u64>,
    /// Non-turn diagnostic spans preserved from earlier settled traces (e.g. `compaction`).
    pub prior_spans: Vec<Value>,
    /// Prior recorded inter-attempt gaps (`{"tStart": ..., "tEnd": ...}`).
    pub prior_gaps: Vec<Value>,
}

/// Complete, fail-closed recovery state authorized for successor continuation.
#[derive(Debug, Clone, PartialEq)]
pub struct AdoptedRecoveryView {
    pub lineage: AcceptedRecoveryLineage,
    pub claim: WorkerClaim,
    pub archive_id: String,
    pub checkpoint_receipt: Value,
    pub messages: Vec<Message>,
    pub committed_content: String,
    pub committed_thinking: String,
    /// Tool rounds owned by the immediate source Attempt inside the adopted
    /// checkpoint (`tool_round_count - inherited_tool_rounds`). Matches
    /// `settled_tools.len()` when every committed source tool round is present
    /// in the checkpoint, across both single-hop and multi-hop resumes.
    pub attempt_tool_rounds: usize,
    pub settled_tools: Vec<SettledToolEvidence>,
    /// Ordered tool-round projection rows matching every settled tool call in
    /// the adopted working view (including inherited rounds from earlier hops),
    /// enriched with persisted presentation fields (`toolArgs`, `query`,
    /// `results`, timing, round metadata) from the durable Turn projection.
    pub adopted_tool_rounds: Vec<Value>,
    pub announced_without_entry: Vec<AnnouncedTool>,
    /// Entered mutating effects the source's restart cut, settled `unknown`
    /// under that named cause. Empty unless the interruption was a restart.
    pub interrupted_effects: Vec<InterruptedEffect>,
    pub source_events: Vec<Value>,
    pub guidance: Option<AdoptedGuidance>,
    pub rolled_back: Vec<Value>,
    pub bg_command_injects: Vec<Value>,
    pub prior_fallback_from: Option<String>,
    pub prior_fallback_model: Option<String>,
    pub prior_fallback_kind: Option<String>,
    pub prior_fallback_reason: Option<String>,
    pub prior_activity_timeline: Option<Value>,
    /// Cumulative Turn usage, `apiRounds`, `lastRoundUsage`, and serving
    /// attribution reconstructed across all prior attempts of this Turn.
    pub prior_usage: TurnUsageTotals,
    /// Original Turn timing origin and prior trace history across all resume hops.
    pub prior_timing: RecoveredTimingHistory,
    pub projection_revision: u64,
}

/// Pinned retired source snapshot verified via `turn.resume.plan.read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredSourceSnapshot {
    pub conversation_id: String,
    pub turn_id: String,
    pub source_attempt_id: String,
    pub source_task_id: String,
    pub projection_revision: u64,
    pub source_status: String,
}

/// Accepted, worker-claimed, started successor Attempt handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedSuccessorHandle {
    pub attempt_id: String,
    pub task_id: String,
    pub claim: WorkerClaim,
    pub base_projection_revision: u64,
}

fn is_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

/// Parse and validate `postMessages` from a checkpoint archive against protocol
/// boundaries, message count, and continuation byte limits.
pub fn parse_checkpoint_messages(raw: &Value) -> Result<Vec<Message>, RecoveryError> {
    let rows = raw.as_array().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::CheckpointBoundaryInvalid,
            "checkpoint postMessages must be a JSON array",
        )
    })?;
    if rows.is_empty() || rows.len() > MAX_CHECKPOINT_MESSAGES {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointBoundaryInvalid,
            format!(
                "checkpoint postMessages count {} out of bounds (1..={MAX_CHECKPOINT_MESSAGES})",
                rows.len()
            ),
        ));
    }
    if byte_len_spaced(raw) > MAX_CHECKPOINT_VIEW_BYTES {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointBoundaryInvalid,
            "checkpoint postMessages exceeds continuation byte bound",
        ));
    }
    let mut messages = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let obj = row.as_object().ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::CheckpointBoundaryInvalid,
                format!("checkpoint postMessages[{idx}] must be an object"),
            )
        })?;
        let role = match str_field(obj, "role") {
            Some("system") => Role::System,
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            Some("tool") => Role::Tool,
            other => {
                return Err(RecoveryError::new(
                    RecoveryRefusalCode::CheckpointBoundaryInvalid,
                    format!("checkpoint postMessages[{idx}] has invalid role {other:?}"),
                ));
            }
        };
        let content = match obj.get("content") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => {
                return Err(RecoveryError::new(
                    RecoveryRefusalCode::CheckpointBoundaryInvalid,
                    format!("checkpoint postMessages[{idx}].content must be a string"),
                ));
            }
        };
        let mut tool_calls = Vec::new();
        if let Some(raw_calls) = obj.get("tool_calls") {
            let calls = raw_calls.as_array().ok_or_else(|| {
                RecoveryError::new(
                    RecoveryRefusalCode::CheckpointBoundaryInvalid,
                    format!("checkpoint postMessages[{idx}].tool_calls must be an array"),
                )
            })?;
            for call in calls {
                let call_obj = call.as_object().ok_or_else(|| {
                    RecoveryError::new(
                        RecoveryRefusalCode::CheckpointBoundaryInvalid,
                        format!("checkpoint postMessages[{idx}] tool_call must be an object"),
                    )
                })?;
                let id = str_field(call_obj, "id")
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        RecoveryError::new(
                            RecoveryRefusalCode::CheckpointBoundaryInvalid,
                            format!("checkpoint postMessages[{idx}] tool_call missing id"),
                        )
                    })?;
                let func = call_obj
                    .get("function")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        RecoveryError::new(
                            RecoveryRefusalCode::CheckpointBoundaryInvalid,
                            format!("checkpoint postMessages[{idx}] tool_call missing function"),
                        )
                    })?;
                let name = str_field(func, "name")
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        RecoveryError::new(
                            RecoveryRefusalCode::CheckpointBoundaryInvalid,
                            format!("checkpoint postMessages[{idx}] tool_call missing name"),
                        )
                    })?;
                let arguments = str_field(func, "arguments").ok_or_else(|| {
                    RecoveryError::new(
                        RecoveryRefusalCode::CheckpointBoundaryInvalid,
                        format!(
                            "checkpoint postMessages[{idx}] tool_call arguments must be string"
                        ),
                    )
                })?;
                tool_calls.push(ToolCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments: arguments.to_owned(),
                });
            }
        }
        let tool_call_id = match obj.get("tool_call_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            Some(_) => {
                return Err(RecoveryError::new(
                    RecoveryRefusalCode::CheckpointBoundaryInvalid,
                    format!(
                        "checkpoint postMessages[{idx}].tool_call_id must be a non-empty string"
                    ),
                ));
            }
        };
        if role == Role::Tool && tool_call_id.is_none() {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::CheckpointBoundaryInvalid,
                format!("checkpoint postMessages[{idx}] tool message missing tool_call_id"),
            ));
        }
        let images = match obj.get("_ownedImageRefs") {
            None | Some(Value::Null) => Vec::new(),
            Some(references) => {
                use super::types::MessageImage;
                use tofu_contracts::image_attachments::ImageReference;
                let invalid = || {
                    RecoveryError::new(
                        RecoveryRefusalCode::CheckpointBoundaryInvalid,
                        format!(
                            "checkpoint postMessages[{idx}] has invalid owned image references"
                        ),
                    )
                };
                references
                    .as_array()
                    .filter(|_| role == Role::User)
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|reference| {
                        ImageReference::from_projection(reference)
                            .map(MessageImage::Reference)
                            .ok_or_else(invalid)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        let videos = match obj.get("_ownedVideoRefs") {
            None | Some(Value::Null) => Vec::new(),
            Some(references) => {
                use super::types::MessageVideo;
                use tofu_contracts::video_attachments::VideoReference;
                let invalid = || {
                    RecoveryError::new(
                        RecoveryRefusalCode::CheckpointBoundaryInvalid,
                        format!(
                            "checkpoint postMessages[{idx}] has invalid owned video references"
                        ),
                    )
                };
                references
                    .as_array()
                    .filter(|_| role == Role::User)
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|reference| {
                        VideoReference::from_projection(reference)
                            .map(MessageVideo::Reference)
                            .ok_or_else(invalid)
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        let retained_user_history = if role == Role::User {
            let entries = tofu_compaction::history::history_entries(row);
            let matches_rendering = tofu_compaction::history::make_history_carrier(&entries, true)
                .is_some_and(|carrier| carrier["content"].as_str() == Some(&content));
            if matches_rendering {
                entries
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let reasoning_blocks = obj
            .get("reasoning_blocks")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| {
                        let block_obj = block.as_object()?;
                        Some(super::types::ReasoningBlock {
                            text: block_obj
                                .get("text")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            signature: block_obj
                                .get("signature")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            redacted_data: block_obj
                                .get("redacted_data")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            provider_hint: block_obj
                                .get("provider_hint")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        messages.push(Message {
            retained_user_history,
            images,
            videos,
            role,
            content,
            tool_calls,
            tool_call_id,
            reasoning_blocks,
            ..Message::default()
        });
    }
    if !is_protocol_valid_boundary(&messages) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointBoundaryInvalid,
            "checkpoint postMessages has an open or unpaired tool batch",
        ));
    }
    Ok(messages)
}

/// Expected target identity when validating a storage-issued successor lineage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SuccessorLineageTarget<'a> {
    pub owner_user_id: u64,
    pub conversation_id: &'a str,
    pub turn_id: &'a str,
    pub successor_attempt_id: &'a str,
    pub successor_task_id: &'a str,
}

/// Validate the storage-issued accepted successor lineage against the source
/// Attempt and current Turn head (`dispatch_contract::read_accepted_resume_lineage`).
pub fn validate_accepted_successor_lineage(
    target: SuccessorLineageTarget<'_>,
    successor_attempt: &Value,
    source_attempt: &Value,
    current_turn: &Value,
) -> Result<AcceptedRecoveryLineage, RecoveryError> {
    let SuccessorLineageTarget {
        owner_user_id,
        conversation_id,
        turn_id,
        successor_attempt_id: expected_successor_attempt_id,
        successor_task_id: expected_successor_task_id,
    } = target;
    if owner_user_id == 0
        || conversation_id.is_empty()
        || turn_id.is_empty()
        || expected_successor_attempt_id.is_empty()
        || expected_successor_task_id.is_empty()
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::InvalidIdentity,
            "recovery lineage requires non-empty owner, conversation, turn, attempt, and task IDs",
        ));
    }
    let succ = successor_attempt.as_object().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::SuccessorNotAccepted,
            "successor attempt document is missing",
        )
    })?;
    let operation = str_field(succ, "operation").unwrap_or("");
    if str_field(succ, "attemptId") != Some(expected_successor_attempt_id)
        || str_field(succ, "taskId") != Some(expected_successor_task_id)
        || str_field(succ, "turnId") != Some(turn_id)
        || str_field(succ, "conversationId") != Some(conversation_id)
        || !matches!(
            operation,
            "continue" | "checkpoint_resume" | "answer_guidance"
        )
        || str_field(succ, "status") != Some("running")
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorNotAccepted,
            format!(
                "successor attempt {} is not an accepted running resume attempt (status={:?}, op={operation:?})",
                expected_successor_attempt_id,
                str_field(succ, "status"),
            ),
        ));
    }

    let resume_source = succ
        .get("config")
        .and_then(Value::as_object)
        .and_then(|cfg| cfg.get("_resumeSource"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::SuccessorLineageMismatch,
                "successor attempt missing storage-issued _resumeSource receipt",
            )
        })?;
    if resume_source.len() != 4
        || !["attemptId", "taskId", "status", "cause"]
            .iter()
            .all(|k| resume_source.get(*k).is_some_and(Value::is_string))
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorLineageMismatch,
            "successor _resumeSource receipt is malformed",
        ));
    }
    let receipt_attempt_id = str_field(resume_source, "attemptId").unwrap_or("");
    let receipt_task_id = str_field(resume_source, "taskId").unwrap_or("");
    let receipt_status = str_field(resume_source, "status").unwrap_or("");
    let receipt_cause = str_field(resume_source, "cause").unwrap_or("");
    if receipt_attempt_id.is_empty()
        || receipt_task_id.is_empty()
        || receipt_attempt_id == expected_successor_attempt_id
        || receipt_task_id == expected_successor_task_id
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorLineageMismatch,
            "successor _resumeSource receipt is ambiguous or self-referential",
        ));
    }

    let src = source_attempt.as_object().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::SourceAttemptNotFound,
            "source attempt document is missing",
        )
    })?;
    let source_status = str_field(src, "status").unwrap_or("");
    if matches!(source_status, "pending" | "running") {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourceAttemptStillActive,
            format!("source attempt {receipt_attempt_id} is still {source_status}"),
        ));
    }
    if str_field(src, "attemptId") != Some(receipt_attempt_id)
        || str_field(src, "taskId") != Some(receipt_task_id)
        || str_field(src, "conversationId") != Some(conversation_id)
        || str_field(src, "turnId") != Some(turn_id)
        || !matches!(source_status, "interrupted" | "truncated" | "failed")
        || source_status != receipt_status
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorLineageMismatch,
            "source attempt differs from accepted _resumeSource receipt",
        ));
    }

    let turn = current_turn.as_object().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::SuccessorSuperseded,
            "current turn document is missing",
        )
    })?;
    if str_field(turn, "turnId") != Some(turn_id)
        || str_field(turn, "conversationId") != Some(conversation_id)
        || str_field(turn, "currentAttemptId") != Some(expected_successor_attempt_id)
        || str_field(turn, "status") != Some("running")
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorSuperseded,
            format!(
                "successor attempt {expected_successor_attempt_id} was superseded (currentAttemptId={:?}, status={:?})",
                str_field(turn, "currentAttemptId"),
                str_field(turn, "status"),
            ),
        ));
    }

    Ok(AcceptedRecoveryLineage {
        owner_user_id,
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        successor_attempt_id: expected_successor_attempt_id.to_owned(),
        successor_task_id: expected_successor_task_id.to_owned(),
        successor_operation: operation.to_owned(),
        source_attempt_id: receipt_attempt_id.to_owned(),
        source_task_id: receipt_task_id.to_owned(),
        source_status: source_status.to_owned(),
        source_cause: receipt_cause.to_owned(),
        source_inherits_working_view: src
            .get("config")
            .and_then(Value::as_object)
            .is_some_and(|config| config.get("_resumeSource").is_some_and(Value::is_object)),
    })
}

fn is_gateway_child_event(obj: &Map<String, Value>) -> bool {
    str_field(obj, "parentToolCallId").is_some_and(|parent| !parent.trim().is_empty())
}

fn normalize_round_settled_order(
    settled_tools: &mut [SettledToolEvidence],
    settled_call_ids: &mut BTreeMap<String, usize>,
    round_start_idx: usize,
    announced_order: &HashMap<String, usize>,
) {
    if round_start_idx >= settled_tools.len() {
        return;
    }
    settled_tools[round_start_idx..].sort_by_key(|evidence| {
        announced_order
            .get(&evidence.call_id)
            .copied()
            .unwrap_or(usize::MAX)
    });
    for (offset, evidence) in settled_tools[round_start_idx..].iter().enumerate() {
        settled_call_ids.insert(evidence.call_id.clone(), round_start_idx + offset);
    }
}

/// Reconstruct settled tools, unsettled intents, and committed presentation
/// strictly from the source Attempt's authoritative task-log rows (`event.list`).
pub fn summarize_source_task_log(task_events: &[Value]) -> Result<SourceLogSummary, RecoveryError> {
    let mut gateway_child_ids: BTreeSet<String> = BTreeSet::new();
    for row in task_events {
        let event = row.get("event").unwrap_or(row);
        let Some(obj) = event.as_object() else {
            continue;
        };
        if is_gateway_child_event(obj) {
            if let Some(call_id) = str_field(obj, "toolCallId") {
                if !call_id.trim().is_empty() {
                    gateway_child_ids.insert(call_id.to_owned());
                }
            }
        }
    }

    let mut settled_tools: Vec<SettledToolEvidence> = Vec::new();
    let mut settled_call_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut entered_effects: Vec<UnsettledEffect> = Vec::new();
    let mut settled_effect_ids: HashMap<String, ()> = HashMap::new();
    let mut announced_in_round: Vec<AnnouncedTool> = Vec::new();
    let mut announced_order: HashMap<String, usize> = HashMap::new();
    let mut next_announced_seq: usize = 0;
    let mut round_settled_start: usize = 0;
    // Durable identity of each announced call: what a lost response belongs to.
    let mut announced_args: HashMap<String, (String, Option<i64>)> = HashMap::new();
    let mut content = String::new();
    let mut thinking = String::new();
    let mut saw_deltas = false;
    let mut presentation_at_tool_round: HashMap<usize, BTreeSet<(String, String)>> = HashMap::new();
    presentation_at_tool_round
        .entry(0)
        .or_default()
        .insert((String::new(), String::new()));
    let mut empty_checkpoint_boundaries = BTreeSet::new();

    for row in task_events {
        let event = row.get("event").unwrap_or(row);
        let Some(obj) = event.as_object() else {
            continue;
        };
        match str_field(obj, "type") {
            Some("delta") => {
                saw_deltas = true;
                if let Some(chunk) = str_field(obj, "content") {
                    content.push_str(chunk);
                }
                if let Some(chunk) = str_field(obj, "thinking") {
                    thinking.push_str(chunk);
                }
            }
            Some("delta_reset" | "retry_reset") => {
                content.clear();
                thinking.clear();
            }
            Some("round_start") => {
                normalize_round_settled_order(
                    &mut settled_tools,
                    &mut settled_call_ids,
                    round_settled_start,
                    &announced_order,
                );
                round_settled_start = settled_tools.len();
                announced_in_round.clear();
            }
            Some("tool_start") => {
                let start_call = str_field(obj, "toolCallId").unwrap_or("");
                let is_child = is_gateway_child_event(obj)
                    || (!start_call.is_empty() && gateway_child_ids.contains(start_call));
                if !start_call.trim().is_empty() {
                    announced_args.insert(
                        start_call.to_owned(),
                        (
                            str_field(obj, "toolArgs").unwrap_or("").to_owned(),
                            obj.get("tStart")
                                .and_then(Value::as_f64)
                                .map(|at| at.round() as i64),
                        ),
                    );
                }
                if !is_child {
                    announced_in_round.push(AnnouncedTool {
                        round_num: obj.get("roundNum").and_then(Value::as_u64).unwrap_or(0),
                        tool_name: str_field(obj, "toolName").unwrap_or("").to_owned(),
                        query: str_field(obj, "query").unwrap_or("").to_owned(),
                    });
                    if !start_call.trim().is_empty() {
                        announced_order
                            .entry(start_call.to_owned())
                            .or_insert_with(|| {
                                let seq = next_announced_seq;
                                next_announced_seq = next_announced_seq.saturating_add(1);
                                seq
                            });
                    }
                }
            }
            Some("tool_effect") => {
                let call_id = str_field(obj, "toolCallId").unwrap_or("").to_owned();
                let tool_name = str_field(obj, "toolName").unwrap_or("").to_owned();
                let is_child = is_gateway_child_event(obj)
                    || (!call_id.is_empty() && gateway_child_ids.contains(&call_id));
                let effect = obj.get("executionEffect").and_then(Value::as_object);
                let state = effect
                    .and_then(|e| str_field(e, "state"))
                    .unwrap_or("")
                    .to_owned();
                let op_id = effect
                    .and_then(|e| str_field(e, "operationId"))
                    .unwrap_or("")
                    .to_owned();
                if state == "entered" {
                    let (arguments, started_at_ms) = announced_args
                        .get(&call_id)
                        .cloned()
                        .unwrap_or_else(|| (String::new(), None));
                    entered_effects.push(UnsettledEffect {
                        call_id,
                        tool_name,
                        operation_id: op_id,
                        arguments,
                        started_at_ms,
                    });
                } else if matches!(state.as_str(), "returned" | "not_started" | "unknown") {
                    if !call_id.is_empty() {
                        settled_effect_ids.insert(call_id.clone(), ());
                    }
                    // Gateway/PTC child calls nest inside their outer gateway
                    // call's result and never appear as top-level `Role::Tool`
                    // messages in `postMessages`, so only top-level calls enter
                    // `settled_tools`.
                    if !is_child {
                        let result = str_field(obj, "toolContent").unwrap_or("").to_owned();
                        let is_error = obj.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        let evidence = SettledToolEvidence {
                            call_id: call_id.clone(),
                            tool_name,
                            effect_state: state,
                            is_error,
                            result,
                            operation_id: (!op_id.is_empty()).then_some(op_id),
                        };
                        if let Some(&existing_idx) = settled_call_ids.get(&call_id) {
                            settled_tools[existing_idx] = evidence;
                        } else {
                            settled_call_ids.insert(call_id, settled_tools.len());
                            settled_tools.push(evidence);
                        }
                    }
                }
            }
            Some("tool_complete") => {
                let call_id = str_field(obj, "toolCallId").unwrap_or("").to_owned();
                let tool_name = str_field(obj, "toolName").unwrap_or("").to_owned();
                let is_child = is_gateway_child_event(obj)
                    || (!call_id.is_empty() && gateway_child_ids.contains(&call_id));
                let result = str_field(obj, "toolContent").unwrap_or("").to_owned();
                let is_error = obj.get("isError").and_then(Value::as_bool).unwrap_or(false);
                if !is_child && !call_id.is_empty() && !settled_call_ids.contains_key(&call_id) {
                    settled_call_ids.insert(call_id.clone(), settled_tools.len());
                    settled_tools.push(SettledToolEvidence {
                        call_id,
                        tool_name,
                        effect_state: if is_error {
                            "unknown".to_owned()
                        } else {
                            "returned".to_owned()
                        },
                        is_error,
                        result,
                        operation_id: None,
                    });
                }
            }
            Some("round_end") => {
                normalize_round_settled_order(
                    &mut settled_tools,
                    &mut settled_call_ids,
                    round_settled_start,
                    &announced_order,
                );
                round_settled_start = settled_tools.len();
                announced_in_round.clear();
                if !settled_tools.is_empty() && content.is_empty() && thinking.is_empty() {
                    empty_checkpoint_boundaries.insert(settled_tools.len());
                }
                presentation_at_tool_round
                    .entry(settled_tools.len())
                    .or_default()
                    .insert((content.clone(), thinking.clone()));
            }
            _ => {}
        }
    }
    normalize_round_settled_order(
        &mut settled_tools,
        &mut settled_call_ids,
        round_settled_start,
        &announced_order,
    );

    let unsettled_entered_effects: Vec<UnsettledEffect> = entered_effects
        .into_iter()
        .filter(|e| !settled_effect_ids.contains_key(&e.call_id))
        .collect();

    // Any tool_start still open in the cut round without a committed intent or settlement.
    let announced_without_entry: Vec<AnnouncedTool> = announced_in_round
        .into_iter()
        .filter(|ann| {
            !unsettled_entered_effects
                .iter()
                .any(|u| u.tool_name == ann.tool_name)
        })
        .collect();

    Ok(SourceLogSummary {
        settled_tools,
        unsettled_entered_effects,
        announced_without_entry,
        committed_content: content,
        committed_thinking: thinking,
        saw_deltas,
        presentation_at_tool_round,
        empty_checkpoint_boundaries,
    })
}

/// Extract ordered `(call_id, tool_name, result_content)` pairs from validated
/// protocol-closed `postMessages`.
fn extract_post_tool_pairs(messages: &[Message]) -> Vec<(String, String, String)> {
    let mut call_names: HashMap<&str, &str> = HashMap::new();
    let mut pairs = Vec::new();
    for msg in messages {
        if msg.role == Role::Assistant {
            for call in &msg.tool_calls {
                call_names.insert(call.id.as_str(), call.name.as_str());
            }
        } else if msg.role == Role::Tool {
            if let Some(id) = msg.tool_call_id.as_deref() {
                let name = call_names.get(id).copied().unwrap_or("");
                pairs.push((id.to_owned(), name.to_owned(), msg.content.clone()));
            }
        }
    }
    pairs
}

/// Fail-closed validation of a candidate checkpoint archive against the
/// verified lineage, source task log, Turn projection, and policy expectations.
#[allow(clippy::too_many_arguments)]
pub fn validate_checkpoint_view(
    lineage: &AcceptedRecoveryLineage,
    archive_id: &str,
    archive_response: &Value,
    source_summary: &SourceLogSummary,
    turn_projection: Option<&Map<String, Value>>,
    expectations: &CheckpointPolicyExpectations,
) -> Result<ValidatedCheckpointView, RecoveryError> {
    validate_checkpoint_view_for_recovery(
        lineage,
        archive_id,
        archive_response,
        source_summary,
        turn_projection,
        expectations,
        false,
        None,
    )
}

fn resolve_inherited_tool_rounds(
    lineage: &AcceptedRecoveryLineage,
    tool_round_count: usize,
    post_pairs: &[(String, String, String)],
    settled_tools: &[SettledToolEvidence],
    expected_inherited_tool_rounds: Option<usize>,
) -> Result<usize, RecoveryError> {
    if !lineage.source_inherits_working_view {
        return Ok(tool_round_count.saturating_sub(settled_tools.len()));
    }
    if let Some(expected) = expected_inherited_tool_rounds {
        if tool_round_count
            .checked_sub(expected)
            .is_none_or(|own| own > settled_tools.len())
        {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::CheckpointToolPrefixMismatch,
                format!(
                    "checkpoint claims {tool_round_count} settled tool rounds with {expected} inherited rounds, incompatible with {} source settlements",
                    settled_tools.len()
                ),
            ));
        }
        return Ok(expected);
    }
    let Some(first_own) = settled_tools.first() else {
        return Ok(tool_round_count);
    };
    let mut matches = post_pairs
        .iter()
        .enumerate()
        .filter_map(|(idx, (call_id, _, _))| (call_id == &first_own.call_id).then_some(idx));
    match (matches.next(), matches.next()) {
        (Some(_), Some(_)) => Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointToolPrefixMismatch,
            format!(
                "checkpoint has multiple matches for first settled source tool call {}",
                first_own.call_id
            ),
        )),
        (Some(idx), None)
            if tool_round_count
                .checked_sub(idx)
                .is_some_and(|own| own <= settled_tools.len()) =>
        {
            Ok(idx)
        }
        _ => Ok(tool_round_count.saturating_sub(settled_tools.len())),
    }
}

fn rolled_back_thinking_only<'a>(
    projection: &'a Map<String, Value>,
    source_attempt_id: &str,
) -> Option<&'a str> {
    let entry = projection
        .get("rolledBack")
        .and_then(Value::as_array)
        .and_then(|entries| entries.last())
        .and_then(Value::as_object)?;
    if str_field(entry, "attemptId") != Some(source_attempt_id) {
        return None;
    }
    let block_id_ok = entry.get("blockId").is_none_or(|value| {
        value
            .as_str()
            .and_then(|id| id.strip_prefix("rolled-back:"))
            == Some(source_attempt_id)
    });
    let content_empty = match entry.get("content") {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(_) => false,
    };
    if !block_id_ok || !content_empty {
        return None;
    }
    str_field(entry, "thinking").filter(|thinking| !thinking.is_empty())
}

#[allow(clippy::too_many_arguments)]
fn validate_checkpoint_view_for_recovery(
    lineage: &AcceptedRecoveryLineage,
    archive_id: &str,
    archive_response: &Value,
    source_summary: &SourceLogSummary,
    turn_projection: Option<&Map<String, Value>>,
    expectations: &CheckpointPolicyExpectations,
    rewound: bool,
    expected_inherited_tool_rounds: Option<usize>,
) -> Result<ValidatedCheckpointView, RecoveryError> {
    if archive_id.is_empty() {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointNotFound,
            "checkpoint archive id is empty",
        ));
    }
    let response = archive_response.as_object().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::CheckpointNotFound,
            format!("checkpoint archive {archive_id} not found"),
        )
    })?;
    let archive = response
        .get("archive")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::CheckpointNotFound,
                format!("checkpoint archive {archive_id} missing archive header"),
            )
        })?;
    if str_field(archive, "convId") != Some(lineage.conversation_id.as_str()) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointIdentityMismatch,
            "checkpoint archive belongs to a different conversation",
        ));
    }
    if str_field(archive, "resultStatus") != Some("completed") {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointNotCompleted,
            format!(
                "checkpoint archive {archive_id} resultStatus is {:?}, not completed",
                str_field(archive, "resultStatus")
            ),
        ));
    }
    let receipt = archive
        .get("receipt")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::CheckpointNotCompleted,
                "checkpoint archive missing receipt object",
            )
        })?;
    if str_field(receipt, "status") != Some("completed")
        || str_field(receipt, "implementation") != Some(CHECKPOINT_IMPLEMENTATION)
        || str_field(receipt, "trigger") != Some("checkpoint")
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointNotCompleted,
            "checkpoint receipt is not a completed suspended_working_context checkpoint",
        ));
    }
    if str_field(receipt, "turnId") != Some(lineage.turn_id.as_str())
        || str_field(receipt, "attemptId") != Some(lineage.source_attempt_id.as_str())
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointIdentityMismatch,
            "checkpoint receipt turnId/attemptId disagrees with accepted source lineage",
        ));
    }
    let witness = receipt
        .get("resumeWitness")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::CheckpointIdentityMismatch,
                "checkpoint receipt missing resumeWitness",
            )
        })?;
    if witness.get("version").and_then(Value::as_u64) != Some(1)
        || str_field(witness, "turnId") != Some(lineage.turn_id.as_str())
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointIdentityMismatch,
            "checkpoint resumeWitness version or turnId mismatch",
        ));
    }

    // Policy & history digest checks: fail closed whenever expected OR witnessed.
    match (
        &expectations.policy_digest,
        str_field(witness, "policyDigest"),
    ) {
        (Some(expected), Some(actual)) if expected == actual => {}
        (None, None) => {}
        _ => {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::CheckpointPolicyMismatch,
                "checkpoint policyDigest disagrees with authenticated policy",
            ));
        }
    }
    match (
        &expectations.history_digest,
        str_field(witness, "historyDigest"),
    ) {
        (Some(expected), Some(actual)) if expected == actual => {}
        (None, None) => {}
        _ => {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::CheckpointHistoryMismatch,
                "checkpoint historyDigest disagrees with authenticated source history",
            ));
        }
    }

    let raw_post = response.get("postMessages").ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::CheckpointBoundaryInvalid,
            "checkpoint archive missing postMessages",
        )
    })?;
    let messages = parse_checkpoint_messages(raw_post)?;

    // Tool-prefix verification against committed durable settlements.
    let tool_round_count = witness
        .get("toolRoundCount")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::CheckpointToolPrefixMismatch,
                "checkpoint resumeWitness missing valid toolRoundCount",
            )
        })?;
    let post_pairs = extract_post_tool_pairs(&messages);
    if post_pairs.len() != tool_round_count {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointToolPrefixMismatch,
            format!(
                "checkpoint postMessages has {} tool results but witness toolRoundCount is {tool_round_count}",
                post_pairs.len()
            ),
        ));
    }
    // `toolRoundCount` counts every tool round in the whole working view, while
    // the source log settles only the rounds this Attempt itself ran. Because
    // checkpoint saves are best-effort, a source that resumed from a checkpoint
    // may have settled more own tools than its latest checkpoint captured, so
    // subtracting `settled_tools.len()` can shift left into the predecessor's
    // prefix. Anchor the boundary using the grandparent checkpoint's exact
    // inherited count when available, or a unique match on the first settled
    // own tool call otherwise (failing closed on ambiguity or mismatch).
    let inherited_tool_rounds = resolve_inherited_tool_rounds(
        lineage,
        tool_round_count,
        &post_pairs,
        &source_summary.settled_tools,
        expected_inherited_tool_rounds,
    )?;
    if inherited_tool_rounds > 0 && !lineage.source_inherits_working_view {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointToolPrefixMismatch,
            format!(
                "checkpoint claims {tool_round_count} settled tool rounds but source only committed {}",
                source_summary.settled_tools.len()
            ),
        ));
    }
    // Tool rounds the view owes to this Attempt itself: the domain every
    // attempt-scoped fact (round-boundary presentation, empty boundaries) uses.
    let attempt_tool_rounds = tool_round_count - inherited_tool_rounds;
    for (idx, (call_id, tool_name, result_text)) in
        post_pairs.iter().enumerate().skip(inherited_tool_rounds)
    {
        let committed = &source_summary.settled_tools[idx - inherited_tool_rounds];
        if committed.call_id != *call_id
            || committed.tool_name != *tool_name
            || committed.result != *result_text
        {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::CheckpointToolPrefixMismatch,
                format!(
                    "checkpoint tool pair {idx} ({call_id}/{tool_name}) disagrees with committed source tool prefix ({}/{}){}",
                    committed.call_id,
                    committed.tool_name,
                    if inherited_tool_rounds == 0 {
                        String::new()
                    } else {
                        format!(" after {inherited_tool_rounds} rounds inherited from its predecessor")
                    }
                ),
            ));
        }
    }
    match (
        &expectations.tool_prefix_digest,
        str_field(witness, "toolPrefixDigest"),
    ) {
        (Some(expected), Some(actual)) if expected == actual => {}
        (None, None) => {}
        _ => {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::CheckpointToolPrefixMismatch,
                "checkpoint toolPrefixDigest disagrees with committed tool prefix",
            ));
        }
    }

    // A mutating call killed inside its handler settles `unknown` under the
    // restart that cut it; only a genuinely traceless effect refuses adoption.
    let interrupted_effects = if expectations.forbid_uncertain_effects {
        attribute_interrupted_effects(
            &lineage.source_cause,
            &source_summary.unsettled_entered_effects,
        )?
    } else {
        Vec::new()
    };

    // Committed presentation-prefix validation.
    let execution_digest = str_field(witness, "executionDigest")
        .filter(|digest| is_hex64(digest))
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::CheckpointPresentationMismatch,
                "checkpoint resumeWitness missing valid 64-hex executionDigest",
            )
        })?;
    // The durable Turn projection is the whole-view presentation authority; the
    // delta log is attempt-scoped. A source that inherited a view resumed with
    // its predecessor's committed prose, so the deltas it acknowledged are that
    // projection's tail and the inherited prose is the prefix in front of them.
    let (mut inherited_content, mut inherited_thinking) = ("", "");
    let (committed_content, committed_thinking, verified_thinking) = if let Some(proj) =
        turn_projection
    {
        let proj_content = str_field(proj, "content").unwrap_or("");
        let proj_thinking = str_field(proj, "thinking").unwrap_or("");
        // Both storage authorities move thinking-only projections into
        // `projection.rolledBack` and clear `projection.thinking` when
        // admitting `continue` or `answer_guidance` with empty `content`.
        // Validate against that moved thinking, but return `proj_thinking`
        // (`""`) so callers never resurrect rolled-back text.
        let verified_thinking = if !rewound
            && matches!(
                lineage.successor_operation.as_str(),
                "continue" | "answer_guidance"
            )
            && proj_content.is_empty()
            && proj_thinking.is_empty()
            && proj
                .get("content")
                .is_none_or(|value| value.is_null() || value.is_string())
            && proj
                .get("thinking")
                .is_none_or(|value| value.is_null() || value.is_string())
        {
            rolled_back_thinking_only(proj, &lineage.source_attempt_id).unwrap_or(proj_thinking)
        } else {
            proj_thinking
        };
        if source_summary.saw_deltas {
            let inherited = if lineage.source_inherits_working_view {
                proj_content
                    .strip_suffix(source_summary.committed_content.as_str())
                    .zip(verified_thinking.strip_suffix(source_summary.committed_thinking.as_str()))
            } else {
                (proj_content == source_summary.committed_content
                    && verified_thinking == source_summary.committed_thinking)
                    .then_some(("", ""))
            };
            let Some((content_prefix, thinking_prefix)) = inherited else {
                return Err(RecoveryError::new(
                    RecoveryRefusalCode::CheckpointPresentationMismatch,
                    "durable turn projection content disagrees with acknowledged delta log",
                ));
            };
            inherited_content = content_prefix;
            inherited_thinking = thinking_prefix;
        }
        (
            proj_content.to_owned(),
            proj_thinking.to_owned(),
            verified_thinking,
        )
    } else {
        (
            source_summary.committed_content.clone(),
            source_summary.committed_thinking.clone(),
            source_summary.committed_thinking.as_str(),
        )
    };

    let frontier_digest = resume_execution_digest(&committed_content, verified_thinking);
    // A checkpoint saved at a settled tool-round boundary claims the presentation
    // of that boundary, which for a resumed source sits behind the inherited
    // prefix exactly as the inherited rounds do.
    let boundary_matches = source_summary.saw_deltas
        && source_summary
            .presentation_at_tool_round
            .get(&attempt_tool_rounds)
            .is_some_and(|snapshots| {
                snapshots
                    .iter()
                    .any(|(boundary_content, boundary_thinking)| {
                        resume_execution_digest(
                            &format!("{inherited_content}{boundary_content}"),
                            &format!("{inherited_thinking}{boundary_thinking}"),
                        ) == execution_digest
                    })
            });
    let matches_rewind_boundary = rewound
        && execution_digest == resume_execution_digest("", "")
        && (source_summary
            .empty_checkpoint_boundaries
            .contains(&attempt_tool_rounds)
            || (inherited_tool_rounds > 0 && attempt_tool_rounds == 0));
    if (rewound && !matches_rewind_boundary)
        || (!rewound && execution_digest != frontier_digest && !boundary_matches)
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::CheckpointPresentationMismatch,
            "checkpoint executionDigest disagrees with committed durable presentation prefix",
        ));
    }

    Ok(ValidatedCheckpointView {
        archive_id: archive_id.to_owned(),
        receipt: Value::Object(receipt.clone()),
        messages,
        tool_round_count,
        attempt_tool_rounds,
        execution_digest: execution_digest.to_owned(),
        committed_content,
        committed_thinking,
        settled_tools: source_summary.settled_tools.clone(),
        announced_without_entry: source_summary.announced_without_entry.clone(),
        interrupted_effects,
    })
}

// A prose rewind is already committed by Attempt admission. Verify the saved
// source presentation, then continue from the proven empty checkpoint lanes.
fn validate_attended_rewind(
    projection: &Map<String, Value>,
    lineage: &AcceptedRecoveryLineage,
    summary: &SourceLogSummary,
) -> Result<(), RecoveryError> {
    let refused =
        || {
            RecoveryError::new(RecoveryRefusalCode::CheckpointPresentationMismatch,
        "The successor's rolledBack entry does not match the source Attempt's committed prose")
        };
    if projection.get("content").and_then(Value::as_str) != Some("")
        || projection.get("thinking").and_then(Value::as_str) != Some("")
        || !summary.saw_deltas
        || summary.committed_content.is_empty()
    {
        return Err(refused());
    }
    let rolled = projection
        .get("rolledBack")
        .and_then(Value::as_array)
        .and_then(|entries| entries.last())
        .and_then(Value::as_object)
        .ok_or_else(refused)?;
    if str_field(rolled, "attemptId") != Some(&lineage.source_attempt_id)
        || str_field(rolled, "content") != Some(&summary.committed_content)
        || str_field(rolled, "thinking").unwrap_or_default() != summary.committed_thinking
    {
        return Err(refused());
    }
    Ok(())
}

fn checkpoint_record_matches_source(record: &Value, identity: &StorageIdentity) -> bool {
    let archive = &record["archive"];
    let receipt = &archive["receipt"];
    archive["resultStatus"] == "completed"
        && archive["taskId"] == identity.task_id
        && receipt["implementation"] == CHECKPOINT_IMPLEMENTATION
        && receipt["trigger"] == "checkpoint"
        && receipt["turnId"] == identity.turn_id
        && receipt["attemptId"] == identity.attempt_id
}

fn has_completed_source_checkpoint(client: &StorageV2Client, identity: &StorageIdentity) -> bool {
    let default_id = format!("ckpt-{}", identity.attempt_id);
    if read_checkpoint_archive(
        client,
        identity.owner_user_id,
        &identity.conversation_id,
        &default_id,
    )
    .ok()
    .is_some_and(|record| checkpoint_record_matches_source(&record, identity))
    {
        return true;
    }
    let Ok(listed) =
        list_compaction_archives(client, identity.owner_user_id, &identity.conversation_id)
    else {
        return false;
    };
    let Some(rows) = listed
        .get("archives")
        .and_then(Value::as_array)
        .or_else(|| listed.as_array())
    else {
        return false;
    };
    rows.iter().rev().any(|row| {
        if row.get("resultStatus").and_then(Value::as_str) != Some("completed")
            || row.get("trigger").and_then(Value::as_str) != Some("checkpoint")
            || row.get("taskId").and_then(Value::as_str) != Some(identity.task_id.as_str())
        {
            return false;
        }
        let Some(archive_id) = row
            .get("id")
            .or_else(|| row.get("archiveId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && *id != default_id)
        else {
            return false;
        };
        read_checkpoint_archive(
            client,
            identity.owner_user_id,
            &identity.conversation_id,
            archive_id,
        )
        .ok()
        .is_some_and(|record| checkpoint_record_matches_source(&record, identity))
    })
}

/// Request parameters for retiring or verifying a dead source Attempt.
pub struct RetireSourceRequest {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub turn_id: String,
    pub source_attempt_id: String,
    pub proof: DeadProcessProof,
    pub cause: String,
    pub now_ms: u64,
    pub command_id: String,
}

/// Verify a source Attempt is retired (or retire a proven-dead source Attempt
/// to `interrupted` through `turn.event.record`) and pin its settled snapshot
/// via `turn.resume.plan.read`.
pub fn retire_dead_source_attempt(
    client: &StorageV2Client,
    req: &RetireSourceRequest,
) -> Result<RetiredSourceSnapshot, RecoveryError> {
    if req.owner_user_id == 0
        || req.conversation_id.is_empty()
        || req.turn_id.is_empty()
        || req.source_attempt_id.is_empty()
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::InvalidIdentity,
            "retire_dead_source_attempt requires complete identity",
        ));
    }
    let source = read_attempt(client, req.owner_user_id, &req.source_attempt_id, true)?;
    let src_obj = source.as_object().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::SourceAttemptNotFound,
            format!("source attempt {} not found", req.source_attempt_id),
        )
    })?;
    if str_field(src_obj, "attemptId") != Some(req.source_attempt_id.as_str())
        || str_field(src_obj, "conversationId") != Some(req.conversation_id.as_str())
        || str_field(src_obj, "turnId") != Some(req.turn_id.as_str())
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourceAttemptNotFound,
            "source attempt identity disagrees with target conversation/turn",
        ));
    }
    let source_task_id = str_field(src_obj, "taskId").unwrap_or("").to_owned();
    let status = str_field(src_obj, "status").unwrap_or("");
    let turn = read_turn_record(
        client,
        req.owner_user_id,
        &req.conversation_id,
        &req.turn_id,
    )?;
    let turn_obj = turn.as_object().ok_or_else(|| {
        RecoveryError::new(
            RecoveryRefusalCode::SourceAttemptNotFound,
            "turn record not found",
        )
    })?;
    if str_field(turn_obj, "currentAttemptId") != Some(req.source_attempt_id.as_str()) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourcePlanStaleOrUnavailable,
            "source attempt is no longer the Turn's currentAttemptId",
        ));
    }

    let (projection_revision, final_status) = if matches!(
        status,
        "interrupted" | "truncated" | "failed"
    ) {
        let rev = turn_obj
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                RecoveryError::new(
                    RecoveryRefusalCode::SourcePlanStaleOrUnavailable,
                    "retired turn missing projectionRevision",
                )
            })?;
        (rev, status.to_owned())
    } else if matches!(status, "pending" | "running") {
        let mut cause = req.cause.as_str();
        let worker_claim = match &req.proof {
            DeadProcessProof::AlreadyRetired => {
                return Err(RecoveryError::new(
                    RecoveryRefusalCode::SourceAttemptStillActive,
                    format!(
                        "source attempt {} is still {status} and no physical-exit proof was provided",
                        req.source_attempt_id
                    ),
                ));
            }
            DeadProcessProof::ExitedPid(pid) => {
                verify_process_dead(*pid)?;
                None
            }
            DeadProcessProof::WorkerTakeoverClaim(claim) => {
                let state = verify_worker_claim_state(client, &source_task_id, claim, req.now_ms)?;
                if state.get("ok") != Some(&Value::Bool(true)) {
                    return Err(RecoveryError::new(
                        RecoveryRefusalCode::PublicationFenceMismatch,
                        "worker takeover claim is stale or invalid",
                    ));
                }
                if cause == "server_restart" && worker_cancellation_requested(&state) {
                    cause = "user_abort";
                }
                Some(claim)
            }
        };
        if source_task_id.is_empty() {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::SourceRetirementRefused,
                "source attempt has no bound taskId",
            ));
        }
        let base_revision = turn_obj
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                RecoveryError::new(
                    RecoveryRefusalCode::SourceRetirementRefused,
                    "turn missing projectionRevision",
                )
            })?;
        let projection = turn_obj
            .get("projection")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let existing_events = read_all_task_events(client, &source_task_id)?;
        let next_sequence = existing_events
            .last()
            .and_then(|row| row.get("sequence"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        let identity = StorageIdentity {
            owner_user_id: req.owner_user_id,
            conversation_id: req.conversation_id.clone(),
            task_id: source_task_id.clone(),
            turn_id: req.turn_id.clone(),
            attempt_id: req.source_attempt_id.clone(),
        };
        let offer_checkpoint_resume = has_completed_source_checkpoint(client, &identity);
        let ack = retire_attempt_interrupted_with_options(
            client,
            &identity,
            base_revision,
            projection,
            next_sequence,
            cause,
            req.now_ms,
            worker_claim,
            &req.command_id,
            offer_checkpoint_resume,
        )?;
        if ack.get("applied") != Some(&Value::Bool(true)) {
            return Err(RecoveryError::new(
                RecoveryRefusalCode::SourceRetirementRefused,
                format!("storage refused source retirement: {ack}"),
            ));
        }
        let updated_turn = read_turn_record(
            client,
            req.owner_user_id,
            &req.conversation_id,
            &req.turn_id,
        )?;
        let rev = updated_turn
            .get("projectionRevision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                RecoveryError::new(
                    RecoveryRefusalCode::SourceRetirementRefused,
                    "retired turn missing updated projectionRevision",
                )
            })?;
        (rev, "interrupted".to_owned())
    } else {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourceRetirementRefused,
            format!("source attempt status {status:?} is not recoverable"),
        ));
    };

    // Pin exact settled source snapshot via `turn.resume.plan.read`.
    let plan = read_resume_source_plan(
        client,
        req.owner_user_id,
        &req.conversation_id,
        &req.turn_id,
        &req.source_attempt_id,
        projection_revision,
    )?;
    if plan.get("status").and_then(Value::as_str) != Some("source_pinned")
        || plan.get("conversationId").and_then(Value::as_str) != Some(req.conversation_id.as_str())
        || plan.get("turnId").and_then(Value::as_str) != Some(req.turn_id.as_str())
        || plan.get("attemptId").and_then(Value::as_str) != Some(req.source_attempt_id.as_str())
        || plan.get("projectionRevision").and_then(Value::as_u64) != Some(projection_revision)
        || plan.get("sourceStatus").and_then(Value::as_str) != Some(final_status.as_str())
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourcePlanStaleOrUnavailable,
            format!("turn.resume.plan.read did not pin settled source: {plan}"),
        ));
    }

    Ok(RetiredSourceSnapshot {
        conversation_id: req.conversation_id.clone(),
        turn_id: req.turn_id.clone(),
        source_attempt_id: req.source_attempt_id.clone(),
        source_task_id,
        projection_revision,
        source_status: final_status,
    })
}

/// Request parameters for creating, dispatching, claiming, and starting an
/// accepted successor Attempt with a storage-issued worker publication fence.
pub struct OpenSuccessorRequest {
    pub owner_user_id: u64,
    pub source: RetiredSourceSnapshot,
    pub operation: String,
    pub config: Value,
    pub worker_id: String,
    pub now_ms: u64,
    pub lease_ms: u64,
    pub command_id: String,
    pub worker_process: Option<Value>,
}

/// Create an accepted successor Attempt (`turn.attempt.create`), dispatch its
/// durable worker job (`turn.attempt.dispatch_worker`), claim it to acquire
/// the storage-issued publication fence (`worker_job.claim_next`), and start it
/// (`turn.attempt.start`).
pub fn open_accepted_successor(
    client: &StorageV2Client,
    req: &OpenSuccessorRequest,
) -> Result<AcceptedSuccessorHandle, RecoveryError> {
    if !matches!(
        req.operation.as_str(),
        "continue" | "checkpoint_resume" | "answer_guidance"
    ) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorNotAccepted,
            format!("unsupported successor operation {:?}", req.operation),
        ));
    }
    let plan = read_resume_source_plan(
        client,
        req.owner_user_id,
        &req.source.conversation_id,
        &req.source.turn_id,
        &req.source.source_attempt_id,
        req.source.projection_revision,
    )?;
    if plan.get("status").and_then(Value::as_str) != Some("source_pinned") {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SourcePlanStaleOrUnavailable,
            format!("resume source pin is stale or unavailable: {plan}"),
        ));
    }
    let created = create_successor_attempt(
        client,
        req.owner_user_id,
        &req.source.conversation_id,
        &req.source.turn_id,
        &req.operation,
        req.source.projection_revision,
        req.config.clone(),
        &req.command_id,
    )?;
    let attempt_id = created
        .get("attempt")
        .and_then(|a| a.get("attemptId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::SuccessorNotAccepted,
                format!("turn.attempt.create did not return an attemptId: {created}"),
            )
        })?
        .to_owned();
    let expected_task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(
        client,
        req.owner_user_id,
        &attempt_id,
        req.now_ms,
        &format!("{}:dispatch", req.command_id),
    )?;
    let claimed = claim_next_worker_job(
        client,
        &req.worker_id,
        &["conversation-attempt"],
        req.now_ms,
        req.lease_ms,
        &format!("{}:claim", req.command_id),
    )?;
    if claimed.is_null() {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMissing,
            "worker_job.claim_next returned no claimable successor job",
        ));
    }
    let claimed_task_id = claimed
        .get("taskId")
        .or_else(|| claimed.get("task_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if claimed_task_id != expected_task_id {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMismatch,
            format!(
                "claimed worker job {claimed_task_id:?} does not match successor {expected_task_id:?}"
            ),
        ));
    }
    let claim = WorkerClaim::from_job_document(&claimed, &req.worker_id).map_err(|err| {
        RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMismatch,
            format!("invalid claimed worker fence: {}", err.message),
        )
    })?;
    let started = start_attempt(
        client,
        req.owner_user_id,
        &attempt_id,
        &expected_task_id,
        &claim,
        req.worker_process.clone(),
        &format!("{}:start", req.command_id),
    )?;
    if started.get("status").and_then(Value::as_str) != Some("running") {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::SuccessorNotAccepted,
            format!("turn.attempt.start refused successor entry: {started}"),
        ));
    }
    let turn = read_turn_record(
        client,
        req.owner_user_id,
        &req.source.conversation_id,
        &req.source.turn_id,
    )?;
    let base_projection_revision = turn
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .unwrap_or(req.source.projection_revision);
    Ok(AcceptedSuccessorHandle {
        attempt_id,
        task_id: expected_task_id,
        claim,
        base_projection_revision,
    })
}

/// Request parameters for fail-closed verification and adoption of a checkpoint
/// archive into an accepted, worker-fenced successor Attempt.
pub struct AdoptRecoveryRequest {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub turn_id: String,
    pub successor_attempt_id: String,
    pub successor_task_id: String,
    pub claim: WorkerClaim,
    pub archive_id: String,
    pub expectations: CheckpointPolicyExpectations,
    pub now_ms: u64,
}

/// Read `ckpt-{grandparent_id}` for an inheriting source Attempt to recover the
/// exact number of inherited tool rounds in its starting working view.
///
/// Missing (`database_not_found` or `null`) or non-completed/unmatched archives
/// yield `Ok(None)` so pure validation falls back to unique first-call alignment;
/// all other storage errors (including transient faults) are propagated.
fn read_expected_inherited_tool_rounds(
    client: &StorageV2Client,
    lineage: &AcceptedRecoveryLineage,
    source_attempt: &Value,
) -> Result<Option<usize>, RecoveryError> {
    if !lineage.source_inherits_working_view {
        return Ok(None);
    }
    let Some(grandparent_id) = source_attempt
        .get("config")
        .and_then(|config| config.get("_resumeSource"))
        .and_then(|source| source.get("attemptId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && *id != lineage.source_attempt_id)
    else {
        return Ok(None);
    };
    let archive_id = format!("ckpt-{grandparent_id}");
    let response = match read_checkpoint_archive(
        client,
        lineage.owner_user_id,
        &lineage.conversation_id,
        &archive_id,
    ) {
        Ok(Value::Null) => return Ok(None),
        Ok(value) => value,
        Err(err) if err.code == "database_not_found" => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let Some(archive) = response.get("archive").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(receipt) = archive.get("receipt").and_then(Value::as_object) else {
        return Ok(None);
    };
    if str_field(archive, "convId") != Some(lineage.conversation_id.as_str())
        || str_field(archive, "resultStatus") != Some("completed")
        || str_field(receipt, "status") != Some("completed")
        || str_field(receipt, "implementation") != Some(CHECKPOINT_IMPLEMENTATION)
        || str_field(receipt, "trigger") != Some("checkpoint")
        || str_field(receipt, "turnId") != Some(lineage.turn_id.as_str())
        || str_field(receipt, "attemptId") != Some(grandparent_id)
    {
        return Ok(None);
    }
    let Some(witness) = receipt.get("resumeWitness").and_then(Value::as_object) else {
        return Ok(None);
    };
    if witness.get("version").and_then(Value::as_u64) != Some(1)
        || str_field(witness, "turnId") != Some(lineage.turn_id.as_str())
    {
        return Ok(None);
    }
    let Some(base_rounds) = witness
        .get("toolRoundCount")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
    else {
        return Ok(None);
    };
    // `answer_guidance` adoption appends the single `[ask_human, answer]` pair
    // directly to `messages` without writing a source task-log event;
    // `settle_interrupted_effects` writes a matching `tool_effect(unknown)` row
    // per appended pair, so its net offset is 0.
    let expected =
        if source_attempt.get("operation").and_then(Value::as_str) == Some("answer_guidance") {
            base_rounds.checked_add(1).ok_or_else(|| {
                RecoveryError::new(
                    RecoveryRefusalCode::CheckpointToolPrefixMismatch,
                    format!("grandparent checkpoint {archive_id} toolRoundCount overflow"),
                )
            })?
        } else {
            base_rounds
        };
    Ok(Some(expected))
}

/// Verify accepted successor lineage, live worker publication fence, source
/// task log prefixes, and checkpoint archive through the storage.v2 authority,
/// failing closed on any tamper, mismatch, or stale fence.
pub fn verify_and_adopt_checkpoint(
    client: &StorageV2Client,
    req: &AdoptRecoveryRequest,
) -> Result<AdoptedRecoveryView, RecoveryError> {
    if req.owner_user_id == 0
        || client.owner_id() != req.owner_user_id
        || req.conversation_id.is_empty()
        || req.turn_id.is_empty()
        || req.successor_attempt_id.is_empty()
        || req.successor_task_id.is_empty()
    {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::InvalidIdentity,
            "verify_and_adopt_checkpoint requires valid owner, conversation, turn, and successor IDs",
        ));
    }
    let expected_worker_task = format!("conversation-attempt:{}", req.successor_attempt_id);
    if req.successor_task_id != expected_worker_task {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMissing,
            format!(
                "successor task {} is not a durable conversation-attempt worker binding",
                req.successor_task_id
            ),
        ));
    }
    if req.claim.worker_id.is_empty() || req.claim.fencing_token == 0 {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMissing,
            "successor publication fence requires non-empty worker_id and positive fencing_token",
        ));
    }

    // 1. Verify live worker publication fence directly with storage authority.
    let claim_state =
        verify_worker_claim_state(client, &req.successor_task_id, &req.claim, req.now_ms)?;
    if claim_state.get("ok") != Some(&Value::Bool(true)) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMismatch,
            format!("successor worker publication fence rejected by authority: {claim_state}"),
        ));
    }
    if worker_cancellation_requested(&claim_state) {
        return Err(RecoveryError::new(
            RecoveryRefusalCode::PublicationFenceMismatch,
            "successor worker job has a pending cancellation request",
        ));
    }

    // 2. Read authoritative successor Attempt, Turn head, and storage-named source Attempt.
    let successor_attempt =
        read_attempt(client, req.owner_user_id, &req.successor_attempt_id, true)?;
    let source_attempt_id = successor_attempt
        .get("config")
        .and_then(|c| c.get("_resumeSource"))
        .and_then(|s| s.get("attemptId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            RecoveryError::new(
                RecoveryRefusalCode::SuccessorLineageMismatch,
                "successor attempt lacks storage-issued _resumeSource.attemptId",
            )
        })?
        .to_owned();
    let source_attempt = read_attempt(client, req.owner_user_id, &source_attempt_id, true)?;
    let current_turn = read_turn_record(
        client,
        req.owner_user_id,
        &req.conversation_id,
        &req.turn_id,
    )?;

    // 3. Validate accepted successor relation and immutable _resumeSource lineage.
    let lineage = validate_accepted_successor_lineage(
        SuccessorLineageTarget {
            owner_user_id: req.owner_user_id,
            conversation_id: &req.conversation_id,
            turn_id: &req.turn_id,
            successor_attempt_id: &req.successor_attempt_id,
            successor_task_id: &req.successor_task_id,
        },
        &successor_attempt,
        &source_attempt,
        &current_turn,
    )?;

    // 4. Read source task event log and summarize committed tool & presentation prefixes.
    let source_events = read_all_task_events(client, &lineage.source_task_id)?;
    let mut source_summary = summarize_source_task_log(&source_events)?;

    // 5. Read and fail-closed validate the completed checkpoint archive.
    let archive_response = read_checkpoint_archive(
        client,
        req.owner_user_id,
        &req.conversation_id,
        &req.archive_id,
    )?;
    let turn_projection = current_turn.get("projection").and_then(Value::as_object);
    let rewound = lineage.successor_operation == "checkpoint_resume"
        && (successor_attempt["config"]["_attendedCheckpointRewind"] == true
            || turn_projection.is_some_and(|proj| {
                proj.get("content").and_then(Value::as_str) == Some("")
                    && proj.get("thinking").and_then(Value::as_str) == Some("")
                    && proj
                        .get("rolledBack")
                        .and_then(Value::as_array)
                        .and_then(|entries| entries.last())
                        .and_then(|entry| entry.get("attemptId"))
                        .and_then(Value::as_str)
                        == Some(lineage.source_attempt_id.as_str())
            }));
    if rewound {
        validate_attended_rewind(
            turn_projection.ok_or_else(|| {
                RecoveryError::new(
                    RecoveryRefusalCode::CheckpointPresentationMismatch,
                    "The successor has no Turn projection",
                )
            })?,
            &lineage,
            &source_summary,
        )?;
    }
    let rolled_back = turn_projection
        .and_then(|projection| projection.get("rolledBack"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let bg_command_injects = turn_projection
        .and_then(|projection| projection.get("_bgCommandInjects"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prior_proj_str = |key: &str| -> Option<String> {
        turn_projection
            .and_then(|projection| projection.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let prior_fallback_from = if rewound {
        None
    } else {
        prior_proj_str("fallbackFrom")
    };
    let prior_fallback_model = if rewound {
        None
    } else {
        prior_proj_str("fallbackModel")
    };
    let prior_fallback_kind = if rewound {
        None
    } else {
        prior_proj_str("fallbackKind")
    };
    let prior_fallback_reason = if rewound {
        None
    } else {
        prior_proj_str("fallbackReason")
    };
    let prior_activity_timeline = if rewound {
        None
    } else {
        turn_projection
            .and_then(|projection| projection.get("activityTimeline"))
            .filter(|v| v.is_object())
            .cloned()
    };
    let mut guidance = None;
    let mut pending_messages = None;
    if lineage.successor_operation == "answer_guidance" {
        let refused = || {
            RecoveryError::new(
                RecoveryRefusalCode::UncertainToolEffect,
                "The accepted answer does not match a single paid, pending source question",
            )
        };
        let receipt = &archive_response["archive"]["receipt"];
        let witness =
            tofu_contracts::pending_guidance::PendingGuidanceWitness::from_checkpoint(receipt)
                .ok_or_else(refused)?;
        let [answered] = current_turn["projection"]["toolRounds"]
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(refused)?
        else {
            return Err(refused());
        };
        let mut pending = answered.clone();
        pending["status"] = json!("awaiting_human");
        pending["toolContent"] = Value::Null;
        pending["guidanceAnswerCommandId"] = Value::Null;
        let pending = json!({"toolRounds":[pending]});
        if successor_attempt["config"]["_attendedLateGuidance"] != true
            || witness.anchor(&pending).as_ref() != Some(&successor_attempt["resumeAnchor"])
            || answered["status"] != "completed"
            || answered["guidanceAnswerAttemptId"] != lineage.successor_attempt_id
            || answered["guidanceAnswerCommandId"] != successor_attempt["commandId"]
            || !source_summary.settled_tools.is_empty()
        {
            return Err(refused());
        }
        let response = tofu_contracts::pending_guidance::requested_answer(
            &successor_attempt["config"]["_humanGuidanceAnswer"],
            true,
        )
        .filter(|response| answered["guidanceResponse"].as_str() == Some(*response))
        .ok_or_else(refused)?;
        let paid = witness
            .paid_round(&source_events)
            .ok_or_else(refused)?
            .clone();
        // The exact pending ask_human entered only the human-wait gate. Its
        // owner answer now supplies this result; other open intents still fail.
        let [effect] = source_summary.unsettled_entered_effects.as_slice() else {
            return Err(refused());
        };
        if effect.call_id != witness.tool_call_id
            || effect.operation_id != witness.operation_id
            || effect.tool_name != "ask_human"
        {
            return Err(refused());
        }
        source_summary.unsettled_entered_effects.clear();
        let tool_result = json!({
            "guidance_id": witness.guidance_id,
            "question": witness.question,
            "response": response,
        })
        .to_string();
        let result = Message::tool_result(&witness.tool_call_id, tool_result);
        let assistant = Message {
            retained_user_history: Vec::new(),
            images: Vec::new(),
            videos: Vec::new(),
            role: Role::Assistant,
            content: witness.assistant_content,
            tool_calls: vec![ToolCall {
                id: witness.tool_call_id,
                name: "ask_human".into(),
                arguments: witness.arguments,
            }],
            tool_call_id: None,
            reasoning_blocks: Vec::new(),
            cache_breakpoint: false,
            is_meta: false,
            steer_blocks: Vec::new(),
            ..Message::default()
        };
        pending_messages = Some([assistant, result]);
        guidance = Some(AdoptedGuidance {
            round: answered.clone(),
            paid_usage: paid,
        });
    }
    let expected_inherited_tool_rounds =
        read_expected_inherited_tool_rounds(client, &lineage, &source_attempt)?;
    let mut validated = validate_checkpoint_view_for_recovery(
        &lineage,
        &req.archive_id,
        &archive_response,
        &source_summary,
        if rewound { None } else { turn_projection },
        &req.expectations,
        rewound,
        expected_inherited_tool_rounds,
    )?;

    let adopted_tool_rounds = reconstruct_adopted_tool_rounds(
        &validated.messages,
        &validated.settled_tools,
        turn_projection,
    );
    let prior_usage = reconstruct_prior_usage(turn_projection, &source_events);
    let prior_timing = reconstruct_prior_timing(
        &current_turn,
        &source_attempt,
        &lineage,
        turn_projection,
        &adopted_tool_rounds,
        &prior_usage,
    );

    if let Some(messages) = pending_messages {
        validated.messages.extend(messages);
    }

    let projection_revision = current_turn
        .get("projectionRevision")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    Ok(AdoptedRecoveryView {
        lineage,
        claim: req.claim.clone(),
        archive_id: validated.archive_id,
        checkpoint_receipt: validated.receipt,
        messages: validated.messages,
        committed_content: if rewound {
            String::new()
        } else {
            validated.committed_content
        },
        committed_thinking: if rewound {
            String::new()
        } else {
            validated.committed_thinking
        },
        attempt_tool_rounds: validated.attempt_tool_rounds,
        settled_tools: validated.settled_tools,
        adopted_tool_rounds,
        announced_without_entry: validated.announced_without_entry,
        interrupted_effects: validated.interrupted_effects,
        source_events,
        guidance,
        rolled_back,
        bg_command_injects,
        prior_fallback_from,
        prior_fallback_model,
        prior_fallback_kind,
        prior_fallback_reason,
        prior_activity_timeline,
        prior_usage,
        prior_timing,
        projection_revision,
    })
}

fn positive_timestamp_ms(value: Option<&Value>) -> Option<u64> {
    let raw = value?;
    if let Some(ms) = raw.as_u64() {
        return (ms > 0).then_some(ms);
    }
    if let Some(ms) = raw.as_f64() {
        if ms.is_finite() && ms >= 1.0 && ms <= (u64::MAX as f64) {
            return Some(ms.round() as u64);
        }
    }
    None
}

/// Reconstruct cumulative Turn usage across all prior Attempts without
/// double-counting. Prefers the durable Turn projection when it already holds
/// at least as many rounds as the immediate source Attempt's task event log
/// (preserving multi-hop history, original request timestamps, frozen per-round
/// cost quotes, and `lastRoundUsage`), and falls back to `source_events` when
/// the projection lags or was omitted by a synthetic fixture.
pub(crate) fn reconstruct_prior_usage(
    turn_projection: Option<&Map<String, Value>>,
    source_events: &[Value],
) -> TurnUsageTotals {
    let proj_usage = turn_projection
        .map(TurnUsageTotals::from_projection)
        .unwrap_or_default();
    let event_usage = TurnUsageTotals::from_round_usage_events(source_events);
    if proj_usage.has_any_rounds() && proj_usage.rounds >= event_usage.rounds {
        proj_usage
    } else if event_usage.has_any_rounds() {
        event_usage
    } else {
        proj_usage
    }
}

/// Reconstruct Turn-level timing origin and prior trace history across one or
/// more resume hops (including hard-killed prior Attempts that never emitted a
/// terminal `timingTrace`).
pub(crate) fn reconstruct_prior_timing(
    current_turn: &Value,
    source_attempt: &Value,
    lineage: &AcceptedRecoveryLineage,
    turn_projection: Option<&Map<String, Value>>,
    adopted_tool_rounds: &[Value],
    prior_usage: &TurnUsageTotals,
) -> RecoveredTimingHistory {
    let prior_trace = turn_projection
        .and_then(|proj| proj.get("timingTrace"))
        .and_then(Value::as_object);
    let from_prior_trace = prior_trace.and_then(|t| positive_timestamp_ms(t.get("tStart")));
    let source_started = positive_timestamp_ms(source_attempt.get("startedAt"));
    let source_created = positive_timestamp_ms(source_attempt.get("createdAt"));
    let from_first_attempt = (!lineage.source_inherits_working_view)
        .then_some(source_started)
        .flatten();
    let from_turn_created = positive_timestamp_ms(current_turn.get("createdAt"));
    let from_earliest_evidence = prior_usage
        .api_rounds
        .iter()
        .filter_map(|row| positive_timestamp_ms(row.get("requestTimestampMs")))
        .chain(
            adopted_tool_rounds
                .iter()
                .filter_map(|row| positive_timestamp_ms(row.get("tStart"))),
        )
        .chain(source_started)
        .chain(source_created)
        .min();

    let mut turn_started_at_ms = from_prior_trace
        .or(from_first_attempt)
        .or(from_turn_created)
        .or(from_earliest_evidence);
    if let (Some(current), Some(earliest)) = (turn_started_at_ms, from_earliest_evidence) {
        // Guard against any missing/later createdAt by never starting after observed prior work.
        if from_prior_trace.is_none() && from_first_attempt.is_none() {
            turn_started_at_ms = Some(current.min(earliest));
        }
    }

    let mut history = RecoveredTimingHistory {
        turn_started_at_ms,
        ..Default::default()
    };

    if let Some(trace) = prior_trace {
        history.prior_t_end_ms = positive_timestamp_ms(trace.get("tEnd"));
        if let Some(summary) = trace.get("summary").and_then(Value::as_object) {
            history.prior_admission_wait_ms = summary
                .get("admissionWaitMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            history.prior_retry_wait_ms = summary
                .get("retryWaitMs")
                .or_else(|| summary.get("waitMs"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            history.prior_compaction_ms = summary
                .get("compactionMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            history.prior_approval_wait_ms = summary
                .get("approvalWaitMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            history.prior_orchestration_ms = summary
                .get("orchestrationMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            history.prior_startup_ms = summary
                .get("startupMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            history.prior_ttft_ms = summary
                .get("ttftMs")
                .and_then(Value::as_u64)
                .filter(|&ms| ms > 0);
        }
        if let Some(spans) = trace.get("spans").and_then(Value::as_array) {
            let mut seen_ids = BTreeSet::new();
            for span in spans {
                let Some(obj) = span.as_object() else {
                    continue;
                };
                if str_field(obj, "kind") != Some("compaction") {
                    continue;
                }
                let span_id = str_field(obj, "spanId").unwrap_or("").to_owned();
                if span_id.is_empty() || seen_ids.insert(span_id) {
                    history.prior_spans.push(span.clone());
                }
            }
        }
        if let Some(gaps) = trace.get("gaps").and_then(Value::as_array) {
            for gap in gaps {
                let Some(obj) = gap.as_object() else {
                    continue;
                };
                if let (Some(s), Some(e)) = (
                    positive_timestamp_ms(obj.get("tStart")),
                    positive_timestamp_ms(obj.get("tEnd")),
                ) {
                    if e > s {
                        history.prior_gaps.push(json!({"tStart": s, "tEnd": e}));
                    }
                }
            }
        }
    } else if !lineage.source_inherits_working_view {
        if let (Some(created), Some(started)) = (source_created, source_started) {
            history.prior_admission_wait_ms = started.saturating_sub(created);
        }
    }

    history
}

/// Reconstruct rich `projection.toolRounds` rows for every verified tool call
/// in the adopted checkpoint transcript, preserving persisted metadata
/// (`toolArgs`, `query`, `results`, `tStart`, `tEnd`, `roundNum`, `llmRound`,
/// `attemptId`, `taskId`) across both single-hop and multi-hop resumes.
fn reconstruct_adopted_tool_rounds(
    messages: &[Message],
    settled_tools: &[SettledToolEvidence],
    turn_projection: Option<&Map<String, Value>>,
) -> Vec<Value> {
    use std::collections::VecDeque;

    let mut existing_by_call_id: HashMap<String, VecDeque<Value>> = HashMap::new();
    if let Some(rounds) = turn_projection
        .and_then(|proj| proj.get("toolRounds"))
        .and_then(Value::as_array)
    {
        for row in rounds {
            if row
                .get("_providerAttemptDiscarded")
                .and_then(Value::as_bool)
                == Some(true)
            {
                continue;
            }
            if let Some(call_id) = row
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                existing_by_call_id
                    .entry(call_id.to_owned())
                    .or_default()
                    .push_back(row.clone());
            }
        }
    }
    let settled_error_by_id: HashMap<&str, bool> = settled_tools
        .iter()
        .map(|tool| (tool.call_id.as_str(), tool.is_error))
        .collect();
    let mut call_args_by_id: HashMap<&str, &str> = HashMap::new();
    for msg in messages {
        if msg.role == Role::Assistant {
            for call in &msg.tool_calls {
                if !call.id.is_empty() {
                    call_args_by_id.insert(call.id.as_str(), call.arguments.as_str());
                }
            }
        }
    }

    let post_pairs = extract_post_tool_pairs(messages);
    post_pairs
        .into_iter()
        .map(|(call_id, tool_name, result_text)| {
            let fallback_status =
                if settled_error_by_id.get(call_id.as_str()).copied() == Some(true) {
                    "error"
                } else {
                    "done"
                };
            if let Some(mut existing) = existing_by_call_id
                .get_mut(&call_id)
                .and_then(VecDeque::pop_front)
            {
                if let Some(obj) = existing.as_object_mut() {
                    obj.entry("toolCallId".to_owned())
                        .or_insert_with(|| json!(call_id));
                    obj.entry("toolName".to_owned())
                        .or_insert_with(|| json!(tool_name));
                    if !obj.get("toolContent").is_some_and(Value::is_string) {
                        obj.insert("toolContent".to_owned(), json!(result_text));
                    }
                    if !matches!(
                        obj.get("status").and_then(Value::as_str),
                        Some("done" | "completed" | "error")
                    ) {
                        obj.insert("status".to_owned(), json!(fallback_status));
                    }
                    if !obj.contains_key("toolArgs") {
                        if let Some(args) = call_args_by_id.get(call_id.as_str()) {
                            if !args.is_empty() {
                                obj.insert("toolArgs".to_owned(), json!(args));
                            }
                        }
                    }
                }
                existing
            } else {
                let mut row = Map::new();
                row.insert("toolCallId".to_owned(), json!(call_id));
                row.insert("toolName".to_owned(), json!(tool_name));
                if let Some(args) = call_args_by_id.get(call_id.as_str()) {
                    if !args.is_empty() {
                        row.insert("toolArgs".to_owned(), json!(args));
                    }
                }
                row.insert("toolContent".to_owned(), json!(result_text));
                row.insert("status".to_owned(), json!(fallback_status));
                Value::Object(row)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::checkpoint::message_json;
    use serde_json::json;

    fn sample_lineage() -> AcceptedRecoveryLineage {
        AcceptedRecoveryLineage {
            owner_user_id: 7,
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            successor_attempt_id: "att-2".into(),
            successor_task_id: "conversation-attempt:att-2".into(),
            successor_operation: "continue".into(),
            source_attempt_id: "att-1".into(),
            source_task_id: "task-1".into(),
            source_status: "interrupted".into(),
            source_cause: "server_restart".into(),
            source_inherits_working_view: false,
        }
    }

    /// The same source Attempt, but one that itself resumed from a checkpoint
    /// (`_resumeSource` present): its view began with its predecessor's rounds
    /// and prose, which its own task log never recorded.
    fn resumed_lineage() -> AcceptedRecoveryLineage {
        AcceptedRecoveryLineage {
            source_inherits_working_view: true,
            ..sample_lineage()
        }
    }

    /// Task log of a resumed source: two tool rounds of its own plus the prose it
    /// streamed itself. `trailing` adds prose streamed after its last boundary.
    fn resumed_source_events(trailing: bool) -> Vec<Value> {
        let mut rows = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "delta", "content": "Own prose. "}}),
            json!({"sequence": 3, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "write_file", "toolContent": "OWN-21", "isError": false}}),
            json!({"sequence": 4, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
            json!({"sequence": 5, "event": {"type": "round_start", "roundNum": 2}}),
            json!({"sequence": 6, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "c22", "toolName": "read_file", "toolContent": "OWN-22", "isError": false}}),
            json!({"sequence": 7, "event": {"type": "round_end", "roundNum": 2, "reason": "tool_calls"}}),
        ];
        if trailing {
            rows.push(
                json!({"sequence": 8, "event": {"type": "delta", "content": "Trailing prose. "}}),
            );
        }
        rows
    }

    /// Checkpoint view of [`resumed_source_events`]: the two rounds its
    /// predecessor committed, then the two rounds the source settled itself.
    /// `own_tail` is the view's claim about those own rounds.
    fn resumed_source_archive(execution_content: &str, own_tail: [(&str, &str, &str); 2]) -> Value {
        let assistant_call = |id: &str, name: &str| {
            let mut assistant = Message::text(Role::Assistant, "");
            assistant.tool_calls.push(ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: "{}".into(),
            });
            assistant
        };
        json!({
            "archive": {
                "id": "arch-1",
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": 4,
                        "executionDigest": resume_execution_digest(execution_content, ""),
                    }
                }
            },
            "postMessages": [
                message_json(&Message::text(Role::User, "write")),
                message_json(&assistant_call("c11", "write_file")),
                message_json(&Message::tool_result("c11", "INHERITED-11")),
                message_json(&assistant_call("c12", "read_file")),
                message_json(&Message::tool_result("c12", "INHERITED-12")),
                message_json(&assistant_call(own_tail[0].0, own_tail[0].1)),
                message_json(&Message::tool_result(own_tail[0].0, own_tail[0].2)),
                message_json(&assistant_call(own_tail[1].0, own_tail[1].1)),
                message_json(&Message::tool_result(own_tail[1].0, own_tail[1].2)),
            ]
        })
    }

    fn strict_expectations() -> CheckpointPolicyExpectations {
        CheckpointPolicyExpectations {
            forbid_uncertain_effects: true,
            ..Default::default()
        }
    }

    fn sample_source_events() -> Vec<Value> {
        vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "delta", "content": "Writing. "}}),
            json!({"sequence": 3, "event": {"type": "tool_start", "roundNum": 1, "toolName": "write_file", "query": "{}"}}),
            json!({"sequence": 4, "event": {"type": "delta_reset", "roundNum": 1}}),
            json!({"sequence": 5, "event": {"type": "tool_effect", "roundNum": 1, "toolCallId": "c1", "toolName": "write_file", "executionEffect": {"operationId": "op-1", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
            json!({"sequence": 6, "event": {"type": "tool_effect", "roundNum": 1, "toolCallId": "c1", "toolName": "write_file", "executionEffect": {"operationId": "op-1", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "WROTE", "isError": false}}),
            json!({"sequence": 7, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c1", "toolName": "write_file", "toolContent": "WROTE", "isError": false}}),
            json!({"sequence": 8, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        ]
    }

    fn sample_archive(content: &str, tool_result: &str) -> Value {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: "{}".into(),
        });
        json!({
            "archive": {
                "id": "arch-1",
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": 1,
                        "executionDigest": resume_execution_digest(content, ""),
                        "policyDigest": "policy-abc",
                        "historyDigest": "history-xyz",
                    }
                }
            },
            "postMessages": [
                message_json(&Message::text(Role::User, "write")),
                message_json(&assistant),
                message_json(&Message::tool_result("c1", tool_result)),
            ]
        })
    }

    #[test]
    fn valid_checkpoint_and_lineage_pass_fail_closed_validation() {
        let lineage = sample_lineage();
        let summary = summarize_source_task_log(&sample_source_events()).unwrap();
        let archive = sample_archive("", "WROTE");
        let expectations = CheckpointPolicyExpectations {
            policy_digest: Some("policy-abc".into()),
            history_digest: Some("history-xyz".into()),
            tool_prefix_digest: None,
            forbid_uncertain_effects: true,
        };
        let validated =
            validate_checkpoint_view(&lineage, "arch-1", &archive, &summary, None, &expectations)
                .unwrap();
        assert_eq!(validated.tool_round_count, 1);
        assert_eq!(validated.messages.len(), 3);
        assert_eq!(validated.settled_tools.len(), 1);
        assert_eq!(validated.committed_content, "");
    }

    #[test]
    fn rewound_checkpoint_revalidates_archived_boundary_and_source_draft() {
        let lineage = sample_lineage();
        let mut events = sample_source_events();
        events.extend([
            json!({"type":"round_start","roundNum":2}),
            json!({"type":"delta","content":"Draft after checkpoint","thinking":"unfinished reasoning"}),
            json!({"type":"round_end","roundNum":2,"reason":"complete"}),
        ]);
        let summary = summarize_source_task_log(&events).unwrap();
        let rolled = json!({"content":"","thinking":"","rolledBack":[{
            "attemptId":"att-1","content":"Draft after checkpoint","thinking":"unfinished reasoning",
        }]});
        validate_attended_rewind(rolled.as_object().unwrap(), &lineage, &summary).unwrap();
        for change in ["different text", ""] {
            let mut wrong = rolled.clone();
            wrong["rolledBack"][0]["content"] = json!(change);
            assert_eq!(
                validate_attended_rewind(wrong.as_object().unwrap(), &lineage, &summary)
                    .unwrap_err()
                    .code,
                RecoveryRefusalCode::CheckpointPresentationMismatch
            );
        }
        let mut wrong_source = rolled.clone();
        wrong_source["rolledBack"][0]["attemptId"] = json!("another-attempt");
        assert!(
            validate_attended_rewind(wrong_source.as_object().unwrap(), &lineage, &summary)
                .is_err()
        );
        let expectations = CheckpointPolicyExpectations {
            policy_digest: Some("policy-abc".into()),
            history_digest: Some("history-xyz".into()),
            tool_prefix_digest: None,
            forbid_uncertain_effects: true,
        };
        assert_eq!(
            validate_checkpoint_view_for_recovery(
                &lineage,
                "arch-1",
                &sample_archive("", "WROTE"),
                &summary,
                None,
                &expectations,
                true,
                None,
            )
            .unwrap()
            .tool_round_count,
            1
        );
        assert_eq!(
            validate_checkpoint_view_for_recovery(
                &lineage,
                "arch-1",
                &sample_archive("Draft after checkpoint", "WROTE"),
                &summary,
                None,
                &expectations,
                true,
                None,
            )
            .unwrap_err()
            .code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );

        // Multi-hop rewound checkpoint: source inherited 1 tool round from its
        // predecessor and committed 1 own tool round (total=2, attempt_tool_rounds=1).
        let mut multi_hop = lineage.clone();
        multi_hop.source_inherits_working_view = true;
        let multi_archive = checkpoint_archive_with_pairs(
            "arch-multi",
            "att-1",
            "",
            "",
            &[
                ("c-prev", "read_file", "OLD"),
                ("c1", "write_file", "WROTE"),
            ],
        );
        let multi_validated = validate_checkpoint_view_for_recovery(
            &multi_hop,
            "arch-multi",
            &multi_archive,
            &summary,
            None,
            &CheckpointPolicyExpectations::default(),
            true,
            Some(1),
        )
        .expect("multi-hop rewound checkpoint with verified inherited prefix must validate");
        assert_eq!(multi_validated.tool_round_count, 2);
        assert_eq!(multi_validated.attempt_tool_rounds, 1);

        // Single-hop (source_inherits_working_view == false) MUST still reject extra rounds.
        assert_eq!(
            validate_checkpoint_view_for_recovery(
                &lineage,
                "arch-multi",
                &multi_archive,
                &summary,
                None,
                &CheckpointPolicyExpectations::default(),
                true,
                None,
            )
            .unwrap_err()
            .code,
            RecoveryRefusalCode::CheckpointToolPrefixMismatch
        );
    }

    #[test]
    fn tampered_checkpoint_fields_fail_closed_with_exact_refusal_codes() {
        let lineage = sample_lineage();
        let summary = summarize_source_task_log(&sample_source_events()).unwrap();
        let expectations = CheckpointPolicyExpectations {
            policy_digest: Some("policy-abc".into()),
            history_digest: Some("history-xyz".into()),
            tool_prefix_digest: None,
            forbid_uncertain_effects: true,
        };

        // Tampered tool output
        let err = validate_checkpoint_view(
            &lineage,
            "arch-1",
            &sample_archive("", "TAMPERED"),
            &summary,
            None,
            &expectations,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

        // Tampered executionDigest (presentation mismatch)
        let err = validate_checkpoint_view(
            &lineage,
            "arch-1",
            &sample_archive("forged prose", "WROTE"),
            &summary,
            None,
            &expectations,
        )
        .unwrap_err();
        assert_eq!(
            err.code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );

        // Policy digest mismatch
        let mut wrong_policy = expectations.clone();
        wrong_policy.policy_digest = Some("policy-other".into());
        let err = validate_checkpoint_view(
            &lineage,
            "arch-1",
            &sample_archive("", "WROTE"),
            &summary,
            None,
            &wrong_policy,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointPolicyMismatch);

        // History digest mismatch
        let mut wrong_history = expectations.clone();
        wrong_history.history_digest = Some("history-other".into());
        let err = validate_checkpoint_view(
            &lineage,
            "arch-1",
            &sample_archive("", "WROTE"),
            &summary,
            None,
            &wrong_history,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointHistoryMismatch);

        // Pending / uncompleted archive
        let mut pending = sample_archive("", "WROTE");
        pending["archive"]["resultStatus"] = json!("pending");
        let err =
            validate_checkpoint_view(&lineage, "arch-1", &pending, &summary, None, &expectations)
                .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointNotCompleted);

        // Open tool batch in postMessages
        let mut open = sample_archive("", "WROTE");
        open["postMessages"].as_array_mut().unwrap().pop();
        let err =
            validate_checkpoint_view(&lineage, "arch-1", &open, &summary, None, &expectations)
                .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointBoundaryInvalid);
    }

    /// The source Attempt of a crash/restart recovery: one mutating call entered
    /// its handler and the restart destroyed the process before it returned.
    fn restart_interrupted_source_events(call_id: &str, op_id: &str) -> Vec<Value> {
        vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": call_id, "toolName": "run_command", "query": "$ ./deploy", "toolArgs": "{\"command\":\"./deploy\"}", "tStart": 1_700_000_000_000.0f64}}),
            json!({"sequence": 3, "event": {"type": "tool_effect", "roundNum": 1, "toolCallId": call_id, "toolName": "run_command", "executionEffect": {"operationId": op_id, "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
        ]
    }

    fn empty_tool_checkpoint() -> Value {
        json!({
            "archive": {
                "id": "arch-0",
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": 0,
                        "executionDigest": resume_execution_digest("", ""),
                    }
                }
            },
            "postMessages": [message_json(&Message::text(Role::User, "write"))]
        })
    }

    fn uncertain_expectations() -> CheckpointPolicyExpectations {
        CheckpointPolicyExpectations {
            forbid_uncertain_effects: true,
            ..Default::default()
        }
    }

    /// The incident: a worker's mutating call was killed by a restart. Its
    /// committed work must continue, the killed call must settle `unknown`
    /// under the named restart, and the attempt must not settle `failed`.
    #[test]
    fn restart_interrupted_mutating_effect_settles_unknown_and_keeps_committed_work() {
        for (cause, label) in [
            ("planned_restart", "planned restart"),
            ("server_restart", "server restart"),
        ] {
            let mut lineage = sample_lineage();
            lineage.source_cause = cause.into();
            let summary =
                summarize_source_task_log(&restart_interrupted_source_events("call-7", "op-7"))
                    .unwrap();
            assert_eq!(summary.unsettled_entered_effects.len(), 1);

            let validated = validate_checkpoint_view(
                &lineage,
                "arch-0",
                &empty_tool_checkpoint(),
                &summary,
                None,
                &uncertain_expectations(),
            )
            .unwrap_or_else(|err| panic!("{cause} must be attributable, refused: {err:?}"));

            // The killed call is settled `unknown` under the cause that cut it,
            // with the durable identity the source committed before entry.
            assert_eq!(validated.interrupted_effects.len(), 1);
            let interrupted = &validated.interrupted_effects[0];
            assert_eq!(interrupted.call_id, "call-7");
            assert_eq!(interrupted.tool_name, "run_command");
            assert_eq!(interrupted.operation_id, "op-7");
            assert_eq!(interrupted.cause, cause);
            assert_eq!(interrupted.arguments, "{\"command\":\"./deploy\"}");
            assert_eq!(interrupted.started_at_ms, Some(1_700_000_000_000));

            let receipt: Value = serde_json::from_str(&interrupted.receipt()).unwrap();
            assert_eq!(receipt["code"], json!("tool_effect_unknown"));
            assert_eq!(receipt["status"], json!("error"));
            assert_eq!(receipt["cause"], json!(cause));
            assert_eq!(receipt["operationId"], json!("op-7"));
            assert_eq!(receipt["retryable"], json!(false));
            let message = receipt["message"].as_str().unwrap();
            assert!(message.contains(label), "{message}");
            assert!(message.contains("run_command"), "{message}");
            assert!(message.contains("unknown"), "{message}");

            // The committed presentation still continues: nothing was discarded.
            assert_eq!(validated.messages.len(), 1);
            assert!(validated.settled_tools.is_empty());
        }
    }

    /// Only a restart and a durably identified effect are attributable. A
    /// person's stop, or an effect with no durable identity, stays a refusal:
    /// there the outcome is genuinely unknown and must be reported as such.
    #[test]
    fn unattributed_or_traceless_mutating_effect_still_fails_closed() {
        // (a) no restart names the interruption
        let mut stopped = sample_lineage();
        stopped.source_cause = "user_abort".into();
        let summary =
            summarize_source_task_log(&restart_interrupted_source_events("call-7", "op-7"))
                .unwrap();
        let err = validate_checkpoint_view(
            &stopped,
            "arch-0",
            &empty_tool_checkpoint(),
            &summary,
            None,
            &uncertain_expectations(),
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::UncertainToolEffect);
        assert!(
            err.detail.contains("no restart names this interruption"),
            "{err:?}"
        );

        // (b) a restart, but the effect carries no durable call/operation identity
        let lineage = sample_lineage();
        let summary =
            summarize_source_task_log(&restart_interrupted_source_events("call-8", "")).unwrap();
        assert_eq!(summary.unsettled_entered_effects.len(), 1);
        let err = validate_checkpoint_view(
            &lineage,
            "arch-0",
            &empty_tool_checkpoint(),
            &summary,
            None,
            &uncertain_expectations(),
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::UncertainToolEffect);
        assert!(
            err.detail.contains("no durable call/operation identity"),
            "{err:?}"
        );
    }

    /// The attribution itself: the receipt never claims the effect landed and
    /// never claims it did not.
    #[test]
    fn interrupted_effect_receipt_names_the_cause_and_never_claims_success() {
        let effect = InterruptedEffect {
            call_id: "call-9".into(),
            tool_name: "write_file".into(),
            operation_id: "op-9".into(),
            cause: "planned_restart".into(),
            arguments: "{\"path\":\"a.txt\"}".into(),
            started_at_ms: None,
        };
        let receipt: Value = serde_json::from_str(&effect.receipt()).unwrap();
        assert_eq!(receipt["code"], json!("tool_effect_unknown"));
        assert_eq!(receipt["nextAction"], json!("verify_effect_before_retry"));
        assert!(!receipt.as_object().unwrap().contains_key("isError"));

        let event = effect.settlement_event(3);
        assert_eq!(event["executionEffect"]["state"], json!("unknown"));
        assert_eq!(event["executionEffect"]["operationId"], json!("op-9"));
        assert_eq!(event["isError"], json!(true));
        assert_eq!(event["roundNum"], json!(3));
        assert_eq!(event["toolArgs"], json!("{\"path\":\"a.txt\"}"));
        // A traceless start time is simply absent, never invented.
        assert!(receipt["message"].as_str().unwrap().contains("write_file"));
    }

    /// Settlement writes the unknown down: one durable row, one transcript
    /// pair that keeps the resumed view a protocol-valid boundary, and a
    /// refusal when the row cannot be committed.
    #[test]
    fn settled_interrupted_effect_is_durable_and_keeps_the_transcript_boundary() {
        use crate::engine::memory_store::{MemoryStore, OP_TOOL_SETTLEMENT};

        let store = MemoryStore::new();
        let effect = InterruptedEffect {
            call_id: "call-7".into(),
            tool_name: "write_file".into(),
            operation_id: "op-7".into(),
            cause: "server_restart".into(),
            arguments: "{\"path\":\"a.txt\"}".into(),
            started_at_ms: Some(1_700_000_000_000),
        };
        let round = interrupted_round(&json!({"resumeWitness": {"toolRoundCount": 1}}));
        assert_eq!(round, 2);
        let mut transcript = vec![Message::text(Role::User, "finish the migration")];
        settle_interrupted_effects(
            &store,
            std::slice::from_ref(&effect),
            round,
            &mut transcript,
        )
        .unwrap();

        let settlements = store.settlements();
        assert_eq!(settlements.len(), 1, "{settlements:?}");
        assert_eq!(settlements[0]["type"], json!("tool_effect"));
        assert_eq!(settlements[0]["executionEffect"]["state"], json!("unknown"));
        assert_eq!(
            settlements[0]["executionEffect"]["recovery"],
            json!("reconcile")
        );
        assert_eq!(settlements[0]["roundNum"], json!(2));
        assert_eq!(settlements[0]["toolCallId"], json!("call-7"));
        assert_eq!(settlements[0]["toolArgs"], json!("{\"path\":\"a.txt\"}"));
        assert_eq!(settlements[0]["isError"], json!(true));

        assert_eq!(transcript.len(), 3, "{transcript:?}");
        assert_eq!(transcript[1].role, Role::Assistant);
        assert_eq!(transcript[1].tool_calls[0].id, "call-7");
        assert_eq!(transcript[2].role, Role::Tool);
        assert_eq!(transcript[2].tool_call_id.as_deref(), Some("call-7"));
        assert_eq!(transcript[2].content, settlements[0]["toolContent"]);
        assert!(
            is_protocol_valid_boundary(&transcript),
            "the receipt pair must close its batch so a checkpoint can save: {transcript:?}"
        );

        // A refused settlement write must not append a receipt it did not durably record.
        store.fail_next(
            OP_TOOL_SETTLEMENT,
            1,
            crate::engine::ports::StoreError {
                code: "storage_unavailable".into(),
                message: "settlement write refused".into(),
                transient: false,
                not_dispatched: false,
            },
        );
        let mut unrecorded = vec![Message::text(Role::User, "finish the migration")];
        let refused = settle_interrupted_effects(
            &store,
            std::slice::from_ref(&effect),
            round,
            &mut unrecorded,
        )
        .unwrap_err();
        assert_eq!(refused.code, RecoveryRefusalCode::UncertainToolEffect);
        assert!(
            refused.detail.contains("call-7"),
            "the refusal names the effect: {}",
            refused.detail
        );
        assert_eq!(unrecorded.len(), 1, "{unrecorded:?}");
    }

    #[test]
    fn lineage_refuses_active_source_forged_resume_source_and_superseded_turn() {
        let succ = json!({
            "attemptId": "att-2",
            "taskId": "conversation-attempt:att-2",
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "operation": "continue",
            "status": "running",
            "config": {
                "_resumeSource": {
                    "attemptId": "att-1",
                    "taskId": "task-1",
                    "status": "interrupted",
                    "cause": "server_restart",
                }
            }
        });
        let src_retired = json!({
            "attemptId": "att-1",
            "taskId": "task-1",
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "status": "interrupted",
        });
        let turn_ok = json!({
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "currentAttemptId": "att-2",
            "status": "running",
        });

        let target = SuccessorLineageTarget {
            owner_user_id: 7,
            conversation_id: "conv-1",
            turn_id: "turn-1",
            successor_attempt_id: "att-2",
            successor_task_id: "conversation-attempt:att-2",
        };

        // Happy path
        let lineage = validate_accepted_successor_lineage(target, &succ, &src_retired, &turn_ok)
            .expect("valid retired source and matching successor must pass lineage validation");
        assert_eq!(lineage.source_attempt_id, "att-1");

        // Active source refused
        let mut src_running = src_retired.clone();
        src_running["status"] = json!("running");
        let err =
            validate_accepted_successor_lineage(target, &succ, &src_running, &turn_ok).unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::SourceAttemptStillActive);

        // Superseded turn refused
        let mut turn_superseded = turn_ok.clone();
        turn_superseded["currentAttemptId"] = json!("att-3");
        let err =
            validate_accepted_successor_lineage(target, &succ, &src_retired, &turn_superseded)
                .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::SuccessorSuperseded);

        // Missing _resumeSource refused
        let mut succ_no_source = succ.clone();
        succ_no_source["config"] = json!({});
        let err =
            validate_accepted_successor_lineage(target, &succ_no_source, &src_retired, &turn_ok)
                .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::SuccessorLineageMismatch);
    }

    #[test]
    fn checkpoint_validation_ignores_gateway_child_events_and_orders_mixed_round_by_tool_start() {
        // Reproduces Global Router turn 5484363b: one round declares
        // `[search_tools (ReadOnly), execute (Mutating)]`; inside `execute`, a
        // gateway child `report_to_user` (`...__gw_8700000_0`) emits
        // `tool_start(parentToolCallId)`, `tool_effect` (even without
        // `parentToolCallId`, matching already-persisted logs), and
        // `tool_complete(parentToolCallId)`, AND `execute`'s direct
        // `tool_effect(returned)` commits before `search_tools`'s buffered
        // `tool_complete`.
        let lineage = sample_lineage();
        let events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "call_search", "toolName": "search_tools", "toolArgs": "{}"}}),
            json!({"sequence": 3, "event": {"type": "tool_start", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "toolArgs": "{}"}}),
            json!({"sequence": 4, "event": {"type": "tool_effect", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "executionEffect": {"operationId": "op-exec", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
            json!({"sequence": 5, "event": {"type": "tool_start", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "report_to_user", "toolArgs": "{}"}}),
            json!({"sequence": 6, "event": {"type": "tool_effect", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "toolName": "report_to_user", "executionEffect": {"operationId": "op-child", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
            json!({"sequence": 7, "event": {"type": "tool_effect", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "toolName": "report_to_user", "executionEffect": {"operationId": "op-child", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "Refused", "isError": true}}),
            json!({"sequence": 8, "event": {"type": "tool_complete", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "report_to_user", "toolContent": "Refused", "isError": true}}),
            // Outer `execute` commits `tool_effect` before `search_tools`'s buffered `tool_complete`.
            json!({"sequence": 9, "event": {"type": "tool_effect", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "executionEffect": {"operationId": "op-exec", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "EXEC_OUT", "isError": false}}),
            json!({"sequence": 10, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "call_search", "toolName": "search_tools", "toolContent": "SEARCH_OUT", "isError": false}}),
            json!({"sequence": 11, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "call_exec", "toolName": "execute", "toolContent": "EXEC_OUT", "isError": false}}),
            json!({"sequence": 12, "event": {"type": "round_end", "roundNum": 2}}),
        ];

        let summary = summarize_source_task_log(&events).unwrap();
        assert_eq!(summary.settled_tools.len(), 2);
        assert_eq!(summary.settled_tools[0].call_id, "call_search");
        assert_eq!(summary.settled_tools[1].call_id, "call_exec");
        assert!(summary.unsettled_entered_effects.is_empty());

        let archive = json!({
            "archive": {
                "archiveId": "arch-gw",
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": 2,
                        "executionDigest": resume_execution_digest("", ""),
                    }
                }
            },
            "postMessages": [
                {"role": "user", "content": "check status"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {"id": "call_search", "type": "function", "function": {"name": "search_tools", "arguments": "{}"}},
                        {"id": "call_exec", "type": "function", "function": {"name": "execute", "arguments": "{}"}}
                    ]
                },
                {"role": "tool", "tool_call_id": "call_search", "content": "SEARCH_OUT"},
                {"role": "tool", "tool_call_id": "call_exec", "content": "EXEC_OUT"}
            ]
        });
        let expectations = CheckpointPolicyExpectations {
            policy_digest: None,
            history_digest: None,
            tool_prefix_digest: None,
            forbid_uncertain_effects: true,
        };
        let validated = validate_checkpoint_view(
            &lineage,
            "arch-gw",
            &archive,
            &summary,
            None,
            &expectations,
        )
        .expect(
            "gateway children and within-round read-only/mutating settlement order must validate",
        );
        assert_eq!(validated.tool_round_count, 2);
        assert!(validated.interrupted_effects.is_empty());
    }

    #[test]
    fn checkpoint_validation_still_rejects_cross_round_swap_and_attributes_cut_gateway_child() {
        // Negative control 1: swapping tool order across two distinct rounds must fail closed.
        let lineage = sample_lineage();
        let two_rounds = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "toolArgs": "{}"}}),
            json!({"sequence": 3, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "toolContent": "A", "isError": false}}),
            json!({"sequence": 4, "event": {"type": "round_end", "roundNum": 1}}),
            json!({"sequence": 5, "event": {"type": "round_start", "roundNum": 2}}),
            json!({"sequence": 6, "event": {"type": "tool_start", "roundNum": 2, "toolCallId": "c2", "toolName": "run_command", "toolArgs": "{}"}}),
            json!({"sequence": 7, "event": {"type": "tool_effect", "roundNum": 2, "toolCallId": "c2", "toolName": "run_command", "executionEffect": {"operationId": "op2", "state": "returned", "recovery": "reconcile", "scope": "attempt"}, "toolContent": "B", "isError": false}}),
            json!({"sequence": 8, "event": {"type": "round_end", "roundNum": 2}}),
        ];
        let summary = summarize_source_task_log(&two_rounds).unwrap();
        let swapped_archive = json!({
            "archive": {
                "archiveId": "arch-swap",
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": 2,
                        "executionDigest": resume_execution_digest("", ""),
                    }
                }
            },
            "postMessages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "c2", "type": "function", "function": {"name": "run_command", "arguments": "{}"}},
                    {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c2", "content": "B"},
                {"role": "tool", "tool_call_id": "c1", "content": "A"}
            ]
        });
        let expectations = CheckpointPolicyExpectations {
            policy_digest: None,
            history_digest: None,
            tool_prefix_digest: None,
            forbid_uncertain_effects: true,
        };
        let err = validate_checkpoint_view(
            &lineage,
            "arch-swap",
            &swapped_archive,
            &summary,
            None,
            &expectations,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

        // Negative control 2: a gateway child mutating effect cut mid-flight by
        // `server_restart` is still preserved in `unsettled_entered_effects` and
        // attributed on resume (and refused on a non-restart stop).
        let cut_child = vec![
            json!({"sequence": 1, "event": {"type": "tool_start", "roundNum": 1, "toolCallId": "call_exec", "toolName": "execute", "toolArgs": "{}"}}),
            json!({"sequence": 2, "event": {"type": "tool_start", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "write_file", "toolArgs": "{\"path\":\"a.txt\"}"}}),
            json!({"sequence": 3, "event": {"type": "tool_effect", "roundNum": 8700000, "toolCallId": "call_exec__gw_8700000_0", "parentToolCallId": "call_exec", "toolName": "write_file", "executionEffect": {"operationId": "op-child-cut", "state": "entered", "recovery": "reconcile", "scope": "attempt"}}}),
        ];
        let cut_summary = summarize_source_task_log(&cut_child).unwrap();
        assert!(cut_summary.settled_tools.is_empty());
        assert_eq!(cut_summary.unsettled_entered_effects.len(), 1);
        assert_eq!(
            cut_summary.unsettled_entered_effects[0].call_id,
            "call_exec__gw_8700000_0"
        );
        assert_eq!(
            cut_summary.unsettled_entered_effects[0].arguments,
            "{\"path\":\"a.txt\"}"
        );
    }

    #[test]
    fn resumed_source_adopts_the_checkpoint_that_carries_its_inherited_rounds() {
        let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
        assert_eq!(summary.settled_tools.len(), 2);
        assert_eq!(summary.committed_content, "Own prose. ");
        let projection = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});
        let validated = validate_checkpoint_view(
            &resumed_lineage(),
            "arch-1",
            &resumed_source_archive(
                "Inherited prose. Own prose. ",
                [
                    ("c21", "write_file", "OWN-21"),
                    ("c22", "read_file", "OWN-22"),
                ],
            ),
            &summary,
            projection.as_object(),
            &strict_expectations(),
        )
        .expect("a resumed Attempt must be adoptable once its own rounds match its own log");

        // The view keeps every inherited round; the settlements stay attempt-scoped.
        assert_eq!(validated.tool_round_count, 4);
        assert_eq!(validated.messages.len(), 9);
        assert_eq!(validated.settled_tools.len(), 2);
        // The successor continues with the whole committed prose, not just its tail.
        assert_eq!(validated.committed_content, "Inherited prose. Own prose. ");
        assert_eq!(validated.committed_thinking, "");
    }

    #[test]
    fn resumed_source_adopts_the_presentation_of_its_own_round_boundary() {
        let summary = summarize_source_task_log(&resumed_source_events(true)).unwrap();
        // The source streamed more prose after its last settled boundary, so the
        // checkpoint claims that boundary's presentation and not the cut's.
        assert_eq!(summary.committed_content, "Own prose. Trailing prose. ");
        let projection =
            json!({"content": "Inherited prose. Own prose. Trailing prose. ", "thinking": ""});
        let validated = validate_checkpoint_view(
            &resumed_lineage(),
            "arch-1",
            &resumed_source_archive(
                "Inherited prose. Own prose. ",
                [
                    ("c21", "write_file", "OWN-21"),
                    ("c22", "read_file", "OWN-22"),
                ],
            ),
            &summary,
            projection.as_object(),
            &strict_expectations(),
        )
        .expect("the boundary of the source's own rounds is a valid checkpoint");

        assert_eq!(
            validated.committed_content,
            "Inherited prose. Own prose. Trailing prose. "
        );
    }

    #[test]
    fn fresh_source_still_refuses_a_checkpoint_claiming_rounds_it_never_settled() {
        let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
        let projection = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});
        // A source that never resumed cannot have inherited those two rounds, so
        // the same view is a real inconsistency and must still refuse.
        let err = validate_checkpoint_view(
            &sample_lineage(),
            "arch-1",
            &resumed_source_archive(
                "Inherited prose. Own prose. ",
                [
                    ("c21", "write_file", "OWN-21"),
                    ("c22", "read_file", "OWN-22"),
                ],
            ),
            &summary,
            projection.as_object(),
            &strict_expectations(),
        )
        .unwrap_err();

        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
        assert!(
            err.detail
                .contains("checkpoint claims 4 settled tool rounds but source only committed 2"),
            "{:?}",
            err.detail
        );
    }

    #[test]
    fn resumed_source_still_refuses_a_round_it_never_settled() {
        let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
        let projection = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});
        // Inheriting the prefix is legitimate; claiming a further round the source
        // never settled is not.
        let err = validate_checkpoint_view(
            &resumed_lineage(),
            "arch-1",
            &resumed_source_archive(
                "Inherited prose. Own prose. ",
                [
                    ("c21", "write_file", "OWN-21"),
                    ("c99", "read_file", "FORGED-99"),
                ],
            ),
            &summary,
            projection.as_object(),
            &strict_expectations(),
        )
        .unwrap_err();

        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
        assert!(
            err.detail
                .contains("checkpoint tool pair 3 (c99/read_file)"),
            "{:?}",
            err.detail
        );
    }

    #[test]
    fn aborted_round_end_does_not_overwrite_earlier_clean_boundary_presentation() {
        let lineage = AcceptedRecoveryLineage {
            owner_user_id: 7,
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            successor_attempt_id: "att-2".into(),
            successor_task_id: "task-2".into(),
            successor_operation: "continue".into(),
            source_attempt_id: "att-1".into(),
            source_task_id: "task-1".into(),
            source_status: "interrupted".into(),
            source_cause: "server_restart".into(),
            source_inherits_working_view: false,
        };
        let events = vec![
            json!({"type": "round_start", "roundNum": 1}),
            json!({"type": "delta", "content": "checking", "thinking": "plan"}),
            json!({"type": "tool_start", "toolCallId": "c1", "toolName": "read_file", "roundNum": 1}),
            json!({"type": "delta_reset", "roundNum": 1, "discard": false}),
            json!({"type": "tool_complete", "toolCallId": "c1", "toolName": "read_file", "toolContent": "ok", "isError": false}),
            json!({"type": "round_end", "roundNum": 1, "reason": "tool_calls"}),
            // Round 2 streams partial text/thinking then aborts with no new settled tools.
            json!({"type": "round_start", "roundNum": 2}),
            json!({"type": "delta", "content": "partial draft", "thinking": "half thought"}),
            json!({"type": "round_end", "roundNum": 2, "reason": "aborted"}),
        ];
        let summary = summarize_source_task_log(&events).unwrap();
        let boundary_set = summary.presentation_at_tool_round.get(&1).unwrap();
        assert!(boundary_set.contains(&(String::new(), String::new())));
        assert!(boundary_set.contains(&("partial draft".to_owned(), "half thought".to_owned())));

        let archive = json!({
            "archive": {
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": 1,
                        "executionDigest": resume_execution_digest("", ""),
                    },
                },
            },
            "postMessages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "checking", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "ok"},
            ],
        });
        let proj = json!({"content": "partial draft", "thinking": "half thought"});
        let validated = validate_checkpoint_view(
            &lineage,
            "ckpt-att-1",
            &archive,
            &summary,
            proj.as_object(),
            &CheckpointPolicyExpectations::default(),
        )
        .expect("earlier clean boundary checkpoint at toolRoundCount=1 must still validate");
        assert_eq!(validated.tool_round_count, 1);
    }

    fn checkpoint_archive_with_pairs(
        archive_id: &str,
        attempt_id: &str,
        content: &str,
        thinking: &str,
        pairs: &[(&str, &str, &str)],
    ) -> Value {
        let mut post_messages = vec![message_json(&Message::text(Role::User, "work"))];
        for (call_id, tool_name, result) in pairs {
            let mut assistant = Message::text(Role::Assistant, "");
            assistant.tool_calls.push(ToolCall {
                id: (*call_id).into(),
                name: (*tool_name).into(),
                arguments: "{}".into(),
            });
            post_messages.push(message_json(&assistant));
            post_messages.push(message_json(&Message::tool_result(
                call_id,
                (*result).to_owned(),
            )));
        }
        json!({
            "archive": {
                "id": archive_id,
                "convId": "conv-1",
                "resultStatus": "completed",
                "receipt": {
                    "status": "completed",
                    "implementation": CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint",
                    "turnId": "turn-1",
                    "attemptId": attempt_id,
                    "resumeWitness": {
                        "version": 1,
                        "turnId": "turn-1",
                        "toolRoundCount": pairs.len(),
                        "executionDigest": resume_execution_digest(content, thinking),
                    }
                }
            },
            "postMessages": post_messages,
        })
    }

    #[test]
    fn continue_accepts_source_thinking_moved_to_rolled_back_and_returns_empty_thinking() {
        let expectations = CheckpointPolicyExpectations::default();

        // Fresh source: round 1 settles `c1` with empty lanes, round 2 streams only thinking.
        let fresh_events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c1", "toolName": "read_file", "toolContent": "OK", "isError": false}}),
            json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
            json!({"sequence": 4, "event": {"type": "round_start", "roundNum": 2}}),
            json!({"sequence": 5, "event": {"type": "delta", "thinking": "deep plan"}}),
        ];
        let fresh_summary = summarize_source_task_log(&fresh_events).unwrap();
        let fresh_proj = json!({
            "content": "",
            "thinking": "",
            "rolledBack": [{
                "blockId": "rolled-back:att-1",
                "at": 1_700_000_000_000u64,
                "attemptId": "att-1",
                "thinking": "deep plan",
            }]
        });
        for thinking_digest_input in ["", "deep plan"] {
            let archive = checkpoint_archive_with_pairs(
                "ckpt-att-1",
                "att-1",
                "",
                thinking_digest_input,
                &[("c1", "read_file", "OK")],
            );
            let validated = validate_checkpoint_view(
                &sample_lineage(),
                "ckpt-att-1",
                &archive,
                &fresh_summary,
                fresh_proj.as_object(),
                &expectations,
            )
            .unwrap_or_else(|err| {
                panic!(
                    "fresh continue with digest thinking={thinking_digest_input:?} failed: {err}"
                )
            });
            assert_eq!(validated.committed_content, "");
            assert_eq!(validated.committed_thinking, "");
        }

        // `answer_guidance` also rolls back thinking-only projections on admission.
        let mut guidance_lineage = sample_lineage();
        guidance_lineage.successor_operation = "answer_guidance".into();
        let guidance_events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "delta", "thinking": "deep plan"}}),
        ];
        let guidance_summary = summarize_source_task_log(&guidance_events).unwrap();
        let guidance_archive =
            checkpoint_archive_with_pairs("ckpt-att-1", "att-1", "", "deep plan", &[]);
        let validated = validate_checkpoint_view(
            &guidance_lineage,
            "ckpt-att-1",
            &guidance_archive,
            &guidance_summary,
            fresh_proj.as_object(),
            &expectations,
        )
        .expect("answer_guidance must accept thinking-only rollback");
        assert_eq!(validated.committed_thinking, "");

        // Inheriting source: supports both empty inherited thinking and non-empty inherited thinking.
        let resumed_events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN", "isError": false}}),
            json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
            json!({"sequence": 4, "event": {"type": "round_start", "roundNum": 2}}),
            json!({"sequence": 5, "event": {"type": "delta", "thinking": "own plan"}}),
        ];
        let resumed_summary = summarize_source_task_log(&resumed_events).unwrap();
        for (inherited_thinking, rolled_thinking) in
            [("", "own plan"), ("prior plan\n", "prior plan\nown plan")]
        {
            let proj = json!({
                "content": "",
                "thinking": "",
                "rolledBack": [{
                    "blockId": "rolled-back:att-1",
                    "at": 1_700_000_000_000u64,
                    "attemptId": "att-1",
                    "thinking": rolled_thinking,
                }]
            });
            for digest_thinking in [inherited_thinking, rolled_thinking] {
                let archive = checkpoint_archive_with_pairs(
                    "ckpt-att-1",
                    "att-1",
                    "",
                    digest_thinking,
                    &[("c11", "read_file", "INH"), ("c21", "read_file", "OWN")],
                );
                let validated = validate_checkpoint_view(
                    &resumed_lineage(),
                    "ckpt-att-1",
                    &archive,
                    &resumed_summary,
                    proj.as_object(),
                    &expectations,
                )
                .unwrap_or_else(|err| {
                    panic!(
                        "resumed continue (inherited={inherited_thinking:?}, digest={digest_thinking:?}) failed: {err}"
                    )
                });
                assert_eq!(validated.committed_content, "");
                assert_eq!(validated.committed_thinking, "");
            }
        }
    }

    #[test]
    fn continue_rejects_mismatched_or_wrong_attempt_rolled_back_thinking() {
        let expectations = CheckpointPolicyExpectations::default();
        let events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "delta", "thinking": "deep plan"}}),
        ];
        let summary = summarize_source_task_log(&events).unwrap();
        let archive = checkpoint_archive_with_pairs("ckpt-att-1", "att-1", "", "", &[]);

        let bad_projections = [
            // Tampered thinking
            json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "forged"}]}),
            // Wrong attemptId
            json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-0", "attemptId": "att-0", "thinking": "deep plan"}]}),
            // Wrong blockId
            json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-other", "attemptId": "att-1", "thinking": "deep plan"}]}),
            // Non-empty rolledBack.content
            json!({"content": "", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "content": "prose", "thinking": "deep plan"}]}),
            // Non-empty proj_content with empty proj_thinking
            json!({"content": "visible", "thinking": "", "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "deep plan"}]}),
        ];
        for proj in bad_projections {
            let err = validate_checkpoint_view(
                &sample_lineage(),
                "ckpt-att-1",
                &archive,
                &summary,
                proj.as_object(),
                &expectations,
            )
            .unwrap_err();
            assert_eq!(
                err.code,
                RecoveryRefusalCode::CheckpointPresentationMismatch,
                "{proj}"
            );
            assert!(
                err.detail.starts_with(
                    "durable turn projection content disagrees with acknowledged delta log"
                ),
                "{}",
                err.detail
            );
        }

        // Non-empty proj_content matching source content still rejects rolledBack thinking lookup.
        let content_events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "delta", "content": "visible", "thinking": "deep plan"}}),
        ];
        let content_summary = summarize_source_task_log(&content_events).unwrap();
        let proj_with_content = json!({
            "content": "visible",
            "thinking": "",
            "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "deep plan"}],
        });
        let err = validate_checkpoint_view(
            &sample_lineage(),
            "ckpt-att-1",
            &checkpoint_archive_with_pairs("ckpt-att-1", "att-1", "visible", "deep plan", &[]),
            &content_summary,
            proj_with_content.as_object(),
            &expectations,
        )
        .unwrap_err();
        assert_eq!(
            err.code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );

        // Non-rewound `checkpoint_resume` does not reconstruct thinking-only rollback.
        let mut rewind_lineage = sample_lineage();
        rewind_lineage.successor_operation = "checkpoint_resume".into();
        let valid_proj = json!({
            "content": "",
            "thinking": "",
            "rolledBack": [{"blockId": "rolled-back:att-1", "attemptId": "att-1", "thinking": "deep plan"}],
        });
        let err = validate_checkpoint_view(
            &rewind_lineage,
            "ckpt-att-1",
            &archive,
            &summary,
            valid_proj.as_object(),
            &expectations,
        )
        .unwrap_err();
        assert_eq!(
            err.code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );
    }

    #[test]
    fn continue_with_no_deltas_accepts_inherited_thinking_rolled_back() {
        let expectations = CheckpointPolicyExpectations::default();
        let summary = summarize_source_task_log(&[]).unwrap();
        assert!(!summary.saw_deltas);
        let proj = json!({
            "content": "",
            "thinking": "",
            "rolledBack": [{
                "blockId": "rolled-back:att-1",
                "at": 1_700_000_000_000u64,
                "attemptId": "att-1",
                "thinking": "T0",
            }],
        });
        let matching_archive = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "",
            "T0",
            &[("c11", "read_file", "INH")],
        );
        let validated = validate_checkpoint_view(
            &resumed_lineage(),
            "ckpt-att-1",
            &matching_archive,
            &summary,
            proj.as_object(),
            &expectations,
        )
        .expect("no-delta continue must hash rolledBack thinking into frontier_digest");
        assert_eq!(validated.committed_content, "");
        assert_eq!(validated.committed_thinking, "");

        let empty_digest_archive = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "",
            "",
            &[("c11", "read_file", "INH")],
        );
        let err = validate_checkpoint_view(
            &resumed_lineage(),
            "ckpt-att-1",
            &empty_digest_archive,
            &summary,
            proj.as_object(),
            &expectations,
        )
        .unwrap_err();
        assert_eq!(
            err.code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );
    }

    #[test]
    fn resumed_source_with_lagging_checkpoint_aligns_at_inherited_boundary() {
        let events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "delta", "content": "One. "}}),
            json!({"sequence": 3, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN-21", "isError": false}}),
            json!({"sequence": 4, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
            json!({"sequence": 5, "event": {"type": "round_start", "roundNum": 2}}),
            json!({"sequence": 6, "event": {"type": "delta", "content": "Two. "}}),
            json!({"sequence": 7, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "c22", "toolName": "read_file", "toolContent": "OWN-22", "isError": false}}),
            json!({"sequence": 8, "event": {"type": "round_end", "roundNum": 2, "reason": "tool_calls"}}),
            json!({"sequence": 9, "event": {"type": "round_start", "roundNum": 3}}),
            json!({"sequence": 10, "event": {"type": "delta", "content": "Three. "}}),
            json!({"sequence": 11, "event": {"type": "tool_complete", "roundNum": 3, "toolCallId": "c23", "toolName": "read_file", "toolContent": "OWN-23", "isError": false}}),
            json!({"sequence": 12, "event": {"type": "round_end", "roundNum": 3, "reason": "tool_calls"}}),
        ];
        let summary = summarize_source_task_log(&events).unwrap();
        assert_eq!(summary.settled_tools.len(), 3);
        let proj = json!({"content": "Inherited. One. Two. Three. ", "thinking": ""});

        // 2 inherited + 1 checkpointed own tool + 2 lagging settled tools in log.
        let archive_m1 = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited. One. ",
            "",
            &[
                ("c11", "read_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
                ("c21", "read_file", "OWN-21"),
            ],
        );
        for expected in [Some(2), None] {
            let validated = validate_checkpoint_view_for_recovery(
                &resumed_lineage(),
                "ckpt-att-1",
                &archive_m1,
                &summary,
                proj.as_object(),
                &strict_expectations(),
                false,
                expected,
            )
            .unwrap_or_else(|err| panic!("expected={expected:?} should align at 2: {err}"));
            assert_eq!(validated.tool_round_count, 3);
            assert_eq!(validated.settled_tools.len(), 3);
            assert_eq!(validated.committed_content, "Inherited. One. Two. Three. ");
        }

        // Wrong round-boundary presentation (round 2 instead of round 1) is rejected.
        let wrong_boundary = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited. One. Two. ",
            "",
            &[
                ("c11", "read_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
                ("c21", "read_file", "OWN-21"),
            ],
        );
        let err = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &wrong_boundary,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            Some(2),
        )
        .unwrap_err();
        assert_eq!(
            err.code,
            RecoveryRefusalCode::CheckpointPresentationMismatch
        );

        // `m == 0` checkpoint saved before source's first own tool call: passes with `Some(2)`,
        // fails closed with `None`.
        let archive_m0 = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited. ",
            "",
            &[
                ("c11", "read_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
            ],
        );
        let validated = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &archive_m0,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            Some(2),
        )
        .expect("m == 0 checkpoint must align when expected_inherited_tool_rounds is known");
        assert_eq!(validated.tool_round_count, 2);
        assert_eq!(validated.settled_tools.len(), 3);

        let err = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &archive_m0,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
    }

    #[test]
    fn resumed_source_with_known_inherited_count_rejects_extra_or_truncated_own_rounds() {
        let summary = summarize_source_task_log(&resumed_source_events(false)).unwrap();
        let proj = json!({"content": "Inherited prose. Own prose. ", "thinking": ""});

        // `Some(2)` with `toolRoundCount = 1` (truncated below inherited boundary).
        let truncated = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited prose. ",
            "",
            &[("c11", "write_file", "INH-11")],
        );
        let err = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &truncated,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            Some(2),
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

        // `Some(2)` with 3 own rounds when log settled 2.
        let extra = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited prose. Own prose. ",
            "",
            &[
                ("c11", "write_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
                ("c21", "write_file", "OWN-21"),
                ("c22", "read_file", "OWN-22"),
                ("c23", "read_file", "FORGED"),
            ],
        );
        for expected in [Some(2), None] {
            let err = validate_checkpoint_view_for_recovery(
                &resumed_lineage(),
                "ckpt-att-1",
                &extra,
                &summary,
                proj.as_object(),
                &strict_expectations(),
                false,
                expected,
            )
            .unwrap_err();
            assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
        }

        // `Some(2)` replacing `own_0`.
        let replaced = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited prose. Own prose. ",
            "",
            &[
                ("c11", "write_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
                ("c99", "write_file", "FORGED"),
                ("c22", "read_file", "OWN-22"),
            ],
        );
        let err = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &replaced,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            Some(2),
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

        // `None` with duplicate `first_own.call_id` (ambiguous alignment).
        let duplicate = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "Inherited prose. Own prose. ",
            "",
            &[
                ("c21", "write_file", "OWN-21"),
                ("c12", "read_file", "INH-12"),
                ("c21", "write_file", "OWN-21"),
                ("c22", "read_file", "OWN-22"),
            ],
        );
        let err = validate_checkpoint_view_for_recovery(
            &resumed_lineage(),
            "ckpt-att-1",
            &duplicate,
            &summary,
            proj.as_object(),
            &strict_expectations(),
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
    }

    #[test]
    fn verify_and_adopt_checkpoint_reads_grandparent_count_and_propagates_errors() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::time::Duration;
        use tofu_contracts::storage_protocol::{
            read_frame, write_frame, Message as WireMessage, Response,
        };
        use tofu_storage_client::ClientConfig;

        fn run_case(
            source_op: &str,
            source_archive: Value,
            grandparent_reply: Result<Value, (&'static str, &'static str, bool)>,
            source_events: Vec<Value>,
        ) -> Result<AdoptedRecoveryView, RecoveryError> {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let source_op = source_op.to_owned();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                loop {
                    let Ok(frame) = read_frame(&mut stream) else {
                        break;
                    };
                    match frame {
                        WireMessage::Hello(hello) => {
                            let ack = WireMessage::Response(Response {
                                correlation_id: hello.correlation_id,
                                schema_id: *hello.schema_ids.last().unwrap(),
                                payload: Vec::new(),
                                status: 0,
                                error_code: None,
                                error_message: None,
                                retryable: false,
                            });
                            write_frame(&mut stream, &ack).unwrap();
                            stream.flush().unwrap();
                        }
                        WireMessage::Request(req) => {
                            let payload: Value = serde_json::from_slice(&req.payload).unwrap();
                            let reply: Result<Value, (&str, &str, bool)> = match req
                                .operation
                                .as_str()
                            {
                                "worker_job.claim_state" => Ok(json!({"ok": true})),
                                "turn.attempt.get" => match payload["attempt_id"].as_str() {
                                    Some("att-2") => Ok(json!({
                                        "attemptId": "att-2",
                                        "taskId": "conversation-attempt:att-2",
                                        "turnId": "turn-1",
                                        "conversationId": "conv-1",
                                        "operation": "continue",
                                        "status": "running",
                                        "config": {
                                            "_resumeSource": {
                                                "attemptId": "att-1",
                                                "taskId": "conversation-attempt:att-1",
                                                "status": "interrupted",
                                                "cause": "server_restart",
                                            }
                                        }
                                    })),
                                    Some("att-1") => Ok(json!({
                                        "attemptId": "att-1",
                                        "taskId": "conversation-attempt:att-1",
                                        "turnId": "turn-1",
                                        "conversationId": "conv-1",
                                        "operation": source_op,
                                        "status": "interrupted",
                                        "config": {
                                            "_resumeSource": {
                                                "attemptId": "att-0",
                                                "taskId": "conversation-attempt:att-0",
                                                "status": "interrupted",
                                                "cause": "server_restart",
                                            }
                                        }
                                    })),
                                    other => {
                                        Err(("database_not_found", other.unwrap_or(""), false))
                                    }
                                },
                                "turn.get" => Ok(json!({
                                    "turnId": "turn-1",
                                    "conversationId": "conv-1",
                                    "currentAttemptId": "att-2",
                                    "status": "running",
                                    "projectionRevision": 4,
                                    "projection": {"content": "", "thinking": ""},
                                })),
                                "event.list" => Ok(Value::Array(source_events.clone())),
                                "compaction_archive.get" => match payload["archive_id"].as_str() {
                                    Some("ckpt-att-1") => Ok(source_archive.clone()),
                                    Some("ckpt-att-0") => grandparent_reply.clone(),
                                    _ => Err(("database_not_found", "missing archive", false)),
                                },
                                _ => Err(("database_protocol_error", "unexpected op", false)),
                            };
                            let wire = match reply {
                                Ok(body) => Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: serde_json::to_vec(&body).unwrap(),
                                    status: 0,
                                    error_code: None,
                                    error_message: None,
                                    retryable: false,
                                },
                                Err((code, msg, retryable)) => Response {
                                    correlation_id: req.correlation_id,
                                    schema_id: req.schema_id,
                                    payload: Vec::new(),
                                    status: 1,
                                    error_code: Some(code.to_owned()),
                                    error_message: Some(msg.to_owned()),
                                    retryable,
                                },
                            };
                            write_frame(&mut stream, &WireMessage::Response(wire)).unwrap();
                            stream.flush().unwrap();
                        }
                        other => panic!("unexpected frame: {other:?}"),
                    }
                }
            });
            let mut cfg = ClientConfig::new(
                "127.0.0.1",
                port,
                b"0123456789abcdef0123456789abcdef",
                7,
                Some(1),
            );
            cfg.read_attempts = 1;
            cfg.session_pool_size = Some(1);
            cfg.timeout = Duration::from_secs(2);
            let client = StorageV2Client::new(cfg).unwrap();
            let result = verify_and_adopt_checkpoint(
                &client,
                &AdoptRecoveryRequest {
                    owner_user_id: 7,
                    conversation_id: "conv-1".into(),
                    turn_id: "turn-1".into(),
                    successor_attempt_id: "att-2".into(),
                    successor_task_id: "conversation-attempt:att-2".into(),
                    claim: WorkerClaim {
                        worker_id: "worker-1".into(),
                        fencing_token: 3,
                    },
                    archive_id: "ckpt-att-1".into(),
                    expectations: strict_expectations(),
                    now_ms: 1_700_000_000_000,
                },
            );
            drop(client);
            let _ = server.join();
            result
        }

        let one_own_event = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN-21", "isError": false}}),
            json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
        ];

        // 1. `continue` source with `m == 0` lagging checkpoint aligns using `ckpt-att-0` count=2.
        let src_m0 = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "",
            "",
            &[
                ("c11", "read_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
            ],
        );
        let gp_2 = checkpoint_archive_with_pairs(
            "ckpt-att-0",
            "att-0",
            "",
            "",
            &[
                ("c11", "read_file", "INH-11"),
                ("c12", "read_file", "INH-12"),
            ],
        );
        let adopted = run_case("continue", src_m0.clone(), Ok(gp_2), one_own_event.clone())
            .expect("grandparent checkpoint count=2 must align m==0 checkpoint");
        assert_eq!(adopted.settled_tools.len(), 1);
        assert_eq!(adopted.messages.len(), 5);

        // 2. `answer_guidance` source adds +1 for its appended `[ask_human, answer]` pair.
        let src_guidance = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "",
            "",
            &[("ask-1", "ask_human", "{\"response\":\"yes\"}")],
        );
        let gp_0 = checkpoint_archive_with_pairs("ckpt-att-0", "att-0", "", "", &[]);
        let adopted = run_case(
            "answer_guidance",
            src_guidance.clone(),
            Ok(gp_0.clone()),
            one_own_event.clone(),
        )
        .expect("answer_guidance grandparent count 0 + 1 must align m==0 checkpoint");
        assert_eq!(adopted.settled_tools.len(), 1);
        // Without `answer_guidance`, the same `gp_0` count=0 does not add +1 and fails closed.
        let err = run_case(
            "continue",
            src_guidance,
            Ok(gp_0.clone()),
            one_own_event.clone(),
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

        // Pending grandparent archive is ignored (`None`), so `m == 0` fails closed.
        let mut gp_pending = gp_0;
        gp_pending["archive"]["resultStatus"] = json!("pending");
        let err = run_case("continue", src_m0, Ok(gp_pending), one_own_event.clone()).unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);

        // 3. Missing grandparent archive (`database_not_found` or `null`) falls back cleanly to `None`.
        let src_m1 = checkpoint_archive_with_pairs(
            "ckpt-att-1",
            "att-1",
            "",
            "",
            &[
                ("c11", "read_file", "INH-11"),
                ("c21", "read_file", "OWN-21"),
            ],
        );
        let two_own_events = vec![
            json!({"sequence": 1, "event": {"type": "round_start", "roundNum": 1}}),
            json!({"sequence": 2, "event": {"type": "tool_complete", "roundNum": 1, "toolCallId": "c21", "toolName": "read_file", "toolContent": "OWN-21", "isError": false}}),
            json!({"sequence": 3, "event": {"type": "round_end", "roundNum": 1, "reason": "tool_calls"}}),
            json!({"sequence": 4, "event": {"type": "round_start", "roundNum": 2}}),
            json!({"sequence": 5, "event": {"type": "tool_complete", "roundNum": 2, "toolCallId": "c22", "toolName": "read_file", "toolContent": "OWN-22", "isError": false}}),
            json!({"sequence": 6, "event": {"type": "round_end", "roundNum": 2, "reason": "tool_calls"}}),
        ];
        assert!(run_case(
            "continue",
            src_m1.clone(),
            Err(("database_not_found", "not found", false)),
            two_own_events.clone(),
        )
        .is_ok());
        assert!(run_case("continue", src_m1.clone(), Ok(Value::Null), two_own_events).is_ok());

        // 4. Transient storage failure reading `ckpt-att-0` propagates as `StorageFailure`.
        let err = run_case(
            "continue",
            src_m1,
            Err(("database_unavailable", "busy", true)),
            one_own_event,
        )
        .unwrap_err();
        assert_eq!(err.code, RecoveryRefusalCode::StorageFailure);
        assert!(
            err.detail.contains("database_unavailable"),
            "{}",
            err.detail
        );
    }

    #[test]
    fn reconstruct_adopted_tool_rounds_preserves_rich_projection_metadata_and_inherited_hops() {
        // Multi-hop transcript: call `c1` inherited from attempt 1, call `c2` settled in attempt 2.
        let mut assistant_1 = Message::text(Role::Assistant, "");
        assistant_1.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"AGENTS.md","start_line":1,"end_line":20}"#.into(),
        });
        let mut assistant_2 = Message::text(Role::Assistant, "");
        assistant_2.tool_calls.push(ToolCall {
            id: "c2".into(),
            name: "run_command".into(),
            arguments: r#"{"command":"git status"}"#.into(),
        });
        let messages = vec![
            Message::text(Role::User, "inspect"),
            assistant_1,
            Message::tool_result("c1", "file body"),
            assistant_2,
            Message::tool_result("c2", "clean"),
        ];
        // Source attempt 2's own task log only contains `c2`, NOT inherited `c1`.
        let settled_tools = vec![SettledToolEvidence {
            call_id: "c2".into(),
            tool_name: "run_command".into(),
            effect_state: "returned".into(),
            is_error: false,
            result: "clean".into(),
            operation_id: Some("op-2".into()),
        }];
        let projection = json!({
            "toolRounds": [
                {
                    "toolCallId": "c1",
                    "toolName": "read_file",
                    "toolArgs": "{\"path\":\"AGENTS.md\",\"start_line\":1,\"end_line\":20}",
                    "query": "Read AGENTS.md L1-20",
                    "toolContent": "file body",
                    "status": "done",
                    "tStart": 1000,
                    "tEnd": 1050,
                    "attemptId": "att-1",
                    "llmRound": 1
                },
                {
                    "toolCallId": "c2",
                    "toolName": "run_command",
                    "toolArgs": "{\"command\":\"git status\"}",
                    "query": "$ git status",
                    "results": [{"command": "git status", "exitCode": 0, "badge": "exit 0"}],
                    "toolContent": "clean",
                    "status": "done",
                    "attemptId": "att-2",
                    "llmRound": 2
                }
            ]
        });
        let reconstructed =
            reconstruct_adopted_tool_rounds(&messages, &settled_tools, projection.as_object());
        assert_eq!(reconstructed.len(), 2);
        assert_eq!(reconstructed[0]["toolCallId"], "c1");
        assert_eq!(reconstructed[0]["query"], "Read AGENTS.md L1-20");
        assert_eq!(
            reconstructed[0]["toolArgs"],
            "{\"path\":\"AGENTS.md\",\"start_line\":1,\"end_line\":20}"
        );
        assert_eq!(reconstructed[0]["attemptId"], "att-1");
        assert_eq!(reconstructed[1]["toolCallId"], "c2");
        assert_eq!(reconstructed[1]["results"][0]["badge"], "exit 0");
    }

    #[test]
    fn reconstruct_prior_usage_and_timing_preserve_multi_hop_history_across_hard_kills() {
        let mut cumulative = TurnUsageTotals::default();
        cumulative.record_round(
            1,
            "deepseek-v4.1-flash-1214",
            "R1",
            &json!({"prompt_tokens": 100_000, "completion_tokens": 2_000, "stream_elapsed_ms": 12_000}),
        );
        cumulative.record_round(
            2,
            "deepseek-v4.1-flash-1214",
            "R2",
            &json!({"prompt_tokens": 120_000, "completion_tokens": 1_500, "stream_elapsed_ms": 9_000}),
        );
        // Immediate source Attempt 2 only has its own round (R2 -> roundNum 1) in source_events.
        let source_events = vec![json!({
            "sequence": 1,
            "event": {
                "type": "round_usage",
                "roundNum": 1,
                "model": "deepseek-v4.1-flash-1214",
                "tag": "R1",
                "usage": {"prompt_tokens": 120_000, "completion_tokens": 1_500, "stream_elapsed_ms": 9_000}
            }
        })];
        let turn_projection = json!({
            "usage": cumulative.to_projection_json(),
            "apiRounds": cumulative.api_rounds,
            "lastRoundUsage": cumulative.last_round_usage,
            "model": "deepseek-v4.1-flash-1214",
        });
        let recovered_usage = reconstruct_prior_usage(turn_projection.as_object(), &source_events);
        assert_eq!(recovered_usage.rounds, 2);
        assert_eq!(recovered_usage.input_tokens, 220_000);
        assert_eq!(recovered_usage.output_tokens, 3_500);
        assert_eq!(recovered_usage.api_rounds.len(), 2);

        // Multi-hop hard kill: prior attempts never wrote timingTrace; Turn createdAt anchors tStart.
        let lineage = AcceptedRecoveryLineage {
            owner_user_id: 1,
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            successor_attempt_id: "att-5".into(),
            successor_task_id: "conversation-attempt:att-5".into(),
            successor_operation: "continue".into(),
            source_attempt_id: "att-4".into(),
            source_task_id: "conversation-attempt:att-4".into(),
            source_status: "interrupted".into(),
            source_cause: "server_restart".into(),
            source_inherits_working_view: true,
        };
        let current_turn = json!({"turnId": "turn-1", "createdAt": 1_798_080_143_518_u64});
        let source_attempt = json!({
            "attemptId": "att-4",
            "createdAt": 1_798_084_020_000_u64,
            "startedAt": 1_798_084_022_000_u64,
        });
        let timing = reconstruct_prior_timing(
            &current_turn,
            &source_attempt,
            &lineage,
            turn_projection.as_object(),
            &[],
            &recovered_usage,
        );
        assert_eq!(timing.turn_started_at_ms, Some(1_798_080_143_518));

        // When a prior settled timingTrace exists, preserve its tStart, tEnd, compaction spans, and gaps.
        let mut with_trace = turn_projection.as_object().unwrap().clone();
        with_trace.insert(
            "timingTrace".into(),
            json!({
                "version": 1,
                "tStart": 1_798_080_143_600_u64,
                "tEnd": 1_798_081_271_600_u64,
                "summary": {
                    "admissionWaitMs": 82,
                    "retryWaitMs": 300,
                    "compactionMs": 1_400,
                    "approvalWaitMs": 500,
                    "orchestrationMs": 250,
                    "startupMs": 180,
                    "ttftMs": 1_900,
                },
                "spans": [
                    {"spanId": "turn", "parent": null, "depth": 0, "kind": "turn", "name": "turn", "tStart": 1_798_080_143_600_u64, "tEnd": 1_798_081_271_600_u64, "status": "aborted", "attrs": {}},
                    {"spanId": "compact-1", "parent": "turn", "depth": 1, "kind": "compaction", "name": "compaction", "tStart": 1_798_080_500_000_u64, "tEnd": 1_798_080_501_400_u64, "status": "done", "attrs": {}}
                ],
                "gaps": [{"tStart": 1_798_080_400_000_u64, "tEnd": 1_798_080_410_000_u64}],
            }),
        );
        let settled_timing = reconstruct_prior_timing(
            &current_turn,
            &source_attempt,
            &lineage,
            Some(&with_trace),
            &[],
            &recovered_usage,
        );
        assert_eq!(settled_timing.turn_started_at_ms, Some(1_798_080_143_600));
        assert_eq!(settled_timing.prior_t_end_ms, Some(1_798_081_271_600));
        assert_eq!(settled_timing.prior_admission_wait_ms, 82);
        assert_eq!(settled_timing.prior_retry_wait_ms, 300);
        assert_eq!(settled_timing.prior_compaction_ms, 1_400);
        assert_eq!(settled_timing.prior_approval_wait_ms, 500);
        assert_eq!(settled_timing.prior_orchestration_ms, 250);
        assert_eq!(settled_timing.prior_startup_ms, 180);
        assert_eq!(settled_timing.prior_ttft_ms, Some(1_900));
        assert_eq!(settled_timing.prior_spans.len(), 1);
        assert_eq!(settled_timing.prior_spans[0]["spanId"], "compact-1");
        assert_eq!(settled_timing.prior_gaps.len(), 1);
    }
}
