//! Periodic detection of a live worker attempt that stopped making durable progress.
//!
//! Single owner: the existing 15 s project-dispatch / watchdog liveness sweep in
//! `project_dispatch_service::spawn_multi_owner_sweeper` calls
//! [`sweep_stalled_worker_attempts`] on every tick. It already owns worker
//! cancellation (`DispatchEffectPort::abort_worker`), coordinator waking
//! (`DispatchEffectPort::wake_coordinator`) and periodic watchdog attention.
//!
//! The stalled bound is the one existing predicate
//! (`tofu_project::topology_tracker::worker_progress_stalled` /
//! `WORKER_NO_PROGRESS_BUDGET_MS`), not a new tuning knob. Every automatic
//! cancellation names itself through the closed `cancel_cause::CancelRecord`
//! (cause + actor + note), releases pending steers/follow-ups through the
//! existing deterministic `queue.enqueue` ids, and wakes the lead with
//! assignment id, attempt id, stale duration and the last tool step.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use tofu_contracts::cancel_cause::{self, CancelActor, CancelRecord};
use tofu_project::dag_pump::AbortWorkerCommand;
use tofu_project::topology_tracker::{worker_progress_stalled, WORKER_NO_PROGRESS_BUDGET_MS};

use super::{DispatchEffectPort, DispatchError};
use crate::routes::NativeRoutes;

const WORKER_ASSIGNMENT_NAMESPACE: &str = tofu_contracts::worker_assignment::NAMESPACE;
const LEGACY_ASSIGNMENT_KEY_PREFIX: &str = "asgn-";
const ACTIVE_TASK_KINDS: [&str; 2] = ["conversation-attempt", "conversation-plan"];
/// Actor tool name stamped on an automatic stalled-attempt cancellation.
const REAPER_TOOL: &str = "stalled_worker_reaper";

/// One live worker attempt proven stalled, with the evidence the lead wake names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StalledWorkerFinding {
    pub assignment_id: String,
    pub parent_conv_id: String,
    pub worker_conv_id: String,
    pub attempt_id: String,
    pub turn_id: String,
    pub project_path: String,
    pub last_progress_ms: i64,
    pub stale_ms: i64,
    pub last_tool_step: String,
}

fn parse_timestamp_ms(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    let norm = |f: f64| -> Option<i64> {
        if !(f > 0.0 && f.is_finite()) {
            return None;
        }
        Some(if f < 1_000_000_000_000.0 {
            (f * 1000.0) as i64
        } else {
            f as i64
        })
    };
    if let Some(n) = value.as_u64() {
        return norm(n as f64);
    }
    if let Some(f) = value.as_f64() {
        return norm(f);
    }
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(f) = text.parse::<f64>() {
        return norm(f);
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn first_ts(values: &[Option<&Value>]) -> Option<i64> {
    values.iter().find_map(|v| parse_timestamp_ms(*v))
}

fn newest_worker_turn<'a>(turns: &'a [Value], attempt_id: &str) -> Option<&'a Value> {
    turns
        .iter()
        .rev()
        .find(|t| {
            t.get("currentAttemptId")
                .or_else(|| t.get("attemptId"))
                .and_then(Value::as_str)
                == Some(attempt_id)
        })
        .or_else(|| {
            turns.iter().rev().find(|t| {
                matches!(
                    t.get("status").and_then(Value::as_str),
                    Some("running" | "pending")
                )
            })
        })
        .or_else(|| turns.last())
}

/// Stable timestamp for requeued steer payloads: the attempt's turn
/// document's persisted `createdAt` (falling back to `updatedAt`). The
/// sweep never mutates the turn, so the same command id keeps a
/// byte-identical payload across ticks.
fn worker_turn_stable_ts(turns: &[Value], attempt_id: &str) -> i64 {
    newest_worker_turn(turns, attempt_id)
        .and_then(|turn| first_ts(&[turn.get("createdAt"), turn.get("updatedAt")]))
        .unwrap_or(0)
}

fn tool_rounds(turn: &Value) -> Option<&Vec<Value>> {
    turn.pointer("/projection/toolRounds")
        .or_else(|| turn.get("toolRounds"))
        .and_then(Value::as_array)
}

