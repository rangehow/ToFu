//! A recovered command batch enters the existing conversation Turn authority.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_storage_client::{StorageError, StorageResult, StorageV2Client};
use tofu_tasks::background::uuidv5_namespace_url;

use crate::engine::storage_v2::read_attempt;
use crate::engine::types::{Message, Role};

const COMMAND_PREFIX: &str = "background-batch:";
const RECEIPT_IDS: &str = "_nativeBackgroundWakeReceipts";
const PENDING_ABORT_NAMESPACE: &str = "conversation.pending_abort.v1";
const BATCH_PROMPT: &str = "The background commands for the previous task have finished. Review the attached results together, complete any remaining work, and give the user one consolidated update.";

const COMPLETION_ATTEMPT_FIELDS: &[&str] = &[
    "assistantMsgId",
    "excludeLast",
    "resumePrefill",
    "contentPrefix",
    "planMode",
];

fn canonical_path_rewrite(value: &Value, mappings: &[(String, String)]) -> Value {
    let Some(s) = value.as_str() else {
        return value.clone();
    };
    let p = Path::new(s);
    if !p.is_absolute() {
        return value.clone();
    }
    for (src, dst) in mappings {
        let sp = Path::new(src);
        let dp = Path::new(dst);
        if !sp.is_absolute() || !dp.is_absolute() {
            continue;
        }
        if let Ok(suffix) = p.strip_prefix(sp) {
            let joined = if suffix.as_os_str().is_empty() {
                dp.to_path_buf()
            } else {
                dp.join(suffix)
            };
            return Value::String(joined.to_string_lossy().into_owned());
        }
    }
    value.clone()
}

