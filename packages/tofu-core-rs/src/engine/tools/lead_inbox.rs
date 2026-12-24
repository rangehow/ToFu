//! Unified level-triggered durable Lead Inbox runtime operations.
//!
//! Portable across TofuDB and SQLite/Postgres using only `StorageV2Client`
//! primitives (`record.get`, `record.put`, `record.list`, `worker_job.active.list`,
//! `queue.list`, `queue.enqueue`).
//!
//! Key guarantees:
//! - **Semantic coalescing**: repeated upserts sharing `(owner_user_id, target_conv_id, semantic_key)`
//!   atomically fold onto ONE `unread` record via versioned CAS, incrementing `coalesced_count`.
//! - **Level-triggered single dirty-bit wake**: `ensure_coalesced_inbox_wake` checks
//!   `worker_job.active.list` first (zero blind `turn.create_pair` probes when busy),
//!   checks for an existing `lead-inbox-wake:{target_conv_id}` pending queue item, and
//!   enqueues at most ONE coalesced wake item at `QUEUE_PRIORITY_PEER_OR_WAKE`.
//! - **Atomic Turn drain**: `drain_lead_inbox_for_turn` returns unread items sorted by
//!   `(priority ASC, last_seen_ms ASC)` and marks them `consumed` with `consumedByTurnId`.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};
use tofu_contracts::lead_inbox::{
    lead_inbox_owner_prefix, lead_inbox_record_key, lead_inbox_target_prefix,
    lead_inbox_wake_queue_id, LeadInboxItem, LEAD_INBOX_NAMESPACE, LEAD_INBOX_STATE_CONSUMED,
    LEAD_INBOX_STATE_UNREAD,
};
use tofu_storage_client::StorageV2Client;

use super::coordination_runtime::{
    enqueue_or_steer_live_turn, list_active_conversation_jobs, now_unix_ms, record_get,
    record_list_all, record_put,
};

/// Monotonic per-process sequence counter ensuring each fresh `queue.enqueue`
/// command receipt is distinct across wake cycles while sharing the exact
/// deterministic `queue_id = lead-inbox-wake:{target_conv_id}`.
static WAKE_CMD_SEQ: AtomicU64 = AtomicU64::new(1);

/// Receipt returned by [`upsert_lead_inbox_item`].
#[derive(Debug, Clone, PartialEq)]
pub struct LeadInboxUpsertReceipt {
    pub record_key: String,
    pub coalesced: bool,
    pub coalesced_count: u64,
    pub version: Option<u64>,
    pub item: LeadInboxItem,
}

/// Level-triggered outcome returned by [`ensure_coalesced_inbox_wake`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeOutcome {
    /// Target conversation already has an active (`running`, `queued`, or
    /// `suspended`) worker job; no wake needed because the live Turn or its
    /// post-settlement drain will pick up unread inbox items.
    SkippedActiveJob { active_task_id: String },
    /// Target conversation already has a pending `lead-inbox-wake:{target_conv_id}`
    /// item in its durable queue; coalesced into the single dirty-bit wake.
    SkippedPendingWake { queue_id: String },
    /// Enqueued one fresh coalesced `lead-inbox-wake:{target_conv_id}` queue item.
    Enqueued { queue_id: String },
}

fn owner_u64(owner_user_id: i64) -> Result<u64, String> {
    u64::try_from(owner_user_id)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("invalid lead inbox owner_user_id: {owner_user_id}"))
}

fn is_cas_version_conflict(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("version conflict")
        || lower.contains("database_conflict")
        || lower.contains("expected_version")
        || lower.contains("version_conflict")
}