fn last_tool_step_summary(turn: Option<&Value>) -> String {
    let Some(turn) = turn else {
        return "none".to_owned();
    };
    if let Some(last) = tool_rounds(turn).and_then(|rounds| rounds.last()) {
        let tool = last
            .get("toolName")
            .or_else(|| last.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("tool");
        let status = last
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("running");
        return format!("[{tool}: {status}]");
    }
    if let Some(content) = turn
        .pointer("/projection/content")
        .or_else(|| turn.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let excerpt: String = content.chars().take(120).collect();
        return format!("[assistant: {excerpt}]");
    }
    "none".to_owned()
}

fn turn_blocked_on_human(turn: &Value) -> bool {
    use tofu_contracts::conversation_supervision::{
        extract_turn_pending_questions, turn_ended_awaiting_human, turn_has_awaiting_stdin,
    };
    if !extract_turn_pending_questions(turn).is_empty()
        || turn_has_awaiting_stdin(turn)
        || turn_ended_awaiting_human(turn)
    {
        return true;
    }
    tool_rounds(turn).is_some_and(|rounds| {
        rounds.iter().any(|round| {
            matches!(
                round.get("status").and_then(Value::as_str),
                Some("awaiting_human" | "pending_approval" | "awaiting_stdin")
            )
        })
    })
}

/// Pure stalled-worker predicate over durable documents: a running worker
/// attempt with a live job whose last proven progress is older than the existing
/// no-progress budget, and which is not waiting on a pending human
/// question/approval.
pub(crate) fn evaluate_stalled_worker_attempt(
    now_ms: i64,
    assignment: &Value,
    attempt: &Value,
    attempt_id: &str,
    conversation_doc: &Value,
    turns: &[Value],
) -> Option<StalledWorkerFinding> {
    let status = attempt.get("status").and_then(Value::as_str).unwrap_or("");
    if !matches!(status, "running" | "pending") {
        return None;
    }
    let assignment_id = assignment
        .get("assignment_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let worker_conv_id = assignment
        .get("worker_conversation_id")
        .or_else(|| assignment.get("workerConversationId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let parent_conv_id = assignment
        .get("parent_conversation_id")
        .or_else(|| assignment.get("parentConversationId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let turn = newest_worker_turn(turns, attempt_id);
    if let Some(turn) = turn {
        if turn_blocked_on_human(turn) {
            return None;
        }
    }
    let meta = conversation_doc.get("metadata").unwrap_or(conversation_doc);
    let mut last_progress_ms = first_ts(&[
        attempt.get("startedAt"),
        attempt.get("createdAt"),
        meta.get("updated_at"),
        meta.get("updatedAt"),
        meta.get("updatedAtMs"),
        conversation_doc.get("updated_at"),
        conversation_doc.get("updatedAt"),
        conversation_doc.get("updatedAtMs"),
    ])
    .unwrap_or(0);
    if let Some(turn) = turn {
        if let Some(ts) = first_ts(&[turn.get("updatedAt"), turn.get("updated_at")]) {
            last_progress_ms = last_progress_ms.max(ts);
        }
        if let Some(rounds) = tool_rounds(turn) {
            for round in rounds {
                if let Some(ts) = first_ts(&[
                    round.get("execTimingAtMs"),
                    round.get("execStartTs"),
                    round.get("updatedAt"),
                ]) {
                    last_progress_ms = last_progress_ms.max(ts);
                }
            }
        }
    }
    if last_progress_ms <= 0 || !worker_progress_stalled(last_progress_ms, now_ms) {
        return None;
    }
    let stale_ms = now_ms.saturating_sub(last_progress_ms);
    let turn_id = turn
        .and_then(|t| t.get("turnId").or_else(|| t.get("id")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(StalledWorkerFinding {
        assignment_id,
        parent_conv_id,
        worker_conv_id,
        attempt_id: attempt_id.to_owned(),
        turn_id,
        project_path: assignment
            .get("project_path")
            .or_else(|| assignment.get("projectPath"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        last_progress_ms,
        stale_ms,
        last_tool_step: last_tool_step_summary(turn),
    })
}

async fn list_owned_assignments(
    routes: &NativeRoutes,
    user_id: i64,
) -> Vec<(String, Value, Option<u64>)> {
    const PAGE: usize = 1000;
    let mut out: Vec<(String, Value, Option<u64>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let prefixed = format!("{user_id}:");
    for prefix in [prefixed.as_str(), LEGACY_ASSIGNMENT_KEY_PREFIX] {
        let mut after_key: Option<String> = None;
        loop {
            let mut q = Map::new();
            q.insert("namespace".into(), json!(WORKER_ASSIGNMENT_NAMESPACE));
            q.insert("user_id".into(), json!(user_id));
            q.insert("prefix".into(), json!(prefix));
            q.insert("limit".into(), json!(PAGE));
            if let Some(cursor) = after_key.as_deref() {
                q.insert("after_key".into(), json!(cursor));
            }
            let Ok(raw) = routes.query("record.list", q).await else {
                break;
            };
            let rows = match raw {
                Value::Array(items) => items,
                Value::Object(obj) => obj
                    .get("records")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            let count = rows.len();
            let last_key = rows
                .last()
                .and_then(|r| r.get("key"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            for row in rows {
                let key = row["key"].as_str().unwrap_or("").to_owned();
                let val = row["value"].clone();
                if !val.is_object() {
                    continue;
                }
                if prefix == LEGACY_ASSIGNMENT_KEY_PREFIX {
                    if let Some(owner) = val.get("owner").and_then(Value::as_u64) {
                        if owner != user_id as u64 {
                            continue;
                        }
                    }
                }
                let aid = val["assignment_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&key)
                    .to_owned();
                if seen.insert(aid) {
                    out.push((key, val, row.get("version").and_then(Value::as_u64)));
                }
            }
            if count < PAGE {
                break;
            }
            match last_key {
                Some(next) if after_key.as_deref() != Some(next.as_str()) => after_key = Some(next),
                _ => break,
            }
        }
    }
    out
}

fn job_conv_id(job: &Value) -> Option<&str> {
    job.get("conversationId")
        .or_else(|| job.get("convId"))
        .or_else(|| job.get("conversation_id"))
        .or_else(|| job.pointer("/payload/conversationId"))
        .or_else(|| job.pointer("/payload/conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn job_task_id(job: &Value) -> Option<&str> {
    job.get("taskId")
        .or_else(|| job.get("task_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn job_is_suspended(job: &Value) -> bool {
    job.get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("suspended"))
}

/// Release the attempt's pending committed steers to the worker conversation
/// queue, reusing the engine's deterministic `StorageQueueSteerRequeue` ids so
/// a later engine settlement requeue is idempotent.
///
/// Returns the number of released steers. Any enqueue failure is surfaced so the
/// caller can keep the reap claim pending for retry instead of confirming a
/// partial release.
///
/// The requeued message/payload timestamps use `stable_ts` (the attempt
/// turn's persisted creation time, passed in by the caller), never the sweep
/// tick, so retries keep byte-identical payloads.
async fn release_pending_steers(
    routes: &NativeRoutes,
    user_id: i64,
    worker_conv_id: &str,
    attempt_id: &str,
    turns: &[Value],
    stable_ts: i64,
) -> Result<usize, DispatchError> {
    let Some(turn) = newest_worker_turn(turns, attempt_id) else {
        return Ok(0);
    };
    let Some(records) = turn
        .pointer("/projection/_userSteerInjects")
        .or_else(|| turn.pointer("/_userSteerInjects"))
        .and_then(Value::as_array)
    else {
        return Ok(0);
    };
    let taken: Vec<String> = records
        .iter()
        .filter(|r| {
            matches!(
                r.get("deliveryState").and_then(Value::as_str),
                Some("delivered" | "queued")
            )
        })
        .filter_map(|r| r.get("blockId").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut released = 0usize;
    for record in records {
        if record.get("deliveryState").and_then(Value::as_str) != Some("pending") {
            continue;
        }
        let Some(block_id) = record.get("blockId").and_then(Value::as_str).filter(|b| {
            b.starts_with(tofu_contracts::turn_steer::BLOCK_PREFIX)
                && !taken.iter().any(|t| t == *b)
        }) else {
            continue;
        };
        let text = record
            .pointer("/author/text")
            .or_else(|| record.get("text"))
            .or_else(|| record.pointer("/previews/0/text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        let author = record.get("author").and_then(Value::as_object);
        let is_human = author.is_some_and(|a| {
            a.get("actor")
                .or_else(|| a.get("kind"))
                .and_then(Value::as_str)
                .is_none_or(|actor| actor == "human")
        });
        let requeue_cmd = format!("steer-requeue:{block_id}");
        let digest = crate::routes::sha256_hex(
            format!("{worker_conv_id}\n{attempt_id}\n{requeue_cmd}").as_bytes(),
        );
        let queue_id = format!("steer-rq-{}", &digest[..32]);
        // `stable_ts` is the attempt turn's persisted creation time, passed in
        // by the caller: command ids are deterministic, so the payload must be
        // byte-identical across retries (confirm failure / next-tick reap).
        let mut msg = Map::new();
        msg.insert("role".into(), json!("user"));
        msg.insert("content".into(), json!(text));
        msg.insert("text".into(), json!(text));
        msg.insert("timestamp".into(), json!(stable_ts));
        msg.insert("_msgId".into(), json!(requeue_cmd));
        if is_human {
            msg.insert("_steerFallback".into(), json!(true));
        } else {
            msg.insert("_isVirtualUser".into(), json!(true));
        }
        msg.insert("_requeuedFromSteer".into(), json!(block_id));
        if let Some(author) = author {
            msg.insert("author".into(), Value::Object(author.clone()));
            if let Some(origin) = author.get("origin") {
                msg.insert("origin".into(), origin.clone());
            }
        }
        if let Some(images) = record
            .get("images")
            .and_then(Value::as_array)
            .filter(|i| !i.is_empty())
        {
            msg.insert("images".into(), Value::Array(images.clone()));
        }
        let payload = json!({
            "user_id": user_id,
            "conv_id": worker_conv_id,
            "queue_id": queue_id,
            "kind": if is_human { "real" } else { "peer_msg" },
            "priority": if is_human {
                tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
            } else {
                tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE
            },
            "message": Value::Object(msg),
            "config": Value::Object(Map::new()),
            "created_at_ms": stable_ts,
        });
        // Deterministic command id: retries after a partial reap must not
        // create a duplicate queue entry (queue.enqueue dedupes by command id).
        let enqueue_cmd = format!(
            "stalled-worker-steer-requeue:{attempt_id}:{}",
            &digest[..32]
        );
        routes
            .command(
                "queue.enqueue",
                payload.as_object().cloned().unwrap_or_default(),
                Some(enqueue_cmd),
            )
            .await
            .map_err(DispatchError::from)?;
        released += 1;
    }
    Ok(released)
}

fn stale_worker_wake_brief(finding: &StalledWorkerFinding, attribution: &str) -> String {
    format!(
        "[Stalled Worker Attempt Cancelled]\n\
         Assignment: {aid}\n\
         Attempt: {attempt}\n\
         Worker conversation: {worker}\n\
         Stalled (no durable progress beyond the {budget}s no-progress budget; last tool step {step}).\n\
         Cancellation: {attribution}\n\
         The stalled attempt was cancelled automatically; its pending steers/follow-ups were released to the Worker queue. Re-dispatch the assignment (delegate_project_work or dispatch_project_assignment) or update the task board so the work is not lost.",
        aid = finding.assignment_id,
        attempt = finding.attempt_id,
        worker = finding.worker_conv_id,
        budget = WORKER_NO_PROGRESS_BUDGET_MS / 1000,
        step = finding.last_tool_step,
    )
}

/// True when this assignment already records the reaper's automatic
/// cancellation of `attempt_id` (structured `cancel_actor`/`cancel_note` or the
/// encoded `cancel_reason`). The engine settles `status` asynchronously, so the
/// marker is what keeps a no-op abort from re-aborting and re-waking every tick.
/// True when a reap claim exists but its abort was never confirmed. Such a
/// marker is retried on the next sweep instead of being treated as a completed
/// reap (covers abort failure, failed claim revert, and a crash after claim).
fn assignment_abort_retry_pending(assignment: &Value, attempt_id: &str) -> bool {
    let parsed = assignment
        .get("cancel_reason")
        .and_then(Value::as_str)
        .and_then(cancel_cause::parse);
    let reaper_actor = assignment
        .pointer("/cancel_actor/tool")
        .and_then(Value::as_str)
        .is_some_and(|tool| tool == REAPER_TOOL)
        || parsed
            .as_ref()
            .is_some_and(|record| record.actor.tool == REAPER_TOOL);
    if !reaper_actor {
        return false;
    }
    let note = assignment
        .get("cancel_note")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| parsed.map(|record| record.note));
    let Some(note) = note else {
        return false;
    };
    let attempt_token = format!("attempt={attempt_id}");
    if !note.split(';').any(|part| part.trim() == attempt_token) {
        return false;
    }
    [REAP_ABORT_PENDING_KEY, REAP_ABORT_FAILED_KEY]
        .iter()
        .any(|key| assignment.get(*key).and_then(Value::as_bool) == Some(true))
}

fn assignment_already_reaped(assignment: &Value, attempt_id: &str) -> bool {
    if assignment_abort_retry_pending(assignment, attempt_id) {
        return false;
    }
    let parsed = assignment
        .get("cancel_reason")
        .and_then(Value::as_str)
        .and_then(cancel_cause::parse);
    let reaper_actor = assignment
        .pointer("/cancel_actor/tool")
        .and_then(Value::as_str)
        .is_some_and(|tool| tool == REAPER_TOOL)
        || parsed
            .as_ref()
            .is_some_and(|record| record.actor.tool == REAPER_TOOL);
    if !reaper_actor {
        return false;
    }
    let note = assignment
        .get("cancel_note")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| parsed.map(|record| record.note));
    let Some(note) = note else {
        return false;
    };
    let attempt_token = format!("attempt={attempt_id}");
    note.split(';').any(|part| part.trim() == attempt_token)
}

/// Append one coordinator-wake lead-audit record off the Tokio runtime
/// (the durable lead-audit append is synchronous filesystem I/O).
#[allow(clippy::too_many_arguments)]
async fn append_coordinator_wake_audit(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    target_conv: &str,
    wake_key: &str,
    outcome: &str,
    reason: &str,
    error: Option<&str>,
) {
    let logs_dir = routes.logs_dir();
    let project = project.to_owned();
    let target_conv = target_conv.to_owned();
    let wake_key = wake_key.to_owned();
    let outcome = outcome.to_owned();
    let reason = reason.to_owned();
    let error = error.map(str::to_owned);
    let joined = crate::spawn_blocking(move || {
        super::dispatch_events::record_coordinator_wake(
            &logs_dir,
            owner,
            &project,
            &target_conv,
            &wake_key,
            &outcome,
            &reason,
            error.as_deref(),
        );
    })
    .await;
    if let Err(error) = joined {
        eprintln!("tofu-front-host: stalled worker wake audit append task failed: {error}");
    }
}

const PENDING_COORDINATOR_WAKE_NAMESPACE: &str = "project.coordinator_wake.pending.v1";
/// Assignment marker states written by the reaper's cancel-claim CAS.
///
/// A claim is durable before `abort_worker` runs. `pending` means the abort
/// has not been acknowledged yet (crash or failed rollback); it must remain
/// retryable on the next sweep even though the engine may have settled the
/// attempt. `failed` records that `abort_worker` failed and the claim could
/// not be reverted; the next sweep retries the abort instead of skipping the
/// attempt forever. A confirmed reap removes both keys.
const REAP_ABORT_PENDING_KEY: &str = "stalled_reap_abort_pending";
const REAP_ABORT_FAILED_KEY: &str = "stalled_reap_abort_failed";

fn unique_command_id(prefix: &str) -> String {
    let nonce = crate::routes::random_hex(8).unwrap_or_else(|_| {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        format!(
            "{:x}-{:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    });
    format!("{prefix}:{nonce}")
}

/// True when storage refused a command id because its stored receipt named a
/// different request. Unlike a version CAS conflict this is never a
/// concurrency skip: every mutating attempt below uses a fresh command id.
fn is_command_id_reuse(error: &DispatchError) -> bool {
    error.message().contains("command_id was reused")
}

/// True only for a real optimistic-version CAS conflict. Command-id reuse is
/// explicitly excluded so it propagates instead of being swallowed as a race.
fn is_version_conflict(error: &DispatchError) -> bool {
    error.is_conflict() && !is_command_id_reuse(error)
}

#[derive(Debug, Clone)]
struct PendingCoordinatorWake {
    key: String,
    /// Durable record version observed by `record.list`. The drain CAS claim
    /// fences on it, so two concurrent sweeps can never claim one row twice.
    version: u64,
    project_path: String,
    target_conv_id: String,
    brief: String,
    reason: String,
}

fn pending_wake_record_key(wake_key: &str) -> String {
    wake_key.to_owned()
}

/// Durable payload of one pending coordinator wake, written before any
/// `wake_coordinator` call and rewritten verbatim by the drain CAS claim.
fn pending_wake_payload(
    wake_key: &str,
    project_path: &str,
    target_conv_id: &str,
    brief: &str,
    reason: &str,
) -> Value {
    json!({
        "wake_key": wake_key,
        "project_path": project_path,
        "target_conv_id": target_conv_id,
        "brief": brief,
        "reason": reason,
    })
}

/// The durable version a `record.put` committed. Every later CAS claim/delete
/// fences on it, so a response without one is a protocol failure, never a
/// silent `None`.
fn durable_put_version(result: &Value) -> Result<u64, DispatchError> {
    result
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            DispatchError::Unavailable(
                "record.put committed without a durable version; refusing an unfenced wake"
                    .to_owned(),
            )
        })
}

fn unreadable_pending_wake(detail: impl std::fmt::Display) -> DispatchError {
    DispatchError::Unavailable(format!(
        "pending coordinator wake record is unreadable: {detail}"
    ))
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn pending_wake_from_row(item: &Value) -> Result<PendingCoordinatorWake, DispatchError> {
    if !item.is_object() {
        return Err(unreadable_pending_wake(format!(
            "record.list row is {} instead of an object",
            json_kind(item)
        )));
    }
    let key = item
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| unreadable_pending_wake("record.list row has no key"))?
        .to_owned();
    let version = item
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| unreadable_pending_wake(format!("row {key} has no durable version")))?;
    let value = item
        .get("value")
        .filter(|value| value.is_object())
        .ok_or_else(|| unreadable_pending_wake(format!("row {key} value is not an object")))?;
    let text = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let project_path = text("project_path")
        .ok_or_else(|| unreadable_pending_wake(format!("row {key} has no project_path")))?;
    let target_conv_id = text("target_conv_id")
        .ok_or_else(|| unreadable_pending_wake(format!("row {key} has no target_conv_id")))?;
    Ok(PendingCoordinatorWake {
        key,
        version,
        project_path,
        target_conv_id,
        brief: text("brief").unwrap_or_default(),
        reason: text("reason").unwrap_or_else(|| "stalled_worker_attempt".to_owned()),
    })
}

async fn list_pending_coordinator_wakes(
    routes: &NativeRoutes,
    user_id: i64,
) -> Result<Vec<PendingCoordinatorWake>, DispatchError> {
    const PAGE_LIMIT: usize = 200;
    let mut all_wakes = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut params = Map::from_iter([
            (
                "namespace".to_owned(),
                json!(PENDING_COORDINATOR_WAKE_NAMESPACE),
            ),
            ("user_id".to_owned(), json!(user_id)),
            ("prefix".to_owned(), json!("")),
            ("limit".to_owned(), json!(PAGE_LIMIT)),
        ]);
        if let Some(cursor) = after_key.as_deref() {
            params.insert("after_key".to_owned(), json!(cursor));
        }
        let raw = routes.query("record.list", params).await?;
        let items = match raw {
            Value::Array(items) => items,
            Value::Object(mut obj) => match obj.remove("items").or_else(|| obj.remove("rows")) {
                Some(Value::Array(items)) => items,
                Some(other) => {
                    return Err(unreadable_pending_wake(format!(
                        "record.list items is {} instead of an array",
                        json_kind(&other)
                    )))
                }
                None => return Err(unreadable_pending_wake("record.list response has no items")),
            },
            other => {
                return Err(unreadable_pending_wake(format!(
                    "record.list response is {} instead of an array or object",
                    json_kind(&other)
                )))
            }
        };
        let page_len = items.len();
        let last_key = items
            .last()
            .and_then(|row| row.get("key").and_then(Value::as_str))
            .map(str::to_owned);
        for row in &items {
            all_wakes.push(pending_wake_from_row(row)?);
        }
        if page_len < PAGE_LIMIT {
            break;
        }
        match last_key {
            Some(next) if after_key.as_deref() != Some(next.as_str()) => after_key = Some(next),
            _ => break,
        }
    }
    Ok(all_wakes)
}

/// Persist one pending coordinator wake before any `wake_coordinator` call and
/// return the durable version the claim/delete CAS must fence on. A failed
/// persist is returned, never swallowed: the caller must not wake the lead
/// without a durable retry record.
#[allow(clippy::too_many_arguments)]
async fn enqueue_pending_coordinator_wake(
    routes: &NativeRoutes,
    user_id: i64,
    wake_key: &str,
    project_path: &str,
    target_conv_id: &str,
    brief: &str,
    reason: &str,
) -> Result<u64, DispatchError> {
    let result = routes
        .command(
            "record.put",
            Map::from_iter([
                (
                    "namespace".to_owned(),
                    json!(PENDING_COORDINATOR_WAKE_NAMESPACE),
                ),
                ("user_id".to_owned(), json!(user_id)),
                ("key".to_owned(), json!(pending_wake_record_key(wake_key))),
                (
                    "value".to_owned(),
                    pending_wake_payload(wake_key, project_path, target_conv_id, brief, reason),
                ),
            ]),
            Some(unique_command_id(&format!(
                "coordinator-wake-pending:{wake_key}"
            ))),
        )
        .await?;
    durable_put_version(&result)
}

/// CAS claim one listed pending wake: rewrite the same payload fenced on the
/// version `record.list` returned. A concurrent sweep that listed the same row
/// loses the fence with a conflict and skips instead of waking twice.
async fn claim_pending_coordinator_wake(
    routes: &NativeRoutes,
    user_id: i64,
    item: &PendingCoordinatorWake,
) -> Result<u64, DispatchError> {
    let result = routes
        .command(
            "record.put",
            Map::from_iter([
                (
                    "namespace".to_owned(),
                    json!(PENDING_COORDINATOR_WAKE_NAMESPACE),
                ),
                ("user_id".to_owned(), json!(user_id)),
                ("key".to_owned(), json!(pending_wake_record_key(&item.key))),
                (
                    "value".to_owned(),
                    pending_wake_payload(
                        &item.key,
                        &item.project_path,
                        &item.target_conv_id,
                        &item.brief,
                        &item.reason,
                    ),
                ),
                ("expected_version".to_owned(), json!(item.version)),
            ]),
            Some(unique_command_id(&format!(
                "coordinator-wake-claim:{}:{}",
                item.key, item.version
            ))),
        )
        .await?;
    durable_put_version(&result)
}

/// Delete the pending record fenced on the claimed version. An absent record
/// (`not_found`, or the authority's `{"deleted": false}`) is already delivered;
/// every other failure — including a version conflict — is returned so the
/// record stays pending for the next sweep instead of a silent false success.
async fn delete_pending_coordinator_wake(
    routes: &NativeRoutes,
    user_id: i64,
    wake_key: &str,
    expected_version: u64,
) -> Result<(), DispatchError> {
    let payload = Map::from_iter([
        (
            "namespace".to_owned(),
            json!(PENDING_COORDINATOR_WAKE_NAMESPACE),
        ),
        ("user_id".to_owned(), json!(user_id)),
        ("key".to_owned(), json!(pending_wake_record_key(wake_key))),
        ("expected_version".to_owned(), json!(expected_version)),
    ]);
    match routes
        .command(
            "record.delete",
            payload,
            Some(unique_command_id(&format!(
                "coordinator-wake-delivered:{wake_key}:{expected_version}"
            ))),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.code == "not_found" || error.code == "database_not_found" => Ok(()),
        Err(error) => Err(DispatchError::from(error)),
    }
}

/// Serializes the pending-wake delivery section inside this process: two
/// sweeps that both listed the same pending row would otherwise claim it in
/// turn (the second lists the post-claim version) and wake the lead twice.
/// The durable `expected_version` CAS still fences every cross-process writer.
static PENDING_WAKE_DRAIN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn drain_pending_coordinator_wakes(
    routes: &NativeRoutes,
    user_id: i64,
    port: &Arc<dyn DispatchEffectPort>,
) -> Result<(), DispatchError> {
    let _drain = PENDING_WAKE_DRAIN.lock().await;
    for item in list_pending_coordinator_wakes(routes, user_id).await? {
        // Claim before waking: only the sweep that wins the version fence
        // delivers this wake; a concurrent sweeper skips the row.
        let claimed_version = match claim_pending_coordinator_wake(routes, user_id, &item).await {
            Ok(version) => version,
            Err(error) if is_version_conflict(&error) => continue,
            Err(error) => return Err(error),
        };
        let wake_port = Arc::clone(port);
        let project = item.project_path.clone();
        let target = item.target_conv_id.clone();
        let wake_key = item.key.clone();
        let brief = item.brief.clone();
        let wake = match crate::spawn_blocking(move || {
            wake_port.wake_coordinator(user_id, &project, &target, &wake_key, &brief)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(format!("coordinator wake task failed: {error}")),
        };
        match wake {
            Ok(outcome) => {
                append_coordinator_wake_audit(
                    routes,
                    user_id,
                    &item.project_path,
                    &item.target_conv_id,
                    &item.key,
                    outcome.as_str(),
                    &item.reason,
                    None,
                )
                .await;
                // Delete first so a successful delivery is not retried; a delete
                // failure propagates and leaves the claimed record pending.
                delete_pending_coordinator_wake(routes, user_id, &item.key, claimed_version)
                    .await?;
            }
            Err(error) => {
                append_coordinator_wake_audit(
                    routes,
                    user_id,
                    &item.project_path,
                    &item.target_conv_id,
                    &item.key,
                    "error",
                    &item.reason,
                    Some(&error),
                )
                .await;
                // Leave pending record for the next sweep (existing 15s timer).
            }
        }
    }
    Ok(())
}

/// Detect live worker attempts whose durable progress froze beyond the existing
/// no-progress budget, cancel them through the existing cancel path with a named
/// cause/actor, release their pending steers, and wake the lead to re-dispatch.
/// Runs on every 15 s project-dispatch sweep tick.
pub(crate) async fn sweep_stalled_worker_attempts(
    routes: &NativeRoutes,
    user_id: i64,
    port: Arc<dyn DispatchEffectPort>,
    now_ms: i64,
) -> Result<usize, DispatchError> {
    // Retry any coordinator wakes that failed on a previous sweep. Uses the
    // existing sweep timer (no new knob) and the wakeKey as the idempotency key.
    drain_pending_coordinator_wakes(routes, user_id, &port).await?;

    let assignments = list_owned_assignments(routes, user_id).await;
    if assignments.is_empty() {
        return Ok(0);
    }
    let mut active_jobs: Vec<Value> = Vec::new();
    if let Ok(raw) = routes
        .query(
            "worker_job.active.list",
            Map::from_iter([
                ("user_id".to_owned(), json!(user_id)),
                ("task_kinds".to_owned(), json!(ACTIVE_TASK_KINDS)),
            ]),
        )
        .await
    {
        active_jobs = match raw {
            Value::Array(items) => items,
            Value::Object(obj) => obj
                .get("items")
                .or_else(|| obj.get("jobs"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
    }
    let live_convs: std::collections::HashSet<String> = active_jobs
        .iter()
        .filter(|job| !job_is_suspended(job))
        .filter_map(|job| job_conv_id(job).map(str::to_owned))
        .collect();
    let live_tasks: std::collections::HashSet<String> = active_jobs
        .iter()
        .filter(|job| !job_is_suspended(job))
        .filter_map(|job| job_task_id(job).map(str::to_owned))
        .collect();

    let mut cancelled = 0usize;
    for (assignment_key, assignment, assignment_version) in assignments {
        if assignment.get("status").and_then(Value::as_str) != Some("running") {
            continue;
        }
        let Some(worker_conv_id) = assignment
            .get("worker_conversation_id")
            .or_else(|| assignment.get("workerConversationId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let _assignment_id = assignment
            .get("assignment_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| assignment_key.clone());
        let task_id = assignment
            .get("task_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "conversation-attempt:{}",
                    assignment["attempt_id"].as_str().unwrap_or("")
                )
            });
        // Only an in-flight attempt (live non-suspended job for this worker).
        if !live_convs.contains(&worker_conv_id) && !live_tasks.contains(&task_id) {
            continue;
        }
        let attempt_id = assignment
            .get("attempt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                task_id
                    .strip_prefix("conversation-attempt:")
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        if attempt_id.is_empty() {
            continue;
        }
        if assignment_already_reaped(&assignment, &attempt_id) {
            continue;
        }
        let Ok(attempt_doc) = routes
            .query(
                "turn.attempt.get",
                Map::from_iter([
                    ("user_id".to_owned(), json!(user_id)),
                    ("attempt_id".to_owned(), json!(attempt_id)),
                    ("include_execution_config".to_owned(), json!(false)),
                ]),
            )
            .await
        else {
            continue;
        };
        if !attempt_doc.is_object() {
            continue;
        }
        let Ok(conversation_doc) = routes
            .query(
                "conversation.get",
                Map::from_iter([
                    ("user_id".to_owned(), json!(user_id)),
                    ("conv_id".to_owned(), json!(worker_conv_id)),
                    ("derive_messages".to_owned(), json!(false)),
                ]),
            )
            .await
        else {
            continue;
        };
        let turns: Vec<Value> = routes
            .query(
                "turn.sync.snapshot",
                Map::from_iter([
                    ("user_id".to_owned(), json!(user_id)),
                    ("conversation_id".to_owned(), json!(worker_conv_id)),
                    ("turn_limit".to_owned(), json!(2)),
                ]),
            )
            .await
            .ok()
            .and_then(|v| v.get("turns").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let Some(finding) = evaluate_stalled_worker_attempt(
            now_ms,
            &assignment,
            &attempt_doc,
            &attempt_id,
            &conversation_doc,
            &turns,
        ) else {
            continue;
        };
        let actor = CancelActor::new(
            finding.parent_conv_id.clone(),
            if finding.turn_id.is_empty() {
                finding.attempt_id.clone()
            } else {
                finding.turn_id.clone()
            },
            REAPER_TOOL,
        );
        let note = format!(
            "stalled > {}s no-progress budget; attempt={}; last_step={}; assignment={}",
            WORKER_NO_PROGRESS_BUDGET_MS / 1000,
            finding.attempt_id,
            finding.last_tool_step,
            finding.assignment_id,
        );
        let record = CancelRecord::new(cancel_cause::COORDINATOR_CANCEL, actor, note);
        let reason = record.encode();
        // Name the cancellation in the assignment record's existing cancel_*
        // attribution fields; status/settlement stays owned by the engine so the
        // Worker's work claims, HEAD and diff stat are preserved.
        //
        // The marker is the reap CLAIM: the CAS on the version `record.list`
        // returned makes exactly one sweep the owner of this attempt, so a
        // concurrent sweep skips instead of aborting, steering and waking twice.
        let mut updated = assignment.clone();
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("cancel_reason".into(), json!(reason));
            obj.insert("cancel_cause".into(), json!(record.cause));
            obj.insert("cancel_actor".into(), record.actor.to_json());
            obj.insert("cancel_note".into(), json!(record.note));
            let iso = chrono::DateTime::from_timestamp_millis(now_ms)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_default();
            obj.insert("updated_at".into(), json!(iso));
            obj.insert("updated_at_ms".into(), json!(now_ms));
            // The abort has not been acknowledged yet: a crash, abort failure
            // or failed rollback leaves this claim retryable instead of looking
            // like a finished reap on the next sweep.
            obj.insert(REAP_ABORT_PENDING_KEY.into(), json!(true));
            obj.remove(REAP_ABORT_FAILED_KEY);
        }
        let marker_version = match routes
            .command(
                "record.put",
                Map::from_iter([
                    ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                    ("user_id".to_owned(), json!(user_id)),
                    ("key".to_owned(), json!(assignment_key)),
                    ("value".to_owned(), updated.clone()),
                    ("expected_version".to_owned(), json!(assignment_version)),
                ]),
                Some(unique_command_id(&format!(
                    "stalled-worker-cancel:{}:{}",
                    finding.assignment_id, finding.attempt_id
                ))),
            )
            .await
        {
            Ok(result) => durable_put_version(&result)?,
            Err(error) => {
                let error = DispatchError::from(error);
                if is_version_conflict(&error) {
                    // Another writer advanced this assignment (a concurrent sweep
                    // already claimed the reap): skip it without touching the
                    // worker, its queue or the lead.
                    continue;
                }
                eprintln!(
                    "tofu-front-host: stalled worker cancel marker failed assignment={} attempt={}: {}",
                    finding.assignment_id,
                    finding.attempt_id,
                    error.message()
                );
                return Err(error);
            }
        };
        // `abort_worker` performs synchronous storage RPCs and blocking
        // loopback waits; keep them off the Tokio runtime.
        let abort_port = Arc::clone(&port);
        let abort_project = finding.project_path.clone();
        let abort_command = AbortWorkerCommand {
            node_id: finding.assignment_id.clone(),
            worker_conv_id: finding.worker_conv_id.clone(),
            reason: reason.clone(),
        };
        let abort = match crate::spawn_blocking(move || {
            abort_port.abort_worker(user_id, &abort_project, &abort_command)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(format!("abort worker task failed: {error}")),
        };
        if let Err(error) = abort {
            eprintln!(
                "tofu-front-host: stalled worker cancel failed assignment={} attempt={}: {error}",
                finding.assignment_id, finding.attempt_id
            );
            // Release the claim so the next sweep retries the cancellation: the
            // worker is still running and must not stay marked reaped.
            match routes
                .command(
                    "record.put",
                    Map::from_iter([
                        ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                        ("user_id".to_owned(), json!(user_id)),
                        ("key".to_owned(), json!(assignment_key)),
                        ("value".to_owned(), assignment.clone()),
                        ("expected_version".to_owned(), json!(marker_version)),
                    ]),
                    Some(unique_command_id(&format!(
                        "stalled-worker-cancel-revert:{}:{}",
                        finding.assignment_id, finding.attempt_id
                    ))),
                )
                .await
            {
                Ok(_) => continue,
                Err(revert_error) => {
                    let revert_error = DispatchError::from(revert_error);
                    eprintln!(
                        "tofu-front-host: stalled worker cancel revert failed assignment={} attempt={}: {}",
                        finding.assignment_id,
                        finding.attempt_id,
                        revert_error.message()
                    );
                    // Reverting failed, so the assignment still carries the
                    // claim marker. Rewrite it as an explicitly failed abort so
                    // the next sweep retries the abort (the pending key keeps
                    // `assignment_already_reaped` false) instead of skipping the
                    // attempt forever.
                    if let Some(obj) = updated.as_object_mut() {
                        obj.insert(REAP_ABORT_FAILED_KEY.into(), json!(true));
                    }
                    match routes
                        .command(
                            "record.put",
                            Map::from_iter([
                                ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                                ("user_id".to_owned(), json!(user_id)),
                                ("key".to_owned(), json!(assignment_key)),
                                ("value".to_owned(), updated.clone()),
                                ("expected_version".to_owned(), json!(marker_version)),
                            ]),
                            Some(unique_command_id(&format!(
                                "stalled-worker-cancel-failed:{}:{}",
                                finding.assignment_id, finding.attempt_id
                            ))),
                        )
                        .await
                    {
                        Ok(_) => return Err(revert_error),
                        Err(marker_error) => {
                            let marker_error = DispatchError::from(marker_error);
                            eprintln!(
                                "tofu-front-host: stalled worker cancel failed-marker write failed assignment={} attempt={}: {}",
                                finding.assignment_id,
                                finding.attempt_id,
                                marker_error.message()
                            );
                            return Err(marker_error);
                        }
                    }
                }
            }
        }
        let wake_key = format!(
            "stalled-worker-attempt:{}:{}",
            finding.assignment_id, finding.attempt_id
        );
        let brief = stale_worker_wake_brief(&finding, &record.render());
        // Persist the pending wake BEFORE waking the lead: a crash or a storage
        // fault between here and the wake leaves a durable retry record for the
        // next sweep instead of a lost coordinator notification.
        let pending_wake_version = enqueue_pending_coordinator_wake(
            routes,
            user_id,
            &wake_key,
            &finding.project_path,
            &finding.parent_conv_id,
            &brief,
            "stalled_worker_attempt",
        )
        .await?;
        // Release pending steers before confirming the reap. A release failure
        // keeps the claim pending (abort already acknowledged, pending markers
        // still present) so the next sweep retries; deterministic enqueue ids
        // make a successful retry idempotent. Only confirm after release
        // succeeds, so we never mark reaped while steers were dropped.
        // The requeued steer payloads carry the attempt turn's persisted
        // creation time, never the sweep tick, so retries stay byte-identical.
        let stable_ts = worker_turn_stable_ts(&turns, &finding.attempt_id);
        if let Err(error) = release_pending_steers(
            routes,
            user_id,
            &finding.worker_conv_id,
            &finding.attempt_id,
            &turns,
            stable_ts,
        )
        .await
        {
            eprintln!(
                "tofu-front-host: stalled worker steer release failed assignment={} attempt={}: {}",
                finding.assignment_id,
                finding.attempt_id,
                error.message()
            );
            // Keep the reap claim retryable but prevent drain_pending_coordinator_wakes
            // from delivering a stale wake before steers are released+confirmed.
            let mut failed = updated.clone();
            if let Some(obj) = failed.as_object_mut() {
                obj.insert(REAP_ABORT_FAILED_KEY.into(), json!(true));
            }
            let _ = routes
                .command(
                    "record.put",
                    Map::from_iter([
                        ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                        ("user_id".to_owned(), json!(user_id)),
                        ("key".to_owned(), json!(assignment_key.clone())),
                        ("value".to_owned(), failed),
                        ("expected_version".to_owned(), json!(marker_version)),
                    ]),
                    Some(unique_command_id(&format!(
                        "stalled-worker-release-failed:{}:{}",
                        finding.assignment_id, finding.attempt_id
                    ))),
                )
                .await;
            let _ =
                delete_pending_coordinator_wake(routes, user_id, &wake_key, pending_wake_version)
                    .await;
            return Err(error);
        }
        // Abort acknowledged, pending wake durable, and steers released: confirm
        // the reap so this attempt is not evaluated again. If the confirm CAS
        // fails the marker stays pending (retryable); release/wake are
        // idempotent so a retry is safe.
        let mut confirmed = updated.clone();
        if let Some(obj) = confirmed.as_object_mut() {
            obj.remove(REAP_ABORT_PENDING_KEY);
            obj.remove(REAP_ABORT_FAILED_KEY);
        }
        match routes
            .command(
                "record.put",
                Map::from_iter([
                    ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                    ("user_id".to_owned(), json!(user_id)),
                    ("key".to_owned(), json!(assignment_key)),
                    ("value".to_owned(), confirmed.clone()),
                    ("expected_version".to_owned(), json!(marker_version)),
                ]),
                Some(unique_command_id(&format!(
                    "stalled-worker-cancel-confirm:{}:{}",
                    finding.assignment_id, finding.attempt_id
                ))),
            )
            .await
        {
            Ok(_) => {}
            Err(error) => {
                let error = DispatchError::from(error);
                eprintln!(
                    "tofu-front-host: stalled worker cancel confirm failed assignment={} attempt={}: {}",
                    finding.assignment_id,
                    finding.attempt_id,
                    error.message()
                );
                // Mark the claim as failed-pending so the next sweep retries
                // (assignment_already_reaped returns false when _failed is set),
                // and drop the pending wake record so drain doesn't deliver a
                // stale wake before the retry confirms. Both are best-effort;
                // if they fail the marker stays pending and a later sweep/drain
                // remains idempotent via the stable wake key / command ids.
                let mut failed = updated.clone();
                if let Some(obj) = failed.as_object_mut() {
                    obj.insert(REAP_ABORT_FAILED_KEY.into(), json!(true));
                }
                let _ = routes
                    .command(
                        "record.put",
                        Map::from_iter([
                            ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                            ("user_id".to_owned(), json!(user_id)),
                            ("key".to_owned(), json!(assignment_key)),
                            ("value".to_owned(), failed),
                            ("expected_version".to_owned(), json!(marker_version)),
                        ]),
                        Some(unique_command_id(&format!(
                            "stalled-worker-cancel-confirm-failed:{}:{}",
                            finding.assignment_id, finding.attempt_id
                        ))),
                    )
                    .await;
                let _ = delete_pending_coordinator_wake(
                    routes,
                    user_id,
                    &wake_key,
                    pending_wake_version,
                )
                .await;
                return Err(error);
            }
        }
        // `wake_coordinator` performs synchronous storage RPCs and blocking
        // loopback control waits; keep it off the Tokio runtime.
        let wake_port = Arc::clone(&port);
        let wake_project = finding.project_path.clone();
        let wake_target = finding.parent_conv_id.clone();
        let wake_key_arg = wake_key.clone();
        let wake_brief = brief.clone();
        let wake = match crate::spawn_blocking(move || {
            wake_port.wake_coordinator(
                user_id,
                &wake_project,
                &wake_target,
                &wake_key_arg,
                &wake_brief,
            )
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(format!("coordinator wake task failed: {error}")),
        };
        match wake {
            Ok(outcome) => {
                append_coordinator_wake_audit(
                    routes,
                    user_id,
                    &finding.project_path,
                    &finding.parent_conv_id,
                    &wake_key,
                    outcome.as_str(),
                    "stalled_worker_attempt",
                    None,
                )
                .await;
                // Clear the retry record only after a delivered wake, fenced on
                // the persisted version; a delete failure keeps it pending.
                delete_pending_coordinator_wake(routes, user_id, &wake_key, pending_wake_version)
                    .await?;
            }
            Err(error) => {
                append_coordinator_wake_audit(
                    routes,
                    user_id,
                    &finding.project_path,
                    &finding.parent_conv_id,
                    &wake_key,
                    "error",
                    "stalled_worker_attempt",
                    Some(&error),
                )
                .await;
                // The persisted pending record is drained by the next sweep
                // tick (existing 15 s timer); the wakeKey keeps delivery
                // idempotent.
            }
        }
        port.wake_resident(user_id);
        cancelled += 1;
    }
    Ok(cancelled)
}

#[cfg(test)]
mod tests {
    use super::super::CoordinatorWakeOutcome;
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct TestStore {
        records: Mutex<BTreeMap<(String, String), (u64, Value)>>,
        attempts: Mutex<BTreeMap<String, Value>>,
        conversations: Mutex<BTreeMap<String, Value>>,
        turns: Mutex<BTreeMap<String, Value>>,
        jobs: Mutex<Vec<Value>>,
        commands: Mutex<Vec<(String, Map<String, Value>, Option<String>)>>,
        /// Production command-receipt dedup: command_id -> (operation, request
        /// digest, response). Same id + same request replays; same id with a
        /// different request fails with `database_conflict` COMMAND_ID_REUSED.
        receipts: Mutex<BTreeMap<String, (String, String, Value)>>,
        /// One-shot barrier concurrent sweeps wait on before their cancel-claim
        /// `record.put` executes, forcing both to race the same listed version.
        marker_put_barrier: Mutex<Option<std::sync::Arc<std::sync::Barrier>>>,
        /// One-shot fault for the abort-failure revert write.
        revert_put_fault: Mutex<Option<RouteStorageError>>,
        /// One-shot fault injection: `(namespace filter, error)`. `None` applies
        /// to the next `record.put` on any namespace.
        record_put_fault: Mutex<Option<(Option<String>, RouteStorageError)>>,
        record_delete_fault: Mutex<Option<RouteStorageError>>,
        record_list_fault: Mutex<Option<RouteStorageError>>,
        /// Optional one-shot fault for the next `queue.enqueue` command.
        queue_enqueue_fault: Mutex<Option<RouteStorageError>>,
        /// Fail `queue.enqueue` on the Nth call (1-based). Used to simulate partial release.
        queue_enqueue_fail_on_call: Mutex<Option<(usize, RouteStorageError)>>,
        /// Count of queue.enqueue attempts (including failed ones that reached the gate).
        queue_enqueue_attempts: Mutex<usize>,
        /// One-shot fault for the confirm record.put (assignment namespace, no pending marker).
        confirm_put_fault: Mutex<Option<RouteStorageError>>,
        /// Override the raw `record.list` result for the pending-wake namespace
        /// so a malformed/absent-items storage answer is testable.
        pending_list_shape: Mutex<Option<Value>>,
    }

    impl TestStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(BTreeMap::new()),
                attempts: Mutex::new(BTreeMap::new()),
                conversations: Mutex::new(BTreeMap::new()),
                turns: Mutex::new(BTreeMap::new()),
                jobs: Mutex::new(Vec::new()),
                commands: Mutex::new(Vec::new()),
                receipts: Mutex::new(BTreeMap::new()),
                marker_put_barrier: Mutex::new(None),
                revert_put_fault: Mutex::new(None),
                record_put_fault: Mutex::new(None),
                record_delete_fault: Mutex::new(None),
                record_list_fault: Mutex::new(None),
                queue_enqueue_fault: Mutex::new(None),
                queue_enqueue_fail_on_call: Mutex::new(None),
                queue_enqueue_attempts: Mutex::new(0),
                confirm_put_fault: Mutex::new(None),
                pending_list_shape: Mutex::new(None),
            }
        }

        fn fail_next_record_put(&self, error: RouteStorageError) {
            *self.record_put_fault.lock().unwrap() = Some((None, error));
        }

        fn fail_next_record_put_in(&self, namespace: &str, error: RouteStorageError) {
            *self.record_put_fault.lock().unwrap() = Some((Some(namespace.to_owned()), error));
        }

        fn arm_marker_put_barrier(&self, barrier: std::sync::Arc<std::sync::Barrier>) {
            *self.marker_put_barrier.lock().unwrap() = Some(barrier);
        }

        fn fail_next_assignment_revert(&self, error: RouteStorageError) {
            *self.revert_put_fault.lock().unwrap() = Some(error);
        }

        fn fail_next_record_delete(&self, error: RouteStorageError) {
            *self.record_delete_fault.lock().unwrap() = Some(error);
        }

        fn fail_next_record_list(&self, error: RouteStorageError) {
            *self.record_list_fault.lock().unwrap() = Some(error);
        }

        fn fail_next_queue_enqueue(&self, error: RouteStorageError) {
            *self.queue_enqueue_fault.lock().unwrap() = Some(error);
        }

        fn fail_queue_enqueue_on_call(&self, n: usize, error: RouteStorageError) {
            *self.queue_enqueue_fail_on_call.lock().unwrap() = Some((n, error));
        }

        fn fail_next_confirm_put(&self, error: RouteStorageError) {
            *self.confirm_put_fault.lock().unwrap() = Some(error);
        }

        fn return_pending_list_shape(&self, shape: Value) {
            *self.pending_list_shape.lock().unwrap() = Some(shape);
        }

        fn pending_wakes(&self) -> BTreeMap<String, (u64, Value)> {
            self.records
                .lock()
                .unwrap()
                .iter()
                .filter(|((ns, _), _)| ns == PENDING_COORDINATOR_WAKE_NAMESPACE)
                .map(|((_, key), (version, value))| (key.clone(), (*version, value.clone())))
                .collect()
        }
    }

    impl ApiStoragePort for TestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.list" => {
                    if let Some(error) = self.record_list_fault.lock().unwrap().take() {
                        return Err(error);
                    }
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ns == PENDING_COORDINATOR_WAKE_NAMESPACE {
                        if let Some(shape) = self.pending_list_shape.lock().unwrap().clone() {
                            return Ok(shape);
                        }
                    }
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let rows: Vec<Value> = self
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((r_ns, r_key), _)| r_ns == ns && r_key.starts_with(prefix))
                        .map(|((_, r_key), (ver, val))| {
                            json!({"key": r_key, "version": ver, "value": val})
                        })
                        .collect();
                    Ok(Value::Array(rows))
                }
                "worker_job.active.list" => Ok(Value::Array(self.jobs.lock().unwrap().clone())),
                "turn.attempt.get" => Ok(self
                    .attempts
                    .lock()
                    .unwrap()
                    .get(payload["attempt_id"].as_str().unwrap_or(""))
                    .cloned()
                    .unwrap_or(Value::Null)),
                "conversation.get" => Ok(self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(payload["conv_id"].as_str().unwrap_or(""))
                    .cloned()
                    .unwrap_or(Value::Null)),
                "turn.sync.snapshot" => Ok(self
                    .turns
                    .lock()
                    .unwrap()
                    .get(payload["conversation_id"].as_str().unwrap_or(""))
                    .cloned()
                    .unwrap_or(json!({"turns": []}))),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands.lock().unwrap().push((
                operation.to_owned(),
                payload.clone(),
                command_id.map(str::to_owned),
            ));
            let payload_digest = serde_json::to_string(payload).unwrap_or_default();
            if let Some(command_id) = command_id {
                let receipts = self.receipts.lock().unwrap();
                if let Some((stored_op, stored_digest, response)) = receipts.get(command_id) {
                    if stored_op == operation && stored_digest == &payload_digest {
                        return Ok(response.clone());
                    }
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "command_id was reused for a different request",
                        false,
                        None,
                        None,
                    ));
                }
            }
            let result = self.execute_command(operation, payload);
            if let (Ok(response), Some(command_id)) = (&result, command_id) {
                self.receipts.lock().unwrap().insert(
                    command_id.to_owned(),
                    (operation.to_owned(), payload_digest, response.clone()),
                );
            }
            result
        }
    }

    impl TestStore {
        fn execute_command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "queue.enqueue" {
                {
                    let mut n = self.queue_enqueue_attempts.lock().unwrap();
                    *n += 1;
                    let current = *n;
                    let mut on_call = self.queue_enqueue_fail_on_call.lock().unwrap();
                    let should_fail = on_call.as_ref().is_some_and(|(k, _)| *k == current);
                    if should_fail {
                        let (_, err) = on_call.take().unwrap();
                        return Err(err);
                    }
                }
                if let Some(error) = self.queue_enqueue_fault.lock().unwrap().take() {
                    return Err(error);
                }
            }
            if operation == "record.put" {
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                let is_confirm = ns == WORKER_ASSIGNMENT_NAMESPACE
                    && payload
                        .get("value")
                        .is_some_and(|v| v.get("cancel_reason").is_some())
                    && payload
                        .get("value")
                        .is_some_and(|v| v.get(REAP_ABORT_PENDING_KEY).is_none());
                if is_confirm {
                    if let Some(error) = self.confirm_put_fault.lock().unwrap().take() {
                        return Err(error);
                    }
                }
                if ns == WORKER_ASSIGNMENT_NAMESPACE
                    && payload
                        .get("value")
                        .is_some_and(|value| value.get("cancel_reason").is_none())
                {
                    if let Some(error) = self.revert_put_fault.lock().unwrap().take() {
                        return Err(error);
                    }
                }
                if payload["value"]
                    .get(REAP_ABORT_PENDING_KEY)
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    let barrier = self.marker_put_barrier.lock().unwrap().clone();
                    if let Some(barrier) = barrier {
                        barrier.wait();
                    }
                }
                {
                    let mut fault = self.record_put_fault.lock().unwrap();
                    let armed = fault
                        .as_ref()
                        .is_some_and(|(filter, _)| filter.as_deref().is_none_or(|f| f == ns));
                    if armed {
                        let (_, error) = fault.take().unwrap();
                        return Err(error);
                    }
                }
                let expected = payload.get("expected_version").and_then(Value::as_u64);
                let mut recs = self.records.lock().unwrap();
                let actual = recs.get(&(ns.clone(), key.clone())).map_or(0, |(v, _)| *v);
                if expected.is_some_and(|expected| expected != actual) {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "Storage record version conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let ver = actual + 1;
                recs.insert(
                    (ns, key),
                    (ver, payload.get("value").cloned().unwrap_or(Value::Null)),
                );
                return Ok(json!({"ok": true, "version": ver}));
            }
            if operation == "record.delete" {
                if let Some(error) = self.record_delete_fault.lock().unwrap().take() {
                    return Err(error);
                }
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                let expected = payload.get("expected_version").and_then(Value::as_u64);
                let mut recs = self.records.lock().unwrap();
                match recs.get(&(ns.clone(), key.clone())) {
                    Some((ver, _)) if expected.is_none_or(|expected| expected == *ver) => {
                        recs.remove(&(ns, key));
                        return Ok(json!({"deleted": true}));
                    }
                    Some(_) => {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "Storage record version conflict",
                            false,
                            None,
                            None,
                        ));
                    }
                    None => return Ok(json!({"deleted": false})),
                }
            }
            Ok(json!({"ok": true}))
        }
    }

    struct RecordingPort {
        aborts: Mutex<Vec<(String, String, String)>>,
        wakes: Mutex<Vec<(String, String, String, String)>>,
    }

    impl RecordingPort {
        fn new() -> Self {
            Self {
                aborts: Mutex::new(Vec::new()),
                wakes: Mutex::new(Vec::new()),
            }
        }
    }

    impl DispatchEffectPort for RecordingPort {
        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            self.aborts.lock().unwrap().push((
                cmd.node_id.clone(),
                cmd.worker_conv_id.clone(),
                cmd.reason.clone(),
            ));
            Ok(())
        }

        fn wake_coordinator(
            &self,
            _owner: i64,
            project: &str,
            conversation: &str,
            key: &str,
            brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            self.wakes.lock().unwrap().push((
                project.to_owned(),
                conversation.to_owned(),
                key.to_owned(),
                brief.to_owned(),
            ));
            Ok(CoordinatorWakeOutcome::Dispatched)
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    const NOW_MS: i64 = 1_796_900_000_000;
    const TWO_H40: i64 = 160 * 60_000;

    fn seed(
        store: &Arc<TestStore>,
        updated_at_ms: i64,
        started_at_ms: i64,
        rounds: Value,
        steer: Value,
    ) {
        store.records.lock().unwrap().insert(
            (WORKER_ASSIGNMENT_NAMESPACE.into(), "9:asgn-stale-1".into()),
            (
                1,
                json!({
                    "assignment_id": "asgn-stale-1",
                    "owner": 9,
                    "parent_conversation_id": "ld-1",
                    "worker_conversation_id": "wk-1",
                    "attempt_id": "att-1",
                    "task_id": "conversation-attempt:att-1",
                    "project_path": "/work/demo",
                    "status": "running",
                }),
            ),
        );
        store.jobs.lock().unwrap().push(json!({
            "taskId": "conversation-attempt:att-1",
            "taskKind": "conversation-attempt",
            "status": "running",
            "conversationId": "wk-1",
        }));
        store.attempts.lock().unwrap().insert(
            "att-1".into(),
            json!({"attemptId": "att-1", "status": "running", "startedAt": started_at_ms}),
        );
        store.conversations.lock().unwrap().insert(
            "wk-1".into(),
            json!({"metadata": {"id": "wk-1", "rev": 7, "updated_at": updated_at_ms}}),
        );
        store.turns.lock().unwrap().insert(
            "wk-1".into(),
            json!({"turns": [{
                "turnId": "t-1",
                "currentAttemptId": "att-1",
                "status": "running",
                // Real turn document time fields (persisted by the turn writer).
                "createdAt": started_at_ms,
                "updatedAt": updated_at_ms,
                "projection": {"toolRounds": rounds, "_userSteerInjects": steer},
            }]}),
        );
    }

    async fn run(
        updated_at_ms: i64,
        started_at_ms: i64,
        rounds: Value,
        steer: Value,
    ) -> (usize, Arc<TestStore>, Arc<RecordingPort>) {
        let store = Arc::new(TestStore::new());
        seed(&store, updated_at_ms, started_at_ms, rounds, steer);
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let n = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .unwrap();
        (n, store, port)
    }

    #[tokio::test]
    async fn stale_running_attempt_is_cancelled_named_and_lead_woken() {
        let steer = json!([{
            "blockId": "injection:user-steer:s-1",
            "deliveryState": "pending",
            "text": "use pnpm",
            "author": {"actor": "virtual_user", "text": "use pnpm"}
        }]);
        let (n, store, port) = run(
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            steer,
        )
        .await;
        assert_eq!(n, 1);
        let aborts = port.aborts.lock().unwrap();
        assert_eq!(aborts.len(), 1);
        assert_eq!(aborts[0].0, "asgn-stale-1");
        assert_eq!(aborts[0].1, "wk-1");
        assert!(
            aborts[0]
                .2
                .starts_with("cancelled (coordinator_cancel) by conversation=ld-1"),
            "{}",
            aborts[0].2
        );
        assert!(aborts[0].2.contains("tool=stalled_worker_reaper"));
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].1, "ld-1");
        assert_eq!(wakes[0].2, "stalled-worker-attempt:asgn-stale-1:att-1");
        let brief = &wakes[0].3;
        assert!(brief.contains("asgn-stale-1"), "{brief}");
        assert!(brief.contains("att-1"), "{brief}");
        assert!(
            brief.contains("Stalled (no durable progress beyond the"),
            "{brief}"
        );
        assert!(
            !brief.contains("2h 40m"),
            "brief must not contain time-varying stale duration: {brief}"
        );
        assert!(brief.contains("[run_command: searching]"), "{brief}");
        assert!(brief.contains("tool=stalled_worker_reaper"), "{brief}");
        let commands = store.commands.lock().unwrap();
        let enqueued = commands
            .iter()
            .find(|(op, p, _)| op == "queue.enqueue" && p["conv_id"] == "wk-1")
            .expect("pending steer must be released to the worker queue");
        assert_eq!(enqueued.1["message"]["content"], json!("use pnpm"));
        assert_eq!(
            enqueued.1["message"]["_requeuedFromSteer"],
            json!("injection:user-steer:s-1")
        );
        let (_, doc) = store
            .records
            .lock()
            .unwrap()
            .get(&(WORKER_ASSIGNMENT_NAMESPACE.into(), "9:asgn-stale-1".into()))
            .cloned()
            .unwrap();
        assert_eq!(doc["cancel_cause"], json!("coordinator_cancel"));
        assert!(doc["cancel_reason"]
            .as_str()
            .unwrap()
            .contains("tool=stalled_worker_reaper"));
    }

    #[tokio::test]
    async fn fresh_running_attempt_is_untouched() {
        let (n, _store, port) = run(
            NOW_MS - 60_000,
            NOW_MS - 120_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([]),
        )
        .await;
        assert_eq!(n, 0);
        assert!(port.aborts.lock().unwrap().is_empty());
        assert!(port.wakes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pending_question_or_approval_attempt_is_untouched() {
        for status in ["awaiting_human", "pending_approval"] {
            let (n, _store, port) = run(
                NOW_MS - TWO_H40,
                NOW_MS - 257 * 60_000,
                json!([{
                    "toolName": "ask_human",
                    "status": status,
                    "guidanceId": "g-1"
                }]),
                json!([]),
            )
            .await;
            assert_eq!(n, 0, "status {status}");
            assert!(port.aborts.lock().unwrap().is_empty(), "status {status}");
            assert!(port.wakes.lock().unwrap().is_empty(), "status {status}");
        }
    }

    #[tokio::test]
    async fn second_sweep_does_not_recancel_or_rewake_a_noop_aborted_attempt() {
        // RecordingPort::abort_worker returns Ok without settling the fixture,
        // exactly like NativeDispatchEffects treating TaskNotFound/NotRunning as
        // Ok: the assignment and job stay `running` on the next 15 s tick.
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([{
                "blockId": "injection:user-steer:s-1",
                "deliveryState": "pending",
                "text": "use pnpm",
                "author": {"actor": "virtual_user", "text": "use pnpm"}
            }]),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let first = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .unwrap();
        assert_eq!(first, 1);
        let second = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .unwrap();
        assert_eq!(
            second, 0,
            "second tick must skip the already-marked attempt"
        );
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert_eq!(port.wakes.lock().unwrap().len(), 1);
        let enqueues = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(enqueues, 1, "pending steer must not be re-enqueued");
    }

    #[tokio::test]
    async fn stale_version_cancel_claim_conflict_skips_without_abort_or_wake() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([]),
        );
        store.fail_next_record_put(RouteStorageError::new(
            "database_conflict",
            "record.put stale version: expected 1, actual 2",
            false,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        // A version conflict means a concurrent writer (or another sweep)
        // already owns this assignment: the loser must not touch the worker,
        // its queue or the lead, and the tick must not report a cancellation.
        let cancelled = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect("a lost CAS claim is a concurrency skip, not a storage fault");
        assert_eq!(cancelled, 0);
        assert!(
            port.aborts.lock().unwrap().is_empty(),
            "a lost CAS claim must not abort the worker"
        );
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "a lost CAS claim must not wake the lead"
        );
        assert!(store.pending_wakes().is_empty());
    }

    struct BlockingWakePort {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl DispatchEffectPort for BlockingWakePort {
        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }

        fn wake_coordinator(
            &self,
            _owner: i64,
            _project: &str,
            _conversation: &str,
            _key: &str,
            _brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            let _ = self.entered.send(());
            self.release
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|error| format!("release wait failed: {error}"))?;
            Ok(CoordinatorWakeOutcome::Dispatched)
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn blocking_wake_coordinator_does_not_starve_other_tokio_tasks() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([]),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let port = Arc::new(BlockingWakePort {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        });
        let sweep_routes = routes.clone();
        let sweep_port = port.clone();
        let sweep = tokio::spawn(async move {
            sweep_stalled_worker_attempts(&sweep_routes, 9, sweep_port, NOW_MS).await
        });
        // Wait until wake_coordinator is actively blocked on its channel.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                entered_rx.recv_timeout(std::time::Duration::from_secs(5))
            }),
        )
        .await
        .expect("sweep never reached wake_coordinator")
        .unwrap()
        .unwrap();
        let other = tokio::spawn(async {
            tokio::task::yield_now().await;
            7u8
        });
        let value = tokio::time::timeout(std::time::Duration::from_secs(2), other)
            .await
            .expect("Tokio runtime stalled behind blocking wake_coordinator")
            .unwrap();
        assert_eq!(value, 7);
        release_tx.send(()).unwrap();
        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), sweep)
            .await
            .expect("sweep did not finish after wake released")
            .unwrap()
            .unwrap();
        assert_eq!(cancelled, 1);
    }

    #[tokio::test]
    async fn idle_lead_with_stalled_worker_is_no_longer_invisible_to_watchdog_sweep() {
        let (n, _store, port) = run(
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([]),
        )
        .await;
        assert_eq!(n, 1);
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes[0].1, "ld-1");
        assert!(wakes[0].3.contains("Re-dispatch"));
    }

    struct FlakyWakePort {
        aborts: Mutex<Vec<(String, String, String)>>,
        wakes: Mutex<Vec<(String, String, String, String)>>,
        fail_wake_calls: Mutex<usize>,
    }

    impl FlakyWakePort {
        fn new(fail_wake_calls: usize) -> Self {
            Self {
                aborts: Mutex::new(Vec::new()),
                wakes: Mutex::new(Vec::new()),
                fail_wake_calls: Mutex::new(fail_wake_calls),
            }
        }
    }

    impl DispatchEffectPort for FlakyWakePort {
        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            self.aborts.lock().unwrap().push((
                cmd.node_id.clone(),
                cmd.worker_conv_id.clone(),
                cmd.reason.clone(),
            ));
            Ok(())
        }

        fn wake_coordinator(
            &self,
            _owner: i64,
            project: &str,
            conversation: &str,
            key: &str,
            brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            let mut remaining = self.fail_wake_calls.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err("model_routing_missing: no route for provider".to_owned());
            }
            drop(remaining);
            self.wakes.lock().unwrap().push((
                project.to_owned(),
                conversation.to_owned(),
                key.to_owned(),
                brief.to_owned(),
            ));
            Ok(CoordinatorWakeOutcome::Dispatched)
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn wake_failure_is_queued_by_wake_key_and_retried_without_duplicate_delivery() {
        // Reproduces the P1: coordinator.wake failed (model_routing_missing) so the
        // stalled worker's parent notification was lost until the next watchdog cycle.
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([{
                "blockId": "injection:user-steer:s-1",
                "deliveryState": "pending",
                "text": "use pnpm",
                "author": {"actor": "virtual_user", "text": "use pnpm"}
            }]),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(FlakyWakePort::new(1)); // first wake fails

        let first = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
        )
        .await
        .expect("first sweep hung")
        .unwrap();
        assert_eq!(first, 1, "stalled attempt should still be cancelled");

        // Cancel/abort happened, but wake was not delivered.
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "failed wake must not be recorded as delivered"
        );

        // Pending wake is queued by wakeKey (idempotency key).
        let pending = list_pending_coordinator_wakes(&routes, 9).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].key, "stalled-worker-attempt:asgn-stale-1:att-1");
        assert_eq!(pending[0].project_path, "/work/demo");
        assert_eq!(pending[0].target_conv_id, "ld-1");
        assert_eq!(pending[0].reason, "stalled_worker_attempt");

        // Second sweep (existing 15s timer) retries the pending wake; no re-abort, no duplicate.
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000),
        )
        .await
        .expect("second sweep hung")
        .unwrap();
        assert_eq!(second, 0, "already-marked attempt must not be recancelled");
        assert_eq!(port.aborts.lock().unwrap().len(), 1, "no duplicate abort");
        {
            let wakes = port.wakes.lock().unwrap();
            assert_eq!(wakes.len(), 1, "wake delivered exactly once");
            assert_eq!(wakes[0].2, "stalled-worker-attempt:asgn-stale-1:att-1");
        }

        // Pending queue drained.
        let pending_after = list_pending_coordinator_wakes(&routes, 9).await.unwrap();
        assert!(
            pending_after.is_empty(),
            "delivered wake must be removed from retry queue"
        );

        // Third sweep: nothing to do, no duplicate delivery.
        let third = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 30_000),
        )
        .await
        .expect("third sweep hung")
        .unwrap();
        assert_eq!(third, 0);
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert_eq!(port.wakes.lock().unwrap().len(), 1);

        // Steer was released only once (idempotent requeue guard still holds).
        let enqueues = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(enqueues, 1, "pending steer must not be re-enqueued");
    }
    /// Wake port that proves the pending record is durable BEFORE the lead is
    /// woken: `wake_coordinator` refuses to deliver unless the store already
    /// holds the pending row for this wakeKey.
    struct PendingDurableBeforeWakePort {
        store: Arc<TestStore>,
        aborts: Mutex<Vec<String>>,
        wakes: Mutex<Vec<(String, String, String, String)>>,
    }

    impl DispatchEffectPort for PendingDurableBeforeWakePort {
        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            self.aborts.lock().unwrap().push(cmd.node_id.clone());
            Ok(())
        }

        fn wake_coordinator(
            &self,
            _owner: i64,
            project: &str,
            conversation: &str,
            key: &str,
            brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            if !self.store.pending_wakes().contains_key(key) {
                return Err(format!(
                    "pending coordinator wake {key} was not durable before wake_coordinator"
                ));
            }
            self.wakes.lock().unwrap().push((
                project.to_owned(),
                conversation.to_owned(),
                key.to_owned(),
                brief.to_owned(),
            ));
            Ok(CoordinatorWakeOutcome::Dispatched)
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn seeded_stalled_store() -> Arc<TestStore> {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([]),
        );
        store
    }

    #[tokio::test]
    async fn pending_wake_is_durable_before_the_lead_is_woken_and_deleted_fenced() {
        let store = seeded_stalled_store();
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(PendingDurableBeforeWakePort {
            store: store.clone(),
            aborts: Mutex::new(Vec::new()),
            wakes: Mutex::new(Vec::new()),
        });
        let cancelled = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect("sweep");
        assert_eq!(cancelled, 1);
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(
            wakes.len(),
            1,
            "wake must be delivered after the durable persist"
        );
        assert_eq!(wakes[0].2, "stalled-worker-attempt:asgn-stale-1:att-1");
        drop(wakes);
        assert!(
            store.pending_wakes().is_empty(),
            "a delivered wake must be deleted"
        );
        let commands = store.commands.lock().unwrap();
        let delete = commands
            .iter()
            .find(|(op, payload, _)| {
                op == "record.delete" && payload["namespace"] == PENDING_COORDINATOR_WAKE_NAMESPACE
            })
            .expect("delivered pending wake must be deleted");
        assert_eq!(
            delete.1["expected_version"],
            json!(1),
            "delete must fence on the persisted version, never an unfenced delete"
        );
    }

    #[tokio::test]
    async fn pending_wake_persist_storage_fault_fails_the_sweep_without_waking() {
        let store = seeded_stalled_store();
        store.fail_next_record_put_in(
            PENDING_COORDINATOR_WAKE_NAMESPACE,
            RouteStorageError::new(
                "database_unavailable",
                "pending wake lane unavailable",
                true,
                None,
                None,
            ),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let error = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("a failed pending persist must surface, not be swallowed");
        assert!(
            error.message().contains("pending wake lane unavailable"),
            "{}",
            error.message()
        );
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "the lead must not be woken before the pending record is durable"
        );
        assert!(
            store
                .commands
                .lock()
                .unwrap()
                .iter()
                .all(|(op, _, _)| op != "queue.enqueue"),
            "no steer is released before the pending wake is durable"
        );
        assert!(store.pending_wakes().is_empty());
    }

    #[tokio::test]
    async fn pending_wake_delete_storage_fault_fails_the_sweep_and_keeps_the_record() {
        let store = seeded_stalled_store();
        store.fail_next_record_delete(RouteStorageError::new(
            "database_unavailable",
            "delete lane unavailable",
            true,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let error = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("a failed delete must surface, not be swallowed");
        assert!(
            error.message().contains("delete lane unavailable"),
            "{}",
            error.message()
        );
        assert_eq!(port.wakes.lock().unwrap().len(), 1);
        let pending = store.pending_wakes();
        assert_eq!(
            pending.len(),
            1,
            "a failed delete keeps the record pending for the next sweep"
        );
        assert_eq!(
            pending["stalled-worker-attempt:asgn-stale-1:att-1"].0, 1,
            "the untouched record keeps its durable version"
        );
        // The next healthy sweep drains the retained record.
        let drained = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("healthy retry sweep");
        assert_eq!(drained, 0);
        assert_eq!(
            port.wakes.lock().unwrap().len(),
            2,
            "retained wake is retried"
        );
        assert!(store.pending_wakes().is_empty());
    }

    #[tokio::test]
    async fn pending_wake_record_list_fault_and_malformed_shape_propagate() {
        let store = seeded_stalled_store();
        store.fail_next_record_list(RouteStorageError::new(
            "database_unavailable",
            "record list unavailable",
            true,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let error = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("record.list failure must fail the sweep");
        assert!(
            error.message().contains("record list unavailable"),
            "{}",
            error.message()
        );
        assert!(
            port.aborts.lock().unwrap().is_empty(),
            "a pending-wake list fault must not cancel the worker on the way"
        );
        assert!(port.wakes.lock().unwrap().is_empty());

        // An answer that is neither an array nor an items/rows object, and a row
        // without key/version/value, are storage protocol faults, never an
        // empty pending set.
        for shape in [
            json!({"ok": true}),
            json!([{"key": "stalled-worker-attempt:asgn-stale-1:att-1"}]),
        ] {
            let store = seeded_stalled_store();
            store.return_pending_list_shape(shape);
            let routes = NativeRoutes::with_store(store.clone());
            let port = Arc::new(RecordingPort::new());
            let error = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
                .await
                .expect_err("a malformed pending-wake list answer must be surfaced");
            assert!(
                error
                    .message()
                    .contains("pending coordinator wake record is unreadable"),
                "{}",
                error.message()
            );
            assert!(port.aborts.lock().unwrap().is_empty());
            assert!(port.wakes.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn concurrent_sweeps_abort_steer_and_wake_exactly_once() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([{
                "blockId": "injection:user-steer:s-1",
                "deliveryState": "pending",
                "text": "use pnpm",
                "author": {"actor": "virtual_user", "text": "use pnpm"}
            }]),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let (first, second) = tokio::join!(
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
        );
        let first = first.expect("first concurrent sweep");
        let second = second.expect("second concurrent sweep");
        assert_eq!(
            first + second,
            1,
            "exactly one sweep owns the reap ({first} + {second})"
        );
        assert_eq!(
            port.aborts.lock().unwrap().len(),
            1,
            "concurrent sweeps must not abort the worker twice"
        );
        assert_eq!(
            port.wakes.lock().unwrap().len(),
            1,
            "concurrent sweeps must not wake the lead twice"
        );
        let enqueues = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(
            enqueues, 1,
            "concurrent sweeps must release the pending steer once"
        );
        assert!(store.pending_wakes().is_empty());
    }

    #[tokio::test]
    async fn concurrent_sweeps_drain_one_pending_wake_exactly_once() {
        // A previous failed delivery left one pending wake; overlapping sweeps
        // must claim it once (CAS + in-process serialization), not deliver it
        // twice.
        let store = Arc::new(TestStore::new());
        let wake_key = "stalled-worker-attempt:asgn-stale-1:att-1";
        store.records.lock().unwrap().insert(
            (PENDING_COORDINATOR_WAKE_NAMESPACE.into(), wake_key.into()),
            (
                1,
                pending_wake_payload(
                    wake_key,
                    "/work/demo",
                    "ld-1",
                    "[Stalled Worker Attempt Cancelled]",
                    "stalled_worker_attempt",
                ),
            ),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let (first, second) = tokio::join!(
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
        );
        first.expect("first concurrent drain");
        second.expect("second concurrent drain");
        assert_eq!(
            port.wakes.lock().unwrap().len(),
            1,
            "concurrent drains must deliver the pending wake exactly once"
        );
        assert_eq!(
            port.wakes.lock().unwrap()[0].2,
            wake_key,
            "the delivered wake is the pending wakeKey"
        );
        assert!(store.pending_wakes().is_empty());
    }
    struct FlakyAbortPort {
        aborts: Mutex<Vec<String>>,
        wakes: Mutex<Vec<(String, String)>>,
        fail_abort_calls: Mutex<usize>,
    }

    impl FlakyAbortPort {
        fn new(fail_abort_calls: usize) -> Self {
            Self {
                aborts: Mutex::new(Vec::new()),
                wakes: Mutex::new(Vec::new()),
                fail_abort_calls: Mutex::new(fail_abort_calls),
            }
        }
    }

    impl DispatchEffectPort for FlakyAbortPort {
        fn abort_worker(
            &self,
            _owner: i64,
            _project: &str,
            cmd: &AbortWorkerCommand,
        ) -> Result<(), String> {
            self.aborts.lock().unwrap().push(cmd.node_id.clone());
            let mut remaining = self.fail_abort_calls.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return Err("abort worker rpc unavailable".to_owned());
            }
            Ok(())
        }

        fn wake_coordinator(
            &self,
            _owner: i64,
            _project: &str,
            conversation: &str,
            key: &str,
            _brief: &str,
        ) -> Result<CoordinatorWakeOutcome, String> {
            self.wakes
                .lock()
                .unwrap()
                .push((conversation.to_owned(), key.to_owned()));
            Ok(CoordinatorWakeOutcome::Dispatched)
        }

        fn spawn_worker(
            &self,
            _owner: i64,
            _project: &str,
            _cmd: &tofu_project::dag_pump::SpawnWorkerCommand,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn pending_steer() -> Value {
        json!([{
            "blockId": "injection:user-steer:s-1",
            "deliveryState": "pending",
            "text": "use pnpm",
            "author": {"actor": "virtual_user", "text": "use pnpm"}
        }])
    }

    #[tokio::test]
    async fn receipt_faithful_drain_retry_after_wake_failure_is_delivered() {
        let store = Arc::new(TestStore::new());
        let wake_key = "stalled-worker-attempt:asgn-stale-1:att-1";
        store.records.lock().unwrap().insert(
            (PENDING_COORDINATOR_WAKE_NAMESPACE.into(), wake_key.into()),
            (
                1,
                pending_wake_payload(
                    wake_key,
                    "/work/demo",
                    "ld-1",
                    "[Stalled Worker Attempt Cancelled]",
                    "stalled_worker_attempt",
                ),
            ),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(FlakyWakePort::new(1));
        let first = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect("first drain sweep");
        assert_eq!(first, 0);
        assert!(port.wakes.lock().unwrap().is_empty());
        assert_eq!(store.pending_wakes().len(), 1);
        let second = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("retry sweep must deliver the pending wake");
        assert_eq!(second, 0);
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 1, "pending wake delivered once on retry");
        assert_eq!(wakes[0].2, wake_key);
        drop(wakes);
        assert!(store.pending_wakes().is_empty());
    }

    #[tokio::test]
    async fn concurrent_pending_claim_same_version_only_one_wins() {
        let store = Arc::new(TestStore::new());
        let wake_key = "stalled-worker-attempt:asgn-stale-1:att-1";
        store.records.lock().unwrap().insert(
            (PENDING_COORDINATOR_WAKE_NAMESPACE.into(), wake_key.into()),
            (
                1,
                pending_wake_payload(
                    wake_key,
                    "/work/demo",
                    "ld-1",
                    "[Stalled Worker Attempt Cancelled]",
                    "stalled_worker_attempt",
                ),
            ),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let item = PendingCoordinatorWake {
            key: wake_key.to_owned(),
            version: 1,
            project_path: "/work/demo".to_owned(),
            target_conv_id: "ld-1".to_owned(),
            brief: "[Stalled Worker Attempt Cancelled]".to_owned(),
            reason: "stalled_worker_attempt".to_owned(),
        };
        let first = claim_pending_coordinator_wake(&routes, 9, &item).await;
        let second = claim_pending_coordinator_wake(&routes, 9, &item).await;
        assert_eq!(first.expect("first claim wins"), 2);
        let error = second.expect_err("second claim must observe a real version conflict");
        assert!(
            is_version_conflict(&error),
            "expected version conflict, got {}",
            error.message()
        );
        assert!(!is_command_id_reuse(&error), "{}", error.message());
    }

    #[tokio::test]
    async fn receipt_faithful_abort_failure_retry_reaborts_and_wakes() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            pending_steer(),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(FlakyAbortPort::new(1));
        let first = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect("a reverted failed abort is not a storage fault");
        assert_eq!(first, 0);
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert!(port.wakes.lock().unwrap().is_empty());
        assert!(
            store
                .commands
                .lock()
                .unwrap()
                .iter()
                .all(|(op, _, _)| op != "queue.enqueue"),
            "failed abort must not release steers or wake"
        );
        assert!(store.pending_wakes().is_empty());
        let second = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("next sweep must retry the abort");
        assert_eq!(second, 1, "retry sweep completes the reap and wakes");
        assert_eq!(port.aborts.lock().unwrap().len(), 2);
        assert_eq!(port.wakes.lock().unwrap().len(), 1);
        assert_eq!(
            store
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|(op, _, _)| op == "queue.enqueue")
                .count(),
            1
        );
        assert!(store.pending_wakes().is_empty());
    }

    #[tokio::test]
    async fn revert_failure_marker_residue_retries_abort_on_next_sweep() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            pending_steer(),
        );
        store.fail_next_assignment_revert(RouteStorageError::new(
            "database_unavailable",
            "revert lane unavailable",
            true,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(FlakyAbortPort::new(1));
        let error = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("failed revert must surface");
        assert!(
            error.message().contains("revert lane unavailable"),
            "{}",
            error.message()
        );
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert!(port.wakes.lock().unwrap().is_empty());
        assert_eq!(
            store
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|(op, _, _)| op == "queue.enqueue")
                .count(),
            0,
            "failed abort must not steer early"
        );
        let marker = store
            .records
            .lock()
            .unwrap()
            .get(&(WORKER_ASSIGNMENT_NAMESPACE.into(), "9:asgn-stale-1".into()))
            .cloned()
            .unwrap()
            .1;
        assert_eq!(marker[REAP_ABORT_PENDING_KEY], json!(true));
        assert_eq!(marker[REAP_ABORT_FAILED_KEY], json!(true));
        let second = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("residual marker must be retried, not skipped");
        assert_eq!(second, 1);
        assert_eq!(port.aborts.lock().unwrap().len(), 2);
        assert_eq!(port.wakes.lock().unwrap().len(), 1);
        assert!(store.pending_wakes().is_empty());
    }

    #[tokio::test]
    async fn enqueue_failure_keeps_reap_pending_then_retry_succeeds_without_duplicate() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([{
                "blockId": "injection:user-steer:s-1",
                "deliveryState": "pending",
                "text": "use pnpm",
                "author": {"actor": "virtual_user", "text": "use pnpm"}
            }]),
        );
        store.fail_next_queue_enqueue(RouteStorageError::new(
            "storage_unavailable",
            "simulated queue.enqueue failure",
            false,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());

        let err = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("enqueue failure must not be swallowed");
        assert!(
            err.message().contains("simulated queue.enqueue failure"),
            "{}",
            err.message()
        );

        // Failure-first: old code swallowed .is_ok() and confirmed before release,
        // so it would have woken and cleared the pending marker even though the
        // steer was never enqueued. Assert the pending marker is still present and
        // no coordinator wake happened.
        let (ver, doc) = store
            .records
            .lock()
            .unwrap()
            .get(&(WORKER_ASSIGNMENT_NAMESPACE.into(), "9:asgn-stale-1".into()))
            .cloned()
            .expect("assignment record");
        assert!(
            ver >= 2,
            "confirm must not be committed on enqueue failure (ver={ver})"
        );
        assert_eq!(doc[REAP_ABORT_PENDING_KEY], json!(true));
        assert_eq!(
            doc[REAP_ABORT_FAILED_KEY],
            json!(true),
            "release failure marks retryable"
        );
        assert_eq!(doc["cancel_cause"], json!("coordinator_cancel"));
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "no wake before release/confirm"
        );
        assert!(
            port.aborts.lock().unwrap().len() == 1,
            "abort already acknowledged"
        );
        let enqueues = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(enqueues, 1, "exactly the failed enqueue attempt happened");
        assert!(
            store.pending_wakes().is_empty(),
            "pending wake cleared on release failure to avoid double-wake before release"
        );

        // Retry: the one-shot fault was consumed; release succeeds, then confirm
        // clears markers. Deterministic command id means no duplicate steer.
        // Use a different sweep tick (NOW_MS + 15_000) to prove the payload is
        // byte-identical across ticks (same command id must not be reused with a
        // different payload).
        let n = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("retry should succeed across tick boundary");
        assert_eq!(n, 1);
        let (ver2, doc2) = store
            .records
            .lock()
            .unwrap()
            .get(&(WORKER_ASSIGNMENT_NAMESPACE.into(), "9:asgn-stale-1".into()))
            .cloned()
            .unwrap();
        assert!(ver2 >= 3, "confirm committed on retry (ver={ver2})");
        assert!(doc2.get(REAP_ABORT_PENDING_KEY).is_none());
        assert!(doc2.get(REAP_ABORT_FAILED_KEY).is_none());
        let enqueues2 = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(
            enqueues2, 2,
            "retry enqueued once more (same deterministic command id)"
        );
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 1, "wake delivered once on successful retry");
        // The command receipt dedup means the storage saw the same command_id;
        // verify only one steer message payload exists in commands and the payload
        // is byte-identical across ticks (no COMMAND_ID_REUSED).
        let enqueue_cmds: Vec<(String, Value)> = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .map(|(_, payload, id)| (id.clone().unwrap(), Value::Object(payload.clone())))
            .collect();
        assert_eq!(enqueue_cmds.len(), 2);
        assert_eq!(
            enqueue_cmds[0].0, enqueue_cmds[1].0,
            "retry must reuse deterministic command id"
        );
        assert_eq!(
            enqueue_cmds[0].1, enqueue_cmds[1].1,
            "same command id must carry identical payload across ticks"
        );
        // The stable timestamp is the attempt turn's persisted createdAt
        // (seeded on the turn document), non-zero, identical in the message
        // and the payload across ticks.
        assert_eq!(
            enqueue_cmds[0].1["created_at_ms"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            enqueue_cmds[0].1["message"]["timestamp"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            enqueue_cmds[1].1["created_at_ms"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            enqueue_cmds[1].1["message"]["timestamp"],
            json!(NOW_MS - 257 * 60_000)
        );
    }

    #[tokio::test]
    async fn stale_worker_wake_brief_is_stable_across_time_and_retry() {
        let finding = StalledWorkerFinding {
            assignment_id: "asgn-stale-1".into(),
            parent_conv_id: "ld-1".into(),
            worker_conv_id: "wk-1".into(),
            attempt_id: "att-1".into(),
            turn_id: "turn-1".into(),
            project_path: "/p".into(),
            last_progress_ms: NOW_MS - TWO_H40,
            stale_ms: TWO_H40,
            last_tool_step: "[run_command: searching]".into(),
        };
        let attribution = "cancelled (coordinator_cancel) by conversation=ld-1 turn=turn-1 tool=stalled_worker_reaper: stalled > 600s no-progress budget";
        let brief_a = super::stale_worker_wake_brief(&finding, attribution);
        let mut finding_later = finding.clone();
        finding_later.stale_ms = TWO_H40 + 61_000; // crosses minute boundary
        finding_later.last_progress_ms = NOW_MS - TWO_H40 - 61_000;
        let brief_b = super::stale_worker_wake_brief(&finding_later, attribution);
        assert_eq!(
            brief_a, brief_b,
            "brief must be byte-identical across minute boundary"
        );
        assert!(brief_a.contains("Stalled (no durable progress beyond the 1500s no-progress budget; last tool step [run_command: searching])."));
        assert!(!brief_a.contains("2h 40m"));
        assert!(!brief_a.contains("2h 41m"));

        // Same wake_key / same finding+attribution => same brief (retry payload identity).
        assert_eq!(
            brief_a,
            super::stale_worker_wake_brief(&finding, attribution)
        );
    }

    #[tokio::test]
    async fn confirm_failure_retry_keeps_same_wake_payload_and_no_duplicate_wake() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([{
                "blockId": "injection:user-steer:s-1",
                "deliveryState": "pending",
                "text": "use pnpm",
                "author": {"actor": "virtual_user", "text": "use pnpm"}
            }]),
        );
        store.fail_next_confirm_put(RouteStorageError::new(
            "database_conflict",
            "simulated confirm CAS conflict",
            false,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());

        let err = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("confirm failure must surface");
        assert!(
            err.message().contains("simulated confirm CAS conflict"),
            "{}",
            err.message()
        );

        // Release happened before confirm; confirm failed, so marker stays pending
        // (marked failed so retry will re-attempt) and no coordinator wake was sent.
        // The released steer used a deterministic command id, so retry is safe.
        let (_, doc) = store
            .records
            .lock()
            .unwrap()
            .get(&(WORKER_ASSIGNMENT_NAMESPACE.into(), "9:asgn-stale-1".into()))
            .cloned()
            .unwrap();
        assert_eq!(
            doc[REAP_ABORT_PENDING_KEY],
            json!(true),
            "confirm must not have committed"
        );
        assert_eq!(
            doc[REAP_ABORT_FAILED_KEY],
            json!(true),
            "confirm failure must mark retryable"
        );
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "wake not sent when confirm failed"
        );
        assert!(
            store.pending_wakes().is_empty(),
            "pending wake cleared on confirm failure to avoid double-wake"
        );
        let enqueues_after_fail = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(
            enqueues_after_fail, 1,
            "steer was released before confirm attempt"
        );

        // Retry succeeds: same deterministic command ids => no duplicate steer; same wake key+brief.
        // Use a different tick (NOW_MS + 15_000) to prove payload is stable across ticks.
        let n = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("retry should succeed across tick boundary");
        assert_eq!(n, 1);
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 1, "exactly one wake delivered");
        let brief = &wakes[0].3;
        assert!(brief.contains("Stalled (no durable progress beyond the 1500s no-progress budget; last tool step [run_command: searching])."));
        assert!(!brief.contains("2h 40m"));
        // wake key is stable
        assert_eq!(wakes[0].2, "stalled-worker-attempt:asgn-stale-1:att-1");
        drop(wakes);
        let enqueues_after_retry = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .count();
        assert_eq!(enqueues_after_retry, 2);
        let enqueue_cmds: Vec<(String, Value)> = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .map(|(_, payload, id)| (id.clone().unwrap(), Value::Object(payload.clone())))
            .collect();
        assert_eq!(
            enqueue_cmds[0].0, enqueue_cmds[1].0,
            "deterministic command id => idempotent retry"
        );
        assert_eq!(
            enqueue_cmds[0].1, enqueue_cmds[1].1,
            "same command id must carry byte-identical payload across ticks (no COMMAND_ID_REUSED)"
        );
        // The stable timestamp is the attempt turn's persisted createdAt
        // (seeded on the turn document), non-zero, and identical in the
        // message and the payload for every tick.
        let stable_ts = NOW_MS - 257 * 60_000;
        assert!(stable_ts > 0, "seeded turn createdAt must be non-zero");
        assert_eq!(enqueue_cmds[0].1["created_at_ms"], json!(stable_ts));
        assert_eq!(enqueue_cmds[0].1["message"]["timestamp"], json!(stable_ts));
        assert_eq!(enqueue_cmds[1].1["created_at_ms"], json!(stable_ts));
        assert_eq!(enqueue_cmds[1].1["message"]["timestamp"], json!(stable_ts));
    }

    #[tokio::test]
    async fn retry_across_tick_keeps_multi_steer_payloads_byte_identical() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([
                {
                    "blockId": "injection:user-steer:s-1",
                    "deliveryState": "pending",
                    "text": "use pnpm",
                    "author": {"actor": "virtual_user", "text": "use pnpm"}
                },
                {
                    "blockId": "injection:user-steer:s-2",
                    "deliveryState": "pending",
                    "text": "also run fmt",
                    "author": {"actor": "human", "origin": {"from": "ui"}, "text": "also run fmt"}
                }
            ]),
        );
        // Fail the first queue.enqueue attempt (so no steers released, marker stays pending).
        store.fail_next_queue_enqueue(RouteStorageError::new(
            "storage_unavailable",
            "simulated queue.enqueue failure",
            false,
            None,
            None,
        ));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());

        let err = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("enqueue failure must surface");
        assert!(err.message().contains("simulated queue.enqueue failure"));

        // Retry on a later tick: both steers released with deterministic ids and
        // tick-independent payloads.
        let n = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("retry should succeed across tick boundary");
        assert_eq!(n, 1);
        let cmds: Vec<(String, Value)> = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .map(|(_, payload, id)| (id.clone().unwrap(), Value::Object(payload.clone())))
            .collect();
        // 1 failed attempt (recorded in commands log but not receipted) + 2 successful
        // enqueues on retry = 3 command records total.
        assert_eq!(
            cmds.len(),
            3,
            "failed attempt + 2 successful enqueues on retry"
        );
        // The failed first attempt was for steer s-1 (first in iteration order).
        assert_ne!(cmds[1].0, cmds[2].0, "different steers get different ids");
        // Both successful payloads carry the attempt turn's persisted createdAt
        // (seeded on the turn document), not the sweep tick; it is non-zero.
        assert_eq!(cmds[1].1["created_at_ms"], json!(NOW_MS - 257 * 60_000));
        assert_eq!(
            cmds[1].1["message"]["timestamp"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(cmds[2].1["created_at_ms"], json!(NOW_MS - 257 * 60_000));
        assert_eq!(
            cmds[2].1["message"]["timestamp"],
            json!(NOW_MS - 257 * 60_000)
        );
        // The failed attempt (cmds[0]) was for s-1 with same deterministic id/payload as cmds[1].
        assert_eq!(
            cmds[0].0, cmds[1].0,
            "retry reuses deterministic command id for s-1"
        );
        assert_eq!(
            cmds[0].1, cmds[1].1,
            "retry payload for s-1 is byte-identical across ticks"
        );

        // A second retry after confirm would be a no-op (marker cleared), but the
        // important property is already asserted: ids/payloads are deterministic and
        // independent of now_ms.
        let wakes = port.wakes.lock().unwrap();
        assert_eq!(wakes.len(), 1);
    }

    #[tokio::test]
    async fn partial_multi_steer_release_retry_is_stable_across_tick() {
        let store = Arc::new(TestStore::new());
        seed(
            &store,
            NOW_MS - TWO_H40,
            NOW_MS - 257 * 60_000,
            json!([{"toolName": "run_command", "status": "searching"}]),
            json!([
                {
                    "blockId": "injection:user-steer:s-1",
                    "deliveryState": "pending",
                    "text": "first",
                    "author": {"actor": "virtual_user", "text": "first"}
                },
                {
                    "blockId": "injection:user-steer:s-2",
                    "deliveryState": "pending",
                    "text": "second",
                    "author": {"actor": "virtual_user", "text": "second"}
                }
            ]),
        );
        // Fail the 2nd queue.enqueue attempt: first steer enqueued, second fails.
        store.fail_queue_enqueue_on_call(
            2,
            RouteStorageError::new(
                "storage_unavailable",
                "simulated partial failure",
                false,
                None,
                None,
            ),
        );
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());

        let err = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("partial release must surface");
        assert!(err.message().contains("simulated partial failure"));

        let cmds_after_fail: Vec<(String, Value)> = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .map(|(_, payload, id)| (id.clone().unwrap(), Value::Object(payload.clone())))
            .collect();
        // 2 attempts recorded (first succeeded, second failed) - failure is recorded by harness log
        // but command receipt not stored; the command log still has both attempts.
        assert_eq!(
            cmds_after_fail.len(),
            2,
            "first enqueue succeeded, second failed (both attempted)"
        );
        let first_cmd = cmds_after_fail[0].clone();

        // Retry on a later tick: first steer is replayed with same deterministic
        // command id+payload (storage dedup), second steer is newly enqueued.
        let n = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS + 15_000)
            .await
            .expect("retry should succeed across tick boundary");
        assert_eq!(n, 1);
        let cmds_after_retry: Vec<(String, Value)> = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, _, _)| op == "queue.enqueue")
            .map(|(_, payload, id)| (id.clone().unwrap(), Value::Object(payload.clone())))
            .collect();
        // 2 (first tick: success + fail) + 2 (retry: replays first + enqueues second) = 4
        assert_eq!(cmds_after_retry.len(), 4);
        // Replayed first steer: same id and identical payload across ticks.
        assert_eq!(
            cmds_after_retry[2].0, first_cmd.0,
            "replayed steer keeps deterministic id"
        );
        assert_eq!(
            cmds_after_retry[2].1, first_cmd.1,
            "replayed steer payload must be byte-identical across ticks"
        );
        // Second steer (previously failed) now succeeds with same deterministic id/payload.
        assert_eq!(
            cmds_after_retry[3].0, cmds_after_fail[1].0,
            "second steer keeps deterministic id"
        );
        assert_eq!(
            cmds_after_retry[3].1, cmds_after_fail[1].1,
            "second steer payload must be byte-identical across ticks"
        );
        assert_ne!(cmds_after_retry[2].0, cmds_after_retry[3].0);
        // Both steers carry the attempt turn's persisted createdAt (seeded on
        // the turn document), not the sweep tick; it is non-zero.
        assert_eq!(
            cmds_after_retry[2].1["created_at_ms"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            cmds_after_retry[2].1["message"]["timestamp"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            cmds_after_retry[3].1["created_at_ms"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            cmds_after_retry[3].1["message"]["timestamp"],
            json!(NOW_MS - 257 * 60_000)
        );
        assert_eq!(
            port.wakes.lock().unwrap().len(),
            1,
            "wake only after full release+confirm"
        );
    }

    #[tokio::test]
    async fn concurrent_sweeps_same_time_same_payload_real_version_conflict() {
        let store = seeded_stalled_store();
        store.arm_marker_put_barrier(std::sync::Arc::new(std::sync::Barrier::new(2)));
        let routes = NativeRoutes::with_store(store.clone());
        let port = Arc::new(RecordingPort::new());
        let (first, second) = tokio::join!(
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
            sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS),
        );
        let first = first.expect("first concurrent sweep");
        let second = second.expect("second concurrent sweep");
        assert_eq!(first + second, 1, "exactly one sweep wins the marker CAS");
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert_eq!(port.wakes.lock().unwrap().len(), 1);
        let marker_ids: Vec<String> = store
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, payload, _)| {
                op == "record.put"
                    && payload["namespace"] == WORKER_ASSIGNMENT_NAMESPACE
                    && payload["value"].get(REAP_ABORT_PENDING_KEY) == Some(&json!(true))
            })
            .filter_map(|(_, _, id)| id.clone())
            .collect();
        assert_eq!(marker_ids.len(), 2);
        let unique: std::collections::BTreeSet<_> = marker_ids.iter().collect();
        assert_eq!(
            unique.len(),
            2,
            "each CAS attempt carries a unique command id"
        );
    }
}
