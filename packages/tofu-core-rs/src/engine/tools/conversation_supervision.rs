//! First-class multi-conversation supervision primitives & event-driven wakeup.
//!
//! Single Rust runtime implementation for the five standard primitives:
//! 1. `conversations_snapshot` — batch high-SNR state snapshot (zero N+1)
//! 2. `conversation_tail` — compact recent turns, tool summaries, blocking point, pending questions
//! 3. `conversation_create` — create & optionally start executing a new conversation
//! 4. `conversation_intervene` — audited `follow_up`, `steer`, `answer`, `resume`, `stop`/`abort`
//! 5. `conversation_watch` — durable event-driven transition subscriptions (zero polling)
//!
//! Shared by ordinary conversations (`SessionRole::Unspecified`), leads/routers,
//! and `tofu-engine serve` / `NativeExecutionHost` lifecycle hooks. `TaskWorkerL2`
//! is strictly denied before entry so delegated workers cannot spawn recursive
//! supervision trees. All interventions and creations write persistent owner-scoped
//! audit records and enforce acyclic supervision (no self-control or mutual cycles).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};
use tofu_contracts::conversation_supervision::{
    audit_record_key, check_supervision_dag, classify_run_state, compute_snapshot_sig,
    compute_state_sig, compute_transition_sig, excerpt_text, extract_decision_pending_question,
    extract_turn_pending_questions, extract_turn_settlement_cause, has_blocking_pending_question,
    is_lead_or_watchdog_role, is_lead_or_watchdog_settings, parse_state_filters,
    parse_watch_events, summarize_turn_tools, supervision_edge_key, turn_ended_awaiting_human,
    turn_has_awaiting_stdin, watch_record_key, InterventionAction, PendingQuestion, RunState,
    RunStateInputs, SupervisionEdge, SupervisionGuardError, WatchEvent, AUDIT_NAMESPACE,
    EDGES_NAMESPACE, ERR_AMBIGUOUS_PENDING_QUESTION, ERR_NO_PENDING_QUESTION, WATCH_NAMESPACE,
    WATCH_WILDCARD,
};
use tofu_contracts::lead_inbox::{LeadInboxItem, LeadInboxKind, LEAD_INBOX_STATE_UNREAD};
use tofu_storage_client::StorageV2Client;

use super::coordination_runtime::{
    cancel_conversation_execution, enqueue_live_turn, enqueue_or_steer_live_turn, job_attempt_id,
    job_conversation_id, job_task_id, list_active_conversation_jobs, normalize_project_path,
    now_iso, now_unix_ms, read_conversation_doc, read_conversation_doc_tail_window, record_delete,
    record_get, record_list_all, record_put, resolve_conversation_model, short_id,
    CoordinationContext, QUESTIONS_NAMESPACE,
};
use super::storage_tools::storage_err_run;
use super::tool_role_policy::SessionRole;
use crate::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use crate::engine::storage_v2::{
    commit_human_guidance_answer, create_successor_attempt, dispatch_attempt_worker,
    read_turn_record,
};
use crate::engine::types::ToolRun;

const MAX_CONVERSATION_CATALOG_PAGE: usize = 50;
const DEFAULT_SNAPSHOT_LIMIT: usize = 50;
const MAX_SNAPSHOT_LIMIT: usize = 1000;
const DEFAULT_TAIL_TURNS: usize = 6;
const MAX_TAIL_TURNS: usize = 100;

/// Enforce that `TaskWorkerL2` cannot invoke supervision primitives.
fn require_supervision_role(role: SessionRole, tool_name: &str) -> Result<(), ToolRun> {
    if role == SessionRole::TaskWorkerL2 {
        return Err(ToolRun::RefusedBeforeEntry {
            reason: format!(
                "TaskWorkerL2 cannot invoke `{tool_name}`: delegated workers are isolated from supervising other conversations."
            ),
        });
    }
    Ok(())
}