/// Atomically upsert one durable Lead Inbox item under `lead.inbox.v1`.
///
/// If an `unread` record already exists at `(owner_user_id, target_conv_id, semantic_key)`,
/// merges onto it in place via optimistic CAS (incrementing `coalesced_count`, keeping the
/// earliest `first_seen_ms` and most urgent `priority`, and updating `last_seen_ms`,
/// `title`, `summary`, and `payload`). If no record exists or the previous record was
/// already `consumed`, writes a fresh `unread` record.
pub fn upsert_lead_inbox_item(
    storage: &StorageV2Client,
    mut item: LeadInboxItem,
) -> Result<LeadInboxUpsertReceipt, String> {
    let owner = owner_u64(item.owner_user_id)?;
    let target_conv_id = item.target_conv_id.trim().to_owned();
    let semantic_key = item.semantic_key.trim().to_owned();
    if target_conv_id.is_empty() {
        return Err("lead inbox item requires non-empty target_conv_id".into());
    }
    if semantic_key.is_empty() {
        return Err("lead inbox item requires non-empty semantic_key".into());
    }
    let now_ms = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
    item.target_conv_id = target_conv_id.clone();
    item.semantic_key = semantic_key.clone();
    if item.first_seen_ms <= 0 {
        item.first_seen_ms = now_ms;
    }
    if item.last_seen_ms <= 0 {
        item.last_seen_ms = now_ms.max(item.first_seen_ms);
    }
    let incoming_count = item.coalesced_count.max(1);
    item.state = LEAD_INBOX_STATE_UNREAD.to_owned();
    item.consumed_by_turn_id = None;
    item.consumed_at_ms = None;

    let key = lead_inbox_record_key(item.owner_user_id, &target_conv_id, &semantic_key);

    // Bounded CAS retry loop for concurrent writers targeting the same semantic key.
    const MAX_CAS_ATTEMPTS: usize = 8;
    let mut last_err = String::new();
    for attempt in 0..MAX_CAS_ATTEMPTS {
        let existing_row = record_get(storage, owner, LEAD_INBOX_NAMESPACE, &key)?;
        let (expected_version, merged, coalesced) = if existing_row.is_null() {
            let mut fresh = item.clone();
            fresh.coalesced_count = incoming_count;
            (Some(0), fresh, false)
        } else {
            let ver = existing_row.get("version").and_then(Value::as_u64);
            let existing_item = existing_row
                .get("value")
                .and_then(|v| serde_json::from_value::<LeadInboxItem>(v.clone()).ok());
            match existing_item {
                Some(prev) if prev.is_unread() => {
                    let mut next = prev.clone();
                    next.kind = item.kind;
                    next.priority = prev.priority.min(item.priority);
                    if item
                        .source_conv_id
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        next.source_conv_id = item.source_conv_id.clone();
                    }
                    if !item.subject_id.trim().is_empty() {
                        next.subject_id = item.subject_id.clone();
                    }
                    if !item.title.trim().is_empty() {
                        next.title = item.title.clone();
                    }
                    if !item.summary.trim().is_empty() {
                        next.summary = item.summary.clone();
                    }
                    if !item.payload.is_null() {
                        next.payload = item.payload.clone();
                    }
                    next.coalesced_count =
                        prev.coalesced_count.max(1).saturating_add(incoming_count);
                    next.first_seen_ms = if prev.first_seen_ms > 0 {
                        prev.first_seen_ms.min(item.first_seen_ms)
                    } else {
                        item.first_seen_ms
                    };
                    next.last_seen_ms = prev.last_seen_ms.max(item.last_seen_ms);
                    next.state = LEAD_INBOX_STATE_UNREAD.to_owned();
                    next.consumed_by_turn_id = None;
                    next.consumed_at_ms = None;
                    (ver, next, true)
                }
                _ => {
                    let mut fresh = item.clone();
                    fresh.coalesced_count = incoming_count;
                    (ver, fresh, false)
                }
            }
        };

        let val = serde_json::to_value(&merged)
            .map_err(|e| format!("failed to serialize lead inbox item: {e}"))?;
        let cmd_id = format!("lead-inbox-upsert:{key}:a{attempt}");
        match record_put(
            storage,
            owner,
            LEAD_INBOX_NAMESPACE,
            &key,
            val,
            expected_version,
            &cmd_id,
        ) {
            Ok(put_res) => {
                let next_ver = put_res
                    .get("version")
                    .and_then(Value::as_u64)
                    .or_else(|| expected_version.map(|v| v.saturating_add(1)));
                return Ok(LeadInboxUpsertReceipt {
                    record_key: key,
                    coalesced,
                    coalesced_count: merged.coalesced_count,
                    version: next_ver,
                    item: merged,
                });
            }
            Err(err) if is_cas_version_conflict(&err) && attempt + 1 < MAX_CAS_ATTEMPTS => {
                last_err = err;
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(format!(
        "lead inbox upsert CAS retries exhausted for {key}: {last_err}"
    ))
}

/// List all `unread` Lead Inbox items for `(owner_user_id, target_conv_id)`,
/// sorted deterministically by `(priority ASC, last_seen_ms ASC, semantic_key ASC)`.
pub fn list_unread_lead_inbox(
    storage: &StorageV2Client,
    owner_user_id: i64,
    target_conv_id: &str,
) -> Result<Vec<LeadInboxItem>, String> {
    let owner = owner_u64(owner_user_id)?;
    let target = target_conv_id.trim();
    if target.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = lead_inbox_target_prefix(owner_user_id, target);
    let rows = record_list_all(storage, owner, LEAD_INBOX_NAMESPACE, Some(&prefix))?;
    let mut items = Vec::new();
    for row in rows {
        let Some(val) = row.get("value") else {
            continue;
        };
        let Ok(item) = serde_json::from_value::<LeadInboxItem>(val.clone()) else {
            continue;
        };
        if item.owner_user_id == owner_user_id && item.target_conv_id == target && item.is_unread()
        {
            items.push(item);
        }
    }
    items.sort_by(|a, b| {
        (a.priority, a.last_seen_ms, a.semantic_key.as_str()).cmp(&(
            b.priority,
            b.last_seen_ms,
            b.semantic_key.as_str(),
        ))
    });
    Ok(items)
}

/// List every distinct `target_conv_id` under `owner_user_id` that currently has
/// at least one `unread` record in `lead.inbox.v1`.
pub fn list_owner_unread_lead_inbox_targets(
    storage: &StorageV2Client,
    owner_user_id: i64,
) -> Result<Vec<String>, String> {
    let owner = owner_u64(owner_user_id)?;
    let prefix = lead_inbox_owner_prefix(owner_user_id);
    let rows = record_list_all(storage, owner, LEAD_INBOX_NAMESPACE, Some(&prefix))?;
    let mut targets = BTreeSet::new();
    for row in rows {
        let Some(val) = row.get("value") else {
            continue;
        };
        if val.get("state").and_then(Value::as_str) != Some(LEAD_INBOX_STATE_UNREAD) {
            continue;
        }
        if val.get("ownerUserId").and_then(Value::as_i64) != Some(owner_user_id) {
            continue;
        }
        if let Some(conv_id) = val
            .get("targetConvId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            targets.insert(conv_id.to_owned());
        }
    }
    Ok(targets.into_iter().collect())
}

/// Drain all `unread` Lead Inbox items for `(owner_user_id, target_conv_id)` into
/// the active Turn `turn_id`: marks each item `consumed` with `consumedByTurnId`
/// via optimistic CAS and returns the drained items sorted by `(priority ASC, last_seen_ms ASC)`.
///
/// If a concurrent writer updates a record during drain, retries CAS once to
/// capture the latest coalesced payload; if still contested, leaves the newly
/// updated record `unread` so the post-settlement drain wakes the next Turn
/// without dropping any event.
pub fn drain_lead_inbox_for_turn(
    storage: &StorageV2Client,
    owner_user_id: i64,
    target_conv_id: &str,
    turn_id: &str,
) -> Result<Vec<LeadInboxItem>, String> {
    let owner = owner_u64(owner_user_id)?;
    let target = target_conv_id.trim();
    if target.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = lead_inbox_target_prefix(owner_user_id, target);
    let rows = record_list_all(storage, owner, LEAD_INBOX_NAMESPACE, Some(&prefix))?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    let now_ms = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
    let mut drained = Vec::new();

    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let mut current_version = row.get("version").and_then(Value::as_u64);
        let Some(mut item) = row
            .get("value")
            .and_then(|v| serde_json::from_value::<LeadInboxItem>(v.clone()).ok())
        else {
            continue;
        };
        if item.owner_user_id != owner_user_id || item.target_conv_id != target || !item.is_unread()
        {
            continue;
        }

        const MAX_DRAIN_CAS: usize = 3;
        for attempt in 0..MAX_DRAIN_CAS {
            let mut consumed = item.clone();
            consumed.state = LEAD_INBOX_STATE_CONSUMED.to_owned();
            consumed.consumed_by_turn_id = (!turn_id.trim().is_empty()).then(|| turn_id.to_owned());
            consumed.consumed_at_ms = Some(now_ms);
            let Ok(val) = serde_json::to_value(&consumed) else {
                break;
            };
            let cmd_id = format!("lead-inbox-drain:{turn_id}:{key}:a{attempt}");
            match record_put(
                storage,
                owner,
                LEAD_INBOX_NAMESPACE,
                key,
                val,
                current_version,
                &cmd_id,
            ) {
                Ok(_) => {
                    drained.push(item);
                    break;
                }
                Err(err) if is_cas_version_conflict(&err) && attempt + 1 < MAX_DRAIN_CAS => {
                    let Ok(refreshed) = record_get(storage, owner, LEAD_INBOX_NAMESPACE, key)
                    else {
                        break;
                    };
                    if refreshed.is_null() {
                        break;
                    }
                    current_version = refreshed.get("version").and_then(Value::as_u64);
                    let Some(latest) = refreshed
                        .get("value")
                        .and_then(|v| serde_json::from_value::<LeadInboxItem>(v.clone()).ok())
                    else {
                        break;
                    };
                    if !latest.is_unread() {
                        break;
                    }
                    item = latest;
                }
                Err(_) => break,
            }
        }
    }

    drained.sort_by(|a, b| {
        (a.priority, a.last_seen_ms, a.semantic_key.as_str()).cmp(&(
            b.priority,
            b.last_seen_ms,
            b.semantic_key.as_str(),
        ))
    });
    Ok(drained)
}

fn queue_items_for_conversation(
    storage: &StorageV2Client,
    owner: u64,
    target_conv_id: &str,
) -> Result<Vec<Value>, String> {
    let payload = json!({
        "user_id": owner,
        "conv_id": target_conv_id,
        "mode": "preview",
    });
    let raw = storage
        .query("queue.list", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())?;
    Ok(match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("rows"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    })
}

/// Level-triggered single dirty-bit wake for a Lead / Watchdog conversation.
///
/// 1. Checks `worker_job.active.list` FIRST — never issues a blind `turn.create_pair`
///    probe while the target already has a `running`/`queued`/`suspended` job.
/// 2. Checks `queue.list` for an existing pending `lead-inbox-wake:{target_conv_id}`
///    item — coalescing repeated wake triggers into ONE single queue item.
/// 3. Enqueues ONE wake item with deterministic `queue_id = lead-inbox-wake:{target_conv_id}`
///    at `QUEUE_PRIORITY_PEER_OR_WAKE` when idle and unqueued.
pub fn ensure_coalesced_inbox_wake(
    storage: &StorageV2Client,
    owner_user_id: i64,
    target_conv_id: &str,
    reason_summary: &str,
) -> Result<WakeOutcome, String> {
    let owner = owner_u64(owner_user_id)?;
    let target = target_conv_id.trim();
    if target.is_empty() {
        return Err("ensure_coalesced_inbox_wake requires non-empty target_conv_id".into());
    }

    // 1. Check active conversation jobs FIRST (zero blind `turn.create_pair` probe!).
    let active_jobs = list_active_conversation_jobs(storage, owner, Some(target))?;
    if let Some(active) = active_jobs.iter().find(|job| {
        matches!(
            job.get("status").and_then(Value::as_str),
            Some("running" | "queued" | "suspended" | "claimed") | None
        )
    }) {
        let task_id = active
            .get("taskId")
            .or_else(|| active.get("task_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return Ok(WakeOutcome::SkippedActiveJob {
            active_task_id: task_id,
        });
    }

    // 2. Check for an already-pending coalesced wake item in the target's queue.
    let wake_queue_id = lead_inbox_wake_queue_id(target);
    let pending = queue_items_for_conversation(storage, owner, target)?;
    if pending
        .iter()
        .any(|row| row.get("queueId").and_then(Value::as_str) == Some(wake_queue_id.as_str()))
    {
        return Ok(WakeOutcome::SkippedPendingWake {
            queue_id: wake_queue_id,
        });
    }

    // 3. Enqueue ONE single coalesced wake item with deterministic `queue_id`.
    let now_ms = now_unix_ms();
    let seq = WAKE_CMD_SEQ.fetch_add(1, Ordering::Relaxed);
    let reason = reason_summary.trim();
    let wake_text = if reason.is_empty() {
        "[Lead Inbox Wake]\nNew unread items have arrived in your Lead Inbox. Review the attached Lead Inbox Digest and take action on the highest-priority items.".to_owned()
    } else {
        format!(
            "[Lead Inbox Wake]\n{reason}\nReview the attached Lead Inbox Digest and take action on the highest-priority items."
        )
    };
    let origin = json!({
        "blockId": "origin",
        "initiator": "proactive",
    });
    let message = json!({
        "text": wake_text,
        "input_actor": "virtual_user",
        "timestamp": now_ms,
        "_leadInboxWake": true,
        "origin": origin,
        "author": {
            "actor": "virtual_user",
            "text": wake_text,
            "origin": origin,
        },
        "_user_msg": {
            "role": "user",
            "content": wake_text,
            "origin": origin,
            "_isVirtualUser": true,
        },
    });
    let queue_payload = json!({
        "conv_id": target,
        "user_id": owner,
        "queue_id": wake_queue_id,
        "kind": "peer_msg",
        "priority": tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
        "message": message,
        "config": {},
        "created_at_ms": now_ms,
    });
    let cmd_id = format!("lead-inbox-wake:{target}:{now_ms}:{seq}");
    match storage.command(
        "queue.enqueue",
        queue_payload.as_object(),
        Some(&cmd_id),
        None,
    ) {
        Ok(_) => Ok(WakeOutcome::Enqueued {
            queue_id: wake_queue_id,
        }),
        Err(err) if err.code == "database_conflict" => {
            // Concurrent caller won the race to enqueue the exact same
            // deterministic `lead-inbox-wake:{target}` queue item.
            Ok(WakeOutcome::SkippedPendingWake {
                queue_id: wake_queue_id,
            })
        }
        Err(err) => Err(err.diagnostic()),
    }
}

/// Unified nonhuman Lead wake delivery choke-point:
/// - When `target_conv_id` already has an active job or pending queue items,
///   folds the event into durable `lead.inbox.v1` via [`upsert_lead_inbox_item`]
///   and ensures at most ONE coalesced dirty-bit wake token via
///   [`ensure_coalesced_inbox_wake`], eliminating N-event queue storms.
/// - When `target_conv_id` is completely idle and unqueued, falls back to
///   immediate `enqueue_or_steer_live_turn` for zero-hop responsiveness.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deliver_or_coalesce_lead_wake(
    storage: &StorageV2Client,
    owner: u64,
    target_conv_id: &str,
    inbox_item: LeadInboxItem,
    wake_reason: &str,
    direct_text: &str,
    direct_cfg: Map<String, Value>,
    direct_cmd_id: &str,
) -> Result<Value, String> {
    let has_active_job = list_active_conversation_jobs(storage, owner, Some(target_conv_id))
        .map(|jobs| !jobs.is_empty())
        .unwrap_or(false);
    let has_queued = queue_items_for_conversation(storage, owner, target_conv_id)
        .map(|items| !items.is_empty())
        .unwrap_or(false);

    if has_active_job || has_queued {
        let receipt = upsert_lead_inbox_item(storage, inbox_item)?;
        let outcome =
            ensure_coalesced_inbox_wake(storage, owner as i64, target_conv_id, wake_reason)?;
        let delivery = match &outcome {
            WakeOutcome::SkippedActiveJob { .. } => "coalesced_inbox_active",
            WakeOutcome::SkippedPendingWake { .. } => "coalesced_inbox_queued",
            WakeOutcome::Enqueued { .. } => "coalesced_inbox_enqueued",
        };
        let queue_id = match &outcome {
            WakeOutcome::SkippedPendingWake { queue_id } | WakeOutcome::Enqueued { queue_id } => {
                Value::String(queue_id.clone())
            }
            WakeOutcome::SkippedActiveJob { .. } => Value::Null,
        };
        return Ok(json!({
            "delivery": delivery,
            "coalesced": true,
            "coalesced_count": receipt.coalesced_count,
            "record_key": receipt.record_key,
            "queue_id": queue_id,
        }));
    }

    enqueue_or_steer_live_turn(
        storage,
        owner,
        target_conv_id,
        direct_text,
        "virtual_user",
        direct_cfg,
        None,
        None,
        false,
        true,
        "peer_msg",
        direct_cmd_id,
    )
}
