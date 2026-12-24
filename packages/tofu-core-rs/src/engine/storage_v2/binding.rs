//! DurableStore over the single storage.v2 client. Payloads follow
//! turn_lifecycle and tasks_pkg/persistence_store; application projection
//! and scheduled-turn admission remain explicit borrowed host authorities.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::turn_steer::{committed_record, Delivery as SteerDelivery};
use tofu_core_utils::turn_contracts::{check_require_human_turn, steer_author_turn};
use tofu_storage_client::{StorageBackend, StorageError, StorageV2Client};

use super::super::events::admit;
use super::super::ports::{DurableStore, StoreError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageIdentity {
    pub owner_user_id: u64,
    pub conversation_id: String,
    pub task_id: String,
    pub turn_id: String,
    pub attempt_id: String,
}

/// Issued by the host, retained across retries and recovery. A new attempt
/// must not overwrite an ancestor's archive.
#[derive(Debug, Clone)]
pub struct CheckpointArchive {
    pub archive_id: String,
    pub created_at_ms: u64,
}

/// The existing projection owner supplies the full storage document, not
/// session.rs's small terminal summary. `sequence` is the task log sequence,
/// NOT the engine emitter's sequence (effect barriers also occupy log rows).
#[derive(Debug, Clone)]
pub struct PreparedTurnEvent {
    pub projection: Map<String, Value>,
    pub patch_operations: Option<Vec<Value>>,
    /// Producer attestation that `patch_operations` targets the stable
    /// segment view: the authority repairs segments on the stored base
    /// (still `running`) before applying field patches, so a terminal
    /// record preserves synthesized live tool segments instead of
    /// replacing the whole document and erasing them.
    pub segments_stable: bool,
    pub base_revision: u64,
    pub status: String,
    pub settlement: Map<String, Value>,
    pub error: Value,
    pub event_type: String,
    pub event_payload: Map<String, Value>,
    pub sequence: u64,
    pub now_ms: u64,
}

/// Opaque candidate state staged by [`StorageProjection::prepare_staged`] and
/// committed strictly after the backing storage command is acknowledged.
pub type StagedProjection = Box<dyn std::any::Any + Send>;

pub trait StorageProjection: Send + Sync {
    /// Must produce byte-identical payloads for the same input on replay.
    /// Worker claims and flow-root fences are issued by the host, never config.
    fn prepare(
        &self,
        identity: &StorageIdentity,
        event: &Value,
        terminal_summary: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError>;

    /// Stage a batch of events without mutating the projection's committed
    /// state until [`Self::commit_staged`] is called. Projections that do not
    /// maintain transactional staged state return `None` and fall back to
    /// [`Self::prepare`].
    fn prepare_staged(
        &self,
        identity: &StorageIdentity,
        events: &[&Value],
        terminal_summary: Option<&Value>,
    ) -> Result<(Vec<PreparedTurnEvent>, Option<StagedProjection>), StoreError> {
        let prepared = events
            .iter()
            .map(|event| self.prepare(identity, event, terminal_summary))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((prepared, None))
    }

    /// Apply a previously staged state after the storage authority confirms the
    /// command (or adopts an exact committed match). When `revision_override`
    /// is `Some(rev)`, set the next expected base revision to `rev` and reset
    /// incremental patch initialization.
    fn commit_staged(&self, _staged: StagedProjection, _revision_override: Option<u64>) {}

    /// Return the authoritative `(content, thinking)` lanes currently committed
    /// in this projection, when tracked.
    fn committed_presentation(&self) -> Option<(String, String)> {
        None
    }

    /// Synchronize the projection owner's next expected base revision after an
    /// authoritative readback (e.g. a concurrent steer or guidance answer
    /// bumped `projectionRevision` while this attempt remained current).
    fn sync_revision(&self, _revision: u64) {}

    /// Record that a completed checkpoint archive has been durably committed
    /// for this Attempt so terminal settlements can truthfully advertise
    /// checkpoint-backed resume operations.
    fn record_checkpoint_committed(&self) {}
}

pub trait SteerRequeue: Send + Sync {
    /// Commit delivered records through the existing projection owner before
    /// the session forgets its pending carriers.
    fn confirm(&self, identity: &StorageIdentity, steers: &[Value]) -> Result<(), StoreError>;

    /// Delegate to scheduled-Turn admission, preserving the stored author and
    /// images. Return only after accepted durable admission. No queue.enqueue
    /// substitute: dispatch owns authorization and the next Turn's identity.
    fn requeue(
        &self,
        identity: &StorageIdentity,
        committed_record: &Value,
        command_id: &str,
    ) -> Result<(), StoreError>;
}

struct PendingRecord {
    payload: Value,
    staged: Option<StagedProjection>,
    committed_revision: Option<u64>,
}

pub struct StorageV2DurableStore {
    client: Arc<StorageV2Client>,
    identity: StorageIdentity,
    archive: CheckpointArchive,
    projection: Arc<dyn StorageProjection>,
    requeue: Arc<dyn SteerRequeue>,
    worker_claim: Option<Value>,
    flow_root_attempt_id: Option<String>,
    model_continuation: Mutex<Option<Value>>,
    steer_deliveries: Mutex<HashMap<u32, BTreeSet<String>>>,
    /// Confirmed background-command receipt batches awaiting commit on their
    /// round's `background_command_inject` event: round -> exact
    /// `(queue_id, command_id)` deliveries. Sent as `background_command_ack`
    /// directly on that single `background_command_inject` record so the
    /// `_bgCommandInjects` evidence block and queue-row removal commit in one
    /// atomic storage transaction.
    background_deliveries: Mutex<HashMap<u32, Vec<(String, String)>>>,
    background_receipt_delivery: bool,
    background_records_root: Option<std::path::PathBuf>,
    checkpoint_created: AtomicBool,
    steers_known_empty_at_rev: Mutex<Option<u64>>,
    // A failed command may have committed: keep its exact prepared payload and
    // staged projection state until acknowledgement, rather than re-projecting
    // changed live state or committing mutations before storage confirms them.
    pending: Mutex<HashMap<String, PendingRecord>>,
}

fn refused(message: &str) -> StoreError {
    StoreError {
        code: "database_protocol_error".into(),
        message: message.into(),
        transient: false,
        not_dispatched: true,
    }
}

fn storage_error(error: StorageError) -> StoreError {
    StoreError {
        transient: error.is_transient(),
        not_dispatched: error.request_not_dispatched,
        code: error.code,
        message: error.message,
    }
}

fn acknowledgement(message: &str) -> StoreError {
    StoreError {
        code: "database_conflict".into(),
        message: message.into(),
        transient: false,
        not_dispatched: false,
    }
}

/// Storage-issued publication fence for a durable `conversation-attempt` job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerClaim {
    pub worker_id: String,
    pub fencing_token: u64,
}

impl WorkerClaim {
    pub fn to_json(&self) -> Value {
        json!({
            "worker_id": self.worker_id,
            "fencing_token": self.fencing_token,
        })
    }

    pub fn from_job_document(doc: &Value, expected_worker_id: &str) -> Result<Self, StoreError> {
        let worker_id = doc
            .get("claimOwner")
            .or_else(|| doc.get("claim_owner"))
            .and_then(Value::as_str)
            .ok_or_else(|| acknowledgement("Worker job claim missing claimOwner"))?;
        if worker_id != expected_worker_id {
            return Err(acknowledgement(
                "Worker job claimOwner differs from expected worker",
            ));
        }
        let fencing_token = doc
            .get("fencingToken")
            .or_else(|| doc.get("fencing_token"))
            .and_then(Value::as_u64)
            .filter(|token| *token > 0)
            .ok_or_else(|| acknowledgement("Worker job claim missing positive fencingToken"))?;
        Ok(Self {
            worker_id: worker_id.to_owned(),
            fencing_token,
        })
    }
}

/// Read an authoritative Attempt document (`turn.attempt.get`).
pub fn read_attempt(
    client: &StorageV2Client,
    owner_user_id: u64,
    attempt_id: &str,
    include_execution_config: bool,
) -> Result<Value, StoreError> {
    if owner_user_id == 0 || client.owner_id() != owner_user_id || attempt_id.is_empty() {
        return Err(refused("Invalid owner or attempt identity"));
    }
    let payload = json!({
        "attempt_id": attempt_id,
        "user_id": owner_user_id,
        "include_execution_config": include_execution_config,
    });
    client
        .query("turn.attempt.get", payload.as_object(), None, None)
        .map_err(storage_error)
}

/// Read an authoritative Turn document (`turn.get`).
pub fn read_turn_record(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
) -> Result<Value, StoreError> {
    if owner_user_id == 0
        || client.owner_id() != owner_user_id
        || conversation_id.is_empty()
        || turn_id.is_empty()
    {
        return Err(refused("Invalid owner, conversation, or turn identity"));
    }
    let payload = json!({
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "user_id": owner_user_id,
    });
    client
        .query("turn.get", payload.as_object(), None, None)
        .map_err(storage_error)
}

/// Resolve the owner request source for a Coordinator/Router reply Turn.
///
/// Precedence follows the owner's current request provenance: (1) a pending
/// or delivered human steer recorded on the reply, (2) the executed Turn
/// itself when it is a genuine human Turn, (3) the paired input Turn in the
/// reply's `parentTurnId` (`turn.create_pair`). A genuine human input Turn
/// (plain, or a forwarded owner request carrying `forwarded: true`) is an
/// owner request; wakes, synthetic inputs and nonhuman notices return `None`.
/// An assistant reply Turn's own `turnId` is never returned as
/// `source_turn_id`, and a forwarded parent never yields a router
/// `route_to_project(source_turn_id=...)` hint.
pub fn coordination_owner_source(
    reply_turn: &Value,
    parent_turn: Option<&Value>,
    owner_user_id: u64,
) -> Option<Value> {
    if let Some(source) = human_steer_source(reply_turn, owner_user_id) {
        return Some(source);
    }
    if let Some(source) = human_turn_source(reply_turn, owner_user_id) {
        return Some(source);
    }
    parent_turn.and_then(|parent| human_turn_source(parent, owner_user_id))
}

fn human_turn_source(turn: &Value, owner_user_id: u64) -> Option<Value> {
    let needs_forwarded_verify = check_require_human_turn(turn, true).ok()?;
    if !turn_owner_evidence_matches(turn, owner_user_id) {
        return None;
    }
    let turn_id = turn
        .get("turnId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if turn_id.is_empty() {
        return None;
    }
    let mut source = Map::new();
    source.insert("turnId".into(), json!(turn_id));
    if needs_forwarded_verify {
        source.insert("forwarded".into(), json!(true));
    }
    Some(Value::Object(source))
}

/// Read the reply's input Turn (`parentTurnId`) and resolve its owner request
/// source for the Layer-4 coordination note and `route_to_project`.
pub fn resolve_owner_request_source(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    reply_turn: &Value,
) -> Option<Value> {
    if owner_user_id == 0 || conversation_id.is_empty() {
        return None;
    }
    let parent = reply_turn
        .get("parentTurnId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|parent_id| {
            read_turn_record(client, owner_user_id, conversation_id, parent_id).ok()
        });
    coordination_owner_source(reply_turn, parent.as_ref(), owner_user_id)
}