/// Read all active directed supervision edges for `owner` from both
/// `EDGES_NAMESPACE` and active `WATCH_NAMESPACE` subscriptions.
pub fn load_owner_supervision_edges(
    client: &StorageV2Client,
    owner: u64,
) -> Result<Vec<SupervisionEdge>, String> {
    let prefix = format!("{owner}:");
    let mut edges = Vec::new();
    if let Ok(rows) = record_list_all(client, owner, EDGES_NAMESPACE, Some(&prefix)) {
        for row in rows {
            let val = &row["value"];
            if val.get("active").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(sup) = val
                .get("supervisorConvId")
                .or_else(|| val.get("supervisor_conv_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(tgt) = val
                .get("targetConvId")
                .or_else(|| val.get("target_conv_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            edges.push(SupervisionEdge {
                supervisor_conv_id: sup.to_owned(),
                target_conv_id: tgt.to_owned(),
            });
        }
    }
    if let Ok(rows) = record_list_all(client, owner, WATCH_NAMESPACE, Some(&prefix)) {
        for row in rows {
            let val = &row["value"];
            if val.get("active").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let Some(sub) = val
                .get("subscriberConvId")
                .or_else(|| val.get("subscriber_conv_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let targets: Vec<&str> = val
                .get("targets")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if targets.is_empty() || targets.contains(&WATCH_WILDCARD) {
                edges.push(SupervisionEdge {
                    supervisor_conv_id: sub.to_owned(),
                    target_conv_id: WATCH_WILDCARD.to_owned(),
                });
            } else {
                for tgt in targets {
                    if !tgt.is_empty() {
                        edges.push(SupervisionEdge {
                            supervisor_conv_id: sub.to_owned(),
                            target_conv_id: tgt.to_owned(),
                        });
                    }
                }
            }
        }
    }
    Ok(edges)
}

/// Validate that `caller_conv_id -> target_conv_id` does not cause self-control or a cycle.
pub fn enforce_supervision_dag(
    client: &StorageV2Client,
    owner: u64,
    caller_conv_id: &str,
    target_conv_id: &str,
) -> Result<(), SupervisionGuardError> {
    let caller = caller_conv_id.trim();
    let target = target_conv_id.trim();
    if caller.is_empty() || target.is_empty() {
        return Ok(());
    }
    let edges = load_owner_supervision_edges(client, owner).unwrap_or_default();
    check_supervision_dag(caller, target, &edges)
}

/// Persist one directed supervision edge `supervisor_conv_id -> target_conv_id`.
pub fn record_supervision_edge(
    client: &StorageV2Client,
    owner: u64,
    supervisor_conv_id: &str,
    target_conv_id: &str,
    provenance: &str,
    cmd_id: &str,
) {
    let sup = supervisor_conv_id.trim();
    let tgt = target_conv_id.trim();
    if sup.is_empty() || tgt.is_empty() || sup == tgt {
        return;
    }
    let key = supervision_edge_key(owner, sup, tgt);
    let now_ms = now_unix_ms();
    let val = json!({
        "owner": owner,
        "supervisorConvId": sup,
        "targetConvId": tgt,
        "provenance": provenance,
        "active": true,
        "updatedAtMs": now_ms,
    });
    let _ = record_put(client, owner, EDGES_NAMESPACE, &key, val, None, cmd_id);
}

/// Write a persistent, owner-scoped supervision audit record in `AUDIT_NAMESPACE`.
#[allow(clippy::too_many_arguments)]
pub fn write_supervision_audit(
    client: &StorageV2Client,
    owner: u64,
    actor_conv_id: Option<&str>,
    actor_role: &str,
    actor_source: &str,
    target_conv_id: &str,
    action: &str,
    reason: &str,
    idempotency_key: Option<&str>,
    guidance_id: Option<&str>,
    outcome: &str,
    details: Value,
) -> String {
    let now_ms = now_unix_ms();
    let seed = format!(
        "{owner}:{}:{target_conv_id}:{action}:{now_ms}:{}",
        actor_conv_id.unwrap_or(""),
        idempotency_key.unwrap_or("")
    );
    let audit_id = short_id("aud", &seed);
    let record = json!({
        "audit_id": audit_id,
        "owner": owner,
        "tenant_id": client.tenant_id(),
        "actor_conv_id": actor_conv_id.filter(|s| !s.trim().is_empty()),
        "actor_role": actor_role,
        "actor_source": actor_source,
        "target_conv_id": target_conv_id,
        "action": action,
        "reason": reason,
        "idempotency_key": idempotency_key,
        "guidance_id": guidance_id,
        "outcome": outcome,
        "details": details,
        "at": now_iso(),
        "at_ms": now_ms,
    });
    let key = audit_record_key(owner, now_ms, &audit_id);
    let _ = record_put(
        client,
        owner,
        AUDIT_NAMESPACE,
        &key,
        record,
        None,
        &format!("sup-audit:{audit_id}"),
    );
    audit_id
}

fn idempotency_receipt_key(owner: u64, scope: &str, idempotency_key: &str) -> String {
    format!("{owner}:idem:{scope}:{idempotency_key}")
}

fn read_idempotency_receipt(
    client: &StorageV2Client,
    owner: u64,
    scope: &str,
    idempotency_key: Option<&str>,
) -> Option<Value> {
    let idem = idempotency_key.map(str::trim).filter(|s| !s.is_empty())?;
    let key = idempotency_receipt_key(owner, scope, idem);
    let row = record_get(client, owner, AUDIT_NAMESPACE, &key).ok()?;
    row.get("value").filter(|v| v.is_object()).cloned()
}

fn write_idempotency_receipt(
    client: &StorageV2Client,
    owner: u64,
    scope: &str,
    idempotency_key: Option<&str>,
    receipt: Value,
) {
    let Some(idem) = idempotency_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let key = idempotency_receipt_key(owner, scope, idem);
    let _ = record_put(
        client,
        owner,
        AUDIT_NAMESPACE,
        &key,
        receipt,
        None,
        &format!("sup-idem:{key}"),
    );
}

fn read_conversation_tail_turns(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    tail_turns: usize,
) -> (Vec<Value>, Option<usize>) {
    // 1. Bounded reverse-tail snapshot (`turn.sync.snapshot`), halving on
    //    `database_resource_exhausted` so long-lived Coordinator conversations
    //    never materialize full history (>64 MiB).
    let mut cur_limit = tail_turns.clamp(1, 256);
    let mut snapshot_exhausted = false;
    loop {
        let payload = json!({
            "conversation_id": conv_id,
            "user_id": owner,
            "turn_limit": cur_limit,
        });
        match client.query("turn.sync.snapshot", payload.as_object(), None, None) {
            Ok(Value::Object(obj)) => {
                let turns = obj
                    .get("turns")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let total = obj
                    .get("turnWindow")
                    .and_then(|w| w.get("totalTurns"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                if !turns.is_empty() || total == Some(0) {
                    return (turns, total);
                }
                break;
            }
            Ok(Value::Null) => return (Vec::new(), Some(0)),
            Err(err) if err.code == "database_resource_exhausted" => {
                if cur_limit > 1 {
                    cur_limit = (cur_limit / 2).max(1);
                    continue;
                }
                snapshot_exhausted = true;
                break;
            }
            _ => break,
        }
    }

    // 2. Bounded main-lane page (`turn.sync.page`) works even when the
    //    conversation is non-linear (branched/regenerated long Coordinator).
    let mut page_limit = tail_turns.clamp(1, 96);
    let mut expected_seq = 0_u64;
    let mut stale_retries = 0_u8;
    loop {
        let payload = json!({
            "conversation_id": conv_id,
            "user_id": owner,
            "lane_id": "main",
            "before_ordinal": i64::MAX,
            "limit": page_limit,
            "sync_sequence": expected_seq,
        });
        match client.query("turn.sync.page", payload.as_object(), None, None) {
            Ok(Value::Object(obj)) => {
                if obj.get("stale").and_then(Value::as_bool) == Some(true) {
                    if let Some(head) = obj.get("syncSequence").and_then(Value::as_u64) {
                        if head != expected_seq && stale_retries < 3 {
                            expected_seq = head;
                            stale_retries += 1;
                            continue;
                        }
                    }
                    break;
                }
                let turns = obj
                    .get("turns")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let total = obj
                    .get("totalTurns")
                    .or_else(|| obj.get("turnWindow").and_then(|w| w.get("totalTurns")))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                if !turns.is_empty() || snapshot_exhausted {
                    return (turns, total);
                }
                break;
            }
            Err(err) if err.code == "database_resource_exhausted" && page_limit > 1 => {
                page_limit = (page_limit / 2).max(1);
                continue;
            }
            _ => break,
        }
    }

    if snapshot_exhausted {
        return (Vec::new(), None);
    }

    // 3. Fallback for minimal/legacy test stores that implement only `turn.list`.
    let payload = json!({
        "conversation_id": conv_id,
        "user_id": owner,
        "include_projection": true,
    });
    let Ok(raw) = client.query("turn.list", payload.as_object(), None, None) else {
        return (Vec::new(), None);
    };
    let turns = match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("turns"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let total = Some(turns.len());
    (turns, total)
}

fn read_conversation_turns(client: &StorageV2Client, owner: u64, conv_id: &str) -> Vec<Value> {
    read_conversation_tail_turns(client, owner, conv_id, DEFAULT_TAIL_TURNS).0
}

fn list_owner_queued_conversations(client: &StorageV2Client, owner: u64) -> HashSet<String> {
    let payload = json!({
        "user_id": owner,
        "reap_probe_contract": "tofu.queue.reap-probe/v1",
        "now_ms": now_unix_ms(),
    });
    let Ok(raw) = client.query(
        "queue.conversations.list_all",
        payload.as_object(),
        None,
        None,
    ) else {
        return HashSet::new();
    };
    let rows = match &raw {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("conversations"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        _ => &[],
    };
    let mut set = HashSet::new();
    for row in rows {
        if let Some(uid) = row
            .get("userId")
            .or_else(|| row.get("user_id"))
            .and_then(Value::as_u64)
        {
            if uid != owner {
                continue;
            }
        }
        if let Some(cid) = row
            .get("conversationId")
            .or_else(|| row.get("convId"))
            .or_else(|| row.get("conv_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            set.insert(cid.to_owned());
        } else if let Some(cid) = row.as_str().filter(|s| !s.is_empty()) {
            set.insert(cid.to_owned());
        }
    }
    set
}

fn list_owner_open_decision_questions(
    client: &StorageV2Client,
    owner: u64,
) -> HashMap<String, Vec<PendingQuestion>> {
    let prefix = format!("{owner}:");
    let mut by_conv: HashMap<String, Vec<PendingQuestion>> = HashMap::new();
    let Ok(rows) = record_list_all(client, owner, QUESTIONS_NAMESPACE, Some(&prefix)) else {
        return by_conv;
    };
    for row in rows {
        let val = &row["value"];
        let Some(conv_id) = val
            .get("coordinatorId")
            .or_else(|| val.get("conversationId"))
            .or_else(|| val.get("conv_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(q) = extract_decision_pending_question(val) {
            by_conv.entry(conv_id.to_owned()).or_default().push(q);
        }
    }
    by_conv
}

fn extract_turn_error(turn: &Value) -> Option<Value> {
    tofu_turn_lifecycle::supervision::extract_turn_error(turn)
}

fn extract_last_assistant_summary(turns: &[Value]) -> Option<String> {
    tofu_turn_lifecycle::supervision::extract_last_assistant_summary(turns, 240)
}

fn summarize_active_job(job: &Value) -> Value {
    json!({
        "task_id": job_task_id(job).unwrap_or(""),
        "attempt_id": job_attempt_id(job),
        "task_kind": job.get("taskKind").or_else(|| job.get("task_kind")).and_then(Value::as_str),
        "status": job.get("status").and_then(Value::as_str),
        "lease_expires_at_ms": job.get("leaseExpiresAtMs").or_else(|| job.get("lease_expires_at_ms")).and_then(Value::as_u64),
    })
}

fn is_job_expired(job: &Value, now_ms: u64) -> bool {
    tofu_turn_lifecycle::supervision::is_job_expired(job, now_ms)
}

fn build_single_conversation_snapshot(
    client: &StorageV2Client,
    owner: u64,
    caller_conv_id: Option<&str>,
    meta_row: &Value,
    active_jobs: &[Value],
    active_bg: &[Value],
    decision_questions: &[PendingQuestion],
    has_undrained_queue: bool,
    now_ms: u64,
) -> Option<Value> {
    let meta = meta_row.get("metadata").unwrap_or(meta_row);
    let conv_id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;

    let turns = read_conversation_tail_turns(client, owner, conv_id, 2).0;
    build_single_conversation_snapshot_from_turns(
        caller_conv_id,
        meta_row,
        &turns,
        active_jobs,
        active_bg,
        decision_questions,
        has_undrained_queue,
        now_ms,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_single_conversation_snapshot_from_turns(
    caller_conv_id: Option<&str>,
    meta_row: &Value,
    turns: &[Value],
    active_jobs: &[Value],
    active_bg: &[Value],
    decision_questions: &[PendingQuestion],
    has_undrained_queue: bool,
    now_ms: u64,
) -> Option<Value> {
    let meta = meta_row.get("metadata").unwrap_or(meta_row);
    let conv_id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let title = meta
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let settings = meta.get("settings").or_else(|| meta_row.get("settings"));
    let project_path = settings
        .and_then(|s| {
            s.get("canonicalProjectPath")
                .or_else(|| s.get("projectPath"))
        })
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let model = settings
        .and_then(|s| s.get("model").or_else(|| s.get("modelOverride")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let rev = meta.get("rev").and_then(Value::as_u64);
    let updated_at = meta
        .get("updated_at")
        .or_else(|| meta.get("updatedAt"))
        .and_then(Value::as_u64);

    let latest_reply_turn = turns
        .iter()
        .rev()
        .find(|t| {
            let kind = t.get("kind").and_then(Value::as_str).unwrap_or("");
            let actor = t.get("actor").and_then(Value::as_str).unwrap_or("");
            kind == "reply" || actor == "assistant"
        })
        .or_else(|| turns.last());

    let latest_turn_id = latest_reply_turn
        .and_then(|t| {
            t.get("turnId")
                .or_else(|| t.get("id"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    let latest_attempt_id = latest_reply_turn
        .and_then(|t| {
            t.get("currentAttemptId")
                .or_else(|| t.get("attemptId"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned)
        .or_else(|| active_jobs.iter().find_map(job_attempt_id));
    let latest_turn_status =
        latest_reply_turn.and_then(|t| t.get("status").and_then(Value::as_str));
    let latest_turn_settlement_cause = latest_reply_turn.and_then(extract_turn_settlement_cause);

    let mut pending_questions = Vec::new();
    let mut seen_gids = HashSet::new();
    if let Some(turn) = latest_reply_turn {
        for q in extract_turn_pending_questions(turn) {
            if seen_gids.insert(q.guidance_id.clone()) {
                pending_questions.push(q);
            }
        }
    }
    for q in decision_questions {
        if seen_gids.insert(q.guidance_id.clone()) {
            pending_questions.push(q.clone());
        }
    }

    let has_awaiting_stdin = latest_reply_turn.is_some_and(turn_has_awaiting_stdin);
    let latest_turn_ended_awaiting_human = latest_reply_turn.is_some_and(turn_ended_awaiting_human);
    let latest_job_expired =
        !active_jobs.is_empty() && active_jobs.iter().all(|job| is_job_expired(job, now_ms));

    let run_state = classify_run_state(&RunStateInputs {
        has_pending_question: has_blocking_pending_question(&pending_questions),
        has_awaiting_stdin,
        has_active_job: !active_jobs.is_empty(),
        has_active_bg_command: !active_bg.is_empty(),
        has_active_subtask: false,
        has_undrained_queue,
        latest_turn_status,
        latest_turn_settlement_cause,
        latest_turn_ended_awaiting_human,
        latest_job_expired,
    });

    let last_assistant_summary = extract_last_assistant_summary(turns);
    let last_error = latest_reply_turn.and_then(extract_turn_error);
    let last_error_code = last_error
        .as_ref()
        .and_then(|e| e.get("code").and_then(Value::as_str));

    let job_ids: Vec<String> = active_jobs
        .iter()
        .filter_map(|j| job_task_id(j).map(str::to_owned))
        .collect();
    let bg_ids: Vec<String> = active_bg
        .iter()
        .filter_map(|b| {
            b.get("command_id")
                .or_else(|| b.get("commandId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();

    let state_sig = compute_state_sig(
        conv_id,
        rev,
        run_state,
        latest_turn_id.as_deref(),
        latest_turn_status,
        &pending_questions,
        &job_ids,
        &bg_ids,
        last_error_code,
    );

    let active_jobs_summary: Vec<Value> = active_jobs.iter().map(summarize_active_job).collect();
    let active_bg_summary: Vec<Value> = active_bg
        .iter()
        .map(|b| {
            json!({
                "command_id": b.get("command_id").or_else(|| b.get("commandId")),
                "status": b.get("status"),
                "command": b.get("command").and_then(Value::as_str).map(|s| excerpt_text(s, 120)),
            })
        })
        .collect();

    Some(json!({
        "conv_id": conv_id,
        "title": title,
        "project_path": project_path,
        "model": model,
        "run_state": run_state.as_str(),
        "rev": rev,
        "updated_at": updated_at,
        "latest_turn_id": latest_turn_id,
        "latest_attempt_id": latest_attempt_id,
        "active_jobs": active_jobs_summary,
        "active_bg_commands": active_bg_summary,
        "pending_questions": pending_questions,
        "last_assistant_summary": last_assistant_summary,
        "last_error": last_error,
        "is_self": caller_conv_id == Some(conv_id),
        "state_sig": state_sig,
    }))
}

/// Filter options for `build_conversations_snapshot`.
#[derive(Debug, Default)]
pub struct SnapshotOptions {
    pub project_path: Option<String>,
    pub states: BTreeSet<RunState>,
    pub conv_ids: Vec<String>,
    pub prefix: Option<String>,
    pub active_only: bool,
    pub limit: usize,
}

/// Build the high-SNR batch snapshot for an authenticated owner.
pub fn build_conversations_snapshot(
    client: &StorageV2Client,
    owner: u64,
    caller_conv_id: Option<&str>,
    registry: Option<&ActiveTurnRegistry>,
    opts: &SnapshotOptions,
) -> Result<Value, String> {
    let now_ms = now_unix_ms();
    let limit = if opts.limit == 0 {
        DEFAULT_SNAPSHOT_LIMIT
    } else {
        opts.limit.clamp(1, MAX_SNAPSHOT_LIMIT)
    };
    let project_filter = opts
        .project_path
        .as_deref()
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());

    // Batch 1: all active conversation jobs for owner in ONE call.
    let all_jobs = list_active_conversation_jobs(client, owner, None)?;
    let mut jobs_by_conv: HashMap<String, Vec<Value>> = HashMap::new();
    for job in all_jobs {
        if let Some(cid) = job_conversation_id(&job) {
            jobs_by_conv.entry(cid.to_owned()).or_default().push(job);
        }
    }

    // Batch 2: all open `request_user_decision` records for owner in ONE call.
    let decision_qs_by_conv = list_owner_open_decision_questions(client, owner);

    // Batch 3: all queued conversations for owner in ONE call.
    let queued_convs = list_owner_queued_conversations(client, owner);

    // Batch 4: live background commands owned by `owner`.
    let mut bg_by_conv: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(reg) = registry {
        for bg in reg.list_background_commands_owned(owner) {
            if let Some(cid) = bg
                .get("conversation_id")
                .or_else(|| bg.get("conversationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                bg_by_conv.entry(cid.to_owned()).or_default().push(bg);
            }
        }
    }

    // Batch 5: collect conversation metadata rows (either explicit conv_ids or catalog pages).
    let mut meta_rows: Vec<Value> = Vec::new();
    if !opts.conv_ids.is_empty() {
        let mut seen = HashSet::new();
        for cid in &opts.conv_ids {
            let trimmed = cid.trim();
            if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
                continue;
            }
            if let Ok(doc) = read_conversation_doc(client, owner, trimmed, false) {
                if !doc.is_null() {
                    meta_rows.push(doc);
                }
            }
        }
    } else {
        let page_limit = limit.min(MAX_CONVERSATION_CATALOG_PAGE);
        let mut cursor: Option<(u64, String)> = None;
        loop {
            let mut payload = json!({
                "user_id": owner,
                "catalog_page": true,
                "include_messages": false,
                "order_by": "updated_at_desc",
                "limit": page_limit,
                "settings_keys": ["projectPath", "model", "modelOverride", "sessionRole"],
            });
            if let Some((before_updated_at, before_id)) = &cursor {
                payload["before_updated_at"] = json!(before_updated_at);
                payload["before_id"] = json!(before_id);
            }
            let raw = client
                .query("conversation.list", payload.as_object(), None, None)
                .map_err(|e| e.diagnostic())?;
            let (rows, has_more) = match &raw {
                Value::Object(page) => (
                    page.get("items")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    page.get("has_more")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ),
                Value::Array(rows) => (rows.clone(), false),
                _ => (Vec::new(), false),
            };
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                let meta = row.get("metadata").unwrap_or(row);
                let Some(id) = meta
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if opts
                    .prefix
                    .as_deref()
                    .is_some_and(|pref| !pref.is_empty() && !id.starts_with(pref))
                {
                    continue;
                }
                let proj = meta
                    .get("settings")
                    .or_else(|| row.get("settings"))
                    .and_then(|s| s.get("projectPath"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if project_filter
                    .as_deref()
                    .is_some_and(|filter| normalize_project_path(proj) != filter)
                {
                    continue;
                }
                meta_rows.push(row.clone());
                if meta_rows.len() >= limit && opts.states.is_empty() && !opts.active_only {
                    break;
                }
            }
            if (meta_rows.len() >= limit && opts.states.is_empty() && !opts.active_only)
                || !has_more
            {
                break;
            }
            let next_cursor = rows.last().and_then(|last| {
                let m = last.get("metadata").unwrap_or(last);
                let ts = m
                    .get("updated_at")
                    .or_else(|| m.get("updatedAt"))
                    .and_then(Value::as_u64)?;
                let id = m.get("id").and_then(Value::as_str)?.to_owned();
                Some((ts, id))
            });
            match next_cursor {
                Some(next) if cursor.as_ref() != Some(&next) => cursor = Some(next),
                _ => break,
            }
        }
    }

    let mut items = Vec::new();
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::from([
        ("running", 0),
        ("waiting_bg", 0),
        ("waiting_for_user", 0),
        ("stalled", 0),
        ("failed", 0),
        ("idle", 0),
    ]);
    let mut sig_pairs = Vec::new();

    for row in &meta_rows {
        let meta = row.get("metadata").unwrap_or(row);
        let Some(cid) = meta.get("id").and_then(Value::as_str) else {
            continue;
        };
        let jobs = jobs_by_conv.get(cid).map(Vec::as_slice).unwrap_or(&[]);
        let bg = bg_by_conv.get(cid).map(Vec::as_slice).unwrap_or(&[]);
        let dec_qs = decision_qs_by_conv
            .get(cid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let queued = queued_convs.contains(cid);
        let Some(item) = build_single_conversation_snapshot(
            client,
            owner,
            caller_conv_id,
            row,
            jobs,
            bg,
            dec_qs,
            queued,
            now_ms,
        ) else {
            continue;
        };
        let state_str = item["run_state"].as_str().unwrap_or("idle");
        let parsed_state = RunState::parse(state_str).unwrap_or(RunState::Idle);
        if opts.active_only && parsed_state == RunState::Idle {
            continue;
        }
        if !opts.states.is_empty() && !opts.states.contains(&parsed_state) {
            continue;
        }
        *counts.entry(parsed_state.as_str()).or_insert(0) += 1;
        sig_pairs.push((
            cid.to_owned(),
            item["state_sig"].as_str().unwrap_or("").to_owned(),
        ));
        items.push(item);
        if items.len() >= limit {
            break;
        }
    }

    let snapshot_sig = compute_snapshot_sig(&sig_pairs);
    Ok(json!({
        "owner_id": owner,
        "snapshot_sig": snapshot_sig,
        "counts": {
            "total": items.len(),
            "running": counts["running"],
            "waiting_bg": counts["waiting_bg"],
            "waiting_for_user": counts["waiting_for_user"],
            "stalled": counts["stalled"],
            "failed": counts["failed"],
            "idle": counts["idle"],
        },
        "conversations": items,
    }))
}

// ── Primitive 1: conversations_snapshot ─────────────────────────────────────

pub(super) fn tool_conversations_snapshot(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_supervision_role(cc.role, "conversations_snapshot") {
        return refused;
    }
    let mut states = BTreeSet::new();
    if let Some(arr) = args.get("states").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                match RunState::parse(s) {
                    Some(st) => {
                        states.insert(st);
                    }
                    None => {
                        return ToolRun::Finished {
                            output: format!("Error: invalid run_state filter `{s}`"),
                            is_error: true,
                        };
                    }
                }
            }
        }
    } else if let Some(csv) = args.get("states").and_then(Value::as_str) {
        match parse_state_filters(csv) {
            Ok(parsed) => states = parsed,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error: {err}"),
                    is_error: true,
                };
            }
        }
    }
    let conv_ids: Vec<String> = args
        .get("conv_ids")
        .or_else(|| args.get("conversation_ids"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let opts = SnapshotOptions {
        project_path: args
            .get("project_path")
            .and_then(Value::as_str)
            .map(str::to_owned),
        states,
        conv_ids,
        prefix: args
            .get("prefix")
            .and_then(Value::as_str)
            .map(str::to_owned),
        active_only: args
            .get("active_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        limit: args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_SNAPSHOT_LIMIT as u64) as usize,
    };
    match build_conversations_snapshot(
        cc.storage.client,
        cc.storage.owner_user_id,
        Some(cc.storage.conversation_id),
        cc.registry,
        &opts,
    ) {
        Ok(snapshot) => ToolRun::Finished {
            output: snapshot.to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error building conversations_snapshot: {err}"),
            is_error: true,
        },
    }
}

// ── Primitive 2: conversation_tail ──────────────────────────────────────────

pub(super) fn tool_conversation_tail(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_supervision_role(cc.role, "conversation_tail") {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: conversation_tail requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let tail_turns = args
        .get("turns")
        .or_else(|| args.get("tail"))
        .or_else(|| args.get("limit"))
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TAIL_TURNS as u64)
        .clamp(1, MAX_TAIL_TURNS as u64) as usize;
    let include_tool_details = args
        .get("include_tool_details")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Metadata only: deriving the full message transcript here hydrates the
    // whole history and is refused as `database_resource_exhausted` once a
    // long conversation exceeds the authority response bound. Tail Turns come
    // from the bounded `turn.sync.*` contract below; legacy message-only
    // conversations read a bounded `message_window` tail only when needed.
    let doc =
        match read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false) {
            Ok(d) if !d.is_null() => d,
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({
                        "error": "conversation_not_found",
                        "conversation_id": conv_id
                    })
                    .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading conversation {conv_id}: {err}"),
                    is_error: true,
                };
            }
        };

    let owner = cc.storage.owner_user_id;
    let active_jobs =
        list_active_conversation_jobs(cc.storage.client, owner, Some(conv_id)).unwrap_or_default();
    let dec_qs = list_owner_open_decision_questions(cc.storage.client, owner)
        .remove(conv_id)
        .unwrap_or_default();
    let queued = list_owner_queued_conversations(cc.storage.client, owner).contains(conv_id);
    let active_bg: Vec<Value> = cc
        .registry
        .map(|reg| {
            reg.list_background_commands_owned(owner)
                .into_iter()
                .filter(|b| {
                    b.get("conversation_id")
                        .or_else(|| b.get("conversationId"))
                        .and_then(Value::as_str)
                        == Some(conv_id)
                })
                .collect()
        })
        .unwrap_or_default();

    let (turns, total_turns_opt) =
        read_conversation_tail_turns(cc.storage.client, owner, conv_id, tail_turns);
    let (doc, total_turns_opt) = if turns.is_empty() {
        match read_conversation_doc_tail_window(cc.storage.client, owner, conv_id, tail_turns) {
            Ok(Some(window_doc)) => {
                let total = window_doc
                    .pointer("/message_page/total_count")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                (window_doc, total.or(total_turns_opt))
            }
            _ => (doc, total_turns_opt),
        }
    } else {
        (doc, total_turns_opt)
    };
    let snap = build_single_conversation_snapshot_from_turns(
        Some(cc.storage.conversation_id),
        &doc,
        &turns,
        &active_jobs,
        &active_bg,
        &dec_qs,
        queued,
        now_unix_ms(),
    )
    .unwrap_or_else(|| json!({"conv_id": conv_id, "run_state": "idle", "state_sig": ""}));

    let projected_turns: Vec<Value> = if !turns.is_empty() {
        let start = turns.len().saturating_sub(tail_turns);
        turns[start..]
            .iter()
            .map(|t| {
                let role = t
                    .pointer("/projection/role")
                    .or_else(|| t.get("role"))
                    .or_else(|| t.get("actor"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let content = t
                    .pointer("/projection/content")
                    .or_else(|| t.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({
                    "turn_id": t.get("turnId").or_else(|| t.get("id")),
                    "role": role,
                    "status": t.get("status"),
                    "timestamp": t.get("updatedAt").or_else(|| t.get("createdAt")).or_else(|| t.pointer("/projection/timestamp")),
                    "content": excerpt_text(content, 1600),
                    "tools": summarize_turn_tools(t, include_tool_details),
                    "error": extract_turn_error(t),
                })
            })
            .collect()
    } else {
        // Fallback for legacy/message-only conversations without Turn records.
        doc.get("messages")
            .and_then(Value::as_array)
            .map(|arr| {
                let start = arr.len().saturating_sub(tail_turns);
                arr[start..]
                    .iter()
                    .map(|m| {
                        json!({
                            "turn_id": m.get("_msgId"),
                            "role": m.get("role"),
                            "status": "done",
                            "timestamp": m.get("timestamp"),
                            "content": excerpt_text(m.get("content").and_then(Value::as_str).unwrap_or(""), 1600),
                            "tools": [],
                            "error": Value::Null,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };

    let blocking_point = build_blocking_point(&snap, queued);
    let output = json!({
        "conv_id": conv_id,
        "title": snap["title"],
        "project_path": snap["project_path"],
        "model": snap["model"],
        "rev": snap["rev"],
        "updated_at": snap["updated_at"],
        "run_state": snap["run_state"],
        "state_sig": snap["state_sig"],
        "latest_turn_id": snap["latest_turn_id"],
        "latest_attempt_id": snap["latest_attempt_id"],
        "active_jobs": snap["active_jobs"],
        "active_bg_commands": snap["active_bg_commands"],
        "pending_questions": snap["pending_questions"],
        "blocking_point": blocking_point,
        "total_turns": total_turns_opt.unwrap_or(turns.len()),
        "turns": projected_turns,
    });
    ToolRun::Finished {
        output: output.to_string(),
        is_error: false,
    }
}

fn build_blocking_point(snap: &Value, queued: bool) -> Value {
    let state = snap["run_state"].as_str().unwrap_or("idle");
    if let Some(first_q) = snap["pending_questions"].as_array().and_then(|arr| {
        arr.iter()
            .find(|q| q.get("blocking").and_then(Value::as_bool).unwrap_or(true))
    }) {
        return json!({
            "kind": "waiting_for_user",
            "guidance_id": first_q["guidance_id"],
            "tool_name": first_q["tool_name"],
            "question": first_q["question"],
            "options": first_q["options"],
            "source": first_q["source"],
        });
    }
    if state == "stalled" {
        return json!({
            "kind": "stalled",
            "undrained_queue": queued,
            "latest_turn_id": snap["latest_turn_id"],
            "latest_attempt_id": snap["latest_attempt_id"],
            "last_error": snap["last_error"],
        });
    }
    if state == "failed" {
        return json!({
            "kind": "failed",
            "latest_turn_id": snap["latest_turn_id"],
            "error": snap["last_error"],
        });
    }
    if state == "waiting_bg" {
        return json!({
            "kind": "waiting_bg",
            "active_bg_commands": snap["active_bg_commands"],
        });
    }
    Value::Null
}

// ── Primitive 3: conversation_create ────────────────────────────────────────

pub(super) fn tool_conversation_create(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_supervision_role(cc.role, "conversation_create") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let idempotency_key = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(mut replay) =
        read_idempotency_receipt(cc.storage.client, owner, "create", idempotency_key)
    {
        if let Some(obj) = replay.as_object_mut() {
            obj.insert("idempotent_replay".into(), json!(true));
        }
        return ToolRun::Finished {
            output: replay.to_string(),
            is_error: false,
        };
    }

    let seed = if let Some(idem) = idempotency_key {
        format!("{owner}:idem-create:{idem}")
    } else {
        format!("{owner}:{}:{}", cc.storage.call_id, now_unix_ms())
    };
    let conv_id = short_id("conv", &seed);
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("New conversation");
    let project_path = args
        .get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            resolve_conversation_model(
                cc.storage.client,
                owner,
                cc.storage.conversation_id,
                None,
                cc.data_root,
            )
        });
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("conversation_create");
    let initial_message = args
        .get("initial_message")
        .or_else(|| args.get("initialMessage"))
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let now_ms = now_unix_ms();
    let parent_folder_id =
        read_conversation_doc(cc.storage.client, owner, cc.storage.conversation_id, false)
            .ok()
            .and_then(|doc| {
                doc.get("settings")
                    .or_else(|| doc.pointer("/metadata/settings"))
                    .and_then(|s| s.get("folderId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
    let mut settings =
        tofu_contracts::conversation_supervision::normalize_headless_conversation_settings(
            args.as_object().unwrap_or(&Map::new()),
            project_path.as_deref(),
            model.as_deref(),
        );
    if !cc.storage.conversation_id.is_empty() {
        settings.insert(
            "parentConversationId".into(),
            json!(cc.storage.conversation_id),
        );
        if cc.role.is_coordination_role() {
            settings.insert(
                "_coordinatorSource".into(),
                json!(cc.storage.conversation_id),
            );
        }
    }
    if let Some(ref fid) = parent_folder_id {
        settings.insert("folderId".into(), json!(fid));
    }

    let cmd_id = idempotency_key
        .map(|k| format!("sup-create:{owner}:{k}"))
        .unwrap_or_else(|| cc.storage.cmd_id(&format!("sup-create:{conv_id}")));

    let receipt = if let Some(initial) = initial_message {
        let mut cfg = Map::new();
        cfg.insert("model".into(), json!(model.as_deref().unwrap_or("default")));
        tofu_contracts::conversation_supervision::apply_persisted_turn_settings(
            &mut cfg, &settings, None,
        );
        if let Some(parent) = settings.get("parentConversationId") {
            cfg.insert("parentConversationId".into(), parent.clone());
        }
        if let Some(coord) = settings.get("_coordinatorSource") {
            cfg.insert("_coordinatorSource".into(), coord.clone());
        }
        if let Some(fid) = settings.get("folderId") {
            cfg.insert("folderId".into(), fid.clone());
        }
        let defaults = json!({
            "allowCreate": true,
            "title": title,
            "createdAt": now_ms,
            "settings": Value::Object(settings),
        });
        match enqueue_live_turn(
            cc.storage.client,
            owner,
            &conv_id,
            initial,
            "virtual_user",
            cfg,
            Some(defaults),
            None,
            true,
            false,
            &cmd_id,
        ) {
            Ok(res) => json!({
                "ok": true,
                "conv_id": conv_id,
                "conversation_id": conv_id,
                "title": title,
                "project_path": project_path.unwrap_or_default(),
                "model": model,
                "dispatched": true,
                "turn_id": res["turn"]["turnId"].as_str(),
                "attempt_id": res["attempt"]["attemptId"].as_str(),
                "run_state": "running",
                "idempotent_replay": false,
            }),
            Err(err) => {
                write_supervision_audit(
                    cc.storage.client,
                    owner,
                    Some(cc.storage.conversation_id),
                    cc.role.as_str(),
                    "tool",
                    &conv_id,
                    "create",
                    reason,
                    idempotency_key,
                    None,
                    "error",
                    json!({"detail": err}),
                );
                return ToolRun::Finished {
                    output: format!("Error creating conversation: {err}"),
                    is_error: true,
                };
            }
        }
    } else {
        let create_p = json!({
            "conv_id": conv_id,
            "user_id": owner,
            "title": title,
            "created_at": now_ms,
            "updated_at": now_ms,
            "settings": Value::Object(settings),
        });
        match cc.storage.client.command(
            "conversation.create",
            create_p.as_object(),
            Some(&cmd_id),
            None,
        ) {
            Ok(_) => json!({
                "ok": true,
                "conv_id": conv_id,
                "conversation_id": conv_id,
                "title": title,
                "project_path": project_path.unwrap_or_default(),
                "model": model,
                "dispatched": false,
                "turn_id": Value::Null,
                "attempt_id": Value::Null,
                "run_state": "idle",
                "idempotent_replay": false,
            }),
            Err(err) => return storage_err_run("conversation_create", err),
        }
    };

    record_supervision_edge(
        cc.storage.client,
        owner,
        cc.storage.conversation_id,
        &conv_id,
        "create",
        &format!("sup-edge:create:{conv_id}"),
    );
    let audit_id = write_supervision_audit(
        cc.storage.client,
        owner,
        Some(cc.storage.conversation_id),
        cc.role.as_str(),
        "tool",
        &conv_id,
        "create",
        reason,
        idempotency_key,
        None,
        "ok",
        json!({"dispatched": receipt["dispatched"], "title": title}),
    );
    let mut out = receipt;
    out["audit_id"] = json!(audit_id);
    write_idempotency_receipt(
        cc.storage.client,
        owner,
        "create",
        idempotency_key,
        out.clone(),
    );
    ToolRun::Finished {
        output: out.to_string(),
        is_error: false,
    }
}

// ── Primitive 4: conversation_intervene ─────────────────────────────────────

fn resolve_target_pending_questions(
    client: &StorageV2Client,
    owner: u64,
    target_conv_id: &str,
) -> (Vec<PendingQuestion>, Vec<(String, Value, Option<u64>)>) {
    let mut questions = Vec::new();
    let mut seen = HashSet::new();

    let turns = read_conversation_turns(client, owner, target_conv_id);
    for turn in turns.iter().rev() {
        for q in extract_turn_pending_questions(turn) {
            if seen.insert(q.guidance_id.clone()) {
                questions.push(q);
            }
        }
    }

    let prefix = format!("{owner}:");
    let mut decision_rows = Vec::new();
    if let Ok(rows) = record_list_all(client, owner, QUESTIONS_NAMESPACE, Some(&prefix)) {
        for row in rows {
            let val = &row["value"];
            let matches_conv = val
                .get("coordinatorId")
                .or_else(|| val.get("conversationId"))
                .or_else(|| val.get("conv_id"))
                .and_then(Value::as_str)
                == Some(target_conv_id);
            if !matches_conv {
                continue;
            }
            if let Some(q) = extract_decision_pending_question(val) {
                if seen.insert(q.guidance_id.clone()) {
                    questions.push(q);
                }
                if let Some(key) = row.get("key").and_then(Value::as_str) {
                    decision_rows.push((
                        key.to_owned(),
                        val.clone(),
                        row.get("version").and_then(Value::as_u64),
                    ));
                }
            }
        }
    }
    (questions, decision_rows)
}

/// Derive the session role of a conversation from persisted settings, matching
/// the same rules used when hydrating nonhuman turns.
fn role_from_settings(
    settings: &Map<String, Value>,
    owner: u64,
    data_root: Option<&Path>,
) -> Option<&'static str> {
    if let Some(role) = settings
        .get("sessionRole")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|role| !role.is_empty())
    {
        let lower = role.to_ascii_lowercase();
        return match lower.as_str() {
            "global_router_l0" | "l0" | "global_router" => Some("global_router_l0"),
            "watchdog" => Some("watchdog"),
            "project_coordinator_l1" => Some("project_coordinator_l1"),
            "attended_project_coordinator" | "attended_coordinator" => {
                Some("attended_project_coordinator")
            }
            _ => None,
        };
    }
    if settings.get("_globalRouter") == Some(&Value::Bool(true)) {
        return Some("global_router_l0");
    }
    if settings.get("_routerWatchdog") == Some(&Value::Bool(true)) {
        return Some("watchdog");
    }
    if settings
        .get("_coordinatorProvision")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Some("project_coordinator_l1");
    }
    let project = settings.get("projectPath").and_then(Value::as_str)?;
    let norm = normalize_project_path(project);
    if let Some(root) = data_root {
        if norm == super::coordination_runtime::router_home_path(root, owner) {
            return Some("global_router_l0");
        }
        if norm == super::coordination_runtime::watchdog_home_path(root, owner) {
            return Some("watchdog");
        }
    } else {
        let trimmed = norm.trim_end_matches('/');
        if trimmed.ends_with(&format!("/router/{owner}")) {
            return Some("global_router_l0");
        }
        if trimmed.ends_with(&format!("/router/{owner}/.tofu-watchdog")) {
            return Some("watchdog");
        }
    }
    None
}

fn conversation_settings(doc: &Value) -> Option<&Map<String, Value>> {
    doc.get("settings")
        .or_else(|| doc.pointer("/metadata/settings"))
        .and_then(Value::as_object)
}

fn build_target_turn_config(
    client: &StorageV2Client,
    owner: u64,
    target_conv_id: &str,
    caller_conv_id: Option<&str>,
    explicit_model: Option<&str>,
    data_root: Option<&Path>,
    doc: &Value,
) -> Map<String, Value> {
    let settings = conversation_settings(doc);
    let model = explicit_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            resolve_conversation_model(client, owner, target_conv_id, caller_conv_id, data_root)
        })
        .unwrap_or_else(|| "default".to_owned());
    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    if let Some(settings) = settings {
        tofu_contracts::conversation_supervision::apply_persisted_turn_settings(
            &mut cfg, settings, None,
        );
        if !cfg.contains_key("sessionRole") {
            if let Some(role) = role_from_settings(settings, owner, data_root) {
                cfg.insert("sessionRole".into(), json!(role));
            }
        }
    }
    cfg
}

/// Select the highest-fidelity in-place resume operation offered by a failed
/// or interrupted Turn, preferring `checkpoint_resume` when backed by a tool
/// checkpoint before falling back to `continue`.
fn select_in_place_resume_operation(turn: &Value) -> Option<&'static str> {
    let status = turn.get("status").and_then(Value::as_str)?;
    if !matches!(status, "failed" | "interrupted") {
        return None;
    }
    let options = turn
        .pointer("/settlement/resumeOptions")
        .and_then(Value::as_array)?;
    if options
        .iter()
        .any(|o| o.get("operation").and_then(Value::as_str) == Some("answer_guidance"))
    {
        return None;
    }
    let has_tool_checkpoint = options.iter().any(|o| {
        o.get("operation").and_then(Value::as_str) == Some("checkpoint_resume")
            && (o.pointer("/anchor/type").and_then(Value::as_str) == Some("tool_checkpoint")
                || o.pointer("/anchor/keptToolRounds")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0)
                || o.pointer("/anchor/replayableToolRounds")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| n > 0))
    });
    if has_tool_checkpoint {
        return Some("checkpoint_resume");
    }
    if options
        .iter()
        .any(|o| o.get("operation").and_then(Value::as_str) == Some("continue"))
    {
        return Some("continue");
    }
    if options
        .iter()
        .any(|o| o.get("operation").and_then(Value::as_str) == Some("checkpoint_resume"))
    {
        return Some("checkpoint_resume");
    }
    None
}

fn try_resume_failed_turn_in_place(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    target_doc: &Value,
    cfg: &Map<String, Value>,
    cmd_id: &str,
) -> Option<Value> {
    let last_msg = target_doc
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| msgs.last())?;
    let actor = last_msg
        .get("_turnActor")
        .or_else(|| last_msg.get("role"))
        .and_then(Value::as_str)?;
    let status = last_msg.get("_turnStatus").and_then(Value::as_str)?;
    if actor != "assistant" || !matches!(status, "failed" | "interrupted") {
        return None;
    }
    let turn_id = last_msg
        .get("_turnId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let turn = read_turn_record(client, owner, conv_id, turn_id).ok()?;
    let operation = select_in_place_resume_operation(&turn)?;
    let expected_revision = turn.get("projectionRevision").and_then(Value::as_u64)?;
    let create_cmd = format!("{cmd_id}:in-place-resume");
    let created = create_successor_attempt(
        client,
        owner,
        conv_id,
        turn_id,
        operation,
        expected_revision,
        Value::Object(cfg.clone()),
        &create_cmd,
    )
    .ok()?;
    let new_attempt_id = created
        .pointer("/attempt/attemptId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let dispatch_cmd = format!("{cmd_id}:in-place-dispatch");
    let _ = dispatch_attempt_worker(client, owner, new_attempt_id, now_unix_ms(), &dispatch_cmd)
        .ok()?;
    Some(json!({
        "ok": true,
        "action": "resume",
        "conv_id": conv_id,
        "conversation_id": conv_id,
        "status": "resumed",
        "delivery": operation,
        "turn_id": turn_id,
        "attempt_id": new_attempt_id,
        "queue_id": Value::Null,
        "idempotent_replay": false,
    }))
}

pub(super) fn tool_conversation_intervene(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_supervision_role(cc.role, "conversation_intervene") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let Some(target_conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: conversation_intervene requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let Some(action_raw) = args.get("action").and_then(Value::as_str) else {
        return ToolRun::Finished {
            output: "Error: conversation_intervene requires `action` (follow_up|steer|answer|resume|stop|abort)".into(),
            is_error: true,
        };
    };
    let Some(action) = InterventionAction::parse(action_raw) else {
        return ToolRun::Finished {
            output: format!("Error: unsupported conversation_intervene action `{action_raw}`"),
            is_error: true,
        };
    };

    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(action.as_str());
    let idempotency_key = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Self-control & cycle guard (always before any mutation).
    if let Err(guard_err) = enforce_supervision_dag(
        cc.storage.client,
        owner,
        cc.storage.conversation_id,
        target_conv_id,
    ) {
        write_supervision_audit(
            cc.storage.client,
            owner,
            Some(cc.storage.conversation_id),
            cc.role.as_str(),
            "tool",
            target_conv_id,
            action.as_str(),
            reason,
            idempotency_key,
            args.get("guidance_id").and_then(Value::as_str),
            guard_err.code(),
            json!({"detail": guard_err.message()}),
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": guard_err.code(),
                "detail": guard_err.message(),
                "conversation_id": target_conv_id,
            })
            .to_string(),
            is_error: true,
        };
    }

    // Idempotent replay short-circuit.
    let idem_scope = format!("intervene:{target_conv_id}:{}", action.as_str());
    if let Some(mut replay) =
        read_idempotency_receipt(cc.storage.client, owner, &idem_scope, idempotency_key)
    {
        if let Some(obj) = replay.as_object_mut() {
            obj.insert("idempotent_replay".into(), json!(true));
        }
        return ToolRun::Finished {
            output: replay.to_string(),
            is_error: false,
        };
    }

    // Verify target conversation exists and belongs to `owner`.
    let target_doc = match read_conversation_doc(cc.storage.client, owner, target_conv_id, false) {
        Ok(doc) if !doc.is_null() => doc,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "conversation_not_found",
                    "conversation_id": target_conv_id,
                })
                .to_string(),
                is_error: true,
            };
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading target conversation {target_conv_id}: {err}"),
                is_error: true,
            };
        }
    };

    let text_arg = args
        .get("message")
        .or_else(|| args.get("instruction"))
        .or_else(|| args.get("response"))
        .or_else(|| args.get("answer"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_model = args.get("model").and_then(Value::as_str);
    let cmd_id = idempotency_key
        .map(|k| format!("sup-int:{target_conv_id}:{}:{k}", action.as_str()))
        .unwrap_or_else(|| {
            cc.storage
                .cmd_id(&format!("sup-int:{target_conv_id}:{}", action.as_str()))
        });

    let outcome_res: Result<(Value, Option<String>), Value> = match action {
        InterventionAction::Stop | InterventionAction::Abort => {
            let raw_cause = args
                .get("cause")
                .and_then(Value::as_str)
                .or_else(|| args.get("reason").and_then(Value::as_str));
            let (reason_kind, note) =
                crate::engine::cancel_cause::control_cause_and_note(raw_cause);
            let actor = cc.actor("conversation_intervene");
            let stop_record = crate::engine::cancel_cause::CancelRecord::new(
                reason_kind,
                actor.clone(),
                note.clone(),
            );
            let stop_reason = stop_record.encode();
            let trace = crate::engine::cancel_cause::TurnControlRecord::new(
                owner,
                action.as_str(),
                target_conv_id,
                actor,
                reason_kind,
                note,
            );
            eprintln!("tofu-engine serve: {}", trace.log_line());
            match cancel_conversation_execution(
                cc.storage.client,
                owner,
                target_conv_id,
                cc.registry,
                &stop_reason,
                &cmd_id,
            ) {
                Ok(res) => Ok((
                    json!({
                        "ok": true,
                        "action": action.as_str(),
                        "conv_id": target_conv_id,
                        "conversation_id": target_conv_id,
                        "result": res,
                        "idempotent_replay": false,
                    }),
                    None,
                )),
                Err(err) => Err(json!({"ok": false, "error": "stop_failed", "detail": err})),
            }
        }
        InterventionAction::FollowUp | InterventionAction::Steer => {
            let Some(instruction) = text_arg else {
                return ToolRun::Finished {
                    output: format!(
                        "Error: conversation_intervene(action={:?}) requires `message` (or `instruction`)",
                        action.as_str()
                    ),
                    is_error: true,
                };
            };
            let cfg = build_target_turn_config(
                cc.storage.client,
                owner,
                target_conv_id,
                Some(cc.storage.conversation_id),
                explicit_model,
                cc.data_root,
                &target_doc,
            );
            let is_steer = action == InterventionAction::Steer;
            match enqueue_or_steer_live_turn(
                cc.storage.client,
                owner,
                target_conv_id,
                instruction,
                "virtual_user",
                cfg,
                None,
                None,
                false,
                is_steer,
                "peer_msg",
                &cmd_id,
            ) {
                Ok(res) => {
                    // When steering a live in-process attempt, also notify ActiveTurnRegistry
                    // immediately so the running turn consumes the steer on its next round boundary.
                    if is_steer && res["delivery"] == "steered" {
                        if let (Some(reg), Some(attempt_id)) =
                            (cc.registry, res["attempt_id"].as_str())
                        {
                            let task_id = format!("conversation-attempt:{attempt_id}");
                            let _ = reg.enqueue_steer(
                                owner,
                                &task_id,
                                json!({
                                    "text": instruction,
                                    "author": {"actor": "virtual_user", "text": instruction},
                                    "sourceConvId": cc.storage.conversation_id,
                                    "reason": reason,
                                }),
                            );
                        }
                    }
                    Ok((
                        json!({
                            "ok": true,
                            "action": action.as_str(),
                            "conv_id": target_conv_id,
                            "conversation_id": target_conv_id,
                            "delivery": res["delivery"],
                            "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                            "queue_id": res["queue_id"],
                            "idempotent_replay": false,
                        }),
                        None,
                    ))
                }
                Err(err) => Err(json!({"ok": false, "error": "intervene_failed", "detail": err})),
            }
        }
        InterventionAction::Resume => {
            let active_jobs =
                list_active_conversation_jobs(cc.storage.client, owner, Some(target_conv_id))
                    .unwrap_or_default();
            let now_ms = now_unix_ms();
            let has_live_job = active_jobs.iter().any(|j| !is_job_expired(j, now_ms));
            if has_live_job {
                Ok((
                    json!({
                        "ok": true,
                        "action": "resume",
                        "conv_id": target_conv_id,
                        "conversation_id": target_conv_id,
                        "status": "already_running",
                        "attempt_id": active_jobs.iter().find_map(job_attempt_id),
                        "idempotent_replay": false,
                    }),
                    None,
                ))
            } else {
                // Recover any orphaned running attempt before dispatching continuation.
                let recover_p = json!({
                    "user_id": owner,
                    "max_rows": 8,
                    "created_before_ms": now_ms.saturating_add(1),
                    "exclude_task_ids": [],
                });
                let _ = cc.storage.client.command(
                    "turn.recover",
                    recover_p.as_object(),
                    Some(&format!("{cmd_id}:recover")),
                    None,
                );
                let cfg = build_target_turn_config(
                    cc.storage.client,
                    owner,
                    target_conv_id,
                    Some(cc.storage.conversation_id),
                    explicit_model,
                    cc.data_root,
                    &target_doc,
                );
                // When resuming without a replacement message, prefer in-place
                // `checkpoint_resume` / `continue` on a failed or interrupted
                // assistant Turn so tool checkpoints and KV cache are preserved
                // instead of appending a cold `virtual_user` follow-up turn.
                if let Some(resumed) = if text_arg.is_none() {
                    try_resume_failed_turn_in_place(
                        cc.storage.client,
                        owner,
                        target_conv_id,
                        &target_doc,
                        &cfg,
                        &cmd_id,
                    )
                } else {
                    None
                } {
                    Ok((resumed, None))
                } else {
                    let resume_prompt = text_arg.map(str::to_owned).unwrap_or_else(|| {
                        format!(
                            "[Supervisor Resume from {}]\nReason: {reason}\nContinue from where this conversation left off and complete the remaining work.",
                            cc.storage.conversation_id
                        )
                    });
                    match enqueue_or_steer_live_turn(
                        cc.storage.client,
                        owner,
                        target_conv_id,
                        &resume_prompt,
                        "virtual_user",
                        cfg,
                        None,
                        None,
                        false,
                        false,
                        "peer_msg",
                        &cmd_id,
                    ) {
                        Ok(res) => Ok((
                            json!({
                                "ok": true,
                                "action": "resume",
                                "conv_id": target_conv_id,
                                "conversation_id": target_conv_id,
                                "status": "resumed",
                                "delivery": res["delivery"],
                                "turn_id": res["turn"]["turnId"].as_str(),
                                "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                                "queue_id": res["queue_id"],
                                "idempotent_replay": false,
                            }),
                            None,
                        )),
                        Err(err) => {
                            Err(json!({"ok": false, "error": "resume_failed", "detail": err}))
                        }
                    }
                }
            }
        }
        InterventionAction::Answer => {
            let Some(answer_text) = text_arg else {
                return ToolRun::Finished {
                    output: "Error: conversation_intervene(action=\"answer\") requires `message` (or `response`)"
                        .into(),
                    is_error: true,
                };
            };
            let explicit_gid = args
                .get("guidance_id")
                .or_else(|| args.get("guidanceId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            answer_pending_question_in_process(
                cc.storage.client,
                owner,
                cc.storage.conversation_id,
                target_conv_id,
                &target_doc,
                cc.human_gates,
                cc.data_root,
                explicit_gid,
                answer_text,
                reason,
                explicit_model,
                &cmd_id,
            )
        }
    };

    match outcome_res {
        Ok((mut receipt, resolved_gid)) => {
            record_supervision_edge(
                cc.storage.client,
                owner,
                cc.storage.conversation_id,
                target_conv_id,
                "intervene",
                &format!(
                    "sup-edge:int:{}:{}",
                    cc.storage.conversation_id, target_conv_id
                ),
            );
            let audit_id = write_supervision_audit(
                cc.storage.client,
                owner,
                Some(cc.storage.conversation_id),
                cc.role.as_str(),
                "tool",
                target_conv_id,
                action.as_str(),
                reason,
                idempotency_key,
                resolved_gid.as_deref(),
                "ok",
                json!({
                    "delivery": receipt.get("delivery"),
                    "status": receipt.get("status"),
                }),
            );
            receipt["audit_id"] = json!(audit_id);
            write_idempotency_receipt(
                cc.storage.client,
                owner,
                &idem_scope,
                idempotency_key,
                receipt.clone(),
            );
            ToolRun::Finished {
                output: receipt.to_string(),
                is_error: false,
            }
        }
        Err(err_val) => {
            write_supervision_audit(
                cc.storage.client,
                owner,
                Some(cc.storage.conversation_id),
                cc.role.as_str(),
                "tool",
                target_conv_id,
                action.as_str(),
                reason,
                idempotency_key,
                args.get("guidance_id").and_then(Value::as_str),
                err_val["error"].as_str().unwrap_or("error"),
                err_val.clone(),
            );
            ToolRun::Finished {
                output: err_val.to_string(),
                is_error: true,
            }
        }
    }
}

/// Core zero-friction direct answering logic for both `ask_human`/`ask_user_question`/`request_approval`
/// live gates and `request_user_decision` persisted questions.
#[allow(clippy::too_many_arguments)]
fn answer_pending_question_in_process(
    client: &StorageV2Client,
    owner: u64,
    caller_conv_id: &str,
    target_conv_id: &str,
    target_doc: &Value,
    human_gates: Option<&PendingHumanGateRegistry>,
    data_root: Option<&Path>,
    explicit_gid: Option<&str>,
    answer_text: &str,
    reason: &str,
    explicit_model: Option<&str>,
    cmd_id: &str,
) -> Result<(Value, Option<String>), Value> {
    let (questions, decision_rows) =
        resolve_target_pending_questions(client, owner, target_conv_id);

    // Check if the target ended with `[END_TURN: awaiting_human]` without an open gate.
    let turns = read_conversation_turns(client, owner, target_conv_id);
    let ended_awaiting_human = turns.last().is_some_and(turn_ended_awaiting_human);

    let selected: Option<PendingQuestion> = if let Some(gid) = explicit_gid {
        questions
            .iter()
            .find(|q| q.guidance_id == gid)
            .cloned()
            .or_else(|| {
                // Allow direct live-gate wake when `guidance_id` is explicitly provided
                // even before projection catch-up.
                Some(PendingQuestion {
                    guidance_id: gid.to_owned(),
                    source: "turn_gate".to_owned(),
                    tool_name: "ask_human".to_owned(),
                    turn_id: turns
                        .last()
                        .and_then(|t| t.get("turnId").and_then(Value::as_str))
                        .map(str::to_owned),
                    attempt_id: turns
                        .last()
                        .and_then(|t| t.get("currentAttemptId").and_then(Value::as_str))
                        .map(str::to_owned),
                    projection_revision: turns
                        .last()
                        .and_then(|t| t.get("projectionRevision").and_then(Value::as_u64)),
                    question: String::new(),
                    response_type: "free_text".to_owned(),
                    options: Vec::new(),
                    recommendation: None,
                    blocking: true,
                })
            })
    } else if questions.len() == 1 {
        Some(questions[0].clone())
    } else if questions.len() > 1 {
        return Err(json!({
            "ok": false,
            "error": ERR_AMBIGUOUS_PENDING_QUESTION,
            "detail": "Multiple pending questions are open; pass `guidance_id` explicitly.",
            "conversation_id": target_conv_id,
            "pending_guidance_ids": questions.iter().map(|q| q.guidance_id.as_str()).collect::<Vec<_>>(),
        }));
    } else if ended_awaiting_human {
        None
    } else {
        return Err(json!({
            "ok": false,
            "error": ERR_NO_PENDING_QUESTION,
            "detail": format!("Conversation `{target_conv_id}` has no pending question to answer."),
            "conversation_id": target_conv_id,
        }));
    };

    if let Some(q) = selected {
        if q.source == "decision_question" {
            let now_ms = now_unix_ms();
            if let Some((key, mut rec, version)) = decision_rows.into_iter().find(|(_, v, _)| {
                v.get("guidanceId")
                    .or_else(|| v.get("id"))
                    .and_then(Value::as_str)
                    == Some(q.guidance_id.as_str())
            }) {
                rec["status"] = json!("answered");
                rec["response"] = json!(answer_text);
                rec["answeredByConvId"] = json!(caller_conv_id);
                rec["answeredReason"] = json!(reason);
                rec["answeredAt"] = json!(now_iso());
                rec["answeredAtMs"] = json!(now_ms);
                record_put(
                    client,
                    owner,
                    QUESTIONS_NAMESPACE,
                    &key,
                    rec,
                    version,
                    &format!("{cmd_id}:decision"),
                )
                .map_err(
                    |err| json!({"ok": false, "error": "decision_commit_failed", "detail": err}),
                )?;
            }
            let cfg = build_target_turn_config(
                client,
                owner,
                target_conv_id,
                Some(caller_conv_id),
                explicit_model,
                data_root,
                target_doc,
            );
            let wake_text = format!(
                "[Decision Answer for {} (by {caller_conv_id})]\nQuestion: {}\nAnswer: {answer_text}\nReason: {reason}",
                q.guidance_id, q.question
            );
            let delivery = enqueue_or_steer_live_turn(
                client,
                owner,
                target_conv_id,
                &wake_text,
                "virtual_user",
                cfg,
                None,
                None,
                false,
                true,
                "peer_msg",
                &format!("{cmd_id}:wake"),
            )
            .map_err(|err| json!({"ok": false, "error": "decision_wake_failed", "detail": err}))?;
            return Ok((
                json!({
                    "ok": true,
                    "action": "answer",
                    "conv_id": target_conv_id,
                    "conversation_id": target_conv_id,
                    "guidance_id": q.guidance_id,
                    "source": "decision_question",
                    "delivery": delivery["delivery"],
                    "resumed": true,
                    "idempotent_replay": false,
                }),
                Some(q.guidance_id),
            ));
        }

        // Turn-gate (`ask_human` / `ask_user_question` / `request_approval`).
        // 1. Try waking live blocking gate in-process first (commits to storage + wakes Condvar).
        if let Some(gates) = human_gates {
            match gates.answer_owned(owner, &q.guidance_id, answer_text) {
                Ok(Some(_receipt)) => {
                    return Ok((
                        json!({
                            "ok": true,
                            "action": "answer",
                            "conv_id": target_conv_id,
                            "conversation_id": target_conv_id,
                            "guidance_id": q.guidance_id,
                            "source": "turn_gate",
                            "delivery": "live_gate",
                            "resumed": true,
                            "idempotent_replay": false,
                        }),
                        Some(q.guidance_id),
                    ));
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(json!({
                        "ok": false,
                        "error": "guidance_commit_failed",
                        "detail": err.message,
                    }));
                }
            }
        }

        // 2. Fallback when no local live waiter exists (e.g. engine restart or detached turn):
        // commit the durable answer onto the Turn projection and wake/resume the conversation.
        if let Some(turn_id) = q.turn_id.as_deref().filter(|s| !s.is_empty()) {
            let _ = commit_human_guidance_answer(
                client,
                owner,
                target_conv_id,
                turn_id,
                &q.guidance_id,
                answer_text,
                None,
            );
        }
        let cfg = build_target_turn_config(
            client,
            owner,
            target_conv_id,
            Some(caller_conv_id),
            explicit_model,
            data_root,
            target_doc,
        );
        let wake_text = format!(
            "[Answer to pending question {} (by {caller_conv_id})]\n{answer_text}",
            q.guidance_id
        );
        let delivery = enqueue_or_steer_live_turn(
            client,
            owner,
            target_conv_id,
            &wake_text,
            "virtual_user",
            cfg,
            None,
            None,
            false,
            true,
            "peer_msg",
            &format!("{cmd_id}:fallback-wake"),
        )
        .map_err(|err| json!({"ok": false, "error": "answer_wake_failed", "detail": err}))?;
        return Ok((
            json!({
                "ok": true,
                "action": "answer",
                "conv_id": target_conv_id,
                "conversation_id": target_conv_id,
                "guidance_id": q.guidance_id,
                "source": "turn_gate",
                "delivery": delivery["delivery"],
                "resumed": true,
                "idempotent_replay": false,
            }),
            Some(q.guidance_id),
        ));
    }

    // Target ended cleanly with `[END_TURN: awaiting_human]` — resume it with the answer.
    let cfg = build_target_turn_config(
        client,
        owner,
        target_conv_id,
        Some(caller_conv_id),
        explicit_model,
        data_root,
        target_doc,
    );
    let delivery = enqueue_or_steer_live_turn(
        client,
        owner,
        target_conv_id,
        answer_text,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        false,
        "peer_msg",
        &format!("{cmd_id}:awaiting-reply"),
    )
    .map_err(|err| json!({"ok": false, "error": "answer_reply_failed", "detail": err}))?;
    Ok((
        json!({
            "ok": true,
            "action": "answer",
            "conv_id": target_conv_id,
            "conversation_id": target_conv_id,
            "guidance_id": Value::Null,
            "source": "awaiting_human_turn",
            "delivery": delivery["delivery"],
            "resumed": true,
            "idempotent_replay": false,
        }),
        None,
    ))
}

// ── Primitive 5: conversation_watch + event-driven transition dispatcher ────

pub(super) fn tool_conversation_watch(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if let Err(refused) = require_supervision_role(cc.role, "conversation_watch") {
        return refused;
    }
    let owner = cc.storage.owner_user_id;
    let subscriber_conv_id = cc.storage.conversation_id;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("subscribe")
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => {
            let show_all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            let rows = record_list_all(
                cc.storage.client,
                owner,
                WATCH_NAMESPACE,
                Some(&format!("{owner}:")),
            )
            .unwrap_or_default();
            let watches: Vec<Value> = rows
                .into_iter()
                .filter_map(|r| {
                    let v = r.get("value")?.clone();
                    if v.get("active").and_then(Value::as_bool) != Some(true) {
                        return None;
                    }
                    if !show_all
                        && v.get("subscriberConvId").and_then(Value::as_str)
                            != Some(subscriber_conv_id)
                    {
                        return None;
                    }
                    Some(v)
                })
                .collect();
            ToolRun::Finished {
                output: json!({"ok": true, "count": watches.len(), "watches": watches}).to_string(),
                is_error: false,
            }
        }
        "unsubscribe" | "delete" | "cancel" => {
            let explicit_id = args
                .get("watch_id")
                .or_else(|| args.get("watchId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(wid) = explicit_id {
                let key = watch_record_key(owner, wid);
                let _ = record_delete(
                    cc.storage.client,
                    owner,
                    WATCH_NAMESPACE,
                    &key,
                    None,
                    &cc.storage.cmd_id(&format!("cw-unsub:{wid}")),
                );
                return ToolRun::Finished {
                    output: json!({"ok": true, "unsubscribed": [wid]}).to_string(),
                    is_error: false,
                };
            }
            // Unsubscribe all active watches belonging to this subscriber conversation.
            let rows = record_list_all(
                cc.storage.client,
                owner,
                WATCH_NAMESPACE,
                Some(&format!("{owner}:")),
            )
            .unwrap_or_default();
            let mut removed = Vec::new();
            for row in rows {
                let v = &row["value"];
                if v.get("subscriberConvId").and_then(Value::as_str) == Some(subscriber_conv_id) {
                    if let Some(wid) = v.get("watchId").and_then(Value::as_str) {
                        let key = watch_record_key(owner, wid);
                        let _ = record_delete(
                            cc.storage.client,
                            owner,
                            WATCH_NAMESPACE,
                            &key,
                            None,
                            &cc.storage.cmd_id(&format!("cw-unsub:{wid}")),
                        );
                        removed.push(wid.to_owned());
                    }
                }
            }
            ToolRun::Finished {
                output: json!({"ok": true, "unsubscribed": removed}).to_string(),
                is_error: false,
            }
        }
        "subscribe" | "watch" => {
            let raw_targets: Vec<String> = args
                .get("conv_ids")
                .or_else(|| args.get("conversation_ids"))
                .or_else(|| args.get("targets"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let targets = if raw_targets.is_empty() {
                vec![WATCH_WILDCARD.to_owned()]
            } else {
                raw_targets
            };

            let raw_events: Option<Vec<String>> = args
                .get("events")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                });
            let events = match parse_watch_events(raw_events.as_deref()) {
                Ok(ev) => ev,
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error: {err}"),
                        is_error: true,
                    };
                }
            };
            let once = args.get("once").and_then(Value::as_bool).unwrap_or(false);

            // Enforce self-watch & cycle guard for every target.
            for target in &targets {
                if let Err(guard_err) =
                    enforce_supervision_dag(cc.storage.client, owner, subscriber_conv_id, target)
                {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": guard_err.code(),
                            "detail": guard_err.message(),
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
            }

            let now_ms = now_unix_ms();
            let watch_id = args
                .get("watch_id")
                .or_else(|| args.get("watchId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    short_id(
                        "cw",
                        &format!("{owner}:{subscriber_conv_id}:{}:{now_ms}", cc.storage.call_id),
                    )
                });

            // Immediate catch-up scan so already-waiting targets are reported synchronously
            // and seeded into `lastDeliveredStateSigs` without losing a race!
            let snap_opts = SnapshotOptions {
                conv_ids: if targets.iter().any(|t| t == WATCH_WILDCARD) {
                    Vec::new()
                } else {
                    targets.clone()
                },
                active_only: false,
                limit: DEFAULT_SNAPSHOT_LIMIT,
                ..Default::default()
            };
            let mut current_matches = Vec::new();
            let mut seeded_sigs = Map::new();
            if let Ok(snap) = build_conversations_snapshot(
                cc.storage.client,
                owner,
                Some(subscriber_conv_id),
                cc.registry,
                &snap_opts,
            ) {
                if let Some(convs) = snap["conversations"].as_array() {
                    for c in convs {
                        let cid = c["conv_id"].as_str().unwrap_or("");
                        if cid.is_empty() || cid == subscriber_conv_id {
                            continue;
                        }
                        let run_state = c["run_state"]
                            .as_str()
                            .and_then(RunState::parse)
                            .unwrap_or(RunState::Idle);
                        if let Some(ev) = WatchEvent::from_run_state(run_state) {
                            if events.contains(&ev) {
                                // Only report non-idle states (waiting_for_user / stalled / failed)
                                // as immediate catch-up matches on wildcard subscribe; for explicit
                                // conv_ids also report already-completed targets.
                                let wildcard = targets.iter().any(|t| t == WATCH_WILDCARD);
                                if !wildcard || ev != WatchEvent::Completed {
                                    current_matches.push(json!({
                                        "conv_id": cid,
                                        "title": c["title"],
                                        "event": ev.as_str(),
                                        "run_state": run_state.as_str(),
                                        "pending_questions": c["pending_questions"],
                                        "last_error": c["last_error"],
                                        "state_sig": c["state_sig"],
                                    }));
                                }
                                let detail_key = c["pending_questions"]
                                    .as_array()
                                    .and_then(|arr| arr.first())
                                    .and_then(|q| q["guidance_id"].as_str())
                                    .or_else(|| c["last_error"]["code"].as_str());
                                let sig = compute_transition_sig(
                                    cid,
                                    ev,
                                    c["latest_turn_id"].as_str(),
                                    detail_key,
                                );
                                seeded_sigs.insert(cid.to_owned(), json!(sig));
                            }
                        }
                    }
                }
            }

            let event_names: Vec<&str> = events.iter().map(|e| e.as_str()).collect();
            let record = json!({
                "watchId": watch_id,
                "owner": owner,
                "subscriberConvId": subscriber_conv_id,
                "subscriberRole": cc.role.as_str(),
                "targets": targets,
                "events": event_names,
                "once": once,
                "active": true,
                "createdAtMs": now_ms,
                "lastDeliveredStateSigs": Value::Object(seeded_sigs),
                "lastTriggeredAtMs": Value::Null,
                "triggerCount": 0,
            });
            let key = watch_record_key(owner, &watch_id);
            if let Err(err) = record_put(
                cc.storage.client,
                owner,
                WATCH_NAMESPACE,
                &key,
                record.clone(),
                None,
                &cc.storage.cmd_id(&format!("cw-sub:{watch_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!("Error saving conversation watch: {err}"),
                    is_error: true,
                };
            }
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "watch_id": watch_id,
                    "subscriber_conv_id": subscriber_conv_id,
                    "targets": targets,
                    "events": event_names,
                    "once": once,
                    "current_matches": current_matches,
                })
                .to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!(
                "Error: unsupported conversation_watch action `{other}`; expected subscribe, list, or unsubscribe"
            ),
            is_error: true,
        },
    }
}

/// Resolve whether a watch subscriber conversation is a Lead or Watchdog role.
///
/// Checks `subscriberRole` first (zero storage I/O for modern watch records),
/// falling back to the conversation's persisted settings (`_globalRouter`,
/// `_routerWatchdog`, `_coordinatorProvision`, `sessionRole`, or router/watchdog
/// home paths) for legacy watch records.
fn resolve_subscriber_is_lead_or_watchdog(
    client: &StorageV2Client,
    owner: u64,
    subscriber_conv_id: &str,
    subscriber_role: Option<&str>,
    data_root: Option<&Path>,
) -> (bool, Option<Value>) {
    if let Some(role) = subscriber_role
        .map(str::trim)
        .filter(|r| !r.is_empty() && !r.eq_ignore_ascii_case("unspecified"))
    {
        return (is_lead_or_watchdog_role(role), None);
    }
    let doc = read_conversation_doc(client, owner, subscriber_conv_id, false).ok();
    let is_lead = doc.as_ref().is_some_and(|d| {
        let Some(settings) = d
            .get("settings")
            .or_else(|| d.pointer("/metadata/settings"))
            .and_then(Value::as_object)
        else {
            return false;
        };
        if is_lead_or_watchdog_settings(settings) {
            return true;
        }
        if let (Some(root), Some(proj)) = (
            data_root,
            settings.get("projectPath").and_then(Value::as_str),
        ) {
            let norm = normalize_project_path(proj);
            return norm == super::coordination_runtime::router_home_path(root, owner)
                || norm == super::coordination_runtime::watchdog_home_path(root, owner);
        }
        false
    });
    (is_lead, doc)
}

fn watch_event_inbox_priority(event: WatchEvent) -> i64 {
    match event {
        WatchEvent::WaitingForUser => 15,
        WatchEvent::Failed => 25,
        WatchEvent::Stalled => 30,
        WatchEvent::Completed => LeadInboxKind::WatchEvent.default_priority(),
    }
}

fn summarize_watch_transition_for_inbox(
    target_conv_id: &str,
    target_title: &str,
    event: WatchEvent,
    turn_id: Option<&str>,
    summary: &Value,
) -> (String, String) {
    let label = if target_title.trim().is_empty() {
        target_conv_id
    } else {
        target_title.trim()
    };
    let title = format!("Watch `{}`: {label} ({target_conv_id})", event.as_str());
    let detail_snippet = summary
        .get("question")
        .or_else(|| summary.pointer("/error/detail"))
        .or_else(|| summary.pointer("/error/message"))
        .or_else(|| summary.get("error"))
        .or_else(|| summary.get("summary"))
        .and_then(Value::as_str)
        .map(|s| excerpt_text(s, 240))
        .filter(|s| !s.is_empty());
    let mut parts = vec![format!(
        "Conversation `{target_conv_id}` transitioned to `{}`",
        event.as_str()
    )];
    if let Some(tid) = turn_id.filter(|s| !s.trim().is_empty()) {
        parts.push(format!("turn={tid}"));
    }
    if let Some(snippet) = detail_snippet {
        parts.push(snippet);
    }
    (title, parts.join(" — "))
}

/// Receipt returned by [`coalesce_pending_watch_wakes`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatchQueueCompactionReceipt {
    pub removed_completed_lead_wakes: usize,
    pub removed_duplicate_watch_wakes: usize,
}

impl WatchQueueCompactionReceipt {
    pub fn total_removed(self) -> usize {
        self.removed_completed_lead_wakes
            .saturating_add(self.removed_duplicate_watch_wakes)
    }
}

fn extract_queue_item_watch_event(item: &Value) -> Option<&Value> {
    item.pointer("/payload/_user_msg/_watchEvent")
        .or_else(|| item.pointer("/payload/_watchEvent"))
        .or_else(|| item.pointer("/_user_msg/_watchEvent"))
        .or_else(|| item.get("_watchEvent"))
        .filter(|v| v.is_object())
}

fn has_pending_watch_wake(
    client: &StorageV2Client,
    owner: u64,
    subscriber_conv_id: &str,
    watch_id: &str,
    target_conv_id: &str,
    event: WatchEvent,
) -> bool {
    let Ok(raw) = client.query(
        "queue.list",
        json!({"user_id": owner, "conv_id": subscriber_conv_id, "mode": "full"}).as_object(),
        None,
        None,
    ) else {
        return false;
    };
    let items: Vec<Value> = match raw {
        Value::Array(arr) => arr,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("rows"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    items.iter().any(|item| {
        extract_queue_item_watch_event(item).is_some_and(|ev| {
            ev.get("watch_id")
                .or_else(|| ev.get("watchId"))
                .and_then(Value::as_str)
                == Some(watch_id)
                && ev
                    .get("conv_id")
                    .or_else(|| ev.get("convId"))
                    .and_then(Value::as_str)
                    == Some(target_conv_id)
                && ev.get("event").and_then(Value::as_str) == Some(event.as_str())
        })
    })
}

/// Compact legacy queued watch wake rows for `conv_id`:
/// 1. Purges any queued `completed` watch rows belonging to a Lead/Watchdog
///    conversation (routine background completions never wake Leads/Watchdog).
/// 2. Coalesces duplicate queued watch wakes sharing `(watch_id, target_conv_id, event)`,
///    retaining only the newest row and removing superseded older duplicates.
///
/// Safe to invoke both before `drain_next_queued_turn` and during
/// `sweep_idle_queues_and_dispatchables` even while `conv_id`'s lane is busy
/// (never touches already-paired items that carry a non-empty `attemptId`).
pub fn coalesce_pending_watch_wakes(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    data_root: Option<&Path>,
) -> WatchQueueCompactionReceipt {
    let mut receipt = WatchQueueCompactionReceipt::default();
    if owner == 0 || conv_id.trim().is_empty() {
        return receipt;
    }
    let Ok(raw) = client.query(
        "queue.list",
        json!({
            "user_id": owner,
            "conv_id": conv_id,
            "mode": "full",
        })
        .as_object(),
        None,
        None,
    ) else {
        return receipt;
    };
    let items: Vec<Value> = match raw {
        Value::Array(arr) => arr,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("rows"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => return receipt,
    };
    if items.is_empty() {
        return receipt;
    }

    // Collect unbound watch-wake items (`attemptId` empty/absent).
    struct WatchQueueEntry {
        queue_id: String,
        watch_id: String,
        target_conv_id: String,
        event: String,
        is_completed: bool,
        order_key: (u64, u64),
    }
    let mut watch_entries = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        if item
            .get("attemptId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            continue;
        }
        let Some(queue_id) = item
            .get("queueId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(watch_ev) = extract_queue_item_watch_event(item) else {
            continue;
        };
        let watch_id = watch_ev
            .get("watch_id")
            .or_else(|| watch_ev.get("watchId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let target_conv_id = watch_ev
            .get("conv_id")
            .or_else(|| watch_ev.get("convId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let event_raw = watch_ev
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let is_completed = WatchEvent::parse(&event_raw) == Some(WatchEvent::Completed);
        let ts = item.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
        let pos = item
            .get("position")
            .and_then(Value::as_u64)
            .unwrap_or(idx as u64);
        watch_entries.push(WatchQueueEntry {
            queue_id: queue_id.to_owned(),
            watch_id,
            target_conv_id,
            event: event_raw,
            is_completed,
            order_key: (ts, pos),
        });
    }
    if watch_entries.is_empty() {
        return receipt;
    }

    let (is_lead_or_watchdog, _) =
        resolve_subscriber_is_lead_or_watchdog(client, owner, conv_id, None, data_root);

    let mut to_remove_completed: Vec<String> = Vec::new();
    let mut newest_by_key: HashMap<(String, String, String), (String, (u64, u64))> = HashMap::new();
    let mut to_remove_duplicates: Vec<String> = Vec::new();

    for entry in watch_entries {
        if is_lead_or_watchdog && entry.is_completed {
            to_remove_completed.push(entry.queue_id);
            continue;
        }
        let dedup_key = (entry.watch_id, entry.target_conv_id, entry.event);
        match newest_by_key.get_mut(&dedup_key) {
            None => {
                newest_by_key.insert(dedup_key, (entry.queue_id, entry.order_key));
            }
            Some((kept_qid, kept_order)) => {
                if entry.order_key >= *kept_order {
                    let old_qid = std::mem::replace(kept_qid, entry.queue_id);
                    *kept_order = entry.order_key;
                    to_remove_duplicates.push(old_qid);
                } else {
                    to_remove_duplicates.push(entry.queue_id);
                }
            }
        }
    }

    for qid in to_remove_completed {
        if client
            .command(
                "queue.remove",
                json!({
                    "user_id": owner,
                    "conv_id": conv_id,
                    "queue_id": qid,
                })
                .as_object(),
                Some(&format!("cw-compact-completed:{conv_id}:{qid}")),
                None,
            )
            .is_ok()
        {
            receipt.removed_completed_lead_wakes += 1;
        }
    }
    for qid in to_remove_duplicates {
        if client
            .command(
                "queue.remove",
                json!({
                    "user_id": owner,
                    "conv_id": conv_id,
                    "queue_id": qid,
                })
                .as_object(),
                Some(&format!("cw-compact-dup:{conv_id}:{qid}")),
                None,
            )
            .is_ok()
        {
            receipt.removed_duplicate_watch_wakes += 1;
        }
    }
    receipt
}

/// True when a dequeued queued row is a routine `completed` wake for a lead/Watchdog
/// subscriber and must be finalized without starting a model turn.
pub fn queued_watch_wake_suppressed(
    client: &StorageV2Client,
    owner: u64,
    subscriber_conv_id: &str,
    item: &Value,
    data_root: Option<&Path>,
) -> bool {
    let Some(recorded) = extract_queue_item_watch_event(item) else {
        return false;
    };
    let event_raw = recorded
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if WatchEvent::parse(event_raw) != Some(WatchEvent::Completed) {
        return false;
    }
    let watch_role = recorded
        .get("watch_id")
        .or_else(|| recorded.get("watchId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|watch_id| {
            client
                .query(
                    "record.get",
                    json!({
                        "namespace": WATCH_NAMESPACE,
                        "key": watch_record_key(owner, watch_id),
                        "user_id": owner,
                    })
                    .as_object(),
                    None,
                    None,
                )
                .ok()
        })
        .and_then(|row| {
            row.pointer("/value/subscriberRole")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let (is_lead, _) = resolve_subscriber_is_lead_or_watchdog(
        client,
        owner,
        subscriber_conv_id,
        watch_role.as_deref(),
        data_root,
    );
    is_lead
}

/// Event-driven transition wakeup dispatcher called directly from Turn lifecycle
/// hooks (`human_guidance_request`, `request_user_decision`, Turn terminal
/// settlement, and orphan stall recovery).
///
/// Zero busy-polling: O(1) fast-path when no owner watch subscriptions exist.
/// Lead/Watchdog roles suppress routine `Completed` transitions **before** any
/// `record.put` CAS on `WATCH_NAMESPACE` (eliminating wildcard `*` CAS storms),
/// and route actionable transitions through the coalesced durable Lead Inbox
/// (`lead.inbox.v1` + single dirty-bit `lead-inbox-wake:{conv}` wake).
#[allow(clippy::too_many_arguments)]
pub fn dispatch_conversation_watch_transition(
    client: &StorageV2Client,
    owner: u64,
    target_conv_id: &str,
    event: WatchEvent,
    turn_id: Option<&str>,
    detail_key: Option<&str>,
    summary: Value,
    data_root: Option<&Path>,
) -> usize {
    if owner == 0 || target_conv_id.trim().is_empty() {
        return 0;
    }
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(client, owner, WATCH_NAMESPACE, Some(&prefix)) else {
        return 0;
    };
    if rows.is_empty() {
        return 0;
    }

    let transition_sig = compute_transition_sig(target_conv_id, event, turn_id, detail_key);
    let now_ms = now_unix_ms();
    let mut cached_target_title: Option<String> = None;

    let mut woken = 0usize;
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let mut version = row.get("version").and_then(Value::as_u64);
        let mut watch = row["value"].clone();
        if watch.get("active").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(watch_id) = watch
            .get("watchId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(subscriber_conv_id) = watch
            .get("subscriberConvId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        // Never wake a conversation about itself.
        if subscriber_conv_id == target_conv_id {
            continue;
        }
        let matches_target = watch
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.is_empty()
                    || arr.iter().any(|t| {
                        t.as_str() == Some(WATCH_WILDCARD) || t.as_str() == Some(target_conv_id)
                    })
            });
        if !matches_target {
            continue;
        }
        let matches_event = watch
            .get("events")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|e| e.as_str().and_then(WatchEvent::parse) == Some(event))
            });
        if !matches_event {
            continue;
        }

        // Lead/Watchdog roles suppress routine `Completed` watch wakes BEFORE
        // touching `WATCH_NAMESPACE` via CAS, completely eliminating wildcard
        // `*` watch version-conflict storms during parallel worker bursts.
        let (subscriber_is_lead_or_watchdog, prefetched_sub_doc) =
            resolve_subscriber_is_lead_or_watchdog(
                client,
                owner,
                &subscriber_conv_id,
                watch.get("subscriberRole").and_then(Value::as_str),
                data_root,
            );
        if event == WatchEvent::Completed && subscriber_is_lead_or_watchdog {
            continue;
        }

        if watch
            .pointer(&format!("/lastDeliveredStateSigs/{target_conv_id}"))
            .and_then(Value::as_str)
            == Some(transition_sig.as_str())
        {
            continue;
        }

        // CAS-advance the watch watermark so concurrent producers cannot double-wake,
        // retrying on unrelated target updates sharing the same wildcard watch record.
        const MAX_WATCH_CAS: usize = 4;
        let mut cas_committed = false;
        for cas_attempt in 0..MAX_WATCH_CAS {
            if watch.get("active").and_then(Value::as_bool) != Some(true) {
                break;
            }
            if watch
                .pointer(&format!("/lastDeliveredStateSigs/{target_conv_id}"))
                .and_then(Value::as_str)
                == Some(transition_sig.as_str())
            {
                break;
            }
            let once = watch.get("once").and_then(Value::as_bool).unwrap_or(false);
            if !watch["lastDeliveredStateSigs"].is_object() {
                watch["lastDeliveredStateSigs"] = json!({});
            }
            watch["lastDeliveredStateSigs"][target_conv_id] = json!(transition_sig);
            watch["lastTriggeredAtMs"] = json!(now_ms);
            let prev_count = watch
                .get("triggerCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            watch["triggerCount"] = json!(prev_count.saturating_add(1));
            if once {
                watch["active"] = json!(false);
            }
            let cas_cmd = format!("cw-cas:{watch_id}:{transition_sig}:a{cas_attempt}");
            match record_put(
                client,
                owner,
                WATCH_NAMESPACE,
                key,
                watch.clone(),
                version,
                &cas_cmd,
            ) {
                Ok(_) => {
                    cas_committed = true;
                    break;
                }
                Err(_) if cas_attempt + 1 < MAX_WATCH_CAS => {
                    let Ok(latest) = record_get(client, owner, WATCH_NAMESPACE, key) else {
                        break;
                    };
                    if latest.is_null() {
                        break;
                    }
                    version = latest.get("version").and_then(Value::as_u64);
                    watch = latest["value"].clone();
                }
                Err(_) => break,
            }
        }
        if !cas_committed {
            continue;
        }

        let target_title = cached_target_title
            .get_or_insert_with(|| {
                read_conversation_doc(client, owner, target_conv_id, false)
                    .ok()
                    .and_then(|d| {
                        d.get("title")
                            .or_else(|| d["metadata"].get("title"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default()
            })
            .clone();

        let event_payload = json!({
            "watch_id": watch_id,
            "event": event.as_str(),
            "conv_id": target_conv_id,
            "title": target_title,
            "turn_id": turn_id,
            "transition_sig": transition_sig,
            "details": summary,
        });

        // Route actionable transitions for Lead/Watchdog roles through the
        // coalesced durable Lead Inbox + single dirty-bit wake instead of
        // pushing N separate queue turns.
        if subscriber_is_lead_or_watchdog {
            let (inbox_title, inbox_summary) = summarize_watch_transition_for_inbox(
                target_conv_id,
                &target_title,
                event,
                turn_id,
                &summary,
            );
            let now_i64 = i64::try_from(now_ms).unwrap_or(i64::MAX);
            let item = LeadInboxItem {
                owner_user_id: i64::try_from(owner).unwrap_or(i64::MAX),
                target_conv_id: subscriber_conv_id.clone(),
                semantic_key: format!("watch:{watch_id}:{target_conv_id}:{}", event.as_str()),
                kind: LeadInboxKind::WatchEvent,
                priority: watch_event_inbox_priority(event),
                source_conv_id: Some(target_conv_id.to_owned()),
                subject_id: target_conv_id.to_owned(),
                title: inbox_title,
                summary: inbox_summary.clone(),
                payload: event_payload,
                coalesced_count: 1,
                first_seen_ms: now_i64,
                last_seen_ms: now_i64,
                state: LEAD_INBOX_STATE_UNREAD.to_owned(),
                consumed_by_turn_id: None,
                consumed_at_ms: None,
            };
            if super::lead_inbox::upsert_lead_inbox_item(client, item).is_ok() {
                let _ = super::lead_inbox::ensure_coalesced_inbox_wake(
                    client,
                    i64::try_from(owner).unwrap_or(i64::MAX),
                    &subscriber_conv_id,
                    &inbox_summary,
                );
                woken += 1;
            }
            continue;
        }

        // Ordinary interactive subscribers keep direct Turn/queue wake delivery,
        // coalescing pending duplicate wakes per (watch, target, event).
        if has_pending_watch_wake(
            client,
            owner,
            &subscriber_conv_id,
            &watch_id,
            target_conv_id,
            event,
        ) {
            continue;
        }
        let subscriber_doc = prefetched_sub_doc.unwrap_or_else(|| {
            read_conversation_doc(client, owner, &subscriber_conv_id, false).unwrap_or(Value::Null)
        });
        let cfg = build_target_turn_config(
            client,
            owner,
            &subscriber_conv_id,
            None,
            None,
            data_root,
            &subscriber_doc,
        );
        let wake_text = format!(
            "[Conversation Watch Event: {}]\nConversation `{}` ({}) transitioned to `{}`.\nDetails: {}\nNext step: call `conversations_snapshot` / `conversation_tail` to inspect or `conversation_intervene` (e.g. action=\"answer\" / \"resume\" / \"steer\") to act.",
            event.as_str(),
            target_conv_id,
            if target_title.is_empty() { "untitled" } else { &target_title },
            event.as_str(),
            event_payload
        );
        let wake_cmd = format!("cw-wake:{watch_id}:{transition_sig}");
        if enqueue_or_steer_live_turn(
            client,
            owner,
            &subscriber_conv_id,
            &wake_text,
            "virtual_user",
            cfg,
            None,
            Some(json!({
                "role": "user",
                "content": wake_text,
                "origin": {
                    "blockId": "origin",
                    "initiator": "peer",
                    "sourceConversationId": target_conv_id,
                },
                "_watchEvent": event_payload,
            })),
            false,
            false,
            "peer_msg",
            &wake_cmd,
        )
        .is_ok()
        {
            woken += 1;
        }
    }
    woken
}

#[cfg(test)]
mod resume_selection_tests {
    use super::*;

    #[test]
    fn select_in_place_resume_operation_prefers_tool_checkpoint_over_replay_continue() {
        let failed_turn = json!({
            "status": "failed",
            "settlement": {
                "resumeOptions": [
                    {"operation": "continue", "anchor": {"type": "replay_only", "contentChars": 0}},
                    {"operation": "checkpoint_resume", "anchor": {"type": "tool_checkpoint", "keptToolRounds": 19, "replayableToolRounds": 18}},
                    {"operation": "regenerate", "anchor": {"type": "turn_start"}}
                ]
            }
        });
        assert_eq!(
            select_in_place_resume_operation(&failed_turn),
            Some("checkpoint_resume")
        );

        let guidance_turn = json!({
            "status": "failed",
            "settlement": {
                "resumeOptions": [
                    {"operation": "answer_guidance", "anchor": {}},
                    {"operation": "checkpoint_resume", "anchor": {"type": "tool_checkpoint", "keptToolRounds": 5}}
                ]
            }
        });
        assert_eq!(select_in_place_resume_operation(&guidance_turn), None);

        let completed_turn = json!({
            "status": "completed",
            "settlement": {
                "resumeOptions": [
                    {"operation": "checkpoint_resume", "anchor": {"type": "tool_checkpoint", "keptToolRounds": 5}}
                ]
            }
        });
        assert_eq!(select_in_place_resume_operation(&completed_turn), None);
    }
}
