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

const WORKER_ASSIGNMENT_NAMESPACE: &str = "project.worker.assignment.v1";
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

fn format_duration_ms(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    if minutes >= 60 {
        format!("{}h {:02}m", minutes / 60, minutes % 60)
    } else if minutes >= 1 {
        format!("{minutes}m")
    } else {
        format!("{}s", ms.max(0) / 1000)
    }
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
async fn release_pending_steers(
    routes: &NativeRoutes,
    user_id: i64,
    worker_conv_id: &str,
    attempt_id: &str,
    turns: &[Value],
    now_ms: i64,
) -> usize {
    let Some(turn) = newest_worker_turn(turns, attempt_id) else {
        return 0;
    };
    let Some(records) = turn
        .pointer("/projection/_userSteerInjects")
        .or_else(|| turn.pointer("/_userSteerInjects"))
        .and_then(Value::as_array)
    else {
        return 0;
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
        let mut msg = Map::new();
        msg.insert("role".into(), json!("user"));
        msg.insert("content".into(), json!(text));
        msg.insert("text".into(), json!(text));
        msg.insert("timestamp".into(), json!(now_ms));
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
            "created_at_ms": now_ms,
        });
        let enqueue_cmd = format!("steer-requeue-enqueue:{}", &digest[..32]);
        if routes
            .command(
                "queue.enqueue",
                payload.as_object().cloned().unwrap_or_default(),
                Some(enqueue_cmd),
            )
            .await
            .is_ok()
        {
            released += 1;
        }
    }
    released
}

fn stale_worker_wake_brief(finding: &StalledWorkerFinding, attribution: &str) -> String {
    format!(
        "[Stalled Worker Attempt Cancelled]\n\
         Assignment: {aid}\n\
         Attempt: {attempt}\n\
         Worker conversation: {worker}\n\
         Stalled for {stale} (no durable progress beyond the {budget}s no-progress budget; last tool step {step}).\n\
         Cancellation: {attribution}\n\
         The stalled attempt was cancelled automatically; its pending steers/follow-ups were released to the Worker queue. Re-dispatch the assignment (delegate_project_work or dispatch_project_assignment) or update the task board so the work is not lost.",
        aid = finding.assignment_id,
        attempt = finding.attempt_id,
        worker = finding.worker_conv_id,
        stale = format_duration_ms(finding.stale_ms),
        budget = WORKER_NO_PROGRESS_BUDGET_MS / 1000,
        step = finding.last_tool_step,
    )
}

/// True when this assignment already records the reaper's automatic
/// cancellation of `attempt_id` (structured `cancel_actor`/`cancel_note` or the
/// encoded `cancel_reason`). The engine settles `status` asynchronously, so the
/// marker is what keeps a no-op abort from re-aborting and re-waking every tick.
fn assignment_already_reaped(assignment: &Value, attempt_id: &str) -> bool {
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
            "stalled {} > {}s no-progress budget; attempt={}; last_step={}; assignment={}",
            format_duration_ms(finding.stale_ms),
            WORKER_NO_PROGRESS_BUDGET_MS / 1000,
            finding.attempt_id,
            finding.last_tool_step,
            finding.assignment_id,
        );
        let record = CancelRecord::new(cancel_cause::COORDINATOR_CANCEL, actor, note);
        let reason = record.encode();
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
            continue;
        }
        // Name the cancellation in the assignment record's existing cancel_*
        // attribution fields; status/settlement stays owned by the engine so the
        // Worker's work claims, HEAD and diff stat are preserved.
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
        }
        if let Err(error) = routes
            .command(
                "record.put",
                Map::from_iter([
                    ("namespace".to_owned(), json!(WORKER_ASSIGNMENT_NAMESPACE)),
                    ("user_id".to_owned(), json!(user_id)),
                    ("key".to_owned(), json!(assignment_key)),
                    ("value".to_owned(), updated),
                    ("expected_version".to_owned(), json!(assignment_version)),
                ]),
                Some(format!(
                    "stalled-worker-cancel:{}:{}",
                    finding.assignment_id, finding.attempt_id
                )),
            )
            .await
        {
            eprintln!(
                "tofu-front-host: stalled worker cancel marker failed assignment={} attempt={} code={}: {}",
                finding.assignment_id,
                finding.attempt_id,
                error.code,
                error.message
            );
            // A stale-version conflict means another writer owns this
            // assignment now; surface the failure and do not wake the lead.
            return Err(DispatchError::from(error));
        }
        let released = release_pending_steers(
            routes,
            user_id,
            &finding.worker_conv_id,
            &finding.attempt_id,
            &turns,
            now_ms,
        )
        .await;
        let wake_key = format!(
            "stalled-worker-attempt:{}:{}",
            finding.assignment_id, finding.attempt_id
        );
        let brief = stale_worker_wake_brief(&finding, &record.render());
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
            }
        }
        port.wake_resident(user_id);
        let _ = released;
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
        record_put_error: Mutex<Option<RouteStorageError>>,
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
                record_put_error: Mutex::new(None),
            }
        }

        fn fail_next_record_put(&self, error: RouteStorageError) {
            *self.record_put_error.lock().unwrap() = Some(error);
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
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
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
            if operation == "record.put" {
                if let Some(error) = self.record_put_error.lock().unwrap().take() {
                    return Err(error);
                }
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                let mut recs = self.records.lock().unwrap();
                let ver = recs
                    .get(&(ns.clone(), key.clone()))
                    .map_or(1, |(v, _)| v + 1);
                recs.insert(
                    (ns, key),
                    (ver, payload.get("value").cloned().unwrap_or(Value::Null)),
                );
                return Ok(json!({"ok": true, "version": ver}));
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
        assert!(brief.contains("2h 40m"), "{brief}");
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
    async fn stale_version_cancel_marker_conflict_is_surfaced_and_skips_wake() {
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
        let error = sweep_stalled_worker_attempts(&routes, 9, port.clone(), NOW_MS)
            .await
            .expect_err("stale-version record.put must fail the sweep, not be swallowed");
        assert!(
            error.message().contains("stale version"),
            "{}",
            error.message()
        );
        assert_eq!(port.aborts.lock().unwrap().len(), 1);
        assert!(
            port.wakes.lock().unwrap().is_empty(),
            "a lost CAS marker must not wake the lead"
        );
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
}