fn completion_config(config: &Value, dispatch_admission_key: &str) -> Map<String, Value> {
    let original = config.as_object().cloned().unwrap_or_default();
    let mut cleaned = Map::new();
    for (k, v) in &original {
        let keep_prefix =
            k == dispatch_admission_key || (!k.starts_with('_') && !k.starts_with("checkpoint"));
        if keep_prefix
            && !COMPLETION_ATTEMPT_FIELDS.contains(&k.as_str())
            && !matches!(
                k.as_str(),
                "canonicalProjectPath" | "canonicalProjectPaths" | "workspaceRuntimeRoots"
            )
        {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    let mut mappings: Vec<(String, String)> = Vec::new();
    if let (Some(p), Some(c)) = (
        original.get("projectPath").and_then(Value::as_str),
        original.get("canonicalProjectPath").and_then(Value::as_str),
    ) {
        if !c.is_empty() {
            mappings.push((p.to_owned(), c.to_owned()));
        }
    }
    if let (Some(extras), Some(cextras)) = (
        original.get("projectPaths").and_then(Value::as_array),
        original
            .get("canonicalProjectPaths")
            .and_then(Value::as_array),
    ) {
        if extras.len() == cextras.len() {
            for (s, t) in extras.iter().zip(cextras.iter()) {
                if let (Some(sv), Some(tv)) = (s.as_str(), t.as_str()) {
                    if !tv.is_empty() {
                        mappings.push((sv.to_owned(), tv.to_owned()));
                    }
                }
            }
        }
    }
    mappings.sort_by_key(|a| std::cmp::Reverse(a.0.chars().count()));

    if let Some(pp) = cleaned.get("projectPath").cloned() {
        cleaned.insert("projectPath".into(), canonical_path_rewrite(&pp, &mappings));
    }
    for key in ["projectPaths", "readOnlyPaths"] {
        if let Some(arr) = cleaned.get(key).and_then(Value::as_array).cloned() {
            let rewritten: Vec<Value> = arr
                .iter()
                .map(|p| canonical_path_rewrite(p, &mappings))
                .collect();
            cleaned.insert(key.into(), Value::Array(rewritten));
        }
    }
    cleaned
}

fn invalid(message: &str) -> StorageError {
    StorageError::new("database_protocol_error", message)
}

fn list_background_rows(
    storage: &StorageV2Client,
    conversation: &str,
    selected: Option<&BTreeSet<String>>,
) -> StorageResult<BTreeMap<String, Value>> {
    if selected.is_some_and(BTreeSet::is_empty) {
        return Ok(BTreeMap::new());
    }
    let mut matches = BTreeMap::new();
    let mut cursor = Value::Null;
    while selected.is_none_or(|wanted| matches.len() < wanted.len()) {
        let payload = json!({
            "user_id": storage.owner_id(),
            "conv_id": conversation,
            "mode": "background_page",
            "cursor": cursor,
        });
        let page = storage.query("queue.list", payload.as_object(), None, None)?;
        let rows = page["items"]
            .as_array()
            .ok_or_else(|| invalid("Background receipt page is invalid"))?;
        for row in rows {
            let Some(id) = row["queueId"].as_str() else {
                continue;
            };
            if selected.is_none_or(|wanted| wanted.contains(id))
                && row["kind"] == "background_receipt"
                && row["userId"] == storage.owner_id()
                && row["payload"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                && row["payload"]["_backgroundCommand"].as_str() == id.strip_prefix("background:")
            {
                matches.insert(id.to_owned(), row.clone());
            }
        }
        let next = &page["nextCursor"];
        if next.is_null() {
            break;
        }
        if next == &cursor {
            return Err(invalid("Background receipt page did not progress"));
        }
        cursor = next.clone();
    }
    Ok(matches)
}

pub(super) fn background_rows(
    storage: &StorageV2Client,
    conversation: &str,
    selected: &BTreeSet<String>,
) -> StorageResult<BTreeMap<String, Value>> {
    list_background_rows(storage, conversation, Some(selected))
}

/// Read every pending owner-scoped `background_receipt` row for `conversation`
/// in deterministic `(priority, timestamp, queue_id)` delivery order.
pub(in crate::engine) fn list_pending_background_receipts(
    storage: &StorageV2Client,
    conversation: &str,
) -> StorageResult<Vec<BackgroundReceipt>> {
    if conversation.is_empty() {
        return Ok(Vec::new());
    }
    let rows = list_background_rows(storage, conversation, None)?;
    let mut ordered: Vec<(&String, &Value)> = rows.iter().collect();
    ordered.sort_by_key(|(id, row)| {
        (
            row["priority"].as_u64(),
            row["timestamp"].as_u64(),
            id.as_str(),
        )
    });
    Ok(ordered
        .into_iter()
        .filter_map(|(queue_id, row)| receipt_from_row(queue_id, row))
        .collect())
}

fn command_id(owner: u64, conversation: &str, selected: &BTreeSet<String>) -> String {
    let keys = selected
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(":");
    let id = uuidv5_namespace_url(&format!(
        "tofu:background-batch:{owner}:{conversation}:{keys}"
    ));
    format!("{COMMAND_PREFIX}{id}")
}

fn wake_create_pair_payload(
    owner: u64,
    conversation: &str,
    id: &str,
    now: u64,
    config: Map<String, Value>,
) -> Value {
    json!({
        "user_id": owner,
        "conversation_id": conversation,
        "command_id": id,
        "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
        "dispatch_worker": true,
        "require_lane_idle": true,
        "reject_if_human_queued": true,
        "lane_id": "main",
        "kind": "reply",
        "input_actor": "virtual_user",
        "output_actor": "assistant",
        "now": now,
        "input_projection": {
            "content": BATCH_PROMPT,
            "timestamp": now,
            "_initiator": "proactive",
            "_proactive": true,
            "_isVirtualUser": true,
            "origin": {
                "blockId": "origin",
                "initiator": "proactive",
            },
        },
        "conversation_defaults": {"allowCreate": false},
        "config": config,
    })
}

fn conversation_stop_fence_ms(
    storage: &StorageV2Client,
    conversation: &str,
) -> StorageResult<Option<f64>> {
    let owner = storage.owner_id();
    let logical_key = format!("{owner}:{:x}", Sha256::digest(conversation.as_bytes()));
    let row = storage.query(
        "record.get",
        json!({
            "user_id": owner,
            "namespace": PENDING_ABORT_NAMESPACE,
            "key": logical_key,
        })
        .as_object(),
        None,
        None,
    )?;
    if row.is_null() {
        return Ok(None);
    }
    let value = row.get("value").unwrap_or(&row);
    let Some(stopped_at_secs) = value["occurredAt"]
        .as_f64()
        .filter(|_| value["owner"] == owner && value["conversationId"] == conversation)
    else {
        return Err(invalid("Conversation Stop fence is malformed"));
    };
    Ok(Some(stopped_at_secs * 1000.0))
}

fn attempt_started_at_ms(attempt: &Value) -> Option<u64> {
    attempt
        .get("startedAt")
        .and_then(Value::as_u64)
        .or_else(|| attempt.get("createdAt").and_then(Value::as_u64))
        .or_else(|| attempt.get("updatedAt").and_then(Value::as_u64))
}

/// The authority owns the idle lane, queued human intent, command replay and
/// worker publication checks in the same transaction.
#[allow(dead_code)]
pub(super) fn admit(
    storage: &StorageV2Client,
    conversation: &str,
    launch_attempts: &BTreeMap<String, String>,
) -> StorageResult<bool> {
    admit_with_starts(storage, conversation, launch_attempts, &BTreeMap::new())
}

/// Admit a recovered background-command completion batch while respecting the
/// durable `conversation.pending_abort.v1` causal stop fence: commands launched
/// at or before a conversation Stop are suppressed instead of reviving the
/// stopped conversation, whereas commands launched strictly after the Stop
/// proceed normally.
pub(super) fn admit_with_starts(
    storage: &StorageV2Client,
    conversation: &str,
    launch_attempts: &BTreeMap<String, String>,
    launch_starts_ms: &BTreeMap<String, u64>,
) -> StorageResult<bool> {
    let selected = launch_attempts.keys().cloned().collect();
    let mut rows = background_rows(storage, conversation, &selected)?;
    let Some((first_id, _)) = rows.iter().min_by_key(|(id, row)| {
        (
            row["priority"].as_u64(),
            row["timestamp"].as_u64(),
            id.as_str(),
        )
    }) else {
        // The user or an existing delivery already removed these receipts.
        return Ok(true);
    };
    let source = read_attempt(
        storage,
        storage.owner_id(),
        &launch_attempts[first_id],
        true,
    )
    .map_err(|error| StorageError::new(&error.code, error.message))?;
    if source["conversationId"] != conversation || !source["config"].is_object() {
        return Err(invalid(
            "Background batch lost the original conversation attempt",
        ));
    }
    let fallback_started_ms = attempt_started_at_ms(&source);
    if let Some(stopped_at_ms) = conversation_stop_fence_ms(storage, conversation)? {
        let mut attempt_start_cache: BTreeMap<String, Option<u64>> = BTreeMap::new();
        attempt_start_cache.insert(launch_attempts[first_id].clone(), fallback_started_ms);
        let mut surviving = BTreeMap::new();
        for (queue_id, row) in rows {
            let started_ms = match launch_starts_ms.get(&queue_id).copied() {
                Some(ms) if ms > 0 => Some(ms),
                _ => {
                    let aid = &launch_attempts[&queue_id];
                    if let Some(cached) = attempt_start_cache.get(aid) {
                        *cached
                    } else {
                        let loaded = read_attempt(storage, storage.owner_id(), aid, true)
                            .ok()
                            .and_then(|att| attempt_started_at_ms(&att));
                        attempt_start_cache.insert(aid.clone(), loaded);
                        loaded
                    }
                }
            };
            if started_ms.is_some_and(|ms| (ms as f64) > stopped_at_ms) {
                surviving.insert(queue_id, row);
            }
        }
        rows = surviving;
        if rows.is_empty() {
            // Every background command in this batch was launched at or before
            // the durable conversation Stop fence; drop the wake instead of
            // auto-reviving the stopped conversation.
            return Ok(true);
        }
    }
    let mut config = completion_config(&source["config"], "_projectDispatchAdmission");
    if config
        .remove("_projectDispatchAdmission")
        .is_some_and(|value| !value.is_null())
    {
        return Ok(true);
    }
    let selected: BTreeSet<_> = rows.keys().cloned().collect();
    let id = command_id(storage.owner_id(), conversation, &selected);
    config.insert(RECEIPT_IDS.into(), json!(selected));
    let batch_started_ms = selected
        .iter()
        .filter_map(|queue_id| {
            launch_starts_ms
                .get(queue_id)
                .copied()
                .filter(|ms| *ms > 0)
                .or(fallback_started_ms)
        })
        .min();
    if let Some(started_ms) = batch_started_ms {
        config.insert("_dispatchRequestStartedAtMs".into(), json!(started_ms));
    }
    let now = rows
        .values()
        .filter_map(|row| row["timestamp"].as_u64())
        .max()
        .unwrap_or(1);
    let payload = wake_create_pair_payload(storage.owner_id(), conversation, &id, now, config);
    match storage.command("turn.create_pair", payload.as_object(), Some(&id), None) {
        Ok(value) => {
            Ok(value["aborted"] == true || value["attempt"]["attemptId"].as_str().is_some())
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_conflict"
                    | "turn_in_progress"
                    | "turn_superseded_by_human"
                    | "turn_lane_advanced"
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

pub(in crate::engine) fn wake_command_id(attempt: &Value) -> Option<&str> {
    attempt["commandId"]
        .as_str()
        .filter(|id| id.starts_with(COMMAND_PREFIX))
}

/// One durable background-command completion receipt: the full model-facing
/// text plus the bounded evidence preview that `_bgCommandInjects` carries and
/// both storage authorities validate on `background_command_ack`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::engine) struct BackgroundReceipt {
    pub queue_id: String,
    pub command_id: String,
    pub text: String,
    pub preview: Value,
}

/// Bounded preview for one receipt row: the queue row's own
/// `backgroundCommand` projection (commandId 128, command/resultPreview
/// 2000 chars, both storage authorities), falling back to the payload
/// identity so a missing completion projection still previews honestly.
fn receipt_preview(queue_id: &str, row: &Value) -> Value {
    let command_id = queue_id
        .strip_prefix("background:")
        .unwrap_or(queue_id)
        .to_owned();
    let mut preview = row
        .get("backgroundCommand")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"commandId": command_id.clone(), "status": "completed"}));
    if let Some(object) = preview.as_object_mut() {
        object
            .entry("commandId".to_owned())
            .or_insert_with(|| json!(command_id));
        object
            .entry("status".to_owned())
            .or_insert_with(|| json!("completed"));
    }
    json!({
        "queueId": queue_id,
        "commandId": preview["commandId"].as_str().unwrap_or(&command_id),
        "text": row["payload"]["text"].as_str().unwrap_or(""),
        "backgroundCommand": preview,
    })
}

/// Parse one validated durable `background_receipt` queue row into its
/// canonical [`BackgroundReceipt`]. Shared across wake admission, mid-turn
/// round-boundary injection, and `poll` deferred confirmation.
pub(in crate::engine) fn receipt_from_row(
    queue_id: &str,
    row: &Value,
) -> Option<BackgroundReceipt> {
    let text = row["payload"]["text"]
        .as_str()
        .filter(|text| !text.is_empty())?
        .to_owned();
    let command_id = row["payload"]["_backgroundCommand"]
        .as_str()
        .filter(|id| !id.is_empty())?
        .to_owned();
    let preview = receipt_preview(queue_id, row);
    Some(BackgroundReceipt {
        queue_id: queue_id.to_owned(),
        command_id,
        text,
        preview,
    })
}

/// Canonical `background_command_inject` event payload emitted after a verified
/// provider return confirms consumption of `receipts`.
pub(in crate::engine) fn build_inject_event(round: u32, receipts: &[BackgroundReceipt]) -> Value {
    json!({
        "roundNum": round,
        "count": receipts.len(),
        "previews": receipts
            .iter()
            .map(|receipt| receipt.preview.clone())
            .collect::<Vec<_>>(),
    })
}

/// Pure deferred-confirm ledger for durable background-command receipts in one
/// Turn attempt, mirroring [`crate::engine::steer::SteerLedger`].
///
/// Unifies all three delivery carriers under one provider-consumption invariant:
/// 1. Proactive Wake Turn startup receipts (`from_initial`, `Role::User`),
/// 2. Mid-turn round-boundary injections (`take_new_for_injection`, `Role::User`),
/// 3. Completed receipts returned to the model via `poll` (`record_polled`, `Role::Tool`).
///
/// A receipt is never injected twice, never re-injected after `poll` already
/// showed it, and never acknowledged until a verified provider return proves
/// the actual request carried its message.
#[derive(Debug, Default, Clone)]
pub(in crate::engine) struct BackgroundReceiptLedger {
    /// Receipts currently in model history awaiting a verified provider return.
    pending: BTreeMap<String, BackgroundReceipt>,
    /// Queue IDs already confirmed consumed in this attempt.
    delivered: BTreeSet<String>,
}

impl BackgroundReceiptLedger {
    pub(in crate::engine) fn from_initial(receipts: Vec<BackgroundReceipt>) -> Self {
        let mut ledger = Self::default();
        for receipt in receipts {
            ledger
                .pending
                .entry(receipt.queue_id.clone())
                .or_insert(receipt);
        }
        ledger
    }

    /// Record completed durable receipts already delivered to the model via a
    /// `poll` / `check_background_command` tool result. Returns the `queue_id`s
    /// to stamp onto that `Role::Tool` message so the next verified provider
    /// return confirms and ACKs them without injecting a duplicate user message.
    pub(in crate::engine) fn record_polled(
        &mut self,
        receipts: Vec<BackgroundReceipt>,
    ) -> Vec<String> {
        let mut carried = Vec::new();
        for receipt in receipts {
            if self.delivered.contains(&receipt.queue_id) {
                continue;
            }
            carried.push(receipt.queue_id.clone());
            self.pending
                .entry(receipt.queue_id.clone())
                .or_insert(receipt);
        }
        carried
    }

    /// If compaction removed an unconfirmed carrier from `history`, drop its
    /// `pending` entry so the standing durable queue row stays eligible for
    /// clean re-injection on the next round instead of being stranded.
    pub(in crate::engine) fn reconcile_history<M: std::borrow::Borrow<Message>>(
        &mut self,
        history: &[M],
    ) {
        if self.pending.is_empty() {
            return;
        }
        let live: BTreeSet<&str> = history
            .iter()
            .flat_map(|m| m.borrow().bg_receipt_ids.iter().map(String::as_str))
            .collect();
        self.pending
            .retain(|queue_id, _| live.contains(queue_id.as_str()));
    }

    /// Filter newly polled durable queue receipts to those neither already
    /// in-flight (`pending`) nor already confirmed (`delivered`), register them
    /// as `pending`, and return them in input order for round-boundary injection.
    pub(in crate::engine) fn take_new_for_injection(
        &mut self,
        fetched: Vec<BackgroundReceipt>,
    ) -> Vec<BackgroundReceipt> {
        let mut to_inject = Vec::new();
        for receipt in fetched {
            if self.delivered.contains(&receipt.queue_id)
                || self.pending.contains_key(&receipt.queue_id)
            {
                continue;
            }
            self.pending
                .insert(receipt.queue_id.clone(), receipt.clone());
            to_inject.push(receipt);
        }
        to_inject
    }

    /// Collect the subset of `pending` queue IDs actually carried by the
    /// outgoing provider request's messages (either injected/wake `Role::User`
    /// carriers or `poll` `Role::Tool` carriers).
    pub(in crate::engine) fn carried_ids<M: std::borrow::Borrow<Message>>(
        &self,
        messages: &[M],
    ) -> BTreeSet<String> {
        if self.pending.is_empty() {
            return BTreeSet::new();
        }
        messages
            .iter()
            .flat_map(|m| m.borrow().bg_receipt_ids.iter())
            .filter(|queue_id| self.pending.contains_key(queue_id.as_str()))
            .cloned()
            .collect()
    }

    /// Move provider-confirmed receipts from `pending` to `delivered` and return
    /// them in deterministic `queue_id` order for atomic `background_command_ack`.
    pub(in crate::engine) fn confirm_consumed(
        &mut self,
        carried: &BTreeSet<String>,
    ) -> Vec<BackgroundReceipt> {
        if carried.is_empty() || self.pending.is_empty() {
            return Vec::new();
        }
        let mut confirmed = Vec::new();
        for queue_id in carried {
            if let Some(receipt) = self.pending.remove(queue_id) {
                self.delivered.insert(queue_id.clone());
                confirmed.push(receipt);
            }
        }
        confirmed
    }
}

/// Include the owner-scoped durable evidence in a proactive wake Turn's initial
/// model request without publishing complete command logs as a user transcript
/// message. Each appended message carries its `bg_receipt_ids` witness so the
/// unified [`BackgroundReceiptLedger`] confirms and ACKs it after a verified
/// provider return; returns an empty list for ordinary attempts.
pub(in crate::engine) fn add_receipt_messages(
    storage: &StorageV2Client,
    conversation: &str,
    attempt: &Value,
    config: &Map<String, Value>,
    messages: &mut Vec<Message>,
) -> StorageResult<Vec<BackgroundReceipt>> {
    let Some(id) = wake_command_id(attempt) else {
        return Ok(Vec::new());
    };
    let Some(ids) = config.get(RECEIPT_IDS).and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let ids = ids
        .iter()
        .map(|entry| entry.as_str().map(str::to_owned))
        .collect::<Option<BTreeSet<_>>>()
        .ok_or_else(|| invalid("Background wake receipt IDs are invalid"))?;
    if ids.is_empty() || id != command_id(storage.owner_id(), conversation, &ids) {
        return Err(invalid(
            "Background wake receipt IDs differ from the recorded batch",
        ));
    }
    let rows = background_rows(storage, conversation, &ids)?;
    if rows.is_empty() {
        return Err(invalid("Background wake no longer has an eligible receipt"));
    }
    let mut receipts = Vec::with_capacity(rows.len());
    for (queue_id, row) in &rows {
        let receipt = receipt_from_row(queue_id, row)
            .ok_or_else(|| invalid("Background wake receipt row is malformed"))?;
        let mut msg = Message::text(Role::User, receipt.text.clone());
        msg.bg_receipt_ids.push(receipt.queue_id.clone());
        messages.push(msg);
        receipts.push(receipt);
    }
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicU64, Ordering};
    use tofu_contracts::turn_steer::{VALID_ORIGIN_FIELDS, VALID_ORIGIN_INITIATORS};

    #[test]
    fn wake_payload_uses_virtual_user_canonical_origin_and_strips_plan_mode() {
        let source_config = json!({
            "model": "mock-model",
            "planMode": true,
            "assistantMsgId": "old-msg",
            "_conversationExecutionIdentity": {"version": 1, "attended": true},
            "_coordinatorReportScope": {"owner": 7},
            "projectPath": "/tmp/ws",
        });
        let mut config = completion_config(&source_config, "_projectDispatchAdmission");
        let selected = BTreeSet::from(["background:cmd-1".to_owned()]);
        let id = command_id(7, "conv-wake", &selected);
        config.insert(RECEIPT_IDS.into(), json!(selected));

        let payload = wake_create_pair_payload(7, "conv-wake", &id, 1_700_000_000_500, config);
        assert_eq!(payload["input_actor"], "virtual_user");
        assert_eq!(payload["dispatch_mode"], "conversation_executor");
        assert_eq!(payload["dispatch_worker"], true);
        assert!(payload.get("dispatch_principal").is_none());
        assert!(payload.get("queue_binding").is_none());
        assert!(payload["config"].get("planMode").is_none());
        assert!(payload["config"].get("assistantMsgId").is_none());
        assert!(payload["config"]
            .get("_conversationExecutionIdentity")
            .is_none());
        assert!(payload["config"].get("_coordinatorReportScope").is_none());
        assert_eq!(payload["input_projection"]["_isVirtualUser"], true);
        assert_eq!(payload["input_projection"]["_proactive"], true);
        assert_eq!(payload["input_projection"]["_initiator"], "proactive");
        let origin = payload["input_projection"]["origin"]
            .as_object()
            .expect("origin object");
        assert_eq!(
            origin,
            json!({"blockId": "origin", "initiator": "proactive"})
                .as_object()
                .unwrap()
        );
        assert!(origin
            .keys()
            .all(|key| VALID_ORIGIN_FIELDS.contains(&key.as_str())));
        assert!(VALID_ORIGIN_INITIATORS.contains(&origin["initiator"].as_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn admit_is_accepted_by_tofudb_with_virtual_user_origin_and_no_plan_mode() {
        use crate::engine::storage_v2::{
            claim_next_worker_job, retire_attempt_interrupted, start_attempt, StorageIdentity,
            WorkerClaim,
        };
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::{SystemTime, UNIX_EPOCH};
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let secret = b"cmd-bg-wake-unit-test-secret-0123456789";
        let owner = 11u64;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let root = std::env::temp_dir().join(format!(
            "tofu-cmd-bg-wake-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let daemon_cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(daemon_cfg, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let port = serde_json::from_str::<Value>(&line).unwrap()["port"]
            .as_u64()
            .unwrap() as u16;
        let client =
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1)))
                .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        let conv_id = "conv-wake-e2e";
        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "title": "Wake test",
                    "created_at": now_ms,
                    "settings": {"model": "mock-model"},
                })
                .as_object(),
                Some("create-conv-wake"),
                None,
            )
            .unwrap();
        let initial = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conv_id,
                    "user_id": owner,
                    "command_id": "seed-turn-1",
                    "input_actor": "human",
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "input_projection": {"content": "Start build", "timestamp": now_ms},
                    "config": {
                        "model": "mock-model",
                        "planMode": true,
                        "_conversationExecutionIdentity": {
                            "version": 1,
                            "attended": true,
                            "principal": {
                                "kind": "user",
                                "subject_id": "user:11",
                                "owner_user_id": owner,
                                "tenant_id": null,
                                "scopes": [],
                            },
                        },
                    },
                })
                .as_object(),
                Some("seed-turn-1"),
                None,
            )
            .unwrap();
        let source_attempt_id = initial["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let source_turn_id = initial["turn"]["turnId"].as_str().unwrap().to_owned();
        let source_task_id = initial["attempt"]["taskId"].as_str().unwrap().to_owned();
        let worker_id = "wake-test-worker";
        let job = claim_next_worker_job(
            &client,
            worker_id,
            &[tofu_contracts::conversation_dispatch::CONVERSATION_JOB_KIND],
            now_ms.saturating_add(5_000),
            60_000,
            "claim-seed-turn-1",
        )
        .unwrap();
        let claim = WorkerClaim::from_job_document(&job, worker_id).unwrap();
        let started = start_attempt(
            &client,
            owner,
            &source_attempt_id,
            &source_task_id,
            &claim,
            None,
            "start-seed-turn-1",
        )
        .unwrap();
        let base_revision = started["turn"]["projectionRevision"]
            .as_u64()
            .unwrap_or_else(|| {
                crate::engine::storage_v2::read_turn_record(
                    &client,
                    owner,
                    conv_id,
                    &source_turn_id,
                )
                .unwrap()["projectionRevision"]
                    .as_u64()
                    .unwrap_or(0)
            });
        let mut projection = Map::new();
        projection.insert("content".into(), json!("Started in background"));
        let retired = retire_attempt_interrupted(
            &client,
            &StorageIdentity {
                owner_user_id: owner,
                conversation_id: conv_id.to_owned(),
                task_id: source_task_id,
                turn_id: source_turn_id,
                attempt_id: source_attempt_id.clone(),
            },
            base_revision,
            projection,
            1,
            "server_restart",
            now_ms.saturating_add(6_000),
            Some(&claim),
            "retire-seed-turn-1",
        )
        .unwrap();
        assert_eq!(retired["applied"], true, "{retired}");
        client
            .command(
                "queue.enqueue",
                json!({
                    "user_id": owner,
                    "conv_id": conv_id,
                    "queue_id": "background:job-42",
                    "kind": "background_receipt",
                    "priority": 80,
                    "created_at_ms": now_ms.saturating_add(7_000),
                    "config": {},
                    "message": {
                        "text": "exit_code=0\nok",
                        "_backgroundCommand": "job-42",
                        "timestamp": now_ms.saturating_add(7_000),
                    },
                })
                .as_object(),
                Some("background:job-42"),
                None,
            )
            .unwrap();

        let launches = BTreeMap::from([("background:job-42".to_owned(), source_attempt_id)]);
        assert!(admit(&client, conv_id, &launches).unwrap());

        let turns = client
            .query(
                "turn.list",
                json!({
                    "user_id": owner,
                    "conversation_id": conv_id,
                    "lane_id": "main",
                    "include_projection": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let rows = turns["turns"]
            .as_array()
            .or_else(|| turns.as_array())
            .expect("turn list");
        let wake_input = rows
            .iter()
            .find(|t| t["projection"]["content"] == BATCH_PROMPT)
            .expect("wake input turn");
        assert_eq!(wake_input["actor"], "virtual_user");
        assert_eq!(
            wake_input["projection"]["origin"],
            json!({"blockId": "origin", "initiator": "proactive"})
        );
        assert_eq!(wake_input["projection"]["_isVirtualUser"], true);

        let wake_output = rows
            .iter()
            .find(|t| t["parentTurnId"] == wake_input["turnId"])
            .expect("wake output turn");
        let wake_attempt = read_attempt(
            &client,
            owner,
            wake_output["currentAttemptId"].as_str().unwrap(),
            true,
        )
        .unwrap();
        assert!(wake_attempt["config"].get("planMode").is_none());
        assert!(wake_attempt["config"]
            .get("_conversationExecutionIdentity")
            .is_none());

        // The admitted batch must carry the exact deliveries the ACK
        // validates, and a second admission must replay the same batch id.
        let wake_attempt_id = wake_output["currentAttemptId"].as_str().unwrap();
        let wake_attempt_doc = read_attempt(&client, owner, wake_attempt_id, true).unwrap();
        let mut messages = vec![Message::text(Role::User, BATCH_PROMPT)];
        let receipts = add_receipt_messages(
            &client,
            conv_id,
            &wake_attempt_doc,
            wake_attempt_doc["config"].as_object().unwrap(),
            &mut messages,
        )
        .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].queue_id, "background:job-42");
        assert_eq!(receipts[0].command_id, "job-42");
        assert_eq!(receipts[0].text, "exit_code=0\nok");
        assert_eq!(receipts[0].preview["queueId"], json!("background:job-42"));
        assert_eq!(receipts[0].preview["commandId"], json!("job-42"));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "exit_code=0\nok");
        assert_eq!(messages[1].bg_receipt_ids, vec!["background:job-42"]);

        // Wrong batch identity is refused, never partially admitted.
        let mut forged_config = wake_attempt_doc["config"].clone();
        forged_config[RECEIPT_IDS] = json!(["background:other"]);
        let mut forged_messages = vec![Message::text(Role::User, BATCH_PROMPT)];
        assert!(add_receipt_messages(
            &client,
            conv_id,
            &wake_attempt_doc,
            forged_config.as_object().unwrap(),
            &mut forged_messages,
        )
        .is_err());

        // Until the deferred-confirm ACK commits, the queue row stays
        // pending: admission alone never removes it.
        let queued = client
            .query(
                "queue.list",
                json!({"user_id": owner, "conv_id": conv_id}).as_object(),
                None,
                None,
            )
            .unwrap();
        assert_eq!(queued.as_array().unwrap().len(), 1);
        assert_eq!(queued[0]["queueId"], json!("background:job-42"));

        drop(lease);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn admit_suppresses_background_wake_after_conversation_stop_fence() {
        use crate::engine::storage_v2::{
            claim_next_worker_job, retire_attempt_interrupted, start_attempt, StorageIdentity,
            WorkerClaim,
        };
        use sha2::{Digest, Sha256};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::{SystemTime, UNIX_EPOCH};
        use tofu_db::daemon::{serve_supervised, DaemonConfig};
        use tofu_db::engine::Engine;
        use tofu_storage_client::{ClientConfig, KnownCredentialRedactor};

        let secret = b"cmd-bg-wake-stop-fence-secret-01234567";
        let owner = 11u64;
        let conv_id = "conv-bg-stop-fence";
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let root = std::env::temp_dir().join(format!(
            "tofu-bg-wake-stop-fence-{}",
            crate::round::random_hex(6)
        ));
        let db_dir = root.join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        drop(Engine::initialize(&db_dir).unwrap());
        let daemon_cfg = DaemonConfig::new(&db_dir, owner, Some(1), &mut secret.to_vec()).unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            serve_supervised(daemon_cfg, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let port = serde_json::from_str::<Value>(&line).unwrap()["port"]
            .as_u64()
            .unwrap() as u16;
        let client =
            StorageV2Client::new(ClientConfig::new("127.0.0.1", port, secret, owner, Some(1)))
                .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

        client
            .command(
                "conversation.create",
                json!({
                    "conv_id": conv_id,
                    "user_id": owner,
                    "title": "Stop Fence Test",
                    "created_at": now_ms,
                    "settings": {"model": "mock-model"},
                })
                .as_object(),
                Some("create-conv-stop-fence"),
                None,
            )
            .unwrap();
        let created = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conv_id,
                    "user_id": owner,
                    "command_id": "seed-stop-turn-1",
                    "input_actor": "human",
                    "dispatch_worker": true,
                    "dispatch_mode": tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    "input_projection": {"content": "Run slow ship", "timestamp": now_ms},
                    "config": {
                        "model": "mock-model",
                        "projectPath": "/workspace/project",
                    },
                })
                .as_object(),
                Some("seed-stop-turn-1"),
                None,
            )
            .unwrap();
        let source_turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
        let source_attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let source_task_id = created["attempt"]["taskId"].as_str().unwrap().to_owned();
        let worker_id = "wake-stop-worker";
        let job = claim_next_worker_job(
            &client,
            worker_id,
            &[tofu_contracts::conversation_dispatch::CONVERSATION_JOB_KIND],
            now_ms.saturating_add(5_000),
            60_000,
            "claim-stop-turn-1",
        )
        .unwrap();
        let claim = WorkerClaim::from_job_document(&job, worker_id).unwrap();
        let started = start_attempt(
            &client,
            owner,
            &source_attempt_id,
            &source_task_id,
            &claim,
            None,
            "start-stop-turn-1",
        )
        .unwrap();
        let base_revision = started["turn"]["projectionRevision"]
            .as_u64()
            .unwrap_or_else(|| {
                crate::engine::storage_v2::read_turn_record(
                    &client,
                    owner,
                    conv_id,
                    &source_turn_id,
                )
                .unwrap()["projectionRevision"]
                    .as_u64()
                    .unwrap_or(0)
            });
        let mut projection = Map::new();
        projection.insert("content".into(), json!("Running in background"));
        let retired = retire_attempt_interrupted(
            &client,
            &StorageIdentity {
                owner_user_id: owner,
                conversation_id: conv_id.to_owned(),
                task_id: source_task_id,
                turn_id: source_turn_id,
                attempt_id: source_attempt_id.clone(),
            },
            base_revision,
            projection,
            1,
            "user_abort",
            now_ms.saturating_add(6_000),
            Some(&claim),
            "retire-stop-turn-1",
        )
        .unwrap();
        assert_eq!(retired["applied"], true, "{retired}");

        // Persist durable conversation Stop fence AFTER the attempt started,
        // and simulate a long-running background command exiting > 5 minutes later
        // (past the 300s race TTL, proving causal ordering still holds).
        let stop_at_secs = (now_ms + 10_000) as f64 / 1000.0;
        let stop_key = format!("{owner}:{:x}", Sha256::digest(conv_id.as_bytes()));
        client
            .command(
                "record.put",
                json!({
                    "user_id": owner,
                    "namespace": "conversation.pending_abort.v1",
                    "key": stop_key,
                    "expected_version": 0,
                    "value": {
                        "owner": owner,
                        "conversationId": conv_id,
                        "occurredAt": stop_at_secs,
                    },
                })
                .as_object(),
                Some("stop-fence-1"),
                None,
            )
            .unwrap();

        client
            .command(
                "queue.enqueue",
                json!({
                    "user_id": owner,
                    "conv_id": conv_id,
                    "queue_id": "background:job-stale-ship",
                    "kind": "background_receipt",
                    "priority": 80,
                    "created_at_ms": now_ms.saturating_add(400_000),
                    "config": {},
                    "message": {
                        "text": "exit_code=143\nterminated",
                        "_backgroundCommand": "job-stale-ship",
                        "timestamp": now_ms.saturating_add(400_000),
                    },
                })
                .as_object(),
                Some("background:job-stale-ship"),
                None,
            )
            .unwrap();

        let launches = BTreeMap::from([(
            "background:job-stale-ship".to_owned(),
            source_attempt_id.clone(),
        )]);
        assert!(admit(&client, conv_id, &launches).unwrap());

        let turns = client
            .query(
                "turn.list",
                json!({
                    "user_id": owner,
                    "conversation_id": conv_id,
                    "lane_id": "main",
                    "include_projection": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let rows = turns["turns"]
            .as_array()
            .or_else(|| turns.as_array())
            .expect("turn list");
        assert!(
            rows.iter()
                .all(|t| t["projection"]["content"] != BATCH_PROMPT),
            "stopped conversation must NOT be auto-revived by pre-stop background command wake: {rows:?}"
        );

        // A brand-new background command launched strictly AFTER the Stop fence
        // MUST still admit its wake normally.
        let post_stop_ms = now_ms.saturating_add(450_000);
        client
            .command(
                "queue.enqueue",
                json!({
                    "user_id": owner,
                    "conv_id": conv_id,
                    "queue_id": "background:job-post-stop",
                    "kind": "background_receipt",
                    "priority": 80,
                    "created_at_ms": post_stop_ms,
                    "config": {},
                    "message": {
                        "text": "exit_code=0\nfresh-after-stop",
                        "_backgroundCommand": "job-post-stop",
                        "timestamp": post_stop_ms,
                    },
                })
                .as_object(),
                Some("background:job-post-stop"),
                None,
            )
            .unwrap();
        let post_launches = BTreeMap::from([(
            "background:job-post-stop".to_owned(),
            source_attempt_id.clone(),
        )]);
        let post_starts = BTreeMap::from([(
            "background:job-post-stop".to_owned(),
            now_ms.saturating_add(420_000),
        )]);
        assert!(admit_with_starts(&client, conv_id, &post_launches, &post_starts).unwrap());
        let turns_after = client
            .query(
                "turn.list",
                json!({
                    "user_id": owner,
                    "conversation_id": conv_id,
                    "lane_id": "main",
                    "include_projection": true,
                })
                .as_object(),
                None,
                None,
            )
            .unwrap();
        let rows_after = turns_after["turns"]
            .as_array()
            .or_else(|| turns_after.as_array())
            .expect("turn list after post-stop command");
        assert!(
            rows_after
                .iter()
                .any(|t| t["projection"]["content"] == BATCH_PROMPT),
            "post-stop background command must still wake normally: {rows_after:?}"
        );

        drop(lease);
        let _ = worker.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn background_receipt_ledger_unifies_wake_midturn_poll_retry_and_compaction() {
        let make = |cmd: &str| BackgroundReceipt {
            queue_id: format!("background:{cmd}"),
            command_id: cmd.to_owned(),
            text: format!("result for {cmd}"),
            preview: json!({"queueId": format!("background:{cmd}"), "commandId": cmd}),
        };
        let r_wake = make("bg_000000000001");
        let r_mid = make("bg_000000000002");
        let r_poll = make("bg_000000000003");

        // 1. Seeded wake receipt is skipped by mid-turn take_new_for_injection.
        let mut ledger = BackgroundReceiptLedger::from_initial(vec![r_wake.clone()]);
        let fresh = ledger.take_new_for_injection(vec![r_wake.clone(), r_mid.clone()]);
        assert_eq!(fresh, vec![r_mid.clone()]);

        // 2. Retrying before confirmation must NOT re-inject already-pending receipts.
        assert!(ledger
            .take_new_for_injection(vec![r_wake.clone(), r_mid.clone()])
            .is_empty());

        // 3. `poll` registers completed receipts without allowing duplicate user injection.
        let poll_ids = ledger.record_polled(vec![r_poll.clone()]);
        assert_eq!(poll_ids, vec!["background:bg_000000000003"]);
        assert!(ledger
            .take_new_for_injection(vec![r_poll.clone()])
            .is_empty());

        // 4. Only receipts actually carried in the provider request confirm.
        let mut msg_wake = Message::text(Role::User, r_wake.text.clone());
        msg_wake.bg_receipt_ids.push(r_wake.queue_id.clone());
        let mut msg_poll = Message::tool_result("call-poll-1", "completed");
        msg_poll.bg_receipt_ids = poll_ids;
        let carried = ledger.carried_ids(&[msg_wake.clone(), msg_poll.clone()]);
        assert_eq!(
            carried,
            BTreeSet::from([r_wake.queue_id.clone(), r_poll.queue_id.clone()])
        );
        let confirmed = ledger.confirm_consumed(&carried);
        assert_eq!(confirmed, vec![r_wake.clone(), r_poll.clone()]);

        // 5. Already-confirmed receipts are never re-injected or re-polled.
        assert!(ledger
            .take_new_for_injection(vec![r_wake.clone(), r_poll.clone()])
            .is_empty());
        assert!(ledger.record_polled(vec![r_poll]).is_empty());

        // 6. If compaction dropped `r_mid`'s unconfirmed carrier from history,
        // `reconcile_history` releases it so it can be cleanly re-injected.
        ledger.reconcile_history(&[msg_wake, msg_poll]);
        assert_eq!(
            ledger.take_new_for_injection(vec![r_mid.clone()]),
            vec![r_mid]
        );
    }
}