fn turn_owner_evidence_matches(turn: &Value, owner_user_id: u64) -> bool {
    ["user_id", "owner_user_id"]
        .iter()
        .all(|key| match turn.get(*key) {
            None | Some(Value::Null) => true,
            Some(value) => value.as_u64() == Some(owner_user_id),
        })
}

/// Validate one committed `_userSteerInjects` record as an active human steer:
/// pending (committed onto the live reply, injected at its next boundary) or
/// delivered (consumed by a provider round). `queued` missed this Turn and
/// belongs to the next one. Returns `(commandId, authored text)` only when the
/// owner evidence matches and the author is a genuine human Turn.
pub(crate) fn human_steer_record(record: &Value, owner_user_id: u64) -> Option<(String, String)> {
    let rec = record.as_object()?;
    let command_id = rec
        .get("commandId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if rec.get("blockId").and_then(Value::as_str)
        != Some(format!("injection:user-steer:{command_id}").as_str())
    {
        return None;
    }
    if !matches!(
        rec.get("deliveryState").and_then(Value::as_str),
        Some("pending" | "delivered")
    ) {
        return None;
    }
    let author = rec.get("author").and_then(Value::as_object)?;
    let text = author
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())?;
    if !turn_owner_evidence_matches(&Value::Object(author.clone()), owner_user_id) {
        return None;
    }
    let author_turn = steer_author_turn(author);
    check_require_human_turn(&author_turn, false).ok()?;
    Some((command_id.to_owned(), text.to_owned()))
}

/// Every active (pending or delivered) human steer committed to `reply_turn`,
/// in commit order. Used to resolve a live owner steer deterministically and to
/// name active steer ids when a stale `source_turn_id` excerpt does not match.
pub(crate) fn active_human_steers(reply_turn: &Value, owner_user_id: u64) -> Vec<(String, String)> {
    reply_turn
        .pointer("/projection/_userSteerInjects")
        .and_then(Value::as_array)
        .map(|records| {
            records
                .iter()
                .filter_map(|record| human_steer_record(record, owner_user_id))
                .collect()
        })
        .unwrap_or_default()
}

fn human_steer_source(reply_turn: &Value, owner_user_id: u64) -> Option<Value> {
    active_human_steers(reply_turn, owner_user_id)
        .pop()
        .map(|(command_id, _)| json!({"steerId": command_id}))
}

/// Pin a settled source snapshot via `turn.resume.plan.read`.
pub fn read_resume_source_plan(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    projection_revision: u64,
) -> Result<Value, StoreError> {
    if owner_user_id == 0
        || client.owner_id() != owner_user_id
        || conversation_id.is_empty()
        || turn_id.is_empty()
        || attempt_id.is_empty()
    {
        return Err(refused("Invalid resume plan source identity"));
    }
    let payload = json!({
        "user_id": owner_user_id,
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "projection_revision": projection_revision,
    });
    client
        .query("turn.resume.plan.read", payload.as_object(), None, None)
        .map_err(storage_error)
}

/// Read every committed task-log row for `task_id` in strictly ascending sequence order.
pub fn read_all_task_events(
    client: &StorageV2Client,
    task_id: &str,
) -> Result<Vec<Value>, StoreError> {
    if task_id.is_empty() {
        return Err(refused("Task event read requires non-empty task_id"));
    }
    const PAGE_LIMIT: u64 = 500;
    let mut after_sequence: u64 = 0;
    let mut out = Vec::new();
    loop {
        let payload = json!({
            "task_id": task_id,
            "after_sequence": after_sequence,
            "limit": PAGE_LIMIT,
        });
        let page = client
            .query("event.list", payload.as_object(), None, None)
            .map_err(storage_error)?;
        let rows = page
            .as_array()
            .ok_or_else(|| acknowledgement("event.list did not return an array"))?;
        if rows.is_empty() {
            break;
        }
        let mut last_seq = after_sequence;
        for row in rows {
            let seq = row
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or_else(|| acknowledgement("event.list row missing numeric sequence"))?;
            if seq <= last_seq {
                return Err(acknowledgement(
                    "event.list returned non-ascending sequence numbers",
                ));
            }
            last_seq = seq;
            out.push(row.clone());
        }
        after_sequence = last_seq;
        if (rows.len() as u64) < PAGE_LIMIT {
            break;
        }
    }
    Ok(out)
}

/// Read a checkpoint archive envelope including its `postMessages` (`compaction_archive.get`).
pub fn read_checkpoint_archive(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    archive_id: &str,
) -> Result<Value, StoreError> {
    if owner_user_id == 0
        || client.owner_id() != owner_user_id
        || conversation_id.is_empty()
        || archive_id.is_empty()
    {
        return Err(refused("Invalid checkpoint archive identity"));
    }
    let payload = json!({
        "conversation_id": conversation_id,
        "user_id": owner_user_id,
        "archive_scope": "",
        "archive_id": archive_id,
        "include_messages": false,
        "include_post_messages": true,
    });
    client
        .query("compaction_archive.get", payload.as_object(), None, None)
        .map_err(storage_error)
}

/// Settle an interrupted Attempt while preserving its existing projection.
#[allow(clippy::too_many_arguments)]
pub fn retire_attempt_interrupted(
    client: &StorageV2Client,
    identity: &StorageIdentity,
    base_revision: u64,
    projection: Map<String, Value>,
    next_sequence: u64,
    cause: &str,
    now_ms: u64,
    worker_claim: Option<&WorkerClaim>,
    command_id: &str,
) -> Result<Value, StoreError> {
    retire_attempt_interrupted_with_options(
        client,
        identity,
        base_revision,
        projection,
        next_sequence,
        cause,
        now_ms,
        worker_claim,
        command_id,
        true,
    )
}

/// Settle an interrupted Attempt while preserving its existing projection and
/// truthfully advertising only resume operations supported by the source
/// attempt (omitting `continue` / `checkpoint_resume` when the source attempt
/// has no resumable native checkpoint, e.g. an unproduced or external-runtime
/// attempt).
#[allow(clippy::too_many_arguments)]
pub fn retire_attempt_interrupted_with_options(
    client: &StorageV2Client,
    identity: &StorageIdentity,
    base_revision: u64,
    projection: Map<String, Value>,
    next_sequence: u64,
    cause: &str,
    now_ms: u64,
    worker_claim: Option<&WorkerClaim>,
    command_id: &str,
    offer_checkpoint_resume: bool,
) -> Result<Value, StoreError> {
    if identity.owner_user_id == 0 || client.owner_id() != identity.owner_user_id {
        return Err(refused("Storage client owner does not match retire owner"));
    }
    let mut projection = projection;
    if cause != "user_abort" {
        super::super::tool_effect::record_interrupted_file_effects(
            &mut projection,
            &identity.conversation_id,
            &identity.turn_id,
            &identity.attempt_id,
            &identity.task_id,
        );
    }
    let target_revision = base_revision
        .checked_add(1)
        .ok_or_else(|| refused("Projection revision overflow during retirement"))?;
    let event = json!({
        "type": "aborted",
        "reason": cause,
        "taskId": identity.task_id,
        "attemptId": identity.attempt_id,
    });
    admit(event.clone()).map_err(|_| refused("Invalid contracted retirement event"))?;
    let (evidence, finish_reason) = if cause == "user_abort" {
        ("user_abort", "aborted")
    } else {
        ("system_recovery", "interrupted")
    };
    let projection = Value::Object(projection);
    let mut resume_options = if cause == "server_restart"
        && tofu_contracts::pending_guidance::has_unanswered_guidance(&projection)
    {
        use tofu_contracts::pending_guidance::PendingGuidanceWitness;
        let archive_id = format!("ckpt-{}", identity.attempt_id);
        let anchor = read_checkpoint_archive(
            client,
            identity.owner_user_id,
            &identity.conversation_id,
            &archive_id,
        )
        .ok()
        .and_then(|record| {
            let archive = &record["archive"];
            let receipt = &archive["receipt"];
            if archive["resultStatus"] != "completed"
                || archive["taskId"] != identity.task_id
                || receipt["implementation"] != super::super::checkpoint::CHECKPOINT_IMPLEMENTATION
                || receipt["trigger"] != "checkpoint"
                || receipt["turnId"] != identity.turn_id
                || receipt["attemptId"] != identity.attempt_id
                || receipt["resumeWitness"]["version"] != 1
                || receipt["resumeWitness"]["turnId"] != identity.turn_id
            {
                return None;
            }
            PendingGuidanceWitness::from_checkpoint(receipt)?.anchor(&projection)
        });
        let mut options = Vec::new();
        if let Some(anchor) = anchor {
            options.push(json!({"operation": "answer_guidance", "anchor": anchor}));
        }
        options
    } else if offer_checkpoint_resume {
        vec![
            json!({"operation": "continue", "anchor": {}}),
            json!({"operation": "checkpoint_resume", "anchor": {}}),
        ]
    } else {
        Vec::new()
    };
    // `regenerate` is always available for a non-successful terminal Turn
    // (docs/contracts/TURN_SETTLEMENT.md); restart successor selection relies
    // on it when an unproduced source Attempt has no completed checkpoint.
    resume_options.push(json!({"operation": "regenerate", "anchor": {"type": "turn_start"}}));
    let mut payload = json!({
        "attempt_id": identity.attempt_id,
        "user_id": identity.owner_user_id,
        "task_id": identity.task_id,
        "terminal": true,
        "status": "interrupted",
        "settlement": {
            "outcome": "interrupted",
            "cause": cause,
            "evidence": evidence,
            "streamState": Value::Null,
            "providerFinishReason": finish_reason,
            "error": Value::Null,
            "resumeOptions": resume_options,
        },
        "error": Value::Null,
        "event_type": "terminal_settlement",
        "event_payload": {
            "updateKind": "aborted",
            "cause": cause,
        },
        "now": now_ms,
        "projection_patch": {
            "version": 1,
            "baseRevision": base_revision,
            "targetRevision": target_revision,
            "operations": [{"op": "set", "path": [], "value": projection}],
        },
        "task_event": {
            "task_id": identity.task_id,
            "sequence": next_sequence,
            "event": event,
            "user_id": identity.owner_user_id,
        },
    });
    if let Some(claim) = worker_claim {
        payload["worker_claim"] = claim.to_json();
    }
    client
        .command(
            "turn.event.record",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

/// Create a storage-issued accepted successor Attempt (`turn.attempt.create`).
#[allow(clippy::too_many_arguments)]
pub fn create_successor_attempt(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    operation: &str,
    expected_projection_revision: u64,
    config: Value,
    command_id: &str,
) -> Result<Value, StoreError> {
    if owner_user_id == 0 || client.owner_id() != owner_user_id {
        return Err(refused(
            "Storage client owner does not match successor attempt owner",
        ));
    }
    let mut payload = json!({
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "user_id": owner_user_id,
        "command_id": command_id,
        "operation": operation,
        "dispatch_mode": "conversation_executor",
        "expected_projection_revision": expected_projection_revision,
        "config": config,
    });
    if operation == "regenerate" {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("target_actor".into(), json!("assistant"));
            obj.insert("target_kind".into(), json!("reply"));
        }
    }
    client
        .command(
            "turn.attempt.create",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

/// Store the owner reply through the live Turn projection authority.
pub(crate) fn commit_human_guidance_answer(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
    turn_id: &str,
    guidance_id: &str,
    response: &str,
    command: Option<&tofu_contracts::live_guidance::LiveGuidanceCommand>,
) -> Result<Value, StoreError> {
    if client.owner_id() != owner_user_id || conversation_id.is_empty() || turn_id.is_empty() {
        return Err(refused("Invalid human guidance Turn identity"));
    }
    let mut answer = json!({"guidanceId": guidance_id, "response": response});
    let (command_id, receipt_id, revision) = if let Some(command) = command {
        let target = &command.target;
        if !command.is_valid()
            || client.tenant_id() != target.tenant_id
            || (target.tenant_id.is_none() && client.backend() != StorageBackend::Sqlite)
            || target.conversation_id != conversation_id
            || target.turn_id != turn_id
        {
            return Err(refused("Invalid live guidance Turn scope"));
        }
        answer["expectedAttemptId"] = json!(target.attempt_id);
        answer["expectedProjectionRevision"] = json!(command.expected_projection_revision);
        let receipt = Sha256::digest(
            format!(
                "{conversation_id} {turn_id} {} {}",
                target.attempt_id, command.command_id
            )
            .as_bytes(),
        );
        (
            command.command_id.clone(),
            format!("live-guidance:{receipt:x}"),
            command.expected_projection_revision,
        )
    } else {
        let receipt = Sha256::digest(format!("{guidance_id} {response}").as_bytes());
        let command_id = format!("guidance-answer:{receipt:x}");
        (command_id.clone(), command_id, 0)
    };
    answer["commandId"] = json!(command_id);
    let payload = json!({
        "user_id": owner_user_id, "conversation_id": conversation_id, "turn_id": turn_id,
        "expected_projection_revision": revision, "human_guidance_answer": answer,
    });
    let result = client
        .command(
            "turn.projection.update",
            payload.as_object(),
            Some(&receipt_id),
            None,
        )
        .map_err(storage_error)?;
    if let Some(command) = command {
        let revision = result["conversationRevision"]
            .as_u64()
            .filter(|_| result["turn"]["currentAttemptId"] == command.target.attempt_id)
            .ok_or_else(|| {
                acknowledgement("Storage did not acknowledge the scoped guidance answer")
            })?;
        return Ok(
            json!({"conversationRevision":revision,"idempotentReplay":result["idempotentReplay"] == true}),
        );
    }
    Ok(Value::Null)
}

/// Dispatch an accepted Attempt onto the durable worker queue (`turn.attempt.dispatch_worker`).
pub fn dispatch_attempt_worker(
    client: &StorageV2Client,
    owner_user_id: u64,
    attempt_id: &str,
    now_ms: u64,
    command_id: &str,
) -> Result<Value, StoreError> {
    if owner_user_id == 0 || client.owner_id() != owner_user_id || attempt_id.is_empty() {
        return Err(refused("Invalid worker dispatch identity"));
    }
    let payload = json!({
        "attempt_id": attempt_id,
        "user_id": owner_user_id,
        "principal": {
            "kind": "user",
            "subject_id": format!("user:{owner_user_id}"),
            "owner_user_id": owner_user_id,
            "tenant_id": Value::Null,
            "scopes": [],
        },
        "priority": 100,
        "now_ms": now_ms,
    });
    client
        .command(
            "turn.attempt.dispatch_worker",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

/// Read-only probe returning milliseconds until any job of `task_kinds` is
/// claimable (`Some(0)` means claimable immediately, `None` means queue empty).
pub fn claim_horizon(
    client: &StorageV2Client,
    task_kinds: &[&str],
) -> Result<Option<u64>, StoreError> {
    if task_kinds.is_empty() {
        return Err(refused("claim_horizon requires at least one task_kind"));
    }
    let payload = json!({
        "task_kinds": task_kinds,
    });
    let reply = client
        .query("worker_job.claim_horizon", payload.as_object(), None, None)
        .map_err(storage_error)?;
    match reply.get("claimableInMs") {
        Some(Value::Null) | None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| acknowledgement("worker_job.claim_horizon returned invalid delay")),
    }
}

/// Renew an active durable worker lease (`worker_job.heartbeat`).
#[allow(clippy::too_many_arguments)]
pub fn heartbeat_worker_job(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    now_ms: u64,
    lease_ms: u64,
    replay_cursor: u64,
    command_id: &str,
) -> Result<Value, StoreError> {
    let payload = json!({
        "task_id": task_id,
        "worker_id": claim.worker_id,
        "fencing_token": claim.fencing_token,
        "now_ms": now_ms,
        "lease_ms": lease_ms,
        "replay_cursor": replay_cursor,
    });
    client
        .command(
            "worker_job.heartbeat",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

/// List compaction/checkpoint archive headers for a conversation (`compaction_archive.list`).
pub fn list_compaction_archives(
    client: &StorageV2Client,
    owner_user_id: u64,
    conversation_id: &str,
) -> Result<Value, StoreError> {
    if owner_user_id == 0 || client.owner_id() != owner_user_id || conversation_id.is_empty() {
        return Err(refused("Invalid compaction archive list identity"));
    }
    let payload = json!({
        "conversation_id": conversation_id,
        "user_id": owner_user_id,
        "archive_scope": "",
        "limit": 200,
    });
    client
        .query("compaction_archive.list", payload.as_object(), None, None)
        .map_err(storage_error)
}

/// Claim the next available worker job (`worker_job.claim_next`).
pub fn claim_next_worker_job(
    client: &StorageV2Client,
    worker_id: &str,
    task_kinds: &[&str],
    now_ms: u64,
    lease_ms: u64,
    command_id: &str,
) -> Result<Value, StoreError> {
    let payload = json!({
        "worker_id": worker_id,
        "task_kinds": task_kinds,
        "now_ms": now_ms,
        "lease_ms": lease_ms,
        "retain_claim": true,
    });
    client
        .command(
            "worker_job.claim_next",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

/// Verify a publication fence is still live and uncancelled in storage (`worker_job.claim_state`).
pub fn verify_worker_claim_state(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    now_ms: u64,
) -> Result<Value, StoreError> {
    let payload = json!({
        "task_id": task_id,
        "worker_id": claim.worker_id,
        "fencing_token": claim.fencing_token,
        "now_ms": now_ms,
    });
    client
        .query("worker_job.claim_state", payload.as_object(), None, None)
        .map_err(storage_error)
}

/// Start an accepted Attempt under its verified worker publication fence (`turn.attempt.start`).
#[allow(clippy::too_many_arguments)]
pub fn start_attempt(
    client: &StorageV2Client,
    owner_user_id: u64,
    attempt_id: &str,
    task_id: &str,
    claim: &WorkerClaim,
    worker_process: Option<Value>,
    command_id: &str,
) -> Result<Value, StoreError> {
    start_attempt_with_project_grant(
        client,
        owner_user_id,
        attempt_id,
        task_id,
        claim,
        worker_process,
        false,
        false,
        command_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_attempt_with_project_grant(
    client: &StorageV2Client,
    owner_user_id: u64,
    attempt_id: &str,
    task_id: &str,
    claim: &WorkerClaim,
    worker_process: Option<Value>,
    segmented_project_grant: bool,
    native_automation_event: bool,
    command_id: &str,
) -> Result<Value, StoreError> {
    if owner_user_id == 0 || client.owner_id() != owner_user_id {
        return Err(refused("Storage client owner does not match start owner"));
    }
    let mut payload = json!({
        "attempt_id": attempt_id,
        "task_id": task_id,
        "user_id": owner_user_id,
        "worker_claim": claim.to_json(),
    });
    if segmented_project_grant {
        payload[tofu_contracts::project_dispatch::SEGMENTED_GRANTS_WORKER] = Value::Bool(true);
    }
    if let Some(process) = worker_process {
        payload["worker_process"] = process;
    }
    if native_automation_event {
        payload["native_automation_event"] = Value::Bool(true);
    }
    client
        .command(
            "turn.attempt.start",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

/// Complete a claimed durable worker job (`worker_job.complete`).
#[allow(clippy::too_many_arguments)]
pub fn complete_worker_job(
    client: &StorageV2Client,
    task_id: &str,
    claim: &WorkerClaim,
    terminal_status: &str,
    result_ref: &str,
    error: Value,
    now_ms: u64,
    command_id: &str,
) -> Result<Value, StoreError> {
    let payload = json!({
        "task_id": task_id,
        "worker_id": claim.worker_id,
        "fencing_token": claim.fencing_token,
        "now_ms": now_ms,
        "terminal_status": terminal_status,
        "result_ref": result_ref,
        "error": error,
    });
    client
        .command(
            "worker_job.complete",
            payload.as_object(),
            Some(command_id),
            None,
        )
        .map_err(storage_error)
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn streaming_command_id<T: serde::Serialize>(
    identity: &StorageIdentity,
    operation: &str,
    input: &T,
) -> String {
    let mut sink = Sha256Writer(Sha256::new());
    let tuple = (
        identity.owner_user_id,
        identity.conversation_id.as_str(),
        identity.task_id.as_str(),
        identity.turn_id.as_str(),
        identity.attempt_id.as_str(),
        operation,
        input,
    );
    let _ = serde_json::to_writer(&mut sink, &tuple);
    format!("engine:{}:{:x}", identity.attempt_id, sink.0.finalize())
}

impl StorageV2DurableStore {
    pub fn new(
        client: Arc<StorageV2Client>,
        identity: StorageIdentity,
        archive: CheckpointArchive,
        projection: Arc<dyn StorageProjection>,
        requeue: Arc<dyn SteerRequeue>,
    ) -> Result<Self, StoreError> {
        if identity.owner_user_id == 0 || client.owner_id() != identity.owner_user_id {
            return Err(refused("Storage client owner does not match engine owner"));
        }
        for (id, maximum) in [
            (&identity.conversation_id, 256),
            (&identity.task_id, 256),
            (&identity.turn_id, 256),
            (&identity.attempt_id, 128),
            (&archive.archive_id, 128),
        ] {
            if id.is_empty() || id.chars().count() > maximum {
                return Err(refused("Invalid engine storage identity"));
            }
        }
        Ok(Self {
            client,
            identity,
            archive,
            projection,
            requeue,
            worker_claim: None,
            flow_root_attempt_id: None,
            model_continuation: Mutex::new(None),
            steer_deliveries: Mutex::new(HashMap::new()),
            background_deliveries: Mutex::new(HashMap::new()),
            background_receipt_delivery: false,
            background_records_root: None,
            checkpoint_created: AtomicBool::new(false),
            steers_known_empty_at_rev: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
        })
    }

    /// Trusted application composition only; these are not request options.
    pub fn with_publication_fence(
        mut self,
        worker_claim: Value,
        flow_root_attempt_id: Option<String>,
    ) -> Self {
        self.worker_claim = Some(worker_claim);
        self.flow_root_attempt_id = flow_root_attempt_id;
        self
    }

    /// Enable round-boundary draining of owner-scoped `background_receipt`
    /// queue rows and immediate post-ACK cleanup of local command records
    /// under `data_root` for this conversation Turn.
    pub fn with_background_receipt_delivery(
        mut self,
        data_root: Option<std::path::PathBuf>,
    ) -> Self {
        self.background_receipt_delivery = true;
        self.background_records_root = data_root;
        self
    }

    /// Seed the Turn-start empty-steer witness from a preloaded Turn document
    /// at `rev` so Round 1 `take_steers()` can verify via metadata-only
    /// `turn.get(include_projection=false)` instead of reading the full
    /// projection payload when no steer has landed since attempt start.
    pub fn with_initial_steers_empty_at_rev(self, rev: u64) -> Self {
        *self
            .steers_known_empty_at_rev
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(rev);
        self
    }

    fn background_queue_eligible(&self) -> bool {
        self.worker_claim.is_some()
            && self.flow_root_attempt_id.is_none()
            && self.identity.task_id == format!("conversation-attempt:{}", self.identity.attempt_id)
    }

    fn finish_committed_deliveries(&self, entries: &[Value]) -> bool {
        let mut deliveries = self
            .steer_deliveries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut bg_deliveries = self
            .background_deliveries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut any_steer_delivery = false;
        let mut acked_command_ids: Vec<String> = Vec::new();
        for entry in entries {
            if let Some(round) = entry["steer_delivery"]["round"]
                .as_u64()
                .and_then(|round| u32::try_from(round).ok())
            {
                deliveries.remove(&round);
                any_steer_delivery = true;
            }
            if let Some(ack) = entry.get("background_command_ack") {
                if let Some(round) = entry["task_event"]["event"]["roundNum"]
                    .as_u64()
                    .and_then(|round| u32::try_from(round).ok())
                {
                    bg_deliveries.remove(&round);
                }
                if let Some(items) = ack.get("deliveries").and_then(Value::as_array) {
                    for item in items {
                        if let Some(cmd_id) = item.get("command_id").and_then(Value::as_str) {
                            acked_command_ids.push(cmd_id.to_owned());
                        }
                    }
                }
            }
        }
        drop(deliveries);
        drop(bg_deliveries);
        #[cfg(target_os = "linux")]
        if !acked_command_ids.is_empty() {
            if let Some(data_root) = &self.background_records_root {
                crate::engine::tools::command_background_records::remove_acknowledged_records(
                    data_root,
                    &self.client,
                    &self.identity.conversation_id,
                    &acked_command_ids,
                );
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = acked_command_ids;
        any_steer_delivery
    }

    pub fn identity(&self) -> &StorageIdentity {
        &self.identity
    }

    pub fn client(&self) -> &Arc<StorageV2Client> {
        &self.client
    }

    pub fn worker_claim(&self) -> Option<&Value> {
        self.worker_claim.as_ref()
    }

    pub fn checkpoint_archive_id(&self) -> &str {
        &self.archive.archive_id
    }

    fn command_id(&self, operation: &str, input: &Value) -> String {
        streaming_command_id(&self.identity, operation, input)
    }

    fn command(&self, operation: &str, payload: &Value, id: &str) -> Result<Value, StoreError> {
        self.client
            .command(operation, payload.as_object(), Some(id), None)
            .map_err(storage_error)
    }

    fn query(&self, operation: &str, payload: Value) -> Result<Value, StoreError> {
        self.client
            .query(operation, payload.as_object(), None, None)
            .map_err(storage_error)
    }

    /// Full authoritative Turn, including the projection and current attempt.
    pub fn read_turn(&self) -> Result<Value, StoreError> {
        self.query(
            "turn.get",
            json!({
                "conversation_id": self.identity.conversation_id,
                "turn_id": self.identity.turn_id, "user_id": self.identity.owner_user_id,
            }),
        )
    }

    /// Lightweight authoritative Turn metadata (`include_projection: false`),
    /// avoiding multi-MB projection materialization when only revision/attempt
    /// fences are needed.
    pub fn read_turn_metadata(&self) -> Result<Value, StoreError> {
        self.query(
            "turn.get",
            json!({
                "conversation_id": self.identity.conversation_id,
                "turn_id": self.identity.turn_id,
                "user_id": self.identity.owner_user_id,
                "include_projection": false,
            }),
        )
    }

    /// One authoritative task-log page, including effect barriers. The caller
    /// checks persisted event format before replay and advances after_sequence.
    pub fn read_task_events(&self, after_sequence: u64, limit: u64) -> Result<Value, StoreError> {
        self.query(
            "event.list",
            json!({
                "task_id": self.identity.task_id, "after_sequence": after_sequence,
                "limit": limit,
            }),
        )
    }

    /// One page of conversation-sync Attempt events, not the task log.
    pub fn read_turn_events(&self, after: u64, limit: u64) -> Result<Value, StoreError> {
        self.query(
            "turn.events.list",
            json!({
                "attempt_id": self.identity.attempt_id, "user_id": self.identity.owner_user_id,
                "after": after, "limit": limit, "projection_mode": "full",
            }),
        )
    }

    /// Archive readback deliberately returns the authority envelope (including
    /// pending/retired receipts). Restore policy must validate the witness.
    pub fn read_checkpoint(&self, archive_id: &str) -> Result<Value, StoreError> {
        self.query(
            "compaction_archive.get",
            json!({
                "conversation_id": self.identity.conversation_id,
                "user_id": self.identity.owner_user_id, "archive_scope": "",
                "archive_id": archive_id, "include_messages": false,
                "include_post_messages": true,
            }),
        )
    }

    pub(crate) fn stage_model_continuation(&self, candidate: Value) {
        *self
            .model_continuation
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(candidate);
    }

    fn validate_record_event(
        &self,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<Option<Value>, StoreError> {
        let effect = &event["executionEffect"];
        let reference = &effect["reconciliation"];
        let inspected = if self.worker_claim.is_some()
            && event["type"] == "tool_effect"
            && event["toolName"]
                .as_str()
                .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement)
            && effect["scope"] == "attempt"
            && effect["recovery"] == "reconcile"
            && reference["kind"] == "project_file_write"
            && reference["taskId"] == self.identity.task_id
            && reference["changeId"].is_string()
            && reference["changeId"] == effect["operationId"]
        {
            let owner = i64::try_from(self.identity.owner_user_id)
                .map_err(|_| refused("Invalid file effect owner"))?;
            let owner_scope = tofu_conversation_sync::turn_image::turn_image_owner_scope(
                owner,
                &self.identity.conversation_id,
            )
            .map_err(|error| refused(&error))?;
            let mut event = event.clone();
            event["executionEffect"]["inspection"] = json!({
                "conversationId": self.identity.conversation_id,
                "turnId": self.identity.turn_id,
                "operationId": effect["operationId"],
                "ownerScope": owner_scope,
            });
            Some(event)
        } else {
            None
        };
        let event = inspected.as_ref().unwrap_or(event);
        admit(event.clone()).map_err(|_| refused("Invalid contracted engine event"))?;
        for (key, expected) in [
            ("taskId", self.identity.task_id.as_str()),
            ("attemptId", self.identity.attempt_id.as_str()),
        ] {
            if event
                .get(key)
                .is_some_and(|value| value.as_str() != Some(expected))
            {
                return Err(refused(
                    "Engine event identity does not match storage binding",
                ));
            }
        }
        if let Some(summary) = terminal {
            for (key, expected) in [
                ("turnId", self.identity.turn_id.as_str()),
                ("attemptId", self.identity.attempt_id.as_str()),
            ] {
                if summary.get(key).and_then(Value::as_str) != Some(expected) {
                    return Err(refused(
                        "Terminal summary identity does not match storage binding",
                    ));
                }
            }
        }
        Ok(inspected)
    }

    fn build_record_payload(
        &self,
        event: &Value,
        terminal: Option<&Value>,
        prepared: PreparedTurnEvent,
    ) -> Result<Value, StoreError> {
        if terminal.is_some() != (prepared.event_type == "terminal_settlement") {
            return Err(refused(
                "Projection owner returned the wrong terminal event class",
            ));
        }
        let target_revision = prepared
            .base_revision
            .checked_add(1)
            .ok_or_else(|| refused("Projection revision overflow"))?;
        let operations = prepared.patch_operations.unwrap_or_else(|| {
            vec![json!({"op": "set", "path": [], "value": prepared.projection})]
        });
        let mut payload = json!({
            "attempt_id": self.identity.attempt_id, "user_id": self.identity.owner_user_id,
            "task_id": self.identity.task_id, "terminal": terminal.is_some(),
            "status": prepared.status, "settlement": prepared.settlement,
            "error": prepared.error, "event_type": prepared.event_type,
            "event_payload": prepared.event_payload, "now": prepared.now_ms,
            "projection_patch": {
                "version": 1, "baseRevision": prepared.base_revision,
                "targetRevision": target_revision,
                "operations": operations,
            },
            "task_event": {
                "task_id": self.identity.task_id, "sequence": prepared.sequence,
                "event": event, "user_id": self.identity.owner_user_id,
            },
        });
        if prepared.segments_stable {
            payload["projection_segments_stable"] = Value::Bool(true);
        }
        if let Some(claim) = &self.worker_claim {
            payload["worker_claim"] = claim.clone();
        }
        if let Some(root) = &self.flow_root_attempt_id {
            payload["flow_root_attempt_id"] = json!(root);
        }
        if event["type"] == "round_end" {
            if let Some(round) = event["roundNum"]
                .as_u64()
                .and_then(|round| u32::try_from(round).ok())
            {
                let deliveries = self
                    .steer_deliveries
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(blocks) = deliveries.get(&round) {
                    let delivery = json!(SteerDelivery {
                        round,
                        blocks: blocks.clone()
                    });
                    if SteerDelivery::from_event(Some(&delivery), event).is_ok() {
                        payload["steer_delivery"] = delivery;
                    }
                }
            }
        }
        if event["type"] == "background_command_inject" {
            if let Some(round) = event["roundNum"]
                .as_u64()
                .and_then(|round| u32::try_from(round).ok())
            {
                // The `background_command_inject` record itself updates
                // `_bgCommandInjects` via its projection patch/document;
                // attach `background_command_ack` right here on this single
                // record so both storage authorities validate the new block
                // and remove the exact queue rows atomically.
                let pending = self
                    .background_deliveries
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(deliveries) = pending.get(&round) {
                    if let Some(block_id) = prepared
                        .event_payload
                        .get("backgroundCommandBlockId")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        payload["background_command_ack"] = json!({
                            "block_id": block_id,
                            "deliveries": deliveries.iter()
                                .map(|(queue_id, command_id)| json!({
                                    "queue_id": queue_id,
                                    "command_id": command_id,
                                }))
                                .collect::<Vec<_>>(),
                        });
                    }
                }
            }
        }
        if terminal.is_some() && prepared.status == "completed" {
            if let Some(candidate) = self
                .model_continuation
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                payload["model_continuation"] = candidate.clone();
            }
        }
        Ok(payload)
    }

    fn read_prepared_file_intent(&self, payload: &Value) -> Result<bool, StoreError> {
        let row = &payload["task_event"];
        let event = &row["event"];
        let effect = &event["executionEffect"];
        let reference = &effect["reconciliation"];
        if self.worker_claim.is_none()
            || payload["terminal"] != false
            || payload["attempt_id"] != self.identity.attempt_id
            || payload["user_id"] != self.identity.owner_user_id
            || row["task_id"] != self.identity.task_id
            || row["user_id"] != self.identity.owner_user_id
            || event["type"] != "tool_effect"
            || !event["toolName"]
                .as_str()
                .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement)
            || effect["state"] != "entered"
            || reference["kind"] != "project_file_write"
            || reference["taskId"] != self.identity.task_id
            || effect["operationId"] != reference["changeId"]
        {
            return Ok(false);
        }
        let Some(sequence) = row["sequence"]
            .as_u64()
            .and_then(|sequence| sequence.checked_sub(1))
        else {
            return Ok(false);
        };
        let query =
            json!({"task_id": self.identity.task_id, "after_sequence": sequence, "limit": 1});
        let rows = self
            .client
            .query("event.list", query.as_object(), None, None)
            .map_err(storage_error)?;
        let Some(stored) = rows.as_array().and_then(|rows| rows.first()) else {
            return Ok(false);
        };
        // The native event owner stamps its reserved format field after
        // admission. Compare the complete format-stamped producer event.
        let mut expected = event.clone();
        expected["v"] = json!(tofu_contracts::storage_protocol::EVENT_FORMAT_VERSION);
        if stored["sequence"] != row["sequence"] || stored["event"] != expected {
            return Ok(false);
        }
        let turn = read_turn_record(
            &self.client,
            self.identity.owner_user_id,
            &self.identity.conversation_id,
            &self.identity.turn_id,
        )?;
        Ok(prepared_file_projection_matches(
            &turn,
            &self.identity,
            payload,
        ))
    }

    fn inspect_committed_entries(
        &self,
        payload: &Value,
    ) -> Result<CommittedEntriesState, StoreError> {
        let entries = payload["entries"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(payload));
        let Some(first_seq) = entries
            .first()
            .and_then(|entry| entry["task_event"]["sequence"].as_u64())
        else {
            return Ok(CommittedEntriesState::Absent);
        };
        let Some(after_sequence) = first_seq.checked_sub(1) else {
            return Ok(CommittedEntriesState::Absent);
        };
        let query = json!({
            "task_id": self.identity.task_id,
            "after_sequence": after_sequence,
            "limit": entries.len(),
        });
        let rows = self
            .client
            .query("event.list", query.as_object(), None, None)
            .map_err(storage_error)?;
        let Some(rows) = rows.as_array() else {
            return Ok(CommittedEntriesState::Absent);
        };
        if !rows
            .iter()
            .any(|row| row["sequence"].as_u64() == Some(first_seq))
        {
            return Ok(CommittedEntriesState::Absent);
        }
        if rows.len() != entries.len() {
            return Ok(CommittedEntriesState::SequenceOccupied);
        }
        for (stored, entry) in rows.iter().zip(entries) {
            let row = &entry["task_event"];
            let mut expected = row["event"].clone();
            expected["v"] = json!(tofu_contracts::storage_protocol::EVENT_FORMAT_VERSION);
            if stored["sequence"] != row["sequence"] || stored["event"] != expected {
                return Ok(CommittedEntriesState::SequenceOccupied);
            }
        }
        Ok(CommittedEntriesState::ExactMatch)
    }

    fn record(&self, events: &[Value], terminal: Option<&Value>) -> Result<(), StoreError> {
        self.record_with_sequences(events, terminal, false)
            .map(|_| ())
    }

    fn record_structural_events(
        &self,
        events: &[Value],
        include_sequences: bool,
    ) -> Result<Option<Vec<u64>>, StoreError> {
        if events.iter().any(|event| {
            matches!(
                event["type"].as_str(),
                Some("done" | "error" | "aborted" | "tool_effect")
            )
        }) {
            return Err(refused(
                "Barrier events require their dedicated commit method",
            ));
        }
        self.record_with_sequences(events, None, include_sequences)
    }

    fn record_with_sequences(
        &self,
        events: &[Value],
        terminal: Option<&Value>,
        include_sequences: bool,
    ) -> Result<Option<Vec<u64>>, StoreError> {
        if events.is_empty() {
            return Ok(None);
        }
        // An ACK-bearing `background_command_inject` must travel as a single
        // `turn.event.record`: both authorities refuse ACK-bearing batch
        // entries, and the ACK validates against that record's own next
        // projection. Preserve batching for contiguous non-ACK runs around it.
        if events.len() > 1 && terminal.is_none() {
            let ack_rounds: std::collections::BTreeSet<u32> = {
                let pending = self
                    .background_deliveries
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                pending.keys().copied().collect()
            };
            let is_ack_event = |event: &Value| {
                event["type"] == "background_command_inject"
                    && event["roundNum"]
                        .as_u64()
                        .and_then(|round| u32::try_from(round).ok())
                        .is_some_and(|round| ack_rounds.contains(&round))
            };
            if !ack_rounds.is_empty() && events.iter().any(is_ack_event) {
                let mut sequences = Vec::with_capacity(events.len());
                let mut start = 0usize;
                while start < events.len() {
                    let end = if is_ack_event(&events[start]) {
                        start + 1
                    } else {
                        let mut next = start + 1;
                        while next < events.len() && !is_ack_event(&events[next]) {
                            next += 1;
                        }
                        next
                    };
                    let part =
                        self.record_with_sequences(&events[start..end], None, include_sequences)?;
                    if let Some(mut seqs) = part {
                        sequences.append(&mut seqs);
                    }
                    start = end;
                }
                return Ok(include_sequences.then_some(sequences));
            }
        }
        // Proactively split oversized multi-entry batches using the storage
        // authority's own ordinary-commit budget (`resourceBudget.eventBatchComposition`
        // / `contracts/storage_v2.json::nativeEventBatchComposition`) BEFORE
        // dispatching `turn.event.record_batch`, avoiding predictable
        // `database_resource_exhausted` refusals while preserving FIFO order,
        // sequences, and single-oversize event admission.
        if events.len() > 1 && terminal.is_none() {
            let chunk_ranges =
                plan_turn_event_batch_chunks(events, &self.client, &self.identity.task_id);
            if chunk_ranges.len() > 1 {
                let mut sequences = Vec::with_capacity(events.len());
                for range in chunk_ranges {
                    let part =
                        self.record_with_sequences(&events[range], None, include_sequences)?;
                    if let Some(mut seqs) = part {
                        sequences.append(&mut seqs);
                    }
                }
                return Ok(include_sequences.then_some(sequences));
            }
        }
        // Native TofuDB deterministically refuses a multi-entry batch
        // (nothing written) once it no longer fits one ordinary commit,
        // defined by the authority's own ordinary-delta capacity. Bisect
        // only that refused interval in FIFO order so the parts commit under
        // the same capacity definition while keeping order and sequences.
        match self.record_with_sequences_once(events, terminal, include_sequences) {
            Err(error)
                if events.len() > 1
                    && terminal.is_none()
                    && is_oversized_turn_event_batch(&error) =>
            {
                let middle = events.len() / 2;
                let first =
                    self.record_with_sequences(&events[..middle], None, include_sequences)?;
                let second =
                    self.record_with_sequences(&events[middle..], None, include_sequences)?;
                Ok(match (first, second) {
                    (Some(mut first), Some(second)) => {
                        first.extend(second);
                        Some(first)
                    }
                    _ => None,
                })
            }
            other => other,
        }
    }

    fn record_with_sequences_once(
        &self,
        events: &[Value],
        terminal: Option<&Value>,
        include_sequences: bool,
    ) -> Result<Option<Vec<u64>>, StoreError> {
        if events.is_empty() {
            return Ok(None);
        }
        let operation = if events.len() == 1 {
            "turn.event.record"
        } else {
            "turn.event.record_batch"
        };
        let id = self.command_id(operation, &json!([events, terminal]));
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        let was_already_pending = pending.contains_key(&id);
        if !was_already_pending {
            if events.len() > 1
                && (terminal.is_some() || events.iter().any(|e| e["type"] == "tool_effect"))
            {
                return Err(refused("Barrier events cannot join a structural batch"));
            }
            let inspected_events = events
                .iter()
                .map(|event| self.validate_record_event(event, terminal))
                .collect::<Result<Vec<_>, _>>()?;
            let event_refs: Vec<&Value> = events
                .iter()
                .zip(inspected_events.iter())
                .map(|(event, inspected)| inspected.as_ref().unwrap_or(event))
                .collect();
            let (prepared_list, staged) =
                self.projection
                    .prepare_staged(&self.identity, &event_refs, terminal)?;
            if prepared_list.len() != event_refs.len() {
                return Err(refused(
                    "Projection owner returned a mismatched batch length",
                ));
            }
            let entries = event_refs
                .into_iter()
                .zip(prepared_list)
                .map(|(event, prepared)| self.build_record_payload(event, terminal, prepared))
                .collect::<Result<Vec<_>, _>>()?;
            let payload = if entries.len() == 1 {
                entries
                    .into_iter()
                    .next()
                    .ok_or_else(|| refused("Prepared single turn event entry is missing"))?
            } else {
                let mut last = None;
                for entry in &entries {
                    let sequence = entry["task_event"]["sequence"]
                        .as_u64()
                        .ok_or_else(|| refused("Task log entry is missing an integer sequence"))?;
                    if last.is_some_and(|previous| sequence <= previous) {
                        return Err(refused("Task log sequences must ascend inside a batch"));
                    }
                    last = Some(sequence);
                }
                json!({"user_id": self.identity.owner_user_id, "entries": entries})
            };
            // Layer-2 proactive pre-RPC size check on purely staged multi-entry
            // batches: `payload` now includes exact `projection_patch` +
            // `task_event` + `event_payload` bytes. If it exceeds the authority's
            // ordinary-commit ceiling on TofuDB, refuse locally BEFORE sending
            // the RPC (dropping the unapplied staged projection cleanly) so the
            // caller bisects with zero `database_resource_exhausted` error logs.
            if events.len() > 1
                && terminal.is_none()
                && staged.is_some()
                && self.client.backend() == StorageBackend::TofuDb
            {
                let limit = ordinary_commit_batch_budget(&self.client).max_carried_bytes;
                let serialized_bytes =
                    crate::engine::agent_runner::json_serialized_byte_len(&payload);
                if serialized_bytes > limit {
                    return Err(StoreError {
                        code: "database_resource_exhausted".to_owned(),
                        message: OVERSIZED_TURN_EVENT_BATCH_MESSAGE.to_owned(),
                        transient: false,
                        not_dispatched: true,
                    });
                }
            }
            pending.insert(
                id.clone(),
                PendingRecord {
                    payload,
                    staged,
                    committed_revision: None,
                },
            );
        }
        let is_tool_effect = events.iter().any(|e| e["type"] == "tool_effect");
        let mut last_rebased_to: Option<u64> = None;
        let result = loop {
            match self.command(operation, &pending[&id].payload, &id) {
                Ok(result) => break result,
                Err(error) if is_turn_projection_stale(&error) => {
                    if self.client.backend() == StorageBackend::TofuDb
                        && operation == "turn.event.record"
                        && self.read_prepared_file_intent(&pending[&id].payload)?
                    {
                        // Nonterminal TofuDB events lack a generic receipt. Adopt only this
                        // exact persisted task event and its matching projection revision.
                        if let Some(entry) = pending.remove(&id) {
                            if let Some(staged) = entry.staged {
                                self.projection
                                    .commit_staged(staged, entry.committed_revision);
                            }
                        }
                        return Ok(None);
                    }
                    let meta = match self.read_turn_metadata() {
                        Ok(meta) => meta,
                        Err(meta_err) if meta_err.transient => return Err(meta_err),
                        Err(_) => return Err(error),
                    };
                    if meta.get("currentAttemptId").and_then(Value::as_str)
                        != Some(self.identity.attempt_id.as_str())
                        || !is_live_attempt_status(meta.get("status").and_then(Value::as_str))
                    {
                        return Err(error);
                    }
                    let Some(live_rev) = meta.get("projectionRevision").and_then(Value::as_u64)
                    else {
                        return Err(error);
                    };
                    if terminal.is_none() {
                        match self.inspect_committed_entries(&pending[&id].payload) {
                            Ok(CommittedEntriesState::ExactMatch)
                                if !is_tool_effect
                                    && self.client.backend() == StorageBackend::TofuDb =>
                            {
                                // The exact event row is already persisted for this attempt (a
                                // retry of an already-committed nonterminal TofuDB event after an
                                // ambiguous response, possibly from a fresh binding): adopt it and
                                // resync the revision cursor instead of reporting it as stale.
                                *self
                                    .steers_known_empty_at_rev
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner()) = None;
                                let Some(entry) = pending.remove(&id) else {
                                    return Err(acknowledgement(
                                        "Adopted committed event payload is missing",
                                    ));
                                };
                                if let Some(staged) = entry.staged {
                                    self.projection.commit_staged(staged, Some(live_rev));
                                } else {
                                    self.projection.sync_revision(live_rev);
                                }
                                let payload = entry.payload;
                                {
                                    let entries_slice = payload["entries"]
                                        .as_array()
                                        .map(Vec::as_slice)
                                        .unwrap_or_else(|| std::slice::from_ref(&payload));
                                    let _ = self.finish_committed_deliveries(entries_slice);
                                }
                                return Ok(if include_sequences {
                                    Some(extract_entry_sequences(&payload, events.len())?)
                                } else {
                                    None
                                });
                            }
                            Ok(CommittedEntriesState::ExactMatch)
                            | Ok(CommittedEntriesState::SequenceOccupied) => {
                                // Sequence is already persisted in the task log; never rebase
                                // and duplicate a previously committed event.
                                return Err(error);
                            }
                            Ok(CommittedEntriesState::Absent) => {}
                            Err(query_err) if query_err.transient => return Err(query_err),
                            Err(_) => return Err(error),
                        }
                    }
                    if !entries_have_contiguous_revisions(&pending[&id].payload) {
                        return Err(error);
                    }
                    let current_base = first_entry_base_revision(&pending[&id].payload);
                    let made_progress = match last_rebased_to {
                        None => current_base != Some(live_rev),
                        Some(prev) => live_rev > prev,
                    };
                    if !made_progress {
                        return Err(error);
                    }
                    let Some((next_rev, has_staged)) = pending.get_mut(&id).and_then(|entry| {
                        let next_rev = rebase_stale_entries(&mut entry.payload, live_rev)?;
                        entry.committed_revision = Some(next_rev);
                        Some((next_rev, entry.staged.is_some()))
                    }) else {
                        return Err(error);
                    };
                    if !has_staged {
                        self.projection.sync_revision(next_rev);
                    }
                    *self
                        .steers_known_empty_at_rev
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = None;
                    last_rebased_to = Some(live_rev);
                }
                Err(error) => {
                    if is_oversized_turn_event_batch(&error) {
                        pending.remove(&id);
                    }
                    return Err(error);
                }
            }
        };
        let exact_ack = |result: &Value, entry: &Value| {
            result.get("applied") == Some(&Value::Bool(true))
                && result.get("task_event_count").and_then(Value::as_u64) == Some(1)
                && entry
                    .get("steer_delivery")
                    .is_none_or(|delivery| result.get("steer_delivery") == Some(delivery))
        };
        let entries = pending[&id].payload["entries"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_else(|| std::slice::from_ref(&pending[&id].payload));
        let applied = if events.len() == 1 {
            exact_ack(&result, &entries[0])
        } else {
            result.as_array().is_some_and(|results| {
                results.len() == entries.len()
                    && results
                        .iter()
                        .zip(entries)
                        .all(|(result, entry)| exact_ack(result, entry))
            })
        };
        if !applied {
            return Err(acknowledgement("Storage did not apply every engine event"));
        }
        {
            let any_steer_delivery = self.finish_committed_deliveries(entries);
            if !any_steer_delivery {
                if let (Some(first_base), Some(last_target)) = (
                    entries
                        .first()
                        .and_then(|e| e["projection_patch"]["baseRevision"].as_u64()),
                    entries
                        .last()
                        .and_then(|e| e["projection_patch"]["targetRevision"].as_u64()),
                ) {
                    let mut known = self
                        .steers_known_empty_at_rev
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if *known == Some(first_base) {
                        *known = Some(last_target);
                    }
                }
            } else {
                *self
                    .steers_known_empty_at_rev
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
            }
        }
        let Some(entry) = pending.remove(&id) else {
            return Err(acknowledgement(
                "Acknowledged prepared event payload is missing",
            ));
        };
        if let Some(staged) = entry.staged {
            self.projection
                .commit_staged(staged, entry.committed_revision);
        }
        let payload = entry.payload;
        if !include_sequences {
            return Ok(None);
        }
        Ok(Some(extract_entry_sequences(&payload, events.len())?))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommittedEntriesState {
    Absent,
    ExactMatch,
    SequenceOccupied,
}

const OVERSIZED_TURN_EVENT_BATCH_MESSAGE: &str =
    "Turn event batch exceeds one ordinary commit; record fewer entries per batch";

/// Contracted single-commit ordinary-delta ceiling sourced from
/// `contracts/storage_v2.json::nativeEventBatchComposition`
/// (`packages/tofu-db/src/transaction.rs::MAX_CARRIED_PAYLOAD_BYTES` = 2 MiB
/// minus `CARRIED_TRANSACTION_HEADROOM_BYTES` = 1/4 of that ceiling).
const CONTRACTED_TOFUDB_MAX_CARRIED_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const CONTRACTED_TOFUDB_TRANSACTION_HEADROOM_BYTES: usize =
    CONTRACTED_TOFUDB_MAX_CARRIED_PAYLOAD_BYTES / 4;

#[derive(Debug, Clone, Copy)]
struct EventBatchBudget {
    max_carried_bytes: usize,
    event_envelope_bytes: usize,
    stream_segment_header_bytes: usize,
    stream_event_header_bytes: usize,
    metadata_base_bytes: usize,
    metadata_task_id_copies: usize,
    metadata_type_copies: usize,
}

impl EventBatchBudget {
    fn event_cost(&self, event: &Value, task_id: &str) -> usize {
        let json_bytes = crate::engine::agent_runner::json_serialized_byte_len(event);
        let logical_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let logical_type_len = logical_type
            .char_indices()
            .nth(128)
            .map_or(logical_type.len(), |(idx, _)| idx);
        let physical_type_len = if logical_type_len == 0 {
            "task_event".len()
        } else {
            logical_type_len
        };
        json_bytes
            .saturating_add(self.event_envelope_bytes)
            .saturating_add(self.stream_segment_header_bytes)
            .saturating_add(task_id.len())
            .saturating_add(self.stream_event_header_bytes)
            .saturating_add(physical_type_len)
            .saturating_add(self.metadata_base_bytes)
            .saturating_add(self.metadata_task_id_copies.saturating_mul(task_id.len()))
            .saturating_add(self.metadata_type_copies.saturating_mul(logical_type_len))
    }
}

/// Resolve the authority's single-commit batch byte budget without introducing
/// tuning knobs:
/// 1. On TofuDB, read the server-declared `resourceBudget.eventBatchComposition`
///    contract when present; otherwise use the contracted ordinary-delta ceiling
///    from `contracts/storage_v2.json::nativeEventBatchComposition`.
/// 2. On non-TofuDB authorities, use `tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES`.
fn ordinary_commit_batch_budget(client: &StorageV2Client) -> EventBatchBudget {
    if client.backend() == StorageBackend::TofuDb {
        let readiness = client.readiness_budget();
        if let Some(comp) = readiness
            .get("eventBatchComposition")
            .and_then(Value::as_object)
        {
            let contract_ok = comp.get("contract").and_then(Value::as_str)
                == Some(
                    tofu_contracts::generated_storage_v2::NATIVE_EVENT_BATCH_COMPOSITION_CONTRACT,
                );
            let field = |name: &str| {
                comp.get(name)
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
            };
            if contract_ok {
                if let (
                    Some(max_carried),
                    Some(headroom),
                    Some(seg_hdr),
                    Some(ev_hdr),
                    Some(envelope),
                    Some(meta_base),
                    Some(task_copies),
                    Some(type_copies),
                ) = (
                    field("maximumCarriedPayloadBytes"),
                    field("transactionHeadroomBytes"),
                    field("streamSegmentHeaderBytes"),
                    field("streamEventHeaderBytes"),
                    field("eventEnvelopeBytes"),
                    field("metadataBaseBytes"),
                    field("metadataTaskIdCopies"),
                    field("metadataTypeCopies"),
                ) {
                    let usable = max_carried.saturating_sub(headroom);
                    if usable > 0 {
                        return EventBatchBudget {
                            max_carried_bytes: usable,
                            event_envelope_bytes: envelope,
                            stream_segment_header_bytes: seg_hdr,
                            stream_event_header_bytes: ev_hdr,
                            metadata_base_bytes: meta_base,
                            metadata_task_id_copies: task_copies,
                            metadata_type_copies: type_copies,
                        };
                    }
                }
            }
        }
        return EventBatchBudget {
            max_carried_bytes: CONTRACTED_TOFUDB_MAX_CARRIED_PAYLOAD_BYTES
                - CONTRACTED_TOFUDB_TRANSACTION_HEADROOM_BYTES,
            event_envelope_bytes: 0,
            stream_segment_header_bytes: 0,
            stream_event_header_bytes: 0,
            metadata_base_bytes: 0,
            metadata_task_id_copies: 0,
            metadata_type_copies: 0,
        };
    }
    EventBatchBudget {
        max_carried_bytes: tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES,
        event_envelope_bytes: 0,
        stream_segment_header_bytes: 0,
        stream_event_header_bytes: 0,
        metadata_base_bytes: 0,
        metadata_task_id_copies: 0,
        metadata_type_copies: 0,
    }
}

/// Partition `events` into contiguous FIFO chunks whose serialized event bytes
/// stay within the authority's single-commit ordinary-delta budget. A single
/// event larger than the budget is placed alone (retaining single-event
/// admission via `turn.event.record` / durable spill path).
fn plan_turn_event_batch_chunks(
    events: &[Value],
    client: &StorageV2Client,
    task_id: &str,
) -> Vec<std::ops::Range<usize>> {
    plan_turn_event_batch_chunks_with_budget(events, ordinary_commit_batch_budget(client), task_id)
}

fn plan_turn_event_batch_chunks_with_budget(
    events: &[Value],
    budget: EventBatchBudget,
    task_id: &str,
) -> Vec<std::ops::Range<usize>> {
    if events.len() <= 1 {
        return std::iter::once(0..events.len()).collect();
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut chunk_bytes = 0usize;
    for (idx, event) in events.iter().enumerate() {
        let cost = budget.event_cost(event, task_id);
        if idx > start && chunk_bytes.saturating_add(cost) > budget.max_carried_bytes {
            ranges.push(start..idx);
            start = idx;
            chunk_bytes = cost;
        } else {
            chunk_bytes = chunk_bytes.saturating_add(cost);
        }
        if idx == start && cost > budget.max_carried_bytes && idx + 1 < events.len() {
            ranges.push(start..idx + 1);
            start = idx + 1;
            chunk_bytes = 0;
        }
    }
    if start < events.len() {
        ranges.push(start..events.len());
    }
    ranges
}

/// Deterministic native refusal of a multi-entry `turn.event.record_batch`
/// that no longer fits one ordinary commit; the authority writes nothing and
/// its size definition is the ordinary-delta capacity. The batch is bisected
/// instead of returned to the caller.
fn is_oversized_turn_event_batch(error: &StoreError) -> bool {
    error.code == "database_resource_exhausted"
        && error.message == OVERSIZED_TURN_EVENT_BATCH_MESSAGE
}

fn is_turn_projection_stale(error: &StoreError) -> bool {
    error.code == "turn_projection_stale" || error.message == "turn_projection_stale"
}

fn is_live_attempt_status(status: Option<&str>) -> bool {
    matches!(status, Some("pending" | "queued" | "running"))
}

fn extract_entry_sequences(payload: &Value, event_count: usize) -> Result<Vec<u64>, StoreError> {
    let sequence = |entry: &Value| {
        entry["task_event"]["sequence"]
            .as_u64()
            .ok_or_else(|| acknowledgement("Prepared event payload is missing task_event.sequence"))
    };
    if event_count == 1 {
        Ok(vec![sequence(payload)?])
    } else {
        let entries = payload["entries"]
            .as_array()
            .ok_or_else(|| acknowledgement("Prepared event batch is missing entries array"))?;
        entries.iter().map(sequence).collect()
    }
}

fn first_entry_base_revision(payload: &Value) -> Option<u64> {
    let first = payload["entries"]
        .as_array()
        .and_then(|entries| entries.first())
        .unwrap_or(payload);
    first["projection_patch"]["baseRevision"].as_u64()
}

fn entries_have_contiguous_revisions(payload: &Value) -> bool {
    let entries = payload["entries"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(payload));
    let Some(first_base) = entries
        .first()
        .and_then(|entry| entry["projection_patch"]["baseRevision"].as_u64())
    else {
        return false;
    };
    for (idx, entry) in entries.iter().enumerate() {
        let Some(expected_base) = first_base.checked_add(idx as u64) else {
            return false;
        };
        let Some(expected_target) = expected_base.checked_add(1) else {
            return false;
        };
        if entry["projection_patch"]["baseRevision"].as_u64() != Some(expected_base)
            || entry["projection_patch"]["targetRevision"].as_u64() != Some(expected_target)
        {
            return false;
        }
    }
    true
}

fn rebase_stale_entries(payload: &mut Value, live_rev: u64) -> Option<u64> {
    let rebase_one = |entry: &mut Value, base: u64| -> Option<()> {
        let target = base.checked_add(1)?;
        let patch = entry.get_mut("projection_patch")?.as_object_mut()?;
        patch.insert("baseRevision".to_owned(), json!(base));
        patch.insert("targetRevision".to_owned(), json!(target));
        Some(())
    };
    if let Some(entries) = payload.get_mut("entries").and_then(Value::as_array_mut) {
        for (idx, entry) in entries.iter_mut().enumerate() {
            let base = live_rev.checked_add(idx as u64)?;
            rebase_one(entry, base)?;
        }
        live_rev.checked_add(entries.len() as u64)
    } else {
        rebase_one(payload, live_rev)?;
        live_rev.checked_add(1)
    }
}

fn prepared_file_projection_matches(
    turn: &Value,
    identity: &StorageIdentity,
    payload: &Value,
) -> bool {
    let event = &payload["task_event"]["event"];
    let effect = &event["executionEffect"];
    if turn["turnId"] != identity.turn_id
        || turn["conversationId"] != identity.conversation_id
        || turn["currentAttemptId"] != identity.attempt_id
        || turn["projectionRevision"] != payload["projection_patch"]["targetRevision"]
    {
        return false;
    }
    let Some(rounds) = turn["projection"]["toolRounds"].as_array() else {
        return false;
    };
    let mut matches = rounds
        .iter()
        .filter(|round| round["executionEffect"]["operationId"] == effect["operationId"]);
    matches.next().is_some_and(|round| {
        round["toolCallId"] == event["toolCallId"]
            && round["toolName"] == event["toolName"]
            && round["taskId"] == identity.task_id
            && round["status"] == "running"
            && round["executionEffect"] == *effect
    }) && matches.next().is_none()
}

#[cfg(test)]
#[test]
fn prepared_file_ack_requires_the_exact_committed_projection() {
    let identity = StorageIdentity {
        owner_user_id: 1,
        conversation_id: "owned-conversation".into(),
        turn_id: "owned-turn".into(),
        attempt_id: "current-attempt".into(),
        task_id: "current-task".into(),
    };
    let effect = json!({
        "state":"entered","operationId":"file-id",
        "reconciliation":{"kind":"project_file_write","postDigest":"expected-digest"}
    });
    let payload = json!({
        "projection_patch":{"targetRevision":9},
        "task_event":{"event":{"toolCallId":"same-call","toolName":"write_file","executionEffect":effect}}
    });
    let mut turn = json!({
        "turnId":identity.turn_id,"conversationId":identity.conversation_id,
        "currentAttemptId":identity.attempt_id,"projectionRevision":9,
        "projection":{"toolRounds":[{"toolCallId":"same-call","toolName":"write_file",
            "taskId":identity.task_id,"status":"running","executionEffect":effect}]}
    });
    assert!(prepared_file_projection_matches(&turn, &identity, &payload));
    turn["projection"]["toolRounds"][0]["executionEffect"]["reconciliation"]["postDigest"] =
        json!("different-digest");
    assert!(!prepared_file_projection_matches(
        &turn, &identity, &payload
    ));
    turn["projection"]["toolRounds"][0]["executionEffect"] = effect;
    turn["projectionRevision"] = json!(10);
    assert!(!prepared_file_projection_matches(
        &turn, &identity, &payload
    ));
    turn["projectionRevision"] = json!(9);
    turn["currentAttemptId"] = json!("different-attempt");
    assert!(!prepared_file_projection_matches(
        &turn, &identity, &payload
    ));
}

impl DurableStore for StorageV2DurableStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        if intent["type"] != "tool_effect" || intent["executionEffect"]["state"] != "entered" {
            return Err(refused("Tool intent must be an entered tool_effect"));
        }
        self.record(std::slice::from_ref(intent), None)
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        if settlement["type"] != "tool_effect"
            || !matches!(
                settlement["executionEffect"]["state"].as_str(),
                Some("returned" | "unknown" | "not_started")
            )
        {
            return Err(refused("Tool settlement must carry a settled tool_effect"));
        }
        self.record(std::slice::from_ref(settlement), None)
    }

    fn committed_presentation(&self) -> Option<(String, String)> {
        self.projection.committed_presentation()
    }

    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
        if checkpoint["turnId"] != self.identity.turn_id
            || checkpoint["attemptId"] != self.identity.attempt_id
            || checkpoint["implementation"] != super::super::checkpoint::CHECKPOINT_IMPLEMENTATION
            || checkpoint["status"] != "completed"
            || checkpoint["trigger"] != "checkpoint"
            || !checkpoint["postMessages"].is_array()
            || !checkpoint["resumeWitness"].is_object()
        {
            return Err(refused("Checkpoint does not match the bound attempt"));
        }
        let ensure_created = || -> Result<(), StoreError> {
            let create = json!({
                "archive_id": self.archive.archive_id, "conversation_id": self.identity.conversation_id,
                "archive_scope": "", "user_id": self.identity.owner_user_id,
                "messages": [], "summary": "", "trigger": "checkpoint", "task_id": self.identity.task_id,
                "created_at_ms": self.archive.created_at_ms,
                "receipt": {"status": "pending", "implementation": super::super::checkpoint::CHECKPOINT_IMPLEMENTATION,
                    "trigger": "checkpoint"},
            });
            let id = self.command_id("compaction_archive.create", &create);
            let created = self.command("compaction_archive.create", &create, &id)?;
            if created["archiveId"] != self.archive.archive_id {
                return Err(acknowledgement(
                    "Storage did not acknowledge the checkpoint archive identity",
                ));
            }
            self.checkpoint_created.store(true, Ordering::Release);
            Ok(())
        };
        let skipped_create = self.checkpoint_created.load(Ordering::Acquire);
        if !skipped_create {
            ensure_created()?;
        }
        let checkpoint_obj = checkpoint
            .as_object()
            .ok_or_else(|| refused("Checkpoint must be a JSON object"))?;
        let post = checkpoint_obj
            .get("postMessages")
            .ok_or_else(|| refused("Checkpoint missing postMessages"))?;
        let msgs_after = post
            .as_array()
            .ok_or_else(|| refused("Checkpoint postMessages must be a JSON array"))?
            .len();
        // Construct the receipt metadata map without cloning `postMessages`
        // (which can be multi-MB) only to immediately remove it.
        let mut receipt = Map::with_capacity(checkpoint_obj.len().saturating_sub(1));
        for (key, value) in checkpoint_obj {
            if key != "postMessages" {
                receipt.insert(key.clone(), value.clone());
            }
        }
        let update = json!({
            "archive_id": self.archive.archive_id, "archive_scope": "", "user_id": self.identity.owner_user_id,
            "summary": "", "tokens_after": 0, "msgs_after": msgs_after,
            "receipt": receipt, "post_messages": post,
        });
        let id = self.command_id("compaction_archive.update_summary", &update);
        let result = match self.command("compaction_archive.update_summary", &update, &id) {
            Ok(result) if result["updated"] == true => result,
            Ok(_) if skipped_create => {
                // Defensive recovery if the archive disappeared between rounds.
                self.checkpoint_created.store(false, Ordering::Release);
                ensure_created()?;
                self.command("compaction_archive.update_summary", &update, &id)?
            }
            Err(err) if skipped_create && err.code == "database_not_found" => {
                self.checkpoint_created.store(false, Ordering::Release);
                ensure_created()?;
                self.command("compaction_archive.update_summary", &update, &id)?
            }
            other => other?,
        };
        if result["updated"] != true {
            return Err(acknowledgement(
                "Storage did not update the checkpoint archive",
            ));
        }
        self.projection.record_checkpoint_committed();
        Ok(())
    }

    fn save_compaction_archive(&self, archive: &Value) -> Result<(), StoreError> {
        let archive_id = archive
            .get("archiveId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| refused("Compaction archive missing archiveId"))?;
        let trigger = archive
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or("window");
        let pre_messages = archive
            .get("messages")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let post_messages = archive
            .get("postMessages")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let summary = archive.get("summary").and_then(Value::as_str).unwrap_or("");
        let tokens_before = archive
            .get("tokensBefore")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let tokens_after = archive
            .get("tokensAfter")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let msgs_before = archive
            .get("msgsBefore")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| pre_messages.as_array().map_or(0, Vec::len) as u64);
        let msgs_after = post_messages.as_array().map_or(0, Vec::len);
        let receipt = archive.get("receipt").cloned().unwrap_or_else(|| {
            json!({
                "status": "completed",
                "trigger": trigger,
                "turnId": self.identity.turn_id,
                "attemptId": self.identity.attempt_id,
            })
        });
        let create = json!({
            "archive_id": archive_id,
            "conversation_id": self.identity.conversation_id,
            "archive_scope": "",
            "user_id": self.identity.owner_user_id,
            "messages": pre_messages,
            "msgs_before": msgs_before,
            "tokens_before": tokens_before,
            "summary": "",
            "trigger": trigger,
            "task_id": self.identity.task_id,
            "created_at_ms": self.archive.created_at_ms,
            "receipt": {"status": "pending", "trigger": trigger},
        });
        let id = self.command_id("compaction_archive.create", &create);
        let created = self.command("compaction_archive.create", &create, &id)?;
        if created["archiveId"] != archive_id {
            return Err(acknowledgement(
                "Storage did not acknowledge the compaction archive identity",
            ));
        }
        let update = json!({
            "archive_id": archive_id,
            "archive_scope": "",
            "user_id": self.identity.owner_user_id,
            "summary": summary,
            "tokens_after": tokens_after,
            "msgs_after": msgs_after,
            "receipt": receipt,
            "post_messages": post_messages,
        });
        let id = self.command_id("compaction_archive.update_summary", &update);
        let result = self.command("compaction_archive.update_summary", &update, &id)?;
        if result["updated"] != true {
            return Err(acknowledgement(
                "Storage did not update the compaction archive",
            ));
        }
        Ok(())
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.record_structural_events(events, false).map(|_| ())
    }

    fn record_event_sequences(&self, events: &[Value]) -> Result<Option<Vec<u64>>, StoreError> {
        self.record_structural_events(events, true)
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        if !matches!(
            terminal["type"].as_str(),
            Some("done" | "error" | "aborted")
        ) {
            return Err(refused(
                "Terminal commit requires a terminal contracted event",
            ));
        }
        self.record(std::slice::from_ref(terminal), Some(projection))
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        let known_empty_rev = *self
            .steers_known_empty_at_rev
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(known_rev) = known_empty_rev {
            if let Ok(meta) = self.read_turn_metadata() {
                if meta["currentAttemptId"] != self.identity.attempt_id {
                    return Err(acknowledgement(
                        "Steer read no longer names the current attempt",
                    ));
                }
                if meta.get("projectionRevision").and_then(Value::as_u64) == Some(known_rev) {
                    return Ok(Vec::new());
                }
            }
        }
        let turn = self.read_turn()?;
        if turn["currentAttemptId"] != self.identity.attempt_id {
            return Err(acknowledgement(
                "Steer read no longer names the current attempt",
            ));
        }
        let rev = turn.get("projectionRevision").and_then(Value::as_u64);
        match turn["projection"].get("_userSteerInjects") {
            None | Some(Value::Null) => {
                *self
                    .steers_known_empty_at_rev
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = rev;
                Ok(Vec::new())
            }
            Some(Value::Array(records)) => {
                *self
                    .steers_known_empty_at_rev
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) =
                    if records.is_empty() { rev } else { None };
                Ok(records.clone())
            }
            _ => Err(acknowledgement("Stored steer lane is not an array")),
        }
    }

    fn read_router_report_steer(
        &self,
        witness: &tofu_contracts::router_report_notice::SteerWitness,
        command: &str,
        preview: &str,
    ) -> Result<Option<String>, StoreError> {
        if self.worker_claim.is_none() || self.flow_root_attempt_id.is_some() {
            return Ok(None);
        }
        let conversation = &self.identity.conversation_id;
        let turn = read_turn_record(
            &self.client,
            self.identity.owner_user_id,
            conversation,
            command,
        )?;
        Ok(witness
            .resolve(&turn, command, conversation, preview, |text| {
                format!("{:x}", Sha256::digest(text.as_bytes()))
            })
            .map(str::to_owned))
    }

    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        *self
            .steers_known_empty_at_rev
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.requeue.confirm(&self.identity, steers)?;
        if self.worker_claim.is_none()
            || self.flow_root_attempt_id.is_some()
            || self.identity.task_id != format!("conversation-attempt:{}", self.identity.attempt_id)
        {
            return Ok(());
        }
        let turn = self.read_turn()?;
        if turn["currentAttemptId"] != self.identity.attempt_id
            || turn["status"] != "running"
            || turn["laneId"] != "main"
        {
            return Ok(());
        }
        let committed = turn["projection"]["_userSteerInjects"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut deliveries = self
            .steer_deliveries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for steer in steers {
            let round = steer["round"]
                .as_u64()
                .and_then(|round| u32::try_from(round).ok())
                .filter(|round| *round > 0)
                .ok_or_else(|| refused("Confirmed steer has no provider round"))?;
            let block = committed_record(steer)
                .ok_or_else(|| refused("Confirmed steer has no block identity"))?;
            if committed.iter().any(|record| {
                record["deliveryState"] == "pending" && committed_record(record) == Some(block)
            }) {
                deliveries.entry(round).or_default().insert(block.into());
            }
        }
        Ok(())
    }

    #[allow(private_interfaces)]
    fn take_background_receipts(
        &self,
    ) -> Result<Vec<crate::engine::tools::command_background_wake::BackgroundReceipt>, StoreError>
    {
        if !self.background_receipt_delivery || !self.background_queue_eligible() {
            return Ok(Vec::new());
        }
        crate::engine::tools::command_background_wake::list_pending_background_receipts(
            &self.client,
            &self.identity.conversation_id,
        )
        .map_err(storage_error)
    }

    fn confirm_background_receipts(
        &self,
        round: u32,
        deliveries: &[(String, String)],
    ) -> Result<(), StoreError> {
        // Deferred-confirm, mirroring confirm_steers: registration only.
        // The ACK rides directly on this round's `background_command_inject`
        // single record, so an aborted or failed commit never removes the
        // queue rows and a crash after provider consumption before commit
        // redelivers — exactly the contract's stated semantics.
        if !self.background_queue_eligible() {
            return Ok(());
        }
        if round == 0 || deliveries.is_empty() {
            return Err(refused(
                "Confirmed background batch has no provider round or deliveries",
            ));
        }
        let mut pending = self
            .background_deliveries
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending.insert(round, deliveries.to_vec());
        Ok(())
    }

    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let records = self.take_steers()?;
        for steer in steers {
            let block = steer["blockId"]
                .as_str()
                .ok_or_else(|| refused("Steer has no block identity"))?;
            let record = records
                .iter()
                .find(|record| record["blockId"] == block)
                .ok_or_else(|| acknowledgement("Requeued steer has no committed source record"))?;
            self.requeue
                .requeue(&self.identity, record, &format!("steer-requeue:{block}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod streaming_command_id_tests {
    use super::*;

    fn legacy_command_id(identity: &StorageIdentity, operation: &str, input: &Value) -> String {
        let bytes = serde_json::to_vec(&json!([
            identity.owner_user_id,
            identity.conversation_id,
            identity.task_id,
            identity.turn_id,
            identity.attempt_id,
            operation,
            input,
        ]))
        .expect("JSON values serialize");
        format!("engine:{}:{:x}", identity.attempt_id, Sha256::digest(bytes))
    }

    #[test]
    fn streaming_command_id_matches_legacy_sha256_bit_for_bit() {
        let identity = StorageIdentity {
            owner_user_id: 42,
            conversation_id: "conv-stream-\"quote\"-é-🚀".into(),
            task_id: "task\\slash/id".into(),
            turn_id: "turn-99".into(),
            attempt_id: "att-7".into(),
        };
        let large_post: Vec<Value> = (0..64)
            .map(|i| {
                json!({
                    "role": if i % 2 == 0 { "assistant" } else { "tool" },
                    "content": format!("line {i}: unicode=中文\n\t\"escaped\"\\path"),
                    "index": i,
                    "ok": i % 3 != 0,
                    "ratio": 0.25 * (i as f64),
                    "meta": Value::Null,
                })
            })
            .collect();
        let payloads = [
            json!({}),
            json!({"empty": [], "nested": {"a": 1, "b": true, "c": null}}),
            json!({
                "archive_id": "arch-1",
                "archive_scope": "",
                "user_id": 42,
                "summary": "",
                "tokens_after": 0,
                "msgs_after": large_post.len(),
                "receipt": {
                    "status": "completed",
                    "turnId": "turn-99",
                    "attemptId": "att-7",
                    "resumeWitness": {"version": 1, "toolRoundCount": 32}
                },
                "post_messages": large_post,
            }),
        ];
        for (idx, payload) in payloads.iter().enumerate() {
            let op = if idx == 2 {
                "compaction_archive.update_summary"
            } else {
                "turn.event.record"
            };
            let legacy = legacy_command_id(&identity, op, payload);
            let streamed = streaming_command_id(&identity, op, payload);
            assert_eq!(
                streamed, legacy,
                "streaming SHA-256 command_id diverged on payload #{idx}"
            );
        }
    }

    #[test]
    fn plan_turn_event_batch_chunks_splits_oversized_batches_proactively() {
        let budget = EventBatchBudget {
            max_carried_bytes: CONTRACTED_TOFUDB_MAX_CARRIED_PAYLOAD_BYTES
                - CONTRACTED_TOFUDB_TRANSACTION_HEADROOM_BYTES,
            event_envelope_bytes: 8,
            stream_segment_header_bytes: 64,
            stream_event_header_bytes: 32,
            metadata_base_bytes: 256,
            metadata_task_id_copies: 4,
            metadata_type_copies: 2,
        };

        // 1. Small batch stays in a single chunk.
        let small: Vec<Value> = (0..5)
            .map(|i| json!({"type": "delta", "content": format!("chunk-{i}")}))
            .collect();
        assert_eq!(
            plan_turn_event_batch_chunks_with_budget(&small, budget, "task-1"),
            vec![0..5]
        );

        // 2. Multi-event batch exceeding 1.5 MiB ordinary-commit limit splits proactively in FIFO order.
        let medium_body = "x".repeat(600 * 1024);
        let medium: Vec<Value> = (0..4)
            .map(|_| json!({"type": "tool_complete", "toolContent": medium_body}))
            .collect();
        let ranges = plan_turn_event_batch_chunks_with_budget(&medium, budget, "task-1");
        assert_eq!(
            ranges,
            vec![0..2, 2..4],
            "4x600KiB must split into 2x2 chunks"
        );
        for r in &ranges {
            let sum: usize = medium[r.clone()]
                .iter()
                .map(|ev| budget.event_cost(ev, "task-1"))
                .sum();
            assert!(sum <= budget.max_carried_bytes);
        }

        // 3. Single oversized event (> 1.5 MiB) is isolated into its own 1-event chunk
        //    so it submits alone via `turn.event.record` without dragging neighbors into refusal.
        let huge_body = "y".repeat(budget.max_carried_bytes + 64 * 1024);
        let mixed = vec![
            json!({"type": "delta", "content": "before"}),
            json!({"type": "tool_complete", "toolContent": huge_body}),
            json!({"type": "delta", "content": "after"}),
        ];
        assert_eq!(
            plan_turn_event_batch_chunks_with_budget(&mixed, budget, "task-1"),
            vec![0..1, 1..2, 2..3]
        );
    }
}
