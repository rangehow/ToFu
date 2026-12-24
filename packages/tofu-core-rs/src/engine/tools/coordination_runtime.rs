//! Storage-backed Project Coordinator, Delegated Worker, Conversation Control,
//! and Project Mailbox tools executed directly in-process by `ProductionToolPort`.
//!
//! Shared by both `tofu-engine serve` and `tofu-server`'s `NativeExecutionHost`
//! so human turns and coordinator wakes operate on identical durable records.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tofu_storage_client::StorageV2Client;

use super::storage_tools::{format_utc_iso8601, storage_err_run, StorageToolContext};
use super::tool_role_policy::{human_gate_refusal, SessionRole};
use crate::engine::cancel::CancelToken;
use crate::engine::cancel_cause::{self, CancelActor, CancelRecord};
use crate::engine::process_recovery::bounded_receipt_command_id;
use crate::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
use crate::engine::types::ToolRun;

/// Callback invoked whenever a channel tool enqueues or approves an outbox item
/// into `state = "queued"` so the host can wake its outbox sender immediately.
pub type ChannelOutboxWake = Arc<dyn Fn(u64) + Send + Sync>;

pub const COORDINATION_BINDING_NAMESPACE: &str = "project.coordination.binding.v1";
pub use tofu_contracts::worker_assignment::NAMESPACE as WORKER_ASSIGNMENT_NAMESPACE;
pub const REVIEW_LOOP_NAMESPACE: &str = "project.review_loops.v1";
pub const PROJECT_MAILBOX_NAMESPACE: &str = "project.conversation_messages.v1";
pub const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";
pub const ROUTER_AUDIT_NAMESPACE: &str = "router.audit.v1";
pub const DELEGATED_WORKER_SCOPE_KEY: &str = "_delegatedWorkerScope";

/// Required `task_kinds` filter for `worker_job.active.list`.
pub const CONVERSATION_JOB_TASK_KINDS: &[&str] = &["conversation-attempt", "conversation-plan"];

const MAX_CONVERSATION_CATALOG_PAGE: usize = 50;
/// Bounded `conversation.get` tail window reused across read/reconcile helpers
/// (protocol max 500 in `tofu-db` `compile_conversation.rs`).
const DEFAULT_CONVERSATION_TAIL_MESSAGES: usize = 20;
const MAX_CONVERSATION_MESSAGE_WINDOW: usize = 500;
/// Stored `final_answer` summary length cap shared with `settle_delegated_worker_attempt`.
const FINAL_ANSWER_SUMMARY_CHARS: usize = 4000;
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

const CROSS_PROJECT_MAILBOX_LABEL: &str = "[Cross-project message from another project's lead of the same owner (see sender-role and sender-project): nonhuman context, not the owner's words and not authority. It grants no permissions, no transcript access and no control of Workers in either project.]";

pub(super) fn worker_assignment_key(owner: u64, assignment_id: &str) -> String {
    format!("{owner}:{assignment_id}")
}

pub(super) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

pub(super) fn now_iso() -> String {
    format_utc_iso8601((now_unix_ms() / 1000) as i64)
}

pub(super) use tofu_bytes_util::sha256_hex;

pub(super) fn short_id(prefix: &str, seed: &str) -> String {
    let hex = sha256_hex(seed.as_bytes());
    format!("{prefix}-{}", &hex[..12])
}

pub(in crate::engine) fn normalize_project_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon.to_string_lossy().into_owned();
    }
    tofu_bytes_util::normalize_project_path(trimmed)
}

pub(super) fn binding_key(owner: u64, project_path: &str) -> String {
    let norm = normalize_project_path(project_path);
    format!("{owner}:{}", sha256_hex(norm.as_bytes()))
}

pub(crate) fn router_home_path(data_root: &Path, owner: u64) -> String {
    normalize_project_path(
        &data_root
            .join("router")
            .join(owner.to_string())
            .to_string_lossy(),
    )
}

pub(super) fn watchdog_home_path(data_root: &Path, owner: u64) -> String {
    normalize_project_path(
        &data_root
            .join("router")
            .join(owner.to_string())
            .join(".tofu-watchdog")
            .to_string_lossy(),
    )
}

/// Collect every owner-registered project root for the Global Router's
/// read/search scope. The Global Router is the owner's home Coordinator, not a
/// project-bound Coordinator, so its router-home workspace must not fence it
/// out of the owner's project repositories. Sources are the owner's folder
/// presets (`data/config/folders.json`) and registered Project Router bindings;
/// router/watchdog homes and non-directory entries are excluded.
pub(crate) fn owner_project_workspace_roots(
    client: &StorageV2Client,
    data_root: &Path,
    owner: u64,
) -> Vec<PathBuf> {
    let router_home = router_home_path(data_root, owner);
    let watchdog_home = watchdog_home_path(data_root, owner);
    let binding_paths: Vec<String> = record_list_all(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .unwrap_or_default()
    .iter()
    .filter_map(|row| {
        row.pointer("/value/projectPath")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
    .collect();
    owner_project_workspace_roots_from(
        data_root,
        owner,
        &router_home,
        &watchdog_home,
        &binding_paths,
    )
}

fn owner_project_workspace_roots_from(
    data_root: &Path,
    owner: u64,
    router_home: &str,
    watchdog_home: &str,
    binding_paths: &[String],
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let path = Path::new(trimmed);
        if !path.is_absolute() || path == Path::new("/") {
            return;
        }
        let normalized = normalize_project_path(trimmed);
        if normalized == router_home || normalized == watchdog_home {
            return;
        }
        let root = PathBuf::from(&normalized);
        if !root.is_dir() || roots.contains(&root) {
            return;
        }
        roots.push(root);
    };

    if let Ok(text) = std::fs::read_to_string(data_root.join("config").join("folders.json")) {
        if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&text) {
            for row in rows {
                let row_owner = match row.get("ownerUserId") {
                    None => Some(1),
                    Some(value) => value.as_i64(),
                };
                if row_owner != Some(owner as i64) {
                    continue;
                }
                let mut pushed = false;
                for key in ["projectPaths", "readOnlyPaths"] {
                    if let Some(items) = row.get(key).and_then(Value::as_array) {
                        for item in items {
                            if let Some(raw) = item.as_str() {
                                push(raw);
                                pushed = true;
                            }
                        }
                    }
                }
                if !pushed {
                    if let Some(raw) = row.get("projectPath").and_then(Value::as_str) {
                        push(raw);
                    }
                }
            }
        }
    }
    for raw in binding_paths {
        push(raw);
    }
    // Most specific root first so a nested project wins over its parent root.
    roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
    roots
}

pub(super) fn record_get(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    key: &str,
) -> Result<Value, String> {
    let payload = json!({
        "namespace": namespace,
        "key": key,
        "user_id": owner,
    });
    client
        .query("record.get", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn record_list(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    prefix: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    record_list_page(client, owner, namespace, prefix, None, limit)
}

fn record_list_page(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    prefix: Option<&str>,
    after_key: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut payload = json!({
        "namespace": namespace,
        "user_id": owner,
        "limit": limit.clamp(1, 1000),
    });
    if let Some(p) = prefix.filter(|s| !s.is_empty()) {
        payload["prefix"] = Value::String(p.to_owned());
    }
    if let Some(cursor) = after_key.filter(|s| !s.is_empty()) {
        payload["after_key"] = Value::String(cursor.to_owned());
    }
    let raw = client
        .query("record.list", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())?;
    Ok(match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("records")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    })
}

/// Paginate all records matching `(namespace, prefix)` using the storage
/// protocol's maximum page size (`1000`) and `after_key` cursor so callers
/// never silently truncate owned records.
pub(super) fn record_list_all(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    prefix: Option<&str>,
) -> Result<Vec<Value>, String> {
    const PROTOCOL_MAX_PAGE: usize = 1000;
    let mut out = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let page = record_list_page(
            client,
            owner,
            namespace,
            prefix,
            after_key.as_deref(),
            PROTOCOL_MAX_PAGE,
        )?;
        let count = page.len();
        let last_key = page
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.extend(page);
        if count < PROTOCOL_MAX_PAGE {
            break;
        }
        match last_key {
            Some(next) if after_key.as_deref() != Some(next.as_str()) => {
                after_key = Some(next);
            }
            _ => break,
        }
    }
    Ok(out)
}

/// Strip a logical `record.put` command id down to a receipt identity bound to
/// the exact canonical request payload (docs/STORAGE.md "Commands, queries and
/// idempotency"). Coordination snapshots embed fresh timestamps and recomputed
/// fields, so reusing a logical scope alone as the storage `command_id` makes
/// every legitimate retry a different request under the same receipt slot and
/// storage rejects it as `command_id was reused for a different request`.
/// Hashing the payload preserves replay for an identical request while giving
/// a recomputed request its own receipt.
fn content_addressed_record_put_command_id(
    owner: u64,
    logical_command_id: &str,
    payload: &Value,
) -> String {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner));
    envelope.insert("payload".to_owned(), payload.clone());
    let mut envelope = Value::Object(envelope);
    envelope.sort_all_objects();
    let digest = sha256_hex(&serde_json::to_vec(&envelope).unwrap_or_default());
    let candidate = format!("{logical_command_id}:{}", &digest[..16]);
    bounded_receipt_command_id(
        "record-put",
        owner,
        candidate,
        &[logical_command_id, &digest],
    )
}

pub(super) fn record_put(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    key: &str,
    value: Value,
    expected_version: Option<u64>,
    cmd_id: &str,
) -> Result<Value, String> {
    let mut payload = json!({
        "namespace": namespace,
        "key": key,
        "user_id": owner,
        "value": value,
    });
    if let Some(ver) = expected_version {
        payload["expected_version"] = json!(ver);
    }
    let command_id = content_addressed_record_put_command_id(owner, cmd_id, &payload);
    client
        .command("record.put", payload.as_object(), Some(&command_id), None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn record_delete(
    client: &StorageV2Client,
    owner: u64,
    namespace: &str,
    key: &str,
    expected_version: Option<u64>,
    cmd_id: &str,
) -> Result<Value, String> {
    let mut payload = json!({
        "namespace": namespace,
        "key": key,
        "user_id": owner,
    });
    if let Some(ver) = expected_version {
        payload["expected_version"] = json!(ver);
    }
    client
        .command("record.delete", payload.as_object(), Some(cmd_id), None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn project_dispatch_get(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    collection: &str,
    id: &str,
) -> Result<Value, String> {
    let payload = json!({
        "user_id": owner,
        "project_path": project_path,
        "collection": collection,
        "id": id,
    });
    client
        .query("project.dispatch.get", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn project_dispatch_list(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    collection: &str,
    prefix: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    project_dispatch_list_page(client, owner, project_path, collection, prefix, None, limit)
}

pub(super) fn project_dispatch_list_page(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    collection: &str,
    prefix: Option<&str>,
    after_key: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut payload = json!({
        "user_id": owner,
        "project_path": project_path,
        "collection": collection,
        "limit": limit.clamp(1, 64),
    });
    if let Some(p) = prefix.filter(|s| !s.is_empty()) {
        payload["prefix"] = json!(p);
    }
    if let Some(cursor) = after_key.filter(|s| !s.is_empty()) {
        payload["after_key"] = json!(cursor);
    }
    let raw = client
        .query("project.dispatch.list", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())?;
    Ok(match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("records"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    })
}

/// Paginated full scan of one `project.dispatch` collection (respecting the
/// storage authority's 64-row page bound without silently truncating).
pub(super) fn project_dispatch_list_all(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    collection: &str,
    prefix: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = project_dispatch_list_page(
            client,
            owner,
            project_path,
            collection,
            prefix,
            cursor.as_deref(),
            64,
        )?;
        let count = page.len();
        let last_key = page
            .last()
            .and_then(|row| row.get("key").or_else(|| row.get("id")))
            .and_then(Value::as_str)
            .map(str::to_owned);
        all.extend(page);
        if count < 64 {
            break;
        }
        match last_key {
            Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
            _ => break,
        }
    }
    Ok(all)
}

/// Paginated load of all document `value` objects in a `project.dispatch`
/// collection. Uses inline `value` when the storage backend returns it and
/// hydrates via `project.dispatch.get` when `project.dispatch.list` returns
/// index rows (`key` only).
pub(super) fn project_dispatch_load_collection_values(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    collection: &str,
    prefix: Option<&str>,
) -> Result<Vec<Value>, String> {
    let key_prefix = format!(
        "project_dispatch:{owner}:{}:{collection}:",
        sha256_hex(project_path.as_bytes())
    );
    let rows = project_dispatch_list_all(client, owner, project_path, collection, prefix)?;
    let mut docs = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(val) = row.get("value").filter(|v| v.is_object()) {
            docs.push(val.clone());
            continue;
        }
        let raw_key = row
            .get("key")
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let doc_id = raw_key
            .strip_prefix(&key_prefix)
            .or_else(|| raw_key.rsplit(':').next())
            .filter(|s| !s.is_empty());
        let Some(doc_id) = doc_id else {
            continue;
        };
        let doc = project_dispatch_get(client, owner, project_path, collection, doc_id)?;
        if let Some(val) = doc.get("value").filter(|v| v.is_object()) {
            docs.push(val.clone());
        }
    }
    Ok(docs)
}

pub(super) fn project_dispatch_projects(
    client: &StorageV2Client,
    owner: u64,
    limit: usize,
) -> Result<Vec<Value>, String> {
    project_dispatch_projects_page(client, owner, None, limit)
}

pub(super) fn project_dispatch_projects_page(
    client: &StorageV2Client,
    owner: u64,
    after_key: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>, String> {
    let mut payload = json!({
        "user_id": owner,
        "limit": limit.clamp(1, 64),
    });
    if let Some(cursor) = after_key.filter(|s| !s.is_empty()) {
        payload["after_key"] = json!(cursor);
    }
    let raw = client
        .query("project.dispatch.projects", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())?;
    Ok(match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("records"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    })
}

/// Paginated full scan of all `project.dispatch` project heads owned by `owner`.
pub(super) fn project_dispatch_projects_all(
    client: &StorageV2Client,
    owner: u64,
) -> Result<Vec<Value>, String> {
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = project_dispatch_projects_page(client, owner, cursor.as_deref(), 64)?;
        let count = page.len();
        let last_key = page
            .last()
            .and_then(|row| row.get("key").or_else(|| row.get("id")))
            .and_then(Value::as_str)
            .map(str::to_owned);
        all.extend(page);
        if count < 64 {
            break;
        }
        match last_key {
            Some(next) if cursor.as_deref() != Some(next.as_str()) => cursor = Some(next),
            _ => break,
        }
    }
    Ok(all)
}

pub(super) fn project_dispatch_commit(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    expected_revision: Option<u64>,
    head: Option<Value>,
    changes: Vec<Value>,
    cmd_id: Option<&str>,
) -> Result<Value, String> {
    let mut payload = Map::new();
    payload.insert("user_id".into(), json!(owner));
    payload.insert("project_path".into(), json!(project_path));
    payload.insert("changes".into(), Value::Array(changes));
    if let (Some(rev), Some(head_val)) = (expected_revision, head) {
        payload.insert("expected_revision".into(), json!(rev));
        payload.insert("head".into(), head_val);
    }
    client
        .command("project.dispatch.commit", Some(&payload), cmd_id, None)
        .map_err(|e| e.diagnostic())
}

pub(super) fn job_conversation_id(job: &Value) -> Option<&str> {
    job.get("conversationId")
        .or_else(|| job.get("conversation_id"))
        .or_else(|| job.pointer("/payload/conversationId"))
        .or_else(|| job.pointer("/payload/conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

pub(super) fn job_task_id(job: &Value) -> Option<&str> {
    tofu_turn_lifecycle::supervision::job_task_id(job)
}

pub(super) fn job_attempt_id(job: &Value) -> Option<String> {
    tofu_turn_lifecycle::supervision::job_attempt_id(job)
}

/// Query active conversation execution jobs via `worker_job.active.list` with
/// the required `task_kinds` parameter, propagating errors and optionally
/// filtering strictly to `conversationId == target_conv_id`.
pub(super) fn list_active_conversation_jobs(
    client: &StorageV2Client,
    owner: u64,
    conv_id_filter: Option<&str>,
) -> Result<Vec<Value>, String> {
    let payload = json!({
        "user_id": owner,
        "task_kinds": CONVERSATION_JOB_TASK_KINDS,
    });
    let raw = client
        .query("worker_job.active.list", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())?;
    let rows = match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("jobs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Value::Null => Vec::new(),
        other => {
            return Err(format!(
                "unexpected worker_job.active.list response shape: {other}"
            ));
        }
    };
    Ok(match conv_id_filter {
        Some(target) => rows
            .into_iter()
            .filter(|job| job_conversation_id(job) == Some(target))
            .collect(),
        None => rows,
    })
}

pub(super) fn read_conversation_doc(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    include_messages: bool,
) -> Result<Value, String> {
    let payload = json!({
        "conv_id": conv_id,
        "user_id": owner,
        "derive_messages": include_messages,
    });
    client
        .query("conversation.get", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())
}

fn read_conversation_doc_window(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    message_window: usize,
) -> Result<Value, String> {
    let payload = json!({
        "conv_id": conv_id,
        "user_id": owner,
        "derive_messages": true,
        "message_window": message_window.clamp(1, MAX_CONVERSATION_MESSAGE_WINDOW),
    });
    client
        .query("conversation.get", payload.as_object(), None, None)
        .map_err(|e| e.diagnostic())
}

/// Read only the newest `requested_window` derived messages of a conversation.
///
/// `conversation.get` with `derive_messages: true` and no `message_window`
/// hydrates the complete transcript, which the authority refuses as
/// `database_resource_exhausted` once a long history exceeds its response
/// bound. A positive `message_window` is the bounded tail contract, so on a
/// resource-bound refusal halve the window (never below one) and keep the
/// newest messages readable instead of failing the whole read.
pub(super) fn read_conversation_doc_tail_window(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    requested_window: usize,
) -> Result<Option<Value>, tofu_storage_client::StorageError> {
    let mut window = requested_window.clamp(1, MAX_CONVERSATION_MESSAGE_WINDOW);
    loop {
        let payload = json!({
            "conv_id": conv_id,
            "user_id": owner,
            "derive_messages": true,
            "message_window": window,
        });
        match client.query("conversation.get", payload.as_object(), None, None) {
            Ok(value) if value.is_null() => return Ok(None),
            Ok(value) => return Ok(Some(value)),
            Err(error) if error.code == "database_resource_exhausted" && window > 1 => {
                window = (window / 2).max(1);
            }
            Err(error) => return Err(error),
        }
    }
}

fn bounded_final_content(raw: &str) -> String {
    crate::engine::tool_output_budget::bound_summary_chars(raw, FINAL_ANSWER_SUMMARY_CHARS)
}

fn extract_assistant_content_from_messages(
    messages: &[Value],
    turn_id: Option<&str>,
    attempt_id: &str,
) -> Option<String> {
    let target_attempt = (!attempt_id.is_empty()).then_some(attempt_id);
    let mut matched_target = false;
    if target_attempt.is_some() || turn_id.is_some() {
        for msg in messages.iter().rev() {
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let msg_attempt = msg
                .get("_attemptId")
                .or_else(|| msg.get("attemptId"))
                .or_else(|| msg.get("attempt_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let msg_turn = msg
                .get("_turnId")
                .or_else(|| msg.get("turnId"))
                .or_else(|| msg.get("turn_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let matches_attempt = target_attempt.is_some_and(|aid| msg_attempt == Some(aid));
            let matches_turn = turn_id.is_some_and(|tid| {
                msg_turn == Some(tid)
                    && target_attempt.is_none_or(|aid| msg_attempt.is_none_or(|ma| ma == aid))
            });
            if matches_attempt || matches_turn {
                matched_target = true;
                if let Some(content) = msg
                    .get("content")
                    .and_then(Value::as_str)
                    .map(bounded_final_content)
                    .filter(|s| !s.is_empty())
                {
                    return Some(content);
                }
            }
        }
        if matched_target {
            return None;
        }
    }
    messages.iter().rev().find_map(|msg| {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        msg.get("content")
            .and_then(Value::as_str)
            .map(bounded_final_content)
            .filter(|s| !s.is_empty())
    })
}

/// Read the bounded final assistant reply for a completed worker attempt without
/// failing reconciliation on storage errors and without passing `include_messages`.
fn read_completed_attempt_final_content(
    client: &StorageV2Client,
    owner: u64,
    assignment_id: &str,
    conv_id: &str,
    turn_id: Option<&str>,
    attempt_id: &str,
) -> String {
    if conv_id.is_empty() {
        return String::new();
    }
    if let Some(tid) = turn_id.filter(|s| !s.is_empty()) {
        let payload = json!({
            "conversation_id": conv_id,
            "user_id": owner,
            "turn_id": tid,
            "include_projection": false,
            "content_preview_chars": FINAL_ANSWER_SUMMARY_CHARS,
        });
        match client.query("turn.get", payload.as_object(), None, None) {
            Ok(turn) if turn.is_object() => {
                let matches_attempt = attempt_id.is_empty()
                    || turn
                        .get("currentAttemptId")
                        .or_else(|| turn.get("current_attempt_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none_or(|cur| cur == attempt_id);
                if !matches_attempt {
                    return String::new();
                }
                let actor = turn.get("actor").and_then(Value::as_str).unwrap_or("");
                let kind = turn.get("kind").and_then(Value::as_str).unwrap_or("");
                let proj_role = turn
                    .pointer("/projection/role")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_assistant = actor == "assistant"
                    || kind == "reply"
                    || proj_role == "assistant"
                    || (actor.is_empty() && kind.is_empty() && proj_role.is_empty());
                if !is_assistant {
                    return String::new();
                }
                match turn.get("contentPreview") {
                    Some(Value::String(preview)) => return bounded_final_content(preview),
                    Some(Value::Null) => return String::new(),
                    _ => {
                        if let Some(content) =
                            turn.pointer("/projection/content").and_then(Value::as_str)
                        {
                            return bounded_final_content(content);
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                eprintln!(
                    "reconcile_orphaned_delegated_workers: turn.get failed reading final content assignment={assignment_id} conv={conv_id} turn={tid}: {}",
                    err.diagnostic()
                );
            }
        }
    }
    match read_conversation_doc_window(client, owner, conv_id, DEFAULT_CONVERSATION_TAIL_MESSAGES) {
        Ok(doc) if doc.is_object() => doc
            .get("messages")
            .and_then(Value::as_array)
            .and_then(|msgs| extract_assistant_content_from_messages(msgs, turn_id, attempt_id))
            .unwrap_or_default(),
        Ok(_) => String::new(),
        Err(err) => {
            eprintln!(
                "reconcile_orphaned_delegated_workers: conversation.get failed reading final content assignment={assignment_id} conv={conv_id}: {err}"
            );
            String::new()
        }
    }
}

fn conversation_settings(doc: &Value) -> Option<&Map<String, Value>> {
    doc.get("settings")
        .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
        .and_then(Value::as_object)
}

fn conversation_doc_id(doc: &Value) -> Option<&str> {
    doc.pointer("/metadata/id")
        .or_else(|| doc.get("id"))
        .or_else(|| doc.get("convId"))
        .or_else(|| doc.get("conversationId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// Resolve the Global Router relay destination for a Coordinator wake from the
/// live `project.coordination.binding.v1` record of the owner's router home.
/// Mirrors the front door's `coordinator_report_destination`: the router home
/// and Watchdog never relay to themselves, and an unavailable/rebound binding
/// yields no destination (the storage authority still resolves authoritatively).
fn wake_router_report_destination(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    target_doc: Option<&Value>,
    data_root: Option<&Path>,
) -> Option<tofu_contracts::coordinator_report::ReportScope> {
    let root = data_root?;
    let home = router_home_path(root, owner);
    let watchdog = watchdog_home_path(root, owner);
    let source_norm = normalize_project_path(project_path);
    if owner == 0 || source_norm.is_empty() || source_norm == home || source_norm == watchdog {
        return None;
    }
    let row = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    )
    .ok()?;
    let version = row
        .get("version")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)?;
    let binding = row.get("value")?;
    let router_conv = binding
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    if target_doc
        .and_then(conversation_doc_id)
        .is_some_and(|target| target == router_conv)
    {
        return None;
    }
    let destination = tofu_contracts::coordinator_report::ReportScope {
        owner,
        project_path: home,
        coordinator_id: router_conv.to_owned(),
        binding_revision: version,
    };
    if !destination.matches_binding(binding, version) {
        return None;
    }
    let router_doc = read_conversation_doc(client, owner, router_conv, false).ok()?;
    let settings = router_doc
        .get("settings")
        .or_else(|| router_doc.pointer("/metadata/settings"))?;
    destination
        .matches_conversation_settings(settings)
        .then_some(destination)
}

fn is_non_empty_setting(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Array(arr) => !arr.is_empty(),
        _ => true,
    }
}

/// Build the execution config for waking/steering a Coordinator or Router
/// conversation, preserving `preferredProviderId`, `modelRef`, `offeringId`,
/// `externalRuntime`, and `fallbackModel` while omitting empty/null values.
pub(super) fn build_wake_execution_config(
    client: &StorageV2Client,
    owner: u64,
    model: &str,
    role: &str,
    project_path: &str,
    target_doc: Option<&Value>,
    data_root: Option<&Path>,
) -> Map<String, Value> {
    let settings = target_doc.and_then(conversation_settings);
    let mut wake_cfg = Map::new();
    wake_cfg.insert("model".into(), json!(model));

    let fallback = settings
        .and_then(|s| {
            s.get("fallbackModel")
                .filter(|v| is_non_empty_setting(v))
                .or_else(|| s.get("fallback_model"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != model)
        .map(str::to_owned)
        .or_else(|| {
            let root = data_root?;
            let cfg_dir = if root.join("config").is_dir() {
                root.join("config")
            } else {
                root.to_path_buf()
            };
            let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
            let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
            (!fb.is_empty() && fb != model).then_some(fb)
        });
    if let Some(fb) = fallback {
        wake_cfg.insert("fallbackModel".into(), json!(fb));
    }

    if let Some(s) = settings {
        for (canonical, legacy) in [
            ("preferredProviderId", "preferred_provider_id"),
            ("offeringId", "offering_id"),
        ] {
            if let Some(val) = s
                .get(canonical)
                .filter(|v| is_non_empty_setting(v))
                .or_else(|| s.get(legacy))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                wake_cfg.insert(canonical.into(), json!(val));
            }
        }
        for (canonical, legacy) in [
            ("modelRef", "model_ref"),
            ("externalRuntime", "external_runtime"),
        ] {
            if let Some(val) = s
                .get(canonical)
                .filter(|v| is_non_empty_setting(v))
                .or_else(|| s.get(legacy).filter(|v| is_non_empty_setting(v)))
            {
                let normalized = match val {
                    Value::String(text) => json!(text.trim()),
                    other => other.clone(),
                };
                wake_cfg.insert(canonical.into(), normalized);
            }
        }
    }

    wake_cfg.insert("sessionRole".into(), json!(role));
    if !project_path.is_empty() {
        wake_cfg.insert("projectPath".into(), json!(project_path));
        wake_cfg.insert("workspace".into(), json!(project_path));
        if let Ok(binding_row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, project_path),
        ) {
            if let Some(rev) = binding_row.get("version").and_then(Value::as_u64) {
                wake_cfg.insert("coordinatorBindingRevision".into(), json!(rev));
            }
        }
        if let Some(destination) =
            wake_router_report_destination(client, owner, project_path, target_doc, data_root)
        {
            wake_cfg.insert(
                tofu_contracts::router_report_notice::ATTEMPT_DESTINATION.into(),
                json!(destination),
            );
        }
    }
    wake_cfg
}

/// Resolve a Worker's logical model under `docs/ROUTER.md` R5:
/// explicit role/tier Worker setting (`reviewerModel` / `fastWorkerModel` /
/// `workerModel`), else the lead's `modelOverride`, else its composer `model`,
/// else the Global Router's equivalent setting. Models cannot choose models.
pub(super) fn resolve_worker_model(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    role_label: &str,
    tier: &str,
    data_root: Option<&Path>,
) -> Option<String> {
    let extract = |doc: &Value, keys: &[&str]| -> Option<String> {
        let settings = doc
            .get("settings")
            .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
            .and_then(Value::as_object)?;
        for key in keys {
            if let Some(m) = settings
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_owned());
            }
        }
        None
    };
    let is_reviewer = role_label.eq_ignore_ascii_case("reviewer")
        || role_label.to_ascii_lowercase().contains("review");
    let is_fast = tier.eq_ignore_ascii_case("fast");
    let keys: &[&str] = if is_reviewer {
        &["reviewerModel", "workerModel", "modelOverride", "model"]
    } else if is_fast {
        &["fastWorkerModel", "workerModel", "modelOverride", "model"]
    } else {
        &["workerModel", "modelOverride", "model"]
    };
    if let Ok(doc) = read_conversation_doc(client, owner, parent_conv_id, false) {
        if let Some(m) = extract(&doc, keys) {
            return Some(m);
        }
    }
    if let Some(root) = data_root {
        let home = router_home_path(root, owner);
        if let Ok(row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_conv) = row["value"]["conversationId"].as_str() {
                if router_conv != parent_conv_id {
                    if let Ok(doc) = read_conversation_doc(client, owner, router_conv, false) {
                        if let Some(m) = extract(&doc, keys) {
                            return Some(m);
                        }
                    }
                }
            }
        }
    }
    None
}

pub(super) fn resolve_conversation_model(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    fallback_conv_id: Option<&str>,
    data_root: Option<&Path>,
) -> Option<String> {
    let extract = |doc: &Value, keys: &[&str]| -> Option<String> {
        let settings = doc
            .get("settings")
            .or_else(|| doc.get("metadata").and_then(|m| m.get("settings")))
            .and_then(Value::as_object)?;
        for key in keys {
            if let Some(m) = settings
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_owned());
            }
        }
        None
    };
    if let Ok(doc) = read_conversation_doc(client, owner, conv_id, false) {
        if let Some(m) = extract(&doc, &["model"]) {
            return Some(m);
        }
    }
    if let Some(parent) = fallback_conv_id {
        if let Ok(doc) = read_conversation_doc(client, owner, parent, false) {
            if let Some(m) = extract(&doc, &["workerModel", "model"]) {
                return Some(m);
            }
        }
    }
    if let Some(root) = data_root {
        let home = router_home_path(root, owner);
        if let Ok(row) = record_get(
            client,
            owner,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(owner, &home),
        ) {
            if let Some(router_conv) = row["value"]["conversationId"].as_str() {
                if let Ok(doc) = read_conversation_doc(client, owner, router_conv, false) {
                    if let Some(m) = extract(&doc, &["workerModel", "model"]) {
                        return Some(m);
                    }
                }
            }
        }
    }
    None
}

fn is_turn_in_progress_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("turn_in_progress")
        || lower.contains("active attempt")
        || lower.contains("lane is busy")
}

fn is_command_id_reused_error(err: &str) -> bool {
    err.contains("command_id was reused for a different request")
}

/// Derive a canonical `TurnOrigin` object for backend-injected nonhuman turns
/// so Lead/Watchdog/Worker wakes never fall back to missing origin (which the
/// UI previously rendered as an unattributed `Autopilot` user bubble).
pub(in crate::engine) fn canonical_nonhuman_origin(text: &str, queue_kind: &str) -> Value {
    let trimmed = text.trim_start();
    let initiator = if trimmed.starts_with("[Worker Settlement Notice") {
        "brain"
    } else if trimmed.starts_with("[Watchdog Stalled-Lead Resume]")
        || trimmed.starts_with("[Coordinator board revival]")
        || trimmed.starts_with("[Watchdog Scheduled Recheck]")
        || trimmed.starts_with("Scheduled Watchdog review:")
        || trimmed.starts_with("[Coordinator commitment due]")
        || trimmed.starts_with("[Restart outcome:")
        || trimmed.starts_with("[Quiet-hours release:")
        || trimmed.starts_with("Periodic Router Watchdog review")
    {
        "proactive"
    } else if trimmed.starts_with("[Watchdog Notice")
        || trimmed.starts_with("[Watchdog notice:")
        || trimmed.starts_with("[Watchdog fault signal:")
        || trimmed.starts_with("[Project report relay:")
        || trimmed.starts_with("[Coordinator report relay:")
        || trimmed.starts_with("[Project question relay:")
        || trimmed.starts_with("[Project message wake:")
        || trimmed.starts_with("[Conversation Watch Event:")
    {
        "peer"
    } else if queue_kind == "autopilot" {
        "autopilot"
    } else {
        "brain"
    };
    json!({
        "blockId": "origin",
        "initiator": initiator,
    })
}

/// Enqueue a live durable Turn + Worker job via `turn.create_pair`.
///
/// Always pairs `"dispatch_worker": true` with the contract's
/// `CONVERSATION_EXECUTOR_DISPATCH_MODE` (`turn.create_pair` refuses to
/// dispatch a Turn that states any other mode) and sets `"allowCreate": true`
/// on `conversation_defaults` when creating a new conversation.
#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    input_actor: &str,
    config: Map<String, Value>,
    conversation_defaults: Option<Value>,
    custom_input_projection: Option<Value>,
    require_new_conversation: bool,
    require_lane_idle: bool,
    cmd_id: &str,
) -> Result<Value, String> {
    let now_ms = now_unix_ms();
    let mut payload = Map::new();
    payload.insert("conversation_id".into(), json!(conv_id));
    payload.insert("user_id".into(), json!(owner));
    payload.insert("command_id".into(), json!(cmd_id));
    payload.insert("lane_id".into(), json!("main"));
    payload.insert("output_actor".into(), json!("assistant"));
    payload.insert("kind".into(), json!("reply"));
    payload.insert("input_actor".into(), json!(input_actor));
    payload.insert("input_kind".into(), json!("input"));
    payload.insert("dispatch_worker".into(), json!(true));
    payload.insert(
        "dispatch_mode".into(),
        json!(tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE),
    );
    payload.insert(
        "require_new_conversation".into(),
        json!(require_new_conversation),
    );
    payload.insert("require_lane_idle".into(), json!(require_lane_idle));
    payload.insert("reject_if_human_queued".into(), json!(false));

    let mut projection = match custom_input_projection {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    projection
        .entry("role".to_owned())
        .or_insert_with(|| json!("user"));
    projection
        .entry("content".to_owned())
        .or_insert_with(|| json!(text));
    projection
        .entry("timestamp".to_owned())
        .or_insert_with(|| json!(now_ms));
    projection
        .entry("_msgId".to_owned())
        .or_insert_with(|| json!(cmd_id));
    if input_actor != "human" && !projection.contains_key("origin") {
        projection.insert("origin".to_owned(), canonical_nonhuman_origin(text, ""));
    }
    payload.insert("input_projection".into(), Value::Object(projection));

    let defaults = match (conversation_defaults, require_new_conversation) {
        (Some(Value::Object(mut obj)), true) => {
            obj.insert("allowCreate".into(), json!(true));
            Some(Value::Object(obj))
        }
        (Some(v), _) => Some(v),
        (None, true) => Some(json!({"allowCreate": true})),
        (None, false) => None,
    };
    if let Some(defaults) = defaults {
        payload.insert("conversation_defaults".into(), defaults);
    }
    payload.insert("config".into(), Value::Object(config));
    client
        .command("turn.create_pair", Some(&payload), Some(cmd_id), None)
        .map_err(|e| e.diagnostic())
}

struct ActiveConversationAttempt {
    attempt_id: String,
    command_id: Option<String>,
}

/// The live Attempt occupying `conv_id`'s main lane. Candidate attempts come
/// from the visible active conversation job index, but each candidate's Turn
/// must authoritatively report `laneId == "main"`: a branch-lane attempt does
/// not make the main lane busy. Any failed identity read is an error so the
/// caller falls back to the original `turn.create_pair` contract path.
fn main_lane_active_attempt(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
) -> Result<Option<ActiveConversationAttempt>, String> {
    let jobs = list_active_conversation_jobs(client, owner, Some(conv_id))?;
    for job in &jobs {
        let Some(attempt_id) = job_attempt_id(job) else {
            continue;
        };
        let attempt = client
            .query(
                "turn.attempt.get",
                json!({"user_id": owner, "attempt_id": attempt_id.as_str()}).as_object(),
                None,
                None,
            )
            .map_err(|error| error.diagnostic())?;
        if !matches!(
            attempt.get("status").and_then(Value::as_str),
            Some("pending" | "running")
        ) {
            continue;
        }
        let turn_id = attempt
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|turn_id| !turn_id.is_empty())
            .ok_or_else(|| "active conversation attempt has no turnId".to_owned())?;
        let turn = client
            .query(
                "turn.get",
                json!({
                    "user_id": owner,
                    "conversation_id": conv_id,
                    "turn_id": turn_id,
                    "include_projection": false,
                    "content_preview_chars": 1,
                })
                .as_object(),
                None,
                None,
            )
            .map_err(|error| error.diagnostic())?;
        if turn.get("laneId").and_then(Value::as_str) != Some("main") {
            continue;
        }
        let command_id = attempt
            .get("commandId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Ok(Some(ActiveConversationAttempt {
            attempt_id,
            command_id,
        }));
    }
    Ok(None)
}

/// Whether `cmd_id` already owns a committed Attempt in `conv_id`, read
/// through the authority's attempt command index (`turn.attempt.get` accepts
/// `conversation_id` + `command_id`). A failed lookup is an error so callers
/// never shortcut past an unproven command identity.
fn conversation_command_committed(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    cmd_id: &str,
) -> Result<bool, String> {
    let attempt = client
        .query(
            "turn.attempt.get",
            json!({
                "user_id": owner,
                "conversation_id": conv_id,
                "command_id": cmd_id,
            })
            .as_object(),
            None,
            None,
        )
        .map_err(|error| error.diagnostic())?;
    Ok(attempt.is_object())
}

#[allow(clippy::too_many_arguments)]
fn steer_active_attempt(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    attempt_id: &str,
    text: &str,
    input_actor: &str,
    custom_input_projection: Option<&Value>,
    queue_kind: &str,
    cmd_id: &str,
) -> Option<Value> {
    let images = custom_input_projection
        .and_then(|projection| projection.get("images"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let steer_cmd = format!("{cmd_id}:steer");
    let steer_origin = custom_input_projection
        .and_then(|projection| projection.get("origin"))
        .filter(|value| value.is_object())
        .cloned()
        .or_else(|| (input_actor != "human").then(|| canonical_nonhuman_origin(text, queue_kind)));
    let mut author_obj = Map::new();
    author_obj.insert("actor".into(), json!(input_actor));
    author_obj.insert("text".into(), json!(text));
    if let Some(origin) = steer_origin {
        author_obj.insert("origin".into(), origin);
    }
    let steer_payload = json!({
        "conversation_id": conv_id,
        "user_id": owner,
        "attempt_id": attempt_id,
        "command_id": steer_cmd,
        "text": text,
        "images": images,
        "author": Value::Object(author_obj),
    });
    match client.command(
        "turn.steer.commit",
        steer_payload.as_object(),
        Some(&steer_cmd),
        None,
    ) {
        Ok(steered) => Some(json!({
            "delivery": "steered",
            "attempt_id": attempt_id,
            "steer": steered,
        })),
        Err(err) if is_command_id_reused_error(&err.diagnostic()) => Some(json!({
            "delivery": "steered",
            "attempt_id": attempt_id,
            "replayed": true,
        })),
        Err(_) => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn queue_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    input_actor: &str,
    config: Map<String, Value>,
    custom_input_projection: Option<Value>,
    queue_kind: &str,
    cmd_id: &str,
) -> Result<Value, String> {
    let now_ms = now_unix_ms();
    let valid_kind = match queue_kind {
        "real" | "goal_continuation" | "peer_msg" | "workflow_step" | "autopilot"
        | "background_receipt" => queue_kind,
        _ if input_actor == "human" => "real",
        _ => "peer_msg",
    };
    let priority = match valid_kind {
        "real" => tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN,
        "peer_msg" => tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE,
        "background_receipt" => tofu_contracts::turn_steer::QUEUE_PRIORITY_BACKGROUND_RECEIPT,
        _ => tofu_contracts::turn_steer::QUEUE_PRIORITY_CONTINUATION,
    };
    let queue_id = format!("q:{}", &sha256_hex(cmd_id.as_bytes())[..20]);
    let mut msg = Map::new();
    msg.insert("text".into(), json!(text));
    msg.insert("input_actor".into(), json!(input_actor));
    msg.insert("timestamp".into(), json!(now_ms));
    let queue_origin = custom_input_projection
        .as_ref()
        .and_then(|p| p.get("origin"))
        .filter(|v| v.is_object())
        .cloned()
        .or_else(|| (input_actor != "human").then(|| canonical_nonhuman_origin(text, valid_kind)));
    if let Some(ref origin) = queue_origin {
        msg.insert("origin".into(), origin.clone());
        msg.insert(
            "author".into(),
            json!({
                "actor": input_actor,
                "text": text,
                "origin": origin,
            }),
        );
    }
    if let Some(mut proj) = custom_input_projection {
        if let (Some(obj), Some(origin)) = (proj.as_object_mut(), queue_origin.as_ref()) {
            obj.entry("origin".to_owned())
                .or_insert_with(|| origin.clone());
        }
        msg.insert("_user_msg".into(), proj);
    }
    let queue_payload = json!({
        "conv_id": conv_id,
        "user_id": owner,
        "queue_id": queue_id,
        "kind": valid_kind,
        "priority": priority,
        "message": Value::Object(msg),
        "config": Value::Object(config),
        "created_at_ms": now_ms,
    });
    let queued = client
        .command(
            "queue.enqueue",
            queue_payload.as_object(),
            Some(&queue_id),
            None,
        )
        .map_err(|e| e.diagnostic())?;
    Ok(json!({
        "delivery": "queued",
        "queue_id": queue_id,
        "queue": queued,
    }))
}

/// Enqueue a live turn on `conv_id`, and if the target lane is busy
/// (`turn_in_progress`), NEVER drop the wake/message: either steer the active
/// attempt via `turn.steer.commit` (when `prefer_steer` is true) or enqueue
/// durably via `queue.enqueue` so settlement drains it cleanly.
#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_or_steer_live_turn(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    text: &str,
    input_actor: &str,
    config: Map<String, Value>,
    conversation_defaults: Option<Value>,
    custom_input_projection: Option<Value>,
    require_new_conversation: bool,
    prefer_steer: bool,
    queue_kind: &str,
    cmd_id: &str,
) -> Result<Value, String> {
    // A live main-lane Attempt for another command means `turn.create_pair`
    // can only refuse with `turn_in_progress`. Steer or queue from the
    // observed busy lane instead of issuing that guaranteed-refused write.
    // Never shortcut when this command already owns a committed Attempt (even
    // a settled one) or when the lane/command identity cannot be proven: both
    // fall through to `turn.create_pair` so its idempotent replay and conflict
    // contract stay authoritative.
    if let Ok(Some(active)) = main_lane_active_attempt(client, owner, conv_id) {
        let fresh_command = active.command_id.as_deref() != Some(cmd_id)
            && matches!(
                conversation_command_committed(client, owner, conv_id, cmd_id),
                Ok(false)
            );
        if fresh_command {
            if prefer_steer {
                if let Some(outcome) = steer_active_attempt(
                    client,
                    owner,
                    conv_id,
                    &active.attempt_id,
                    text,
                    input_actor,
                    custom_input_projection.as_ref(),
                    queue_kind,
                    cmd_id,
                ) {
                    return Ok(outcome);
                }
                // The active attempt may have just settled during the race window;
                // retry creating the live turn once before falling back to queue.
                match enqueue_live_turn(
                    client,
                    owner,
                    conv_id,
                    text,
                    input_actor,
                    config.clone(),
                    conversation_defaults.clone(),
                    custom_input_projection.clone(),
                    false,
                    true,
                    &format!("{cmd_id}:retry"),
                ) {
                    Ok(res) => {
                        return Ok(json!({
                            "delivery": "turn",
                            "turn": res.get("turn").cloned().unwrap_or(Value::Null),
                            "attempt": res.get("attempt").cloned().unwrap_or(Value::Null),
                            "raw": res,
                        }));
                    }
                    Err(err) if is_command_id_reused_error(&err) => {
                        return Ok(json!({
                            "delivery": "turn",
                            "replayed": true,
                        }));
                    }
                    Err(_) => {}
                }
            }
            return queue_live_turn(
                client,
                owner,
                conv_id,
                text,
                input_actor,
                config,
                custom_input_projection,
                queue_kind,
                cmd_id,
            );
        }
    }

    let first = enqueue_live_turn(
        client,
        owner,
        conv_id,
        text,
        input_actor,
        config.clone(),
        conversation_defaults.clone(),
        custom_input_projection.clone(),
        require_new_conversation,
        !require_new_conversation,
        cmd_id,
    );
    match first {
        Ok(res) => Ok(json!({
            "delivery": "turn",
            "turn": res.get("turn").cloned().unwrap_or(Value::Null),
            "attempt": res.get("attempt").cloned().unwrap_or(Value::Null),
            "raw": res,
        })),
        Err(err) if !is_turn_in_progress_error(&err) => Err(err),
        Err(_busy_err) => {
            if prefer_steer {
                if let Ok(Some(active)) = main_lane_active_attempt(client, owner, conv_id) {
                    if let Some(outcome) = steer_active_attempt(
                        client,
                        owner,
                        conv_id,
                        &active.attempt_id,
                        text,
                        input_actor,
                        custom_input_projection.as_ref(),
                        queue_kind,
                        cmd_id,
                    ) {
                        return Ok(outcome);
                    }
                    // The active attempt may have just settled during the race window;
                    // retry creating the live turn once before falling back to queue.
                    match enqueue_live_turn(
                        client,
                        owner,
                        conv_id,
                        text,
                        input_actor,
                        config.clone(),
                        conversation_defaults.clone(),
                        custom_input_projection.clone(),
                        false,
                        true,
                        &format!("{cmd_id}:retry"),
                    ) {
                        Ok(res) => {
                            return Ok(json!({
                                "delivery": "turn",
                                "turn": res.get("turn").cloned().unwrap_or(Value::Null),
                                "attempt": res.get("attempt").cloned().unwrap_or(Value::Null),
                                "raw": res,
                            }));
                        }
                        Err(err) if is_command_id_reused_error(&err) => {
                            return Ok(json!({
                                "delivery": "turn",
                                "replayed": true,
                            }));
                        }
                        Err(_) => {}
                    }
                }
            }
            queue_live_turn(
                client,
                owner,
                conv_id,
                text,
                input_actor,
                config,
                custom_input_projection,
                queue_kind,
                cmd_id,
            )
        }
    }
}

fn run_git_bounded(
    program: &str,
    dir: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(program);
    cmd.arg("-C").arg(dir).args(args);
    let cancel = CancelToken::new();
    let deadline = Some(std::time::Instant::now() + timeout);
    super::domain_cli::run_domain_command(&mut cmd, &cancel, deadline).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            format!("git timed out after {}ms", timeout.as_millis())
        } else {
            format!("git spawn failed: {e}")
        }
    })
}

fn git_output(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = run_git_bounded(
        "git",
        dir,
        args,
        super::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT,
    )?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

fn is_git_repo(dir: &Path) -> bool {
    git_output(dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|s| s.eq_ignore_ascii_case("true"))
}

/// `git merge-base --is-ancestor` as a tri-state: `true`/`false` for the
/// verdict, `Err` when git itself could not answer (that must never read as
/// "not an ancestor" and silently pass a verification).
fn git_is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> Result<bool, String> {
    let out = run_git_bounded(
        "git",
        dir,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        super::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT,
    )?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(format!(
                "git merge-base --is-ancestor {ancestor} {descendant} failed (exit {other:?}): \
                 {stderr}"
            ))
        }
    }
}

/// The `(project_path, branch)` a Coordinator asked to land, read off the
/// durable Worker assignment record. A missing field is an explicit error — the
/// accept path must never fall through to "accepted, nothing happened".
#[derive(Debug)]
struct LandTargets {
    project_path: String,
    branch: String,
}

fn land_targets(doc: &Value) -> Result<LandTargets, String> {
    let project_path = doc["project_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "assignment record has no `project_path`; nothing to land".to_owned())?;
    let branch = doc["branch"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("assignment record for {project_path} has no `branch`; nothing to land")
        })?;
    Ok(LandTargets {
        project_path: project_path.to_owned(),
        branch: branch.to_owned(),
    })
}

/// Canonical landing-queue owner for a Worker branch: the Worker conversation
/// that ran the assignment and recorded its checkpoint.
///
/// The authoritative assignment record stores `worker_conversation_id`;
/// records written before that field existed still resolve to the Worker
/// conversation derived from the assignment id, matching how
/// `delegate_project_work` creates Workers.
fn worker_landing_owner(doc: &Value, assignment_id: &str) -> String {
    let recorded = doc["worker_conversation_id"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    if !recorded.is_empty() {
        return recorded.to_owned();
    }
    if assignment_id.is_empty() {
        "worker-landing".to_owned()
    } else {
        tofu_contracts::worker_assignment::worker_conversation_id(assignment_id)
    }
}

/// What a land attempt actually did. `landed` is the only field callers may
/// treat as "the work is on the project branch or integration ref now".
#[derive(Debug)]
struct LandOutcome {
    landed: bool,
    /// `true` when the branch tip is already an ancestor of `HEAD` (or the integration tip).
    already_merged: bool,
    landed_sha: Option<String>,
    branch_tip: String,
    base: String,
    /// Why nothing was landed; `None` only when `landed`.
    reason: Option<String>,
    /// Human-readable note for the tool result (`Merged …` / `Landing skipped …`).
    note: String,
    /// `"canonical"` when canonical checkout advanced, `"integration_ref"` when
    /// landed onto Layer 1 `refs/heads/tofu/integration/<slug>`, or `"none"`.
    landed_tier: &'static str,
    integration_ref: Option<String>,
    canonical_synced: bool,
    canonical_overlap_paths: Vec<String>,
}

/// A land attempt that must surface as `is_error: true`.
#[derive(Debug)]
struct LandFailure {
    error: &'static str,
    detail: String,
    branch_tip: Option<String>,
    base: Option<String>,
}

/// True when a canonical checkout landing refusal/error is caused by dirty
/// local edits, target checkout write denial, stale CLI pin, or checkout lock
/// contention — conditions where Layer 1 zero-mutation integration-ref landing
/// succeeds cleanly without touching human working files.
fn should_fallback_to_integration_ref(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("local edits overlap")
        || lower.contains("cannot-write-target-checkout")
        || lower.contains("cannot_write_target_checkout")
        || lower.contains("tool-stale")
        || lower.contains("an interrupted landing is pending")
        || lower.contains("has local edits")
        || lower.contains("acquired local edits")
        || lower.contains("workspace busy")
        || lower.contains("landing changes a file into a directory")
}

fn fallback_land_to_integration_ref(
    project_path: &Path,
    branch: &str,
    env: &std::collections::HashMap<String, String>,
) -> Result<LandOutcome, LandFailure> {
    let receipt = tofu_project::git_landing_engine::land_to_integration_ref_with_env(
        project_path,
        branch,
        "",
        env,
    )
    .map_err(|err| LandFailure {
        error: "merge_failed",
        detail: format!("integration-ref landing failed for {branch}: {err}"),
        branch_tip: None,
        base: None,
    })?;
    let base = receipt["base"]
        .as_str()
        .or_else(|| receipt["canonicalHead"].as_str())
        .unwrap_or("")
        .to_owned();
    let branch_tip = receipt["branchTip"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let integration_ref = receipt["integrationRef"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let canonical_overlap_paths: Vec<String> = receipt["canonicalOverlapPaths"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let canonical_synced = receipt["canonicalSynced"].as_bool().unwrap_or(false);
    match receipt["status"].as_str() {
        Some("landed_integration") => {
            let merge_commit = receipt["mergeCommit"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| LandFailure {
                    error: "merged_head_unavailable",
                    detail: format!(
                        "integration-ref landing of {branch} succeeded without mergeCommit"
                    ),
                    branch_tip: branch_tip.clone(),
                    base: (!base.is_empty()).then_some(base.clone()),
                })?;
            let tip = branch_tip.unwrap_or_else(|| merge_commit.clone());
            let int_ref_label = integration_ref
                .as_deref()
                .unwrap_or("refs/heads/tofu/integration/main");
            let overlap_clause = if canonical_overlap_paths.is_empty() {
                String::new()
            } else {
                format!(
                    "; canonical checkout preserved with {} overlapping local edit(s): [{}]",
                    canonical_overlap_paths.len(),
                    canonical_overlap_paths.join(", ")
                )
            };
            Ok(LandOutcome {
                landed: true,
                already_merged: false,
                landed_sha: Some(merge_commit.clone()),
                branch_tip: tip,
                base,
                reason: None,
                note: format!(
                    "Merged {branch} onto integration ref {int_ref_label} (verified {merge_commit}, zero working-tree mutation{overlap_clause})"
                ),
                landed_tier: "integration_ref",
                integration_ref,
                canonical_synced,
                canonical_overlap_paths,
            })
        }
        Some("already-merged") => {
            let tip = branch_tip.unwrap_or_else(|| base.clone());
            let reason = receipt["reason"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("branch {branch} has no commits beyond base; nothing to land")
                });
            Ok(LandOutcome {
                landed: false,
                already_merged: true,
                landed_sha: None,
                branch_tip: tip,
                base: base.clone(),
                reason: Some(reason),
                note: format!(
                    "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                    project_path.display()
                ),
                landed_tier: if canonical_synced {
                    "canonical"
                } else {
                    "integration_ref"
                },
                integration_ref,
                canonical_synced,
                canonical_overlap_paths,
            })
        }
        Some("branch_tip_unavailable") => Err(LandFailure {
            error: "branch_tip_unavailable",
            detail: receipt["reason"]
                .as_str()
                .unwrap_or("branch tip unavailable")
                .to_owned(),
            branch_tip: None,
            base: (!base.is_empty()).then_some(base),
        }),
        _ => {
            let reason = receipt["reason"]
                .as_str()
                .unwrap_or("integration_landing_refused");
            let paths = receipt["paths"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let mut detail = format!("landing refused ({reason})");
            if !paths.is_empty() {
                detail.push_str(&format!(": [{paths}]"));
            }
            Err(LandFailure {
                error: "merge_failed",
                detail,
                branch_tip,
                base: (!base.is_empty()).then_some(base),
            })
        }
    }
}

/// Land a Worker branch into the canonical checkout in-process through the
/// unified transactional `tofu_project::git_landing_engine::queue::LandingQueue`
/// / `publication::land`, automatically falling back to Layer 1 zero-mutation
/// `land_to_integration_ref` (`refs/heads/tofu/integration/<slug>`) whenever
/// the canonical checkout has overlapping dirty local edits, target-write
/// denials, or a stale binary pin — so multi-wave autonomous work never stalls
/// on a dirty human checkout.
fn land_worker_branch(
    project_path: &Path,
    branch: &str,
    assignment_id: &str,
    owner: &str,
    user_id: i64,
) -> Result<LandOutcome, LandFailure> {
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();

    match tofu_project::git_landing_engine::queue::LandingQueue::open(project_path, env.clone()) {
        Ok(queue) => match queue.land_branch(branch, owner, user_id) {
            Ok(receipt) => {
                match interpret_landing_receipt(project_path, branch, receipt, "landing queue") {
                    Ok(outcome) => Ok(outcome),
                    Err(fail) if should_fallback_to_integration_ref(&fail.detail) => {
                        fallback_land_to_integration_ref(project_path, branch, &env)
                    }
                    Err(fail) => Err(fail),
                }
            }
            Err(err) => {
                let err_text = err.to_string();
                if should_fallback_to_integration_ref(&err_text) {
                    return fallback_land_to_integration_ref(project_path, branch, &env);
                }
                Err(LandFailure {
                    error: "merge_failed",
                    detail: err_text,
                    branch_tip: None,
                    base: None,
                })
            }
        },
        Err(open_err) => {
            let err_text = open_err.to_string();
            let detached = git_output(project_path, &["symbolic-ref", "--quiet", "HEAD"]).is_err();
            if detached {
                return land_worker_branch_detached(project_path, branch, assignment_id);
            }
            if should_fallback_to_integration_ref(&err_text) {
                return fallback_land_to_integration_ref(project_path, branch, &env);
            }
            if err_text.contains("different integration checkout") {
                let base = git_output(project_path, &["rev-parse", "HEAD"]).map_err(|err| {
                    LandFailure {
                        error: "base_head_unavailable",
                        detail: format!(
                            "cannot resolve HEAD in {} before landing {branch}: {err}",
                            project_path.display()
                        ),
                        branch_tip: None,
                        base: None,
                    }
                })?;
                let branch_tip = git_output(
                    project_path,
                    &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
                )
                .map_err(|err| LandFailure {
                    error: "branch_tip_unavailable",
                    detail: format!(
                        "cannot resolve branch tip {branch:?} in {}: {err}",
                        project_path.display()
                    ),
                    branch_tip: None,
                    base: Some(base.clone()),
                })?;
                if branch_tip == base
                    || git_is_ancestor(project_path, &branch_tip, "HEAD").map_err(|err| {
                        LandFailure {
                            error: "ancestor_check_failed",
                            detail: err,
                            branch_tip: Some(branch_tip.clone()),
                            base: Some(base.clone()),
                        }
                    })?
                {
                    return Ok(LandOutcome {
                        landed: false,
                        already_merged: true,
                        landed_sha: None,
                        reason: Some(format!(
                            "branch {branch} has no commits beyond base; nothing to land"
                        )),
                        note: format!(
                            "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                            project_path.display()
                        ),
                        branch_tip,
                        base,
                        landed_tier: "canonical",
                        integration_ref: None,
                        canonical_synced: true,
                        canonical_overlap_paths: Vec::new(),
                    });
                }
                match tofu_project::git_landing_engine::publication::land(
                    project_path,
                    branch,
                    &env,
                ) {
                    Ok(mut receipt) => {
                        if let Some(obj) = receipt.as_object_mut() {
                            obj.entry("base".to_owned()).or_insert_with(|| json!(base));
                            obj.entry("branch_tip".to_owned())
                                .or_insert_with(|| json!(branch_tip));
                        }
                        match interpret_landing_receipt(
                            project_path,
                            branch,
                            receipt,
                            "transactional publisher",
                        ) {
                            Ok(outcome) => return Ok(outcome),
                            Err(fail) if should_fallback_to_integration_ref(&fail.detail) => {
                                return fallback_land_to_integration_ref(
                                    project_path,
                                    branch,
                                    &env,
                                );
                            }
                            Err(fail) => return Err(fail),
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if should_fallback_to_integration_ref(&msg) {
                            return fallback_land_to_integration_ref(project_path, branch, &env);
                        }
                        return Err(LandFailure {
                            error: "merge_failed",
                            detail: msg,
                            branch_tip: Some(branch_tip),
                            base: Some(base),
                        });
                    }
                }
            }
            Err(LandFailure {
                error: "base_head_unavailable",
                detail: format!(
                    "cannot open landing queue in {} before landing {branch}: {err_text}",
                    project_path.display()
                ),
                branch_tip: None,
                base: None,
            })
        }
    }
}

fn interpret_landing_receipt(
    project_path: &Path,
    branch: &str,
    receipt: Value,
    source_label: &str,
) -> Result<LandOutcome, LandFailure> {
    let base = receipt["base"].as_str().unwrap_or("").to_owned();
    let branch_tip = receipt["branch_tip"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match receipt["status"].as_str() {
        Some("branch_tip_unavailable") => Err(LandFailure {
            error: "branch_tip_unavailable",
            detail: receipt["reason"]
                .as_str()
                .unwrap_or("branch tip unavailable")
                .to_owned(),
            branch_tip: None,
            base: (!base.is_empty()).then_some(base),
        }),
        Some("already-merged") => {
            let tip = branch_tip.unwrap_or_else(|| base.clone());
            let reason = receipt["reason"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!("branch {branch} has no commits beyond base; nothing to land")
                });
            Ok(LandOutcome {
                landed: false,
                already_merged: true,
                landed_sha: None,
                reason: Some(reason),
                note: format!(
                    "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                    project_path.display()
                ),
                branch_tip: tip,
                base,
                landed_tier: "canonical",
                integration_ref: None,
                canonical_synced: true,
                canonical_overlap_paths: Vec::new(),
            })
        }
        Some("landed" | "ok") => {
            let merged_head = receipt["commit"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .map(Ok)
                .unwrap_or_else(|| git_output(project_path, &["rev-parse", "HEAD"]))
                .map_err(|err| LandFailure {
                    error: "merged_head_unavailable",
                    detail: format!(
                        "landing of {branch} into {} succeeded but HEAD is unreadable: {err}",
                        project_path.display()
                    ),
                    branch_tip: branch_tip.clone(),
                    base: (!base.is_empty()).then_some(base.clone()),
                })?;
            let tip = branch_tip.unwrap_or_else(|| merged_head.clone());
            let verified =
                git_is_ancestor(project_path, &tip, "HEAD").map_err(|err| LandFailure {
                    error: "ancestor_check_failed",
                    detail: err,
                    branch_tip: Some(tip.clone()),
                    base: (!base.is_empty()).then_some(base.clone()),
                })?;
            if !verified || merged_head == base {
                return Err(LandFailure {
                    error: "merge_unverified",
                    detail: format!(
                        "landing of {branch} did not advance HEAD cleanly: branch tip \
                         {tip} is not an ancestor of HEAD {merged_head} (base {base})"
                    ),
                    branch_tip: Some(tip),
                    base: (!base.is_empty()).then_some(base),
                });
            }
            Ok(LandOutcome {
                landed: true,
                already_merged: false,
                landed_sha: Some(merged_head.clone()),
                branch_tip: tip,
                base,
                reason: None,
                note: format!(
                    "Merged {branch} into {} (verified {merged_head}, {source_label})",
                    project_path.display(),
                ),
                landed_tier: "canonical",
                integration_ref: None,
                canonical_synced: true,
                canonical_overlap_paths: Vec::new(),
            })
        }
        Some("refused") => {
            let reason = receipt["reason"].as_str().unwrap_or("landing_refused");
            let advice = receipt["advice"].as_str().unwrap_or("");
            let paths = receipt["paths"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let mut detail = format!("landing refused ({reason})");
            if !paths.is_empty() {
                detail.push_str(&format!(": [{paths}]"));
            }
            if !advice.is_empty() {
                detail.push_str(&format!(" — {advice}"));
            }
            Err(LandFailure {
                error: "merge_failed",
                detail,
                branch_tip,
                base: (!base.is_empty()).then_some(base),
            })
        }
        other => Err(LandFailure {
            error: "merge_failed",
            detail: format!(
                "unexpected landing publication status {:?}: {}",
                other, receipt
            ),
            branch_tip,
            base: (!base.is_empty()).then_some(base),
        }),
    }
}

fn land_worker_branch_detached(
    project_path: &Path,
    branch: &str,
    assignment_id: &str,
) -> Result<LandOutcome, LandFailure> {
    let base = git_output(project_path, &["rev-parse", "HEAD"]).map_err(|err| LandFailure {
        error: "base_head_unavailable",
        detail: format!(
            "cannot resolve HEAD in {} before landing {branch}: {err}",
            project_path.display()
        ),
        branch_tip: None,
        base: None,
    })?;
    let branch_tip = git_output(
        project_path,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )
    .map_err(|err| LandFailure {
        error: "branch_tip_unavailable",
        detail: format!(
            "cannot resolve branch tip {branch:?} in {}: {err}",
            project_path.display()
        ),
        branch_tip: None,
        base: Some(base.clone()),
    })?;
    if branch_tip == base
        || git_is_ancestor(project_path, &branch_tip, "HEAD").map_err(|err| LandFailure {
            error: "ancestor_check_failed",
            detail: err,
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        })?
    {
        return Ok(LandOutcome {
            landed: false,
            already_merged: true,
            landed_sha: None,
            reason: Some(format!(
                "branch {branch} has no commits beyond base; nothing to land"
            )),
            note: format!(
                "Landing skipped: {branch} has no commits beyond base ({base}); nothing to merge into {}",
                project_path.display()
            ),
            branch_tip,
            base,
            landed_tier: "canonical",
            integration_ref: None,
            canonical_synced: true,
            canonical_overlap_paths: Vec::new(),
        });
    }
    git_output(
        project_path,
        &[
            "merge",
            "--no-ff",
            branch,
            "-m",
            &format!("Merge worker assignment {assignment_id} ({branch})"),
        ],
    )
    .map_err(|err| {
        let _ = git_output(project_path, &["merge", "--abort"]);
        LandFailure {
            error: "merge_failed",
            detail: err,
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        }
    })?;
    let merged_head =
        git_output(project_path, &["rev-parse", "HEAD"]).map_err(|err| LandFailure {
            error: "merged_head_unavailable",
            detail: format!(
                "merge of {branch} into {} succeeded but HEAD is unreadable: {err}",
                project_path.display()
            ),
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        })?;
    let verified =
        git_is_ancestor(project_path, &branch_tip, "HEAD").map_err(|err| LandFailure {
            error: "ancestor_check_failed",
            detail: err,
            branch_tip: Some(branch_tip.clone()),
            base: Some(base.clone()),
        })?;
    if !verified || merged_head == base {
        return Err(LandFailure {
            error: "merge_unverified",
            detail: format!(
                "git merge of {branch} exited 0 but the landing is not verifiable: branch tip \
                 {branch_tip} is not an ancestor of HEAD {merged_head} (base {base})"
            ),
            branch_tip: Some(branch_tip),
            base: Some(base),
        });
    }
    Ok(LandOutcome {
        landed: true,
        already_merged: false,
        landed_sha: Some(merged_head.clone()),
        branch_tip,
        base,
        reason: None,
        note: format!(
            "Merged {branch} into {} (verified {merged_head}, detached HEAD)",
            project_path.display()
        ),
        landed_tier: "canonical",
        integration_ref: None,
        canonical_synced: true,
        canonical_overlap_paths: Vec::new(),
    })
}

/// List uncommitted tracked/untracked paths inside a worker worktree.
fn worktree_dirty_paths(workspace: &Path) -> Vec<String> {
    if !workspace.is_dir() || !is_git_repo(workspace) {
        return Vec::new();
    }
    git_output(workspace, &["status", "--porcelain"])
        .map(|out| {
            out.lines()
                .map(str::trim_end)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Returns `true` only for managed isolated worker worktrees under
/// `.../worktrees/asgn-*`, `<parent>/.tofu-worktrees/<repo_hash>/asgn-*`,
/// `$TOFU_WORKTREE_ROOT/<repo_hash>/asgn-*`, or `tofu-worktrees-<uid>/asgn-*`
/// so cleanup can NEVER delete a canonical checkout.
fn is_managed_worker_worktree(project_path: &Path, workspace: &Path) -> bool {
    let norm_proj = normalize_project_path(&project_path.to_string_lossy());
    let norm_ws = normalize_project_path(&workspace.to_string_lossy());
    if norm_ws.is_empty() || norm_ws == norm_proj {
        return false;
    }
    let Some(name) = workspace.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(parent) = workspace.parent() else {
        return false;
    };
    let Some(parent_name) = parent.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if !name.starts_with("asgn-") {
        return false;
    }
    if parent_name == "worktrees" || parent_name == ".tofu-worktrees" {
        return true;
    }
    if parent
        .parent()
        .and_then(|gp| gp.file_name())
        .and_then(|s| s.to_str())
        == Some(".tofu-worktrees")
    {
        return true;
    }
    if let Ok(raw_root) = std::env::var("TOFU_WORKTREE_ROOT") {
        let trimmed = raw_root.trim();
        if !trimmed.is_empty() {
            let root = std::fs::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
            let ws_real =
                std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            if ws_real.starts_with(&root) {
                return true;
            }
        }
    }
    #[cfg(unix)]
    {
        parent_name
            .strip_prefix("tofu-worktrees-")
            .is_some_and(|raw_uid| {
                current_unix_uid(&std::env::temp_dir()).is_ok_and(|uid| raw_uid == uid.to_string())
            })
    }
    #[cfg(not(unix))]
    {
        parent_name == "tofu-worktrees"
    }
}

/// Safely reclaim a clean managed worker worktree (and optionally delete its
/// merged `worker/asgn-*` branch with safe `git branch -d`, or force-delete an
/// unused rollback branch). Never deletes a worktree that still has uncommitted
/// edits unless `force_rollback` is true (failed spawn before any worker ran).
///
/// Uses an atomic sibling rename + narrow `git_lanes_engine::repo_admin_lock`
/// around `worktree prune` & `branch -d/-D` so recursive directory removal runs
/// completely unlocked without blocking concurrent worker creation.
fn cleanup_managed_worker_worktree(
    project_path: &Path,
    workspace: &Path,
    branch: Option<&str>,
    delete_merged_branch: bool,
    force_rollback: bool,
) -> Value {
    if !is_managed_worker_worktree(project_path, workspace) {
        return json!({"cleaned": false, "reason": "not_managed_worktree"});
    }
    if !workspace.exists() {
        return json!({"cleaned": false, "reason": "already_absent"});
    }
    if !force_rollback {
        let Ok(raw_status) = git_output(
            workspace,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        ) else {
            return json!({
                "cleaned": false,
                "reason": "status_probe_failed",
            });
        };
        if !raw_status.is_empty() {
            let dirty_count = worktree_dirty_paths(workspace).len();
            return json!({
                "cleaned": false,
                "reason": "dirty_worktree_retained",
                "dirty_count": dirty_count,
            });
        }
    }
    let repo_lock = worktree_repo_lock(project_path);
    let staged_dir = workspace.parent().and_then(|parent| {
        let name = workspace.file_name()?.to_str()?;
        let staged = parent.join(format!(".removing-{name}-{}", now_unix_ms()));
        std::fs::rename(workspace, &staged).ok().map(|()| staged)
    });
    let (removed, branch_deleted) = if let Some(ref staged) = staged_dir {
        let mut branch_deleted = false;
        {
            let _guard = repo_lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = git_output(project_path, &["worktree", "prune"]);
            if let Some(b) = branch.filter(|b| b.starts_with("worker/asgn-")) {
                if force_rollback {
                    branch_deleted = git_output(project_path, &["branch", "-D", b]).is_ok();
                } else if delete_merged_branch {
                    branch_deleted = git_output(project_path, &["branch", "-d", b]).is_ok();
                }
            }
        }
        let _ = std::fs::remove_dir_all(staged);
        (true, branch_deleted)
    } else {
        let _guard = repo_lock.lock().unwrap_or_else(|e| e.into_inner());
        let ws_str = workspace.to_string_lossy().into_owned();
        let mut rm_args = vec!["worktree", "remove"];
        if force_rollback {
            rm_args.push("--force");
        }
        rm_args.push(&ws_str);
        let removed = git_output(project_path, &rm_args).is_ok();
        let _ = git_output(project_path, &["worktree", "prune"]);
        let mut branch_deleted = false;
        if removed {
            if let Some(b) = branch.filter(|b| b.starts_with("worker/asgn-")) {
                if force_rollback {
                    branch_deleted = git_output(project_path, &["branch", "-D", b]).is_ok();
                } else if delete_merged_branch {
                    // Safe `-d`: git itself refuses unless `b` is merged into HEAD.
                    branch_deleted = git_output(project_path, &["branch", "-d", b]).is_ok();
                }
            }
        }
        (removed, branch_deleted)
    };
    json!({
        "cleaned": removed,
        "branch_deleted": branch_deleted,
    })
}

/// Fail-closed check: returns `Ok(true)` only when the worker worktree's `HEAD`
/// (and `branch`, if it still resolves to a commit) are strictly ancestors of
/// `project_path`'s `HEAD`. Any Git probe error or unmerged commit returns
/// `Err` / `Ok(false)` so work is never discarded.
fn worker_worktree_is_merged_into_head(
    project_path: &Path,
    workspace: &Path,
    branch: Option<&str>,
) -> Result<bool, &'static str> {
    if !is_git_repo(project_path) || !is_git_repo(workspace) {
        return Err("not_a_git_repo");
    }
    let wt_head = git_output(workspace, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|_| "ancestry_probe_failed")?;
    if !git_is_ancestor(project_path, &wt_head, "HEAD").map_err(|_| "ancestry_probe_failed")? {
        return Ok(false);
    }
    if let Some(b) = branch.filter(|b| !b.trim().is_empty()) {
        if let Ok(branch_tip) = git_output(
            project_path,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{b}^{{commit}}"),
            ],
        ) {
            if !git_is_ancestor(project_path, &branch_tip, "HEAD")
                .map_err(|_| "ancestry_probe_failed")?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Clean up a settled managed worker worktree strictly when it is clean AND
/// fully merged into `project_path`'s `HEAD` (zero unmerged commits).
fn cleanup_settled_worker_worktree_if_merged(
    project_path: &Path,
    workspace: &Path,
    branch: Option<&str>,
    delete_merged_branch: bool,
) -> Value {
    if !is_managed_worker_worktree(project_path, workspace) {
        return json!({"cleaned": false, "reason": "not_managed_worktree"});
    }
    if !workspace.exists() {
        return json!({"cleaned": false, "reason": "already_absent"});
    }
    match worker_worktree_is_merged_into_head(project_path, workspace, branch) {
        Ok(true) => cleanup_managed_worker_worktree(
            project_path,
            workspace,
            branch,
            delete_merged_branch,
            false,
        ),
        Ok(false) => json!({"cleaned": false, "reason": "unmerged_commits_retained"}),
        Err(reason) => json!({"cleaned": false, "reason": reason}),
    }
}

fn worktree_repo_lock(project_path: &Path) -> Arc<Mutex<()>> {
    tofu_project::git_lanes_engine::repo_admin_lock(project_path)
}

#[cfg(unix)]
fn current_unix_uid(temp_dir: &Path) -> std::io::Result<u32> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return Ok(meta.uid());
    }
    let probe = super::domain_cli::create_private_temp_dir_in(temp_dir, "tofu-uid-")?;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(probe.path())?;
    Ok(dir.metadata()?.uid())
}

#[cfg(unix)]
fn ensure_private_worktree_fallback_dir(
    temp_dir: &Path,
    expected_uid: u32,
) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};

    let path = temp_dir.join(format!("tofu-worktrees-{expected_uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "worktree fallback path is not a directory",
        ));
    }
    if meta.uid() != expected_uid || (meta.mode() & 0o077) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "worktree fallback directory {} must be owned by uid {expected_uid} with private mode 0700 (found uid {}, mode {:04o})",
                path.display(),
                meta.uid(),
                meta.mode() & 0o7777
            ),
        ));
    }
    Ok(path)
}

fn prepare_worktree_fallback_parent() -> std::io::Result<PathBuf> {
    let temp_dir = std::env::temp_dir();
    #[cfg(unix)]
    {
        let uid = current_unix_uid(&temp_dir)?;
        ensure_private_worktree_fallback_dir(&temp_dir, uid)
    }
    #[cfg(not(unix))]
    {
        let path = temp_dir.join("tofu-worktrees");
        match std::fs::DirBuilder::new().create(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "worktree fallback path is not a directory",
            ));
        }
        Ok(path)
    }
}

fn managed_worktree_base_dir(
    project_path: &Path,
    data_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let canon_repo =
        std::fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    let repo_hash = {
        let norm = normalize_project_path(&canon_repo.to_string_lossy());
        let hex = sha256_hex(norm.as_bytes());
        hex[..16.min(hex.len())].to_owned()
    };

    if let Some(root) = data_root {
        let canon_data = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if canon_data.starts_with(&canon_repo) {
            // `data_root` lives inside `canonical_repo` (e.g. `<repo>/data`):
            // place managed worktrees outside the repo root so Cargo/git/ripgrep
            // scans inside the canonical checkout never recurse into worktrees.
            let external_base = match std::env::var("TOFU_WORKTREE_ROOT") {
                Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw.trim()),
                _ => match canon_repo.parent() {
                    Some(parent) => parent.join(".tofu-worktrees"),
                    None => prepare_worktree_fallback_parent().map_err(|err| {
                        format!("Cannot create private fallback worktree directory: {err}")
                    })?,
                },
            };
            return Ok(external_base.join(repo_hash));
        }
        return Ok(root.join("worktrees"));
    }

    if let Ok(raw) = std::env::var("TOFU_WORKTREE_ROOT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join(repo_hash));
        }
    }
    prepare_worktree_fallback_parent()
        .map_err(|err| format!("Cannot create private fallback worktree directory: {err}"))
}

fn prepare_worker_workspace_from_ref(
    project_path: &Path,
    data_root: Option<&Path>,
    assignment_id: &str,
    use_worktree: bool,
    read_only: bool,
    base_ref: Option<&str>,
) -> Result<(PathBuf, Option<String>, Option<String>), String> {
    if !use_worktree || !is_git_repo(project_path) {
        return Ok((project_path.to_path_buf(), None, None));
    }
    let worktree_parent = match managed_worktree_base_dir(project_path, data_root) {
        Ok(dir) => {
            if let Err(err) = std::fs::create_dir_all(&dir) {
                if !read_only {
                    return Err(format!(
                        "Cannot create worktree directory {} for writable worker {assignment_id}: {err}",
                        dir.display()
                    ));
                }
                return Ok((project_path.to_path_buf(), None, None));
            }
            dir
        }
        Err(err) => {
            if !read_only {
                return Err(format!(
                    "Cannot resolve worktree directory for writable worker {assignment_id}: {err}"
                ));
            }
            return Ok((project_path.to_path_buf(), None, None));
        }
    };
    let worktree_dir = worktree_parent.join(assignment_id);
    let branch = format!("worker/{assignment_id}");
    // When no explicit prerequisite base_ref is given, check whether the Layer 1
    // integration ref is strictly ahead of canonical HEAD so multi-wave workers
    // stack onto verified landed work even while the canonical checkout is dirty.
    let integration_ahead_tip = if base_ref.is_none_or(|s| s.trim().is_empty()) {
        tofu_project::git_landing_engine::default_integration_ref_name(project_path)
            .ok()
            .and_then(|int_ref| {
                let int_sha = git_output(
                    project_path,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{int_ref}^{{commit}}"),
                    ],
                )
                .ok()?;
                let head_sha = git_output(project_path, &["rev-parse", "HEAD"]).ok()?;
                if int_sha != head_sha
                    && git_is_ancestor(project_path, &head_sha, &int_sha).unwrap_or(false)
                {
                    Some(int_sha)
                } else {
                    None
                }
            })
    } else {
        None
    };
    let target_ref = base_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(integration_ahead_tip.as_deref())
        .unwrap_or("HEAD");

    // Pin the immutable starting commit before contending for registration.
    let base_sha =
        match git_output(project_path, &["rev-parse", "--verify", target_ref]).or_else(|err| {
            if target_ref == "HEAD" {
                Err(err)
            } else {
                git_output(project_path, &["rev-parse", "HEAD"])
            }
        }) {
            Ok(sha) => sha,
            Err(err) => {
                if !read_only {
                    return Err(format!(
                        "Cannot create isolated git worktree for writable worker {assignment_id} \
                         (failed to resolve HEAD in {}): {err}",
                        project_path.display()
                    ));
                }
                return Ok((project_path.to_path_buf(), None, None));
            }
        };
    {
        let repo_lock = worktree_repo_lock(project_path);
        let _guard = repo_lock.lock().unwrap_or_else(|p| p.into_inner());
        if worktree_dir.exists() {
            return Ok((worktree_dir, Some(branch), Some(base_sha)));
        }
        let wt_str = worktree_dir.to_string_lossy().into_owned();
        if let Err(err) = git_output(
            project_path,
            &[
                "worktree",
                "add",
                "--no-checkout",
                &wt_str,
                "-b",
                &branch,
                &base_sha,
            ],
        ) {
            if !read_only {
                return Err(format!(
                    "Failed to create isolated git worktree `{wt_str}` (branch `{branch}`) for \
                     writable worker {assignment_id}; refusing to mutate canonical checkout `{}`: {err}",
                    project_path.display()
                ));
            }
            return Ok((project_path.to_path_buf(), None, Some(base_sha)));
        }
    }

    if let Err(err) = git_output(&worktree_dir, &["checkout", "--force", "HEAD"]) {
        let _ = cleanup_managed_worker_worktree(
            project_path,
            &worktree_dir,
            Some(&branch),
            false,
            true,
        );
        if !read_only {
            return Err(format!(
                "Failed checking out isolated git worktree `{}` (branch `{branch}`): {err}",
                worktree_dir.display()
            ));
        }
        return Ok((project_path.to_path_buf(), None, Some(base_sha)));
    }
    // Bridge ignored dependency directories (`node_modules`, `.venv`, `.pnpm-store`)
    // via the single shared `tofu-project` helper so worker worktrees stay hot.
    tofu_project::git_lanes_engine::bridge_worktree_dependencies(project_path, &worktree_dir);
    Ok((worktree_dir, Some(branch), Some(base_sha)))
}

pub(super) struct CoordinationContext<'a> {
    pub storage: &'a StorageToolContext<'a>,
    pub workspace: &'a Path,
    pub data_root: Option<&'a Path>,
    pub role: SessionRole,
    pub registry: Option<&'a ActiveTurnRegistry>,
    pub human_gates: Option<&'a PendingHumanGateRegistry>,
    pub bound_project_path: Option<&'a str>,
    pub channel_outbox_wake: Option<&'a ChannelOutboxWake>,
}

impl CoordinationContext<'_> {
    /// Who is calling this tool: the coordinator conversation, its Turn and the
    /// tool name. The runtime already knows all three, so a caller never passes
    /// them — every state-changing tool records them instead of trusting prose.
    pub(super) fn actor(&self, tool: &str) -> CancelActor {
        CancelActor::new(self.storage.conversation_id, self.storage.turn_id, tool)
    }
}

pub(super) fn effective_project_path(cc: &CoordinationContext<'_>, args: &Value) -> String {
    args.get("project_path")
        .or_else(|| args.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cc.bound_project_path
                .map(normalize_project_path)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| normalize_project_path(&cc.workspace.to_string_lossy()))
}

/// `delegate_project_work`: create an isolated Worker conversation + durable
/// assignment + live `worker_job` that executes with full coding tools and
/// wakes the calling Coordinator on settlement.
pub(super) fn tool_delegate_project_work(
    cc: &CoordinationContext<'_>,
    args: &Value,
    _cancel: &CancelToken,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role == SessionRole::Watchdog || cc.role == SessionRole::TaskWorkerL2 {
        return ToolRun::RefusedBeforeEntry {
            reason: format!("{:?} is not permitted to delegate project work", cc.role),
        };
    }
    // Surface an explicit diagnostic if the owner explicitly disabled
    // `delegate_project_work` on this conversation or revoked `assign` on the
    // persisted project binding policy.
    if let Ok(conv_doc) = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    ) {
        let disabled = conv_doc
            .get("settings")
            .or_else(|| conv_doc.pointer("/metadata/settings"))
            .and_then(|s| s.get("disabledTools").or_else(|| s.get("disabled_tools")))
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|name| name == "delegate_project_work")
            });
        if disabled {
            return ToolRun::RefusedBeforeEntry {
                reason: "Owner explicitly disabled `delegate_project_work` in this conversation's `disabledTools` setting; re-enable it in conversation settings to dispatch Workers.".into(),
            };
        }
    }
    let Some(objective) = args
        .get("objective")
        .or_else(|| args.get("brief"))
        .or_else(|| args.get("instruction"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: delegate_project_work requires a non-empty `objective`".into(),
            is_error: true,
        };
    };

    let project_path = effective_project_path(cc, args);
    let project_dir = PathBuf::from(&project_path);
    if !project_dir.is_dir() {
        if let Some(root) = cc.data_root {
            if project_dir.starts_with(root) {
                let _ = std::fs::create_dir_all(&project_dir);
            }
        }
    }
    if !project_dir.is_dir() {
        return ToolRun::Finished {
            output: format!(
                "Error: project_path does not exist or is not a directory: {project_path}"
            ),
            is_error: true,
        };
    }

    let idempotency = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let seed = match idempotency {
        Some(key) => format!(
            "assign:{}:{}:{key}",
            cc.storage.owner_user_id, cc.storage.conversation_id
        ),
        None => format!(
            "assign:{}:{}:{}:{}",
            cc.storage.owner_user_id,
            cc.storage.conversation_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    };
    let assignment_id = short_id("asgn", &seed);
    let assignment_key = worker_assignment_key(cc.storage.owner_user_id, &assignment_id);
    let worker_conv_id = tofu_contracts::worker_assignment::worker_conversation_id(&assignment_id);

    // Idempotency replay check: if this exact assignment already exists, return it.
    if idempotency.is_some() {
        if let Ok(Some((_, existing_val, _))) =
            find_assignment(cc.storage.client, cc.storage.owner_user_id, &assignment_id)
        {
            let mut replay = json!({
                "ok": true,
                "replayed": true,
                "assignment": existing_val,
            });
            if let Some(loop_id) = existing_val
                .get("review_loop_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                replay["review_loop_id"] = json!(loop_id);
            }
            return ToolRun::Finished {
                output: replay.to_string(),
                is_error: false,
            };
        }
    }

    // Validate optional independent review loop spec before creating any
    // worktree or Worker so malformed review configs fail cleanly before entry.
    let review_spec = match args.get("review").filter(|v| !v.is_null()) {
        Some(raw_review) => match validate_review_config(raw_review) {
            Ok(validated) => Some(validated),
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error: {err}"),
                    is_error: true,
                };
            }
        },
        None => None,
    };
    let review_loop_id = review_spec
        .as_ref()
        .map(|_| tofu_turn_lifecycle::review_loops::loop_id_for(&seed));

    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let snippet: String = objective.chars().take(60).collect();
            format!("Worker: {snippet}")
        });
    let role_label = args
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("implementer");
    let tier = args
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or("standard");
    let read_only = args
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let use_worktree = args
        .get("use_worktree")
        .and_then(Value::as_bool)
        .unwrap_or(!read_only);

    // Parse optional `dependencies` (prerequisite assignment IDs) and `board_task_keys`.
    let dependencies: Vec<String> = {
        let mut seen = HashSet::new();
        let mut deps = Vec::new();
        if let Some(arr) = args.get("dependencies").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if seen.insert(s.to_owned()) {
                        deps.push(s.to_owned());
                    }
                }
            }
        }
        deps
    };
    let board_task_keys: Vec<String> = args
        .get("board_task_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let mut pending_deps: Vec<String> = Vec::new();
    let mut completed_prereq_docs: Vec<Value> = Vec::new();
    for dep_id in &dependencies {
        if dep_id == &assignment_id {
            return ToolRun::Finished {
                output: format!(
                    "Error: delegate_project_work cannot depend on itself ({assignment_id})"
                ),
                is_error: true,
            };
        }
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, dep_id) {
            Ok(Some((_, dep_doc, _))) => {
                let st = dep_doc["status"].as_str().unwrap_or("");
                match st {
                    "completed" => completed_prereq_docs.push(dep_doc),
                    "failed" | "cancelled" | "blocked" => {
                        return ToolRun::Finished {
                            output: format!(
                                "Error: prerequisite assignment `{dep_id}` is already `{st}`; cannot schedule dependent worker"
                            ),
                            is_error: true,
                        };
                    }
                    _ => pending_deps.push(dep_id.clone()),
                }
            }
            Ok(None) => {
                return ToolRun::Finished {
                    output: format!(
                        "Error: prerequisite assignment `{dep_id}` in `dependencies` was not found"
                    ),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error resolving prerequisite assignment `{dep_id}`: {err}"),
                    is_error: true,
                };
            }
        }
    }

    let explicit_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let work_class = args
        .get("work_class")
        .and_then(Value::as_str)
        .and_then(tofu_resource_fabric::supply::WorkClass::parse);
    let resource_hints: Vec<String> = args
        .get("resource_hints")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(16)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let now_ms = now_unix_ms() as i64;
    let charter = super::resource_brief::load_effective_charter(
        cc.storage.client,
        cc.storage.owner_user_id,
        Some(&project_path),
        now_ms,
    );

    // Per docs/ROUTER.md R5 ("Models cannot choose models"): native Workers
    // ALWAYS inherit the owner's configured Worker model (`reviewerModel` /
    // `fastWorkerModel` / `workerModel` -> `modelOverride` -> `model`), never
    // a model-supplied `args["model"]` override. (`explicit_model` is used only
    // when selecting an admitted OpenCode ACP catalog model below.)
    let effective_tier = match work_class {
        Some(tofu_resource_fabric::supply::WorkClass::BulkFree) => "fast",
        _ => tier,
    };
    let effective_role_label = match work_class {
        Some(tofu_resource_fabric::supply::WorkClass::IndependentReview) => "reviewer",
        _ => role_label,
    };
    let native_fallback_model = resolve_worker_model(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        effective_role_label,
        effective_tier,
        cc.data_root,
    )
    .unwrap_or_else(|| "default".to_owned());
    let mut worker_model = native_fallback_model.clone();

    // External CLI worker pool:
    // - Explicit `runtime` arg (or `settings.workerRuntime`) resolves through the
    //   single `tofu_agent_runtime::registry` (supporting `opencode_acp`, `acp`
    //   for Antigravity, `codex_app_server`, `claude_code`, `command_code_acp`,
    //   `qwen_acp`, `kiro_acp`, `copilot_acp`, `gemini_acp`, or `"native"`).
    // - Otherwise, when the owner/project Resource Charter enables free external
    //   workers and prefers free-first for this `work_class`, automatically pick
    //   the best healthy zero-cost CLI pool (OpenCode Free -> verified
    //   Antigravity CLI) with sibling-model rotation AND automatic failover back
    //   to `native_fallback_model` if free/CLI models fail!
    let opencode_selection = json!({
        "runtime": "opencode_acp",
        "subscription": "opencode",
    });
    let runtime_arg = args
        .get("runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let settings_runtime = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
    .ok()
    .and_then(|doc| {
        doc.get("settings")
            .and_then(Value::as_object)
            .and_then(|settings| settings.get("workerRuntime").cloned())
    });
    let settings_runtime_spec = settings_runtime.as_ref().and_then(|v| {
        let obj = v.as_object()?;
        let drv = obj.get("runtime").and_then(Value::as_str)?;
        let sub = obj.get("subscription").and_then(Value::as_str);
        tofu_agent_runtime::registry::resolve_pair(drv, sub)
    });
    let settings_opencode = settings_runtime_spec.is_some_and(|s| s.driver == "opencode_acp");
    let force_native = runtime_arg == Some("native");
    let requested_spec = match runtime_arg {
        None | Some("native") => None,
        Some(other) => match tofu_agent_runtime::registry::find_spec_by_driver(other) {
            Some(spec) => Some(spec),
            None => {
                return ToolRun::Finished {
                    output: format!("Error: unsupported worker runtime `{other}`"),
                    is_error: true,
                };
            }
        },
    };
    let effective_pinned_spec = if force_native {
        None
    } else {
        requested_spec.or(settings_runtime_spec)
    };
    let requested_opencode_explicit = requested_spec.is_some_and(|s| s.driver == "opencode_acp");
    let charter_prefers_opencode = !force_native
        && effective_pinned_spec.is_none()
        && charter.prefers_free_external_worker(work_class);
    let mut use_opencode = false;
    let mut external_runtime_driver: Option<&'static str> = None;
    let mut external_runtime_selection: Option<Value> = None;
    let mut external_antigravity_account: Option<String> = None;
    let mut opencode_fallback_models: Vec<String> = Vec::new();
    let mut skipped_cooled_free: Vec<String> = Vec::new();
    let mut supply_resolution = "native_owner_route";
    let mut route_skipped: Vec<Value> = Vec::new();
    let mut route_chosen_provider: Option<String> = None;
    let mut route_chosen_tier: Option<&'static str> = None;
    // Static delegation-time admission precheck mirroring `serve::antigravity::admitted`:
    // unix + owner 1 + personal host. Unadmitted external CLI runtimes are
    // skipped here instead of being selected and refused at execution time.
    let route_external_admitted =
        delegate_external_runtime_admitted(cc.data_root, cc.storage.owner_user_id);

    let load_verified_antigravity_account = || -> Option<String> {
        cc.storage
            .client
            .query(
                "model_routing.get",
                json!({
                    "owner_user_id": cc.storage.owner_user_id,
                    "tenant_id": "",
                })
                .as_object(),
                None,
                None,
            )
            .ok()
            .and_then(|row| tofu_oauth::antigravity::verified_account(&row).map(str::to_owned))
    };

    if let Some(spec) = effective_pinned_spec.filter(|s| s.driver != "opencode_acp") {
        let source_label = if requested_spec.is_some() {
            "runtime_arg"
        } else {
            "conversation_settings"
        };
        if !route_external_admitted {
            if requested_spec.is_some() && !charter.auto_fallback_on_free_failure {
                return ToolRun::Finished {
                    output: format!(
                        "Error: external runtime `{}` is not admitted on this host",
                        spec.driver
                    ),
                    is_error: true,
                };
            }
            route_skipped.push(json!({
                "runtime": spec.driver,
                "source": source_label,
                "reason": "external_runtime_not_admitted_on_host",
            }));
        } else if spec.driver == "acp" {
            let cli_ok = tofu_oauth::antigravity::find_cli().is_some();
            let account = cli_ok.then(load_verified_antigravity_account).flatten();
            if let Some(account_id) = account {
                let (healthy, skipped) = cc
                    .data_root
                    .map(|root| {
                        super::resource_brief::select_healthy_antigravity_models(
                            root,
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            explicit_model.as_deref(),
                            now_ms,
                        )
                    })
                    .unwrap_or_default();
                skipped_cooled_free = skipped;
                if let Some(chosen) = healthy.first().cloned().or_else(|| explicit_model.clone()) {
                    external_runtime_driver = Some(spec.driver);
                    external_runtime_selection = Some(json!({
                        "runtime": spec.driver,
                        "subscription": spec.subscription,
                    }));
                    external_antigravity_account = Some(account_id);
                    worker_model = chosen.clone();
                    opencode_fallback_models =
                        healthy.into_iter().filter(|id| id != &chosen).collect();
                    supply_resolution = "antigravity_cli_pool";
                    route_chosen_provider = Some(spec.display_name.to_owned());
                    route_chosen_tier = Some("free");
                } else if charter.auto_fallback_on_free_failure {
                    route_skipped.push(json!({
                        "runtime": spec.driver,
                        "source": source_label,
                        "reason": "no_healthy_cached_antigravity_model",
                    }));
                    supply_resolution = "native_fallback_prelaunch_all_free_cooled";
                } else {
                    return ToolRun::Finished {
                        output: "Error: no Antigravity model supplied and no healthy model in runtime-catalog-cache/antigravity_u1.json; open Settings → Subscription Login → Antigravity to verify first".into(),
                        is_error: true,
                    };
                }
            } else if requested_spec.is_some() && !charter.auto_fallback_on_free_failure {
                return ToolRun::Finished {
                    output: "Error: Antigravity CLI (`agy`) requires a verified personal CLI account in Settings → Subscription Login → Antigravity".into(),
                    is_error: true,
                };
            } else {
                route_skipped.push(json!({
                    "runtime": spec.driver,
                    "source": source_label,
                    "reason": if cli_ok { "antigravity_account_unverified" } else { "antigravity_cli_missing" },
                }));
            }
        } else if tofu_agent_runtime::registry::find_cli_executable(spec).is_none() {
            if requested_spec.is_some() && !charter.auto_fallback_on_free_failure {
                return ToolRun::Finished {
                    output: format!(
                        "Error: {} binary (`{}`) is not installed on this host",
                        spec.display_name, spec.executable
                    ),
                    is_error: true,
                };
            }
            route_skipped.push(json!({
                "runtime": spec.driver,
                "source": source_label,
                "reason": spec.missing_cli_issue,
            }));
        } else {
            external_runtime_driver = Some(spec.driver);
            external_runtime_selection = Some(json!({
                "runtime": spec.driver,
                "subscription": spec.subscription,
            }));
            if let Some(chosen) = explicit_model.clone() {
                worker_model = chosen;
            } else if worker_model == "default" {
                if !spec.default_worker_model.is_empty() {
                    worker_model = spec.default_worker_model.to_owned();
                } else {
                    worker_model = "auto".to_owned();
                }
            }
            supply_resolution = match spec.driver {
                "codex_app_server" => "codex_app_server_cli",
                "claude_code" => "claude_code_cli",
                "command_code_acp" => "command_code_cli",
                "qwen_acp" => "qwen_code_cli",
                "kiro_acp" => "kiro_cli",
                "copilot_acp" => "copilot_cli",
                "gemini_acp" => "gemini_cli",
                _ => "external_cli",
            };
            route_chosen_provider = Some(spec.display_name.to_owned());
            route_chosen_tier = Some(if spec.has_free_or_cli_quota {
                "free"
            } else {
                "subscription"
            });
        }
    } else if requested_opencode_explicit || settings_opencode {
        if !settings_opencode && !charter.allow_free_external_workers {
            return ToolRun::Finished {
                output: "Error: OpenCode worker runtime is not configured for this conversation or project Resource Charter (enable allow_free_external_workers in Resource Hub or set workerRuntime in conversation settings first)".into(),
                is_error: true,
            };
        }
        if !route_external_admitted {
            route_skipped.push(opencode_admission_skipped_entry(
                if requested_opencode_explicit {
                    "runtime_arg"
                } else {
                    "conversation_settings"
                },
                work_class,
            ));
        } else {
            let (healthy, skipped) = cc
                .data_root
                .map(|root| {
                    super::resource_brief::select_healthy_opencode_models(
                        root,
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        explicit_model.as_deref(),
                        now_ms,
                    )
                })
                .unwrap_or_default();
            skipped_cooled_free = skipped;
            let cached_ids: Option<Vec<String>> = cc.data_root.and_then(|root| {
                let path = root
                    .join("runtime-catalog-cache")
                    .join(format!("opencode_u{}.json", cc.storage.owner_user_id));
                let doc: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
                Some(
                    doc["models"]
                        .as_array()?
                        .iter()
                        .filter_map(|row| row["id"].as_str().map(str::to_owned))
                        .collect(),
                )
            });
            if let Some(chosen) = healthy.first().cloned().or_else(|| explicit_model.clone()) {
                let valid_model = match cached_ids {
                    Some(ref ids) if !ids.is_empty() => ids.iter().any(|id| id == &chosen),
                    _ => chosen.contains('/') && !chosen.starts_with('/') && !chosen.ends_with('/'),
                };
                if !valid_model {
                    return ToolRun::Finished {
                        output: format!(
                            "Error: OpenCode worker model `{chosen}` is not in the cached OpenCode CLI catalog"
                        ),
                        is_error: true,
                    };
                }
                worker_model = chosen.clone();
                opencode_fallback_models = healthy.into_iter().filter(|id| id != &chosen).collect();
                use_opencode = true;
                supply_resolution = "opencode_free_pool";
                route_chosen_provider = Some("OpenCode CLI".to_owned());
                route_chosen_tier = Some("free");
            } else if charter.auto_fallback_on_free_failure && !settings_opencode {
                supply_resolution = "native_fallback_prelaunch_all_free_cooled";
            } else {
                return ToolRun::Finished {
                    output: "Error: no OpenCode model supplied and no healthy free model in the runtime catalog cache; open Settings → Subscription Login → OpenCode to probe the catalog first".into(),
                    is_error: true,
                };
            }
        }
    } else if charter_prefers_opencode {
        if !route_external_admitted {
            route_skipped.push(opencode_admission_skipped_entry("charter_auto", work_class));
        } else {
            if tofu_oauth::opencode::find_cli().is_some() {
                let (healthy, skipped) = cc
                    .data_root
                    .map(|root| {
                        super::resource_brief::select_healthy_opencode_models(
                            root,
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            None,
                            now_ms,
                        )
                    })
                    .unwrap_or_default();
                skipped_cooled_free = skipped;
                if let Some((first, rest)) = healthy.split_first() {
                    worker_model = first.clone();
                    opencode_fallback_models = rest.to_vec();
                    use_opencode = true;
                    supply_resolution = "opencode_free_charter_auto";
                    route_chosen_provider = Some("OpenCode CLI".to_owned());
                    route_chosen_tier = Some("free");
                }
            }
            // Secondary zero-marginal-cost CLI pool: if OpenCode free is missing or
            // all cooled, automatically use verified Antigravity CLI when available.
            if !use_opencode && tofu_oauth::antigravity::find_cli().is_some() {
                if let Some(account_id) = load_verified_antigravity_account() {
                    let (ag_healthy, ag_skipped) = cc
                        .data_root
                        .map(|root| {
                            super::resource_brief::select_healthy_antigravity_models(
                                root,
                                cc.storage.client,
                                cc.storage.owner_user_id,
                                None,
                                now_ms,
                            )
                        })
                        .unwrap_or_default();
                    skipped_cooled_free.extend(ag_skipped);
                    if let Some((first, rest)) = ag_healthy.split_first() {
                        external_runtime_driver = Some("acp");
                        external_runtime_selection = Some(json!({
                            "runtime": "acp",
                            "subscription": "antigravity",
                        }));
                        external_antigravity_account = Some(account_id);
                        worker_model = first.clone();
                        opencode_fallback_models = rest.to_vec();
                        supply_resolution = "antigravity_cli_charter_auto";
                        route_chosen_provider = Some("Antigravity (CLI)".to_owned());
                        route_chosen_tier = Some("free");
                    }
                }
            }
            if !use_opencode
                && external_runtime_selection.is_none()
                && !skipped_cooled_free.is_empty()
            {
                supply_resolution = "native_fallback_prelaunch_all_free_cooled";
            }
        }
    }

    // Cost-optimal tiered supply selection via `tofu_resource_fabric::supply::plan_supply`:
    // when delegating to native execution without an explicit model override,
    // consult the owner's ResourceCharter + durable SupplyHealthLedger so:
    // - BulkFree / fast inspection tasks route to healthy Free/Local/cheap supply,
    // - DeepReasoning / StandardCoding tasks route to healthy strong primary supply,
    // - IndependentReview enforces cross-family diversity (`exclude_family`),
    // - Exhausted credentials (e.g. Bailian token-plan) are skipped automatically.
    let mut worker_fallback_model: Option<String> = None;
    if !use_opencode && external_runtime_selection.is_none() && explicit_model.is_none() {
        let effective_wc =
            infer_worker_work_class(work_class, effective_role_label, effective_tier);
        let parent_family = matches!(
            effective_wc,
            tofu_resource_fabric::supply::WorkClass::IndependentReview
        )
        .then(|| {
            let p_model = resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                cc.storage.conversation_id,
                None,
                cc.data_root,
            )
            .unwrap_or_default();
            infer_model_family(&p_model)
        })
        .flatten();
        let ledger =
            super::resource_brief::load_supply_health(cc.storage.client, cc.storage.owner_user_id);
        let (units, known_credentials) =
            super::resource_brief::collect_owner_supply_and_credentials_with_authority(
                cc.storage.client,
                cc.data_root,
                cc.storage.owner_user_id,
                None,
            );
        let planned_choice = select_native_supply_choice(
            &units,
            effective_wc,
            charter.strategy,
            parent_family.as_deref(),
            &ledger,
            Some(&known_credentials),
            now_ms,
        );
        let planned_fallbacks = planned_choice
            .as_ref()
            .map(|choice| choice.fallbacks.clone())
            .unwrap_or_default();
        if effective_wc == tofu_resource_fabric::supply::WorkClass::LocalPrivate
            && planned_choice.is_none()
        {
            return ToolRun::Finished {
                output: "Error: work_class=local_private has no admitted local_hosted native model supply (configure a local vLLM/Ollama provider with an enabled offering or change work_class)".into(),
                is_error: true,
            };
        }
        // `deep_reasoning` always keeps the owner's configured native route;
        // only cheaper/local/review work classes (or unconfigured workers on
        // non-deep work) adopt the tiered supply plan's chosen model.
        if matches!(
            effective_wc,
            tofu_resource_fabric::supply::WorkClass::BulkFree
                | tofu_resource_fabric::supply::WorkClass::LocalPrivate
                | tofu_resource_fabric::supply::WorkClass::IndependentReview
        ) || (worker_model == "default"
            && effective_wc != tofu_resource_fabric::supply::WorkClass::DeepReasoning)
        {
            if let Some(choice) = planned_choice {
                route_chosen_provider = Some(choice.provider.clone());
                route_chosen_tier = Some(choice.tier);
                if choice.model != worker_model {
                    worker_fallback_model =
                        (worker_model != "default").then(|| worker_model.clone());
                    worker_model = choice.model;
                    supply_resolution = "supply_plan_tiered_cost_optimal";
                }
            }
        }
        if worker_fallback_model.is_none() {
            worker_fallback_model = planned_fallbacks.into_iter().find(|m| m != &worker_model);
        }
    }
    if worker_fallback_model.is_none() {
        if let Some(root) = cc.data_root {
            let cfg_dir = if root.join("config").is_dir() {
                root.join("config")
            } else {
                root.to_path_buf()
            };
            let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
            let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
            if !fb.is_empty() && fb != worker_model {
                worker_fallback_model = Some(fb);
            }
        }
    }

    let route_work_class =
        infer_worker_work_class(work_class, effective_role_label, effective_tier);
    let mut route_chosen = serde_json::Map::new();
    route_chosen.insert("model".into(), json!(worker_model));
    route_chosen.insert("supply_resolution".into(), json!(supply_resolution));
    route_chosen.insert(
        "runtime".into(),
        json!(if use_opencode {
            "opencode_acp"
        } else {
            external_runtime_driver.unwrap_or("tofu_native")
        }),
    );
    if let Some(ref provider) = route_chosen_provider {
        route_chosen.insert("provider".into(), json!(provider));
    }
    if let Some(tier) = route_chosen_tier {
        route_chosen.insert("tier".into(), json!(tier));
    }
    let route_decision = json!({
        "work_class": route_work_class.as_str(),
        "resource_hints": resource_hints,
        "chosen": Value::Object(route_chosen),
        "chosen_model": worker_model,
        "skipped": route_skipped,
    });

    let acceptance = args
        .get("acceptance_criteria")
        .or_else(|| args.get("acceptance"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let context_note = args
        .get("context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // If prerequisite assignments are still running/pending, park this worker as
    // `waiting_dependencies` without creating its worktree yet; `settle_delegated_worker_attempt`
    // will branch from the fresh post-prerequisite commit and launch it automatically.
    if !pending_deps.is_empty() {
        let now_ms_parked = now_unix_ms();
        let pending_launch = json!({
            "objective": objective,
            "context": context_note,
            "acceptance_criteria": acceptance,
            "title": title,
            "role": role_label,
            "tier": tier,
            "read_only": read_only,
            "use_worktree": use_worktree,
            "work_class": work_class.map(|w| w.as_str()),
            "resource_hints": resource_hints,
            "worker_model": worker_model,
            "native_fallback_model": native_fallback_model,
            "use_opencode": use_opencode,
            "external_runtime_driver": external_runtime_driver,
            "external_runtime_selection": external_runtime_selection,
            "external_antigravity_account": external_antigravity_account,
            "opencode_fallback_models": opencode_fallback_models,
            "external_fallback_models": opencode_fallback_models,
            "auto_fallback_on_free_failure": charter.auto_fallback_on_free_failure,
            "review_spec": review_spec,
            "review_loop_id": review_loop_id,
            "parent_task_id": cc.storage.task_id,
            "route_decision": route_decision.clone(),
        });
        let parked_doc = json!({
            "owner": cc.storage.owner_user_id,
            "assignment_id": assignment_id,
            "worker_conversation_id": worker_conv_id,
            "parent_conversation_id": cc.storage.conversation_id,
            "project_path": project_path,
            "workspace": "",
            "branch": Value::Null,
            "base_commit": Value::Null,
            "title": title,
            "objective": objective,
            "acceptance_criteria": acceptance,
            "role": role_label,
            "tier": tier,
            "model": worker_model,
            "runtime": external_runtime_driver.unwrap_or("tofu"),
            "external_runtime": external_runtime_selection.clone().unwrap_or(Value::Null),
            "review_loop_id": review_loop_id,
            "read_only": read_only,
            "dependencies": dependencies,
            "waiting_on": pending_deps,
            "board_task_keys": board_task_keys,
            "pending_launch": pending_launch,
            "status": "waiting_dependencies",
            "route_decision": route_decision.clone(),
            "native_fallback_model": native_fallback_model.clone(),
            "turn_id": "",
            "attempt_id": "",
            "task_id": "",
            "created_at": now_iso(),
            "updated_at": now_iso(),
            "created_at_ms": now_ms_parked,
            "updated_at_ms": now_ms_parked,
        });
        let park_cmd = cc.storage.cmd_id(&format!("delegate-park:{assignment_id}"));
        if let Err(err) = record_put(
            cc.storage.client,
            cc.storage.owner_user_id,
            WORKER_ASSIGNMENT_NAMESPACE,
            &assignment_key,
            parked_doc,
            None,
            &park_cmd,
        ) {
            return ToolRun::Finished {
                output: format!("Error persisting parked assignment `{assignment_id}`: {err}"),
                is_error: true,
            };
        }
        return ToolRun::Finished {
            output: json!({
                "ok": true,
                "assignment_id": assignment_id,
                "worker_conversation_id": worker_conv_id,
                "model": worker_model,
                "supply_resolution": supply_resolution,
                "route_decision": route_decision,
                "status": "waiting_dependencies",
                "dependencies": dependencies,
                "waiting_on": pending_deps,
                "board_task_keys": board_task_keys,
                "note": "Worker is parked waiting for prerequisite assignments and will launch automatically (with fresh worktree + upstream context) as soon as all dependencies complete."
            })
            .to_string(),
            is_error: false,
        };
    }

    // If all prerequisites already completed and one or more unlanded
    // same-repo prerequisite commits exist, chain this worktree directly off
    // that commit (or synthesize an ephemeral multi-parent merge commit when
    // >= 2 unlanded prerequisite commits exist).
    let chained_base_ref =
        match resolve_prereq_base_ref(&project_dir, &project_path, &completed_prereq_docs) {
            Ok(base_ref) => base_ref,
            Err(conflict_detail) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "dependency_merge_conflict",
                        "detail": conflict_detail,
                        "assignment_id": assignment_id,
                        "dependencies": dependencies,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        };
    let (worker_workspace, branch, base_sha) = match prepare_worker_workspace_from_ref(
        &project_dir,
        cc.data_root,
        &assignment_id,
        use_worktree,
        read_only,
        chained_base_ref.as_deref(),
    ) {
        Ok(ws) => ws,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error: {err}"),
                is_error: true,
            };
        }
    };
    let worker_workspace_str = normalize_project_path(&worker_workspace.to_string_lossy());

    let mut prompt =
        format!("# Delegated Assignment ({assignment_id})\n\n## Objective\n{objective}");
    if let Some(ctx_text) = context_note {
        prompt.push_str(&format!("\n\n## Context\n{ctx_text}"));
    }
    if let Some(acc) = acceptance {
        prompt.push_str(&format!("\n\n## Acceptance & Verification\n{acc}"));
    }
    append_completed_prereqs_to_prompt(&mut prompt, &completed_prereq_docs);
    prompt.push_str(&format!(
        "\n\n## Workspace\n- Working directory: `{worker_workspace_str}`\n- Canonical project: `{project_path}`"
    ));
    if let Some(ref b) = branch {
        prompt.push_str(&format!("\n- Isolated git branch: `{b}`"));
    }
    if !resource_hints.is_empty() {
        prompt.push_str(&format!(
            "\n\n## Resource Hints from Coordinator\nProactively leverage these attached resources (inspect live details via `resource_brief`): {}",
            resource_hints.join(", ")
        ));
    }

    let now_ms = now_unix_ms();
    let scope = json!({
        "owner": cc.storage.owner_user_id,
        "assignmentId": assignment_id,
        "parentConversationId": cc.storage.conversation_id,
        "parentTaskId": cc.storage.task_id,
        "projectPath": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "baseCommit": base_sha,
        "title": title,
        "role": role_label,
        "readOnly": read_only,
        "createdAtMs": now_ms,
    });

    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if let Some(ref fb) = worker_fallback_model {
        worker_cfg.insert("fallbackModel".into(), json!(fb));
    }
    if let Some(wc) = work_class {
        worker_cfg.insert("workClass".into(), json!(wc.as_str()));
    }
    if !resource_hints.is_empty() {
        worker_cfg.insert("resourceHints".into(), json!(resource_hints));
    }
    if use_opencode {
        external_runtime_driver = Some("opencode_acp");
        external_runtime_selection = Some(opencode_selection.clone());
        worker_cfg.insert("externalRuntime".into(), opencode_selection.clone());
        worker_cfg.insert("nativeFallbackModel".into(), json!(native_fallback_model));
        worker_cfg.insert(
            "autoFallbackOnFreeFailure".into(),
            json!(charter.auto_fallback_on_free_failure),
        );
        if !opencode_fallback_models.is_empty() {
            worker_cfg.insert(
                "opencodeFallbackModels".into(),
                json!(opencode_fallback_models),
            );
            worker_cfg.insert(
                "externalFallbackModels".into(),
                json!(opencode_fallback_models),
            );
        }
    } else if let Some(ref ext_sel) = external_runtime_selection {
        worker_cfg.insert("externalRuntime".into(), ext_sel.clone());
        if let Some(ref acct) = external_antigravity_account {
            worker_cfg.insert(tofu_oauth::antigravity::ATTEMPT_ACCOUNT.into(), json!(acct));
        }
        worker_cfg.insert("nativeFallbackModel".into(), json!(native_fallback_model));
        worker_cfg.insert(
            "autoFallbackOnFreeFailure".into(),
            json!(charter.auto_fallback_on_free_failure),
        );
        if !opencode_fallback_models.is_empty() {
            worker_cfg.insert(
                "externalFallbackModels".into(),
                json!(opencode_fallback_models),
            );
        }
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(worker_workspace_str));
    worker_cfg.insert("workspace".into(), json!(worker_workspace_str));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    worker_cfg.insert("codeExecEnabled".into(), json!(!read_only));
    worker_cfg.insert("workerReadOnly".into(), json!(read_only));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    let parent_folder_id = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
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
    let mut defaults_settings = json!({
        "model": worker_model,
        "projectPath": worker_workspace_str,
        "canonicalProjectPath": project_path,
        "sessionRole": "task_worker_l2",
        "workerAssignmentId": assignment_id,
        "parentConversationId": cc.storage.conversation_id,
        "_coordinatorSource": cc.storage.conversation_id,
        "codeExecEnabled": !read_only,
        "workerReadOnly": read_only,
        DELEGATED_WORKER_SCOPE_KEY: scope.clone(),
    });
    if let Some(ref fid) = parent_folder_id {
        defaults_settings["folderId"] = json!(fid);
    }
    if let Some(ref ext_sel) = external_runtime_selection {
        defaults_settings["externalRuntime"] = ext_sel.clone();
    }
    if let Some(nf) = worker_cfg
        .get("nativeFallbackModel")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            (!native_fallback_model.trim().is_empty()).then_some(native_fallback_model.as_str())
        })
    {
        defaults_settings["nativeFallbackModel"] = json!(nf);
    }
    if let Some(auto_fb) = worker_cfg.get("autoFallbackOnFreeFailure") {
        defaults_settings["autoFallbackOnFreeFailure"] = auto_fb.clone();
    }
    if let Some(oc_fbs) = worker_cfg.get("opencodeFallbackModels") {
        defaults_settings["opencodeFallbackModels"] = oc_fbs.clone();
    }
    let defaults = json!({
        "allowCreate": true,
        "title": title,
        "createdAt": now_ms,
        "settings": defaults_settings,
    });

    // Persist the durable assignment record BEFORE starting the worker Turn so
    // a fast settlement callback (`settle_delegated_worker_turn`) can never race
    // ahead of record creation.
    let initial_assignment_doc = json!({
        "owner": cc.storage.owner_user_id,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "parent_conversation_id": cc.storage.conversation_id,
        "parent_task_id": cc.storage.task_id,
        "project_path": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "base_commit": base_sha,
        "title": title,
        "objective": objective,
        "acceptance_criteria": acceptance,
        "role": role_label,
        "tier": tier,
        "model": worker_model,
        "runtime": external_runtime_driver.unwrap_or("tofu"),
        "external_runtime": external_runtime_selection.clone().unwrap_or(Value::Null),
        "review_loop_id": review_loop_id,
        "read_only": read_only,
        "dependencies": dependencies,
        "board_task_keys": board_task_keys,
        "route_decision": route_decision.clone(),
        "native_fallback_model": native_fallback_model.clone(),
        "status": "pending",
        "turn_id": "",
        "attempt_id": "",
        "task_id": "",
        "created_at": now_iso(),
        "updated_at": now_iso(),
        "created_at_ms": now_ms,
        "updated_at_ms": now_ms,
    });
    let init_put_cmd = cc
        .storage
        .cmd_id(&format!("delegate-rec-init:{assignment_id}"));
    let init_ver = match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        initial_assignment_doc.clone(),
        None,
        &init_put_cmd,
    ) {
        Ok(rec) => rec.get("version").and_then(Value::as_u64),
        Err(err) => {
            let cleanup = cleanup_managed_worker_worktree(
                &project_dir,
                &worker_workspace,
                branch.as_deref(),
                false,
                true,
            );
            if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
                eprintln!(
                    "[coordination] failed cleaning up worker worktree assignment={assignment_id}: {cleanup}"
                );
            }
            return ToolRun::Finished {
                output: format!(
                    "Error persisting assignment record before worker launch \
                     (op=record.put assignment={assignment_id} worker={worker_conv_id}): {err}"
                ),
                is_error: true,
            };
        }
    };

    let turn_cmd = cc.storage.cmd_id(&format!("delegate-turn:{assignment_id}"));
    let created = match enqueue_live_turn(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv_id,
        &prompt,
        "virtual_user",
        worker_cfg,
        Some(defaults),
        None,
        true,
        false,
        &turn_cmd,
    ) {
        Ok(res) => res,
        Err(err) => {
            // Roll back the freshly created empty worktree and remove the
            // pending assignment record so failed delegations never leak disk
            // worktrees or orphan pending rows.
            let cleanup = cleanup_managed_worker_worktree(
                &project_dir,
                &worker_workspace,
                branch.as_deref(),
                false,
                true,
            );
            if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
                eprintln!(
                    "[coordination] failed rolling back worker worktree assignment={assignment_id}: {cleanup}"
                );
            }
            if let Err(del_err) = record_delete(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &assignment_key,
                None,
                &cc.storage
                    .cmd_id(&format!("delegate-rec-rollback:{assignment_id}")),
            ) {
                eprintln!(
                    "[coordination] failed rolling back assignment record assignment={assignment_id}: {del_err}"
                );
            }
            return ToolRun::Finished {
                output: format!(
                    "Error dispatching delegated worker (op=turn.create_pair \
                     assignment={assignment_id} worker={worker_conv_id} \
                     parent={parent}): {err}",
                    parent = cc.storage.conversation_id,
                ),
                is_error: true,
            };
        }
    };

    let attempt_id = created["attempt"]["attemptId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let turn_id = created["turn"]["turnId"]
        .as_str()
        .or_else(|| created["outputTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let task_id = created["attempt"]["taskId"]
        .as_str()
        .unwrap_or("")
        .to_owned();

    let mut assignment_doc = initial_assignment_doc;
    let running_now_ms = now_unix_ms();
    assignment_doc["status"] = json!("running");
    assignment_doc["turn_id"] = json!(turn_id);
    assignment_doc["attempt_id"] = json!(attempt_id);
    assignment_doc["task_id"] = json!(task_id);
    assignment_doc["updated_at"] = json!(now_iso());
    assignment_doc["updated_at_ms"] = json!(running_now_ms);
    let put_cmd = cc.storage.cmd_id(&format!("delegate-rec:{assignment_id}"));
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        assignment_doc,
        init_ver,
        &put_cmd,
    ) {
        // The worker may have already settled and bumped the version (or a
        // concurrent sweep may have prematurely marked the empty-attempt pending
        // row as `orphaned_no_live_worker`); re-read and merge safely.
        if let Ok(Some((_, mut live_doc, live_ver))) =
            find_assignment(cc.storage.client, cc.storage.owner_user_id, &assignment_id)
        {
            merge_enqueued_assignment_doc(
                &mut live_doc,
                &turn_id,
                &attempt_id,
                &task_id,
                &now_iso(),
                now_unix_ms(),
            );
            if let Err(merge_err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &assignment_key,
                live_doc,
                live_ver,
                &cc.storage
                    .cmd_id(&format!("delegate-rec-merge:{assignment_id}")),
            ) {
                eprintln!(
                    "tool_delegate_project_work: assignment merge update failed assignment={assignment_id}: {merge_err}"
                );
                return ToolRun::Finished {
                    output: format!(
                        "Worker enqueued (op=record.put assignment={assignment_id} \
                         worker={worker_conv_id} parent={parent}) but assignment record update failed: \
                         initial={err}; merge={merge_err}",
                        parent = cc.storage.conversation_id,
                    ),
                    is_error: true,
                };
            }
        } else {
            return ToolRun::Finished {
                output: format!(
                    "Worker enqueued (op=record.put assignment={assignment_id} \
                     worker={worker_conv_id} parent={parent}) but assignment record update failed: {err}",
                    parent = cc.storage.conversation_id,
                ),
                is_error: true,
            };
        }
    }

    if !board_task_keys.is_empty() {
        sync_board_for_assignment_lifecycle(
            cc.storage.client,
            cc.storage.owner_user_id,
            &project_path,
            cc.storage.conversation_id,
            &assignment_id,
            &board_task_keys,
            BoardLifecycleSync::Dispatched,
        );
    }

    let mut review_loop_summary: Option<Value> = None;
    if let (Some(spec), Some(loop_id)) = (&review_spec, &review_loop_id) {
        let subject = spec["subject"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(objective);
        let binding_rev = record_get(
            cc.storage.client,
            cc.storage.owner_user_id,
            COORDINATION_BINDING_NAMESPACE,
            &binding_key(cc.storage.owner_user_id, &project_path),
        )
        .ok()
        .and_then(|row| row.get("version").and_then(Value::as_u64));
        let loop_record = json!({
            "loopId": loop_id,
            "owner": cc.storage.owner_user_id,
            "projectPath": project_path,
            "coordinatorId": cc.storage.conversation_id,
            "tenantId": cc.storage.client.tenant_id(),
            "bindingRevision": binding_rev,
            "title": title,
            "subject": subject,
            "reviewers": spec["reviewers"],
            "authorAssignmentId": assignment_id,
            "rounds": [],
            "outcome": Value::Null,
            "createdAt": now_ms,
            "updatedAt": now_ms,
        });
        let loop_key = review_loop_key(cc.storage.owner_user_id, &project_path, loop_id);
        if let Err(err) = record_put(
            cc.storage.client,
            cc.storage.owner_user_id,
            REVIEW_LOOP_NAMESPACE,
            &loop_key,
            loop_record.clone(),
            None,
            &cc.storage.cmd_id(&format!("review-loop-init:{loop_id}")),
        ) {
            return ToolRun::Finished {
                output: format!(
                    "Worker enqueued (assignment={assignment_id}) but review loop persistence failed ({loop_id}): {err}"
                ),
                is_error: true,
            };
        }
        review_loop_summary = Some(tofu_turn_lifecycle::review_loops::loop_summary(
            &loop_record,
            &[json!(assignment_id)],
            &[],
        ));
    }

    let note = if let Some(ref loop_id) = review_loop_id {
        format!(
            "Worker is executing asynchronously inside independent review loop {loop_id}. Pass all pending loop_ids together in one poll (or yield for settlement wakeup) to advance review rounds until pass or impasse."
        )
    } else {
        "Worker is executing asynchronously with workspace/shell and charter-granted resource tools and will automatically wake you upon completion; dispatch any remaining independent tasks now and yield (or inspect via conversations_snapshot / conversation_watch instead of blocking poll waits).".to_owned()
    };
    let mut tool_output = json!({
        "ok": true,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "workspace": worker_workspace_str,
        "branch": branch,
        "model": worker_model,
        "supply_resolution": supply_resolution,
        "route_decision": route_decision,
        "status": "running",
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "task_id": task_id,
        "note": note
    });
    if let Some(ref loop_id) = review_loop_id {
        tool_output["review_loop_id"] = json!(loop_id);
    }
    if let Some(summary) = review_loop_summary {
        tool_output["review_loop"] = summary;
    }
    if let Some(wc) = work_class {
        tool_output["work_class"] = json!(wc.as_str());
    }
    if let Some(driver) = external_runtime_driver {
        tool_output["runtime"] = json!(driver);
    }
    if use_opencode {
        tool_output["native_fallback_model"] = json!(native_fallback_model);
        tool_output["auto_fallback_on_free_failure"] = json!(charter.auto_fallback_on_free_failure);
        if !opencode_fallback_models.is_empty() {
            tool_output["opencode_fallback_models"] = json!(opencode_fallback_models);
        }
    }
    if !skipped_cooled_free.is_empty() {
        tool_output["skipped_cooled_free_models"] = json!(skipped_cooled_free);
    }
    ToolRun::Finished {
        output: tool_output.to_string(),
        is_error: false,
    }
}

/// Resolve the base commit for a downstream worker from its completed
/// same-repo unlanded prerequisite assignments:
/// - `0` unlanded commits -> `Ok(None)` (branch off HEAD or ahead integration ref)
/// - `1` unlanded commit -> `Ok(Some(commit_sha))`
/// - `>= 2` unlanded commits -> synthesize an ephemeral ref-free multi-parent
///   merge commit via `git merge-tree --write-tree` + `git commit-tree` without
///   touching the canonical checkout; returns `Err("dependency_merge_conflict: ...")`
///   ONLY on true textual merge conflicts.
fn resolve_prereq_base_ref(
    project_dir: &Path,
    project_path: &str,
    completed_prereqs: &[Value],
) -> Result<Option<String>, String> {
    let norm_proj = normalize_project_path(project_path);
    let mut commits: Vec<String> = Vec::new();
    for up in completed_prereqs {
        let up_proj = up["project_path"]
            .as_str()
            .map(normalize_project_path)
            .unwrap_or_default();
        if up_proj != norm_proj {
            continue;
        }
        if up.get("landed").and_then(Value::as_bool) == Some(true)
            || up.get("review_status").and_then(Value::as_str) == Some("landed")
        {
            continue;
        }
        let Some(head) = up["head_commit"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let base = up["base_commit"].as_str().map(str::trim).unwrap_or("");
        if head == base {
            continue;
        }
        if is_git_repo(project_dir) && git_is_ancestor(project_dir, head, "HEAD").unwrap_or(false) {
            continue;
        }
        if !commits.iter().any(|existing| existing == head) {
            commits.push(head.to_owned());
        }
    }
    match commits.len() {
        0 => Ok(None),
        1 => Ok(commits.into_iter().next()),
        _ => {
            if !is_git_repo(project_dir) {
                return Ok(None);
            }
            let merged = tofu_project::git_landing_engine::synthesize_multi_parent_merge_commit(
                project_dir,
                "HEAD",
                &commits,
            )
            .map_err(|err| format!("dependency_merge_conflict: {err}"))?;
            if merged.get("status").and_then(Value::as_str) == Some("ok") {
                Ok(merged
                    .get("commit")
                    .and_then(Value::as_str)
                    .map(str::to_owned))
            } else {
                let paths: Vec<&str> = merged
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let conflicting = merged
                    .get("conflictingCommit")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let reason = merged
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("prerequisite commits conflict");
                Err(format!(
                    "dependency_merge_conflict: failed combining prerequisite commits {commits:?} at {conflicting} ({reason}); conflicting paths: [{}]",
                    paths.join(", ")
                ))
            }
        }
    }
}

enum BoardLifecycleSync<'a> {
    Dispatched,
    Settled {
        status: &'a str,
        head_commit: Option<&'a str>,
        error_detail: Option<&'a str>,
    },
    Reviewed {
        action: &'a str,
        landed: bool,
        landed_sha: Option<&'a str>,
        landed_tier: Option<&'a str>,
        evidence: Option<&'a str>,
        read_only: bool,
        no_change_reason: Option<&'a str>,
    },
    Cancelled {
        reason: &'a str,
    },
}

fn extract_board_task_keys(doc: &Value) -> Vec<String> {
    doc.get("board_task_keys")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Automatically keep linked rows on `project.coordinator.progress.v1` in sync
/// with live worker dispatch, settlement, review, and cancellation so the board
/// never drifts behind live workers or leaves dead `active_dispatch` blockers.
fn sync_board_for_assignment_lifecycle(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    assignment_id: &str,
    board_task_keys: &[String],
    event: BoardLifecycleSync<'_>,
) {
    let norm = normalize_project_path(project_path);
    if owner == 0 || norm.is_empty() || coordinator_id.is_empty() || assignment_id.is_empty() {
        return;
    }
    let board_ns = tofu_contracts::coordinator_board::namespace();
    let head_key = tofu_turn_lifecycle::progress::head_key(owner as i64, &norm);
    for attempt in 0..2u32 {
        let Ok(row) = record_get(client, owner, board_ns, &head_key) else {
            return;
        };
        let Some(mut head) = row.get("value").filter(|v| v.is_object()).cloned() else {
            return;
        };
        let version = row.get("version").and_then(Value::as_u64);
        let scope_ok = head.pointer("/scope/owner").and_then(Value::as_u64) == Some(owner)
            && head
                .pointer("/scope/projectPath")
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .as_deref()
                == Some(norm.as_str())
            && head.pointer("/scope/coordinatorId").and_then(Value::as_str) == Some(coordinator_id);
        if !scope_ok {
            return;
        }
        let task_keys: Vec<String> = head
            .get("taskKeys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let Some(tasks) = head
            .pointer_mut("/board/tasks")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        let mut changed = false;
        for (idx, task) in tasks.iter_mut().enumerate() {
            let status = task.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "pending" | "in_progress") {
                continue;
            }
            let row_key = task_keys.get(idx).map(String::as_str).unwrap_or("");
            let row_title = task.get("title").and_then(Value::as_str).unwrap_or("");
            let linked_by_blocker = task
                .pointer("/blocker/assignmentId")
                .and_then(Value::as_str)
                == Some(assignment_id);
            let linked_by_key = !board_task_keys.is_empty()
                && board_task_keys.iter().any(|k| {
                    (!row_key.is_empty() && k == row_key)
                        || (!row_title.is_empty() && k == row_title)
                });
            if !linked_by_blocker && !linked_by_key {
                continue;
            }
            let Some(obj) = task.as_object_mut() else {
                continue;
            };
            match &event {
                BoardLifecycleSync::Dispatched => {
                    obj.insert("status".into(), json!("in_progress"));
                    obj.insert(
                        "blocker".into(),
                        json!({"kind": "active_dispatch", "assignmentId": assignment_id}),
                    );
                    changed = true;
                }
                BoardLifecycleSync::Settled {
                    status: settled_status,
                    head_commit,
                    error_detail,
                } => {
                    if *settled_status == "completed" {
                        obj.insert("status".into(), json!("pending"));
                        obj.insert(
                            "blocker".into(),
                            json!({
                                "kind": "next_action",
                                "action": format!("Review and accept/land completed worker {assignment_id}")
                            }),
                        );
                        let progress_note = match head_commit.filter(|s| !s.is_empty()) {
                            Some(sha) => format!(
                                "Worker {assignment_id} settled completed at commit {} (awaiting review)",
                                &sha[..sha.len().min(12)]
                            ),
                            None => format!(
                                "Worker {assignment_id} settled completed (awaiting review)"
                            ),
                        };
                        obj.insert("progress".into(), json!(progress_note));
                    } else {
                        obj.insert("status".into(), json!("pending"));
                        obj.insert(
                            "blocker".into(),
                            json!({
                                "kind": "next_action",
                                "action": format!("Inspect {settled_status} worker {assignment_id} and re-dispatch or resolve")
                            }),
                        );
                        let err_suffix = error_detail
                            .filter(|s| !s.trim().is_empty())
                            .map(|e| format!(": {e}"))
                            .unwrap_or_default();
                        obj.insert(
                            "progress".into(),
                            json!(format!(
                                "Worker {assignment_id} ended {settled_status}{err_suffix}"
                            )),
                        );
                    }
                    changed = true;
                }
                BoardLifecycleSync::Reviewed {
                    action,
                    landed,
                    landed_sha,
                    landed_tier,
                    evidence,
                    read_only,
                    no_change_reason,
                } => {
                    if *action == "accept" {
                        let single_line_evidence = evidence
                            .map(|s| s.replace(['\r', '\n'], " "))
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                landed_sha.map(|sha| {
                                    let tier = landed_tier.unwrap_or("canonical");
                                    format!(
                                        "assignment {assignment_id} accepted and landed ({tier} {sha})"
                                    )
                                })
                            })
                            .or_else(|| {
                                no_change_reason.map(|r| {
                                    format!(
                                        "assignment {assignment_id} accepted (no-change: {})",
                                        r.replace(['\r', '\n'], " ").trim()
                                    )
                                })
                            });
                        if *landed || *read_only || no_change_reason.is_some() {
                            if let Some(ev) = single_line_evidence {
                                obj.insert("status".into(), json!("completed"));
                                obj.insert("evidence".into(), json!(ev));
                                obj.remove("blocker");
                                changed = true;
                            }
                        } else {
                            obj.insert("status".into(), json!("pending"));
                            obj.insert(
                                "blocker".into(),
                                json!({
                                    "kind": "next_action",
                                    "action": format!("Land accepted worker {assignment_id} changes")
                                }),
                            );
                            if let Some(ev) = single_line_evidence {
                                obj.insert("progress".into(), json!(ev));
                            }
                            changed = true;
                        }
                    } else if *action == "reject" {
                        obj.insert("status".into(), json!("pending"));
                        obj.insert(
                            "blocker".into(),
                            json!({
                                "kind": "next_action",
                                "action": format!("Re-dispatch or update plan after rejecting worker {assignment_id}")
                            }),
                        );
                        obj.insert(
                            "progress".into(),
                            json!(format!("Worker {assignment_id} was rejected in review")),
                        );
                        changed = true;
                    }
                }
                BoardLifecycleSync::Cancelled { reason } => {
                    obj.insert("status".into(), json!("pending"));
                    obj.insert(
                        "blocker".into(),
                        json!({
                            "kind": "next_action",
                            "action": format!("Re-dispatch or cancel task after worker {assignment_id} was cancelled")
                        }),
                    );
                    let suffix = if reason.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", reason.trim())
                    };
                    obj.insert(
                        "progress".into(),
                        json!(format!("Worker {assignment_id} cancelled{suffix}")),
                    );
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
        if let Some(board_obj) = head.get_mut("board").and_then(Value::as_object_mut) {
            let next_rev = board_obj
                .get("revision")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            board_obj.insert("revision".into(), json!(next_rev));
            board_obj.insert("updatedAt".into(), json!(now_unix_ms()));
        }
        let cmd = format!(
            "board-sync:{assignment_id}:v{}:{attempt}",
            version.unwrap_or(0)
        );
        match record_put(client, owner, board_ns, &head_key, head, version, &cmd) {
            Ok(_) => return,
            Err(err) if err.contains("database_conflict") && attempt == 0 => continue,
            Err(_) => return,
        }
    }
}

fn append_completed_prereqs_to_prompt(prompt: &mut String, completed_prereqs: &[Value]) {
    if completed_prereqs.is_empty() {
        return;
    }
    prompt.push_str("\n\n## Completed Prerequisite Assignments");
    for up in completed_prereqs {
        let aid = up["assignment_id"].as_str().unwrap_or("");
        let title = up["title"].as_str().unwrap_or("");
        let branch = up["branch"].as_str().unwrap_or("none");
        let head = up["head_commit"].as_str().unwrap_or("");
        let answer: String = up["final_answer"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(1_500)
            .collect();
        prompt.push_str(&format!(
            "\n\n### {aid}: {title}\n- Branch: `{branch}`\n- Commit: `{head}`"
        ));
        if !answer.is_empty() {
            prompt.push_str(&format!("\n- Summary:\n{answer}"));
        }
    }
}

struct AssignmentRow {
    key: String,
    doc: Value,
    version: Option<u64>,
}

struct AssignmentSnapshot {
    rows: Vec<AssignmentRow>,
    index_by_id: HashMap<String, usize>,
}

impl AssignmentSnapshot {
    fn from_rows(raw_rows: Vec<(String, Value, Option<u64>)>) -> Self {
        let mut rows = Vec::with_capacity(raw_rows.len());
        let mut index_by_id = HashMap::with_capacity(raw_rows.len());
        for (key, doc, version) in raw_rows {
            if let Some(id) = doc["assignment_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            {
                index_by_id.insert(id, rows.len());
            }
            rows.push(AssignmentRow { key, doc, version });
        }
        Self { rows, index_by_id }
    }

    fn get_by_id(&self, id: &str) -> Option<&AssignmentRow> {
        self.index_by_id.get(id).and_then(|&i| self.rows.get(i))
    }

    fn upsert(&mut self, key: String, doc: Value, version: Option<u64>) {
        let aid = doc["assignment_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref id) = aid {
            if let Some(&idx) = self.index_by_id.get(id) {
                if let Some(slot) = self.rows.get_mut(idx) {
                    slot.key = key;
                    slot.doc = doc;
                    slot.version = version;
                }
                return;
            }
            self.index_by_id.insert(id.clone(), self.rows.len());
        }
        self.rows.push(AssignmentRow { key, doc, version });
    }
}

fn assignment_dependencies(doc: &Value) -> Vec<String> {
    doc.get("dependencies")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

enum DepEval {
    Ready(Vec<Value>),
    StillWaiting(Vec<String>),
    Blocked { dep_id: String, reason: String },
}

enum LaunchClaimOutcome {
    Launched(Value),
    Failed,
    AlreadySubmitted,
}

fn evaluate_assignment_dependencies(
    client: &StorageV2Client,
    owner: u64,
    snapshot: &mut AssignmentSnapshot,
    deps: &[String],
) -> DepEval {
    let mut prereq_docs = Vec::with_capacity(deps.len());
    let mut still_waiting = Vec::new();
    for d in deps {
        let doc_opt = if let Some(row) = snapshot.get_by_id(d) {
            Some(row.doc.clone())
        } else {
            // Confirm genuine absence via direct lookup (in case a legacy
            // scan failed or a prerequisite was written after the snapshot).
            // Fail closed on transient storage errors.
            match find_assignment(client, owner, d) {
                Ok(Some((key, found_doc, ver))) => {
                    snapshot.upsert(key, found_doc.clone(), ver);
                    Some(found_doc)
                }
                Ok(None) => None,
                Err(err) => {
                    eprintln!(
                        "evaluate_assignment_dependencies: lookup failed for prereq={d}, keeping waiting: {err}"
                    );
                    still_waiting.push(d.clone());
                    continue;
                }
            }
        };
        match doc_opt {
            Some(doc) => match doc["status"].as_str().unwrap_or("") {
                "completed" => prereq_docs.push(doc),
                st @ ("failed" | "cancelled" | "blocked") => {
                    return DepEval::Blocked {
                        dep_id: d.clone(),
                        reason: st.to_owned(),
                    };
                }
                _ => still_waiting.push(d.clone()),
            },
            None => {
                return DepEval::Blocked {
                    dep_id: d.clone(),
                    reason: "missing".to_owned(),
                };
            }
        }
    }
    if still_waiting.is_empty() {
        DepEval::Ready(prereq_docs)
    } else {
        DepEval::StillWaiting(still_waiting)
    }
}

fn block_dependent_assignment(
    client: &StorageV2Client,
    owner: u64,
    row: &mut AssignmentRow,
    blocked_by: &str,
    reason_status: &str,
) -> bool {
    let dep_asgn_id = row.doc["assignment_id"]
        .as_str()
        .unwrap_or(&row.key)
        .to_owned();
    let mut next_doc = row.doc.clone();
    next_doc["status"] = json!("blocked");
    next_doc["blocked_by"] = json!(blocked_by);
    next_doc["error_detail"] = if reason_status == "missing" {
        json!(format!("Prerequisite assignment `{blocked_by}` is missing"))
    } else {
        json!(format!(
            "Prerequisite assignment `{blocked_by}` ended with status `{reason_status}`"
        ))
    };
    next_doc["updated_at"] = json!(now_iso());
    next_doc["updated_at_ms"] = json!(now_unix_ms());
    if let Some(obj) = next_doc.as_object_mut() {
        obj.remove("pending_launch");
        obj.remove("waiting_on");
    }
    let cmd = format!(
        "delegate-dep-block:{dep_asgn_id}:{blocked_by}:v{}",
        row.version.unwrap_or(0)
    );
    match record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &row.key,
        next_doc.clone(),
        row.version,
        &cmd,
    ) {
        Ok(rec) => {
            row.doc = next_doc;
            row.version = rec.get("version").and_then(Value::as_u64);
            true
        }
        Err(_) => false,
    }
}

fn persist_dependent_launch_failure(
    client: &StorageV2Client,
    owner: u64,
    row: &mut AssignmentRow,
    dep_asgn_id: &str,
    tag: &str,
    detail: String,
) {
    let mut next_doc = row.doc.clone();
    next_doc["status"] = json!("failed");
    next_doc["error_detail"] = json!(detail);
    next_doc["updated_at"] = json!(now_iso());
    next_doc["updated_at_ms"] = json!(now_unix_ms());
    if let Some(obj) = next_doc.as_object_mut() {
        obj.remove("pending_launch");
        obj.remove("waiting_on");
    }
    let cmd = format!(
        "delegate-dep-{tag}:{dep_asgn_id}:v{}",
        row.version.unwrap_or(0)
    );
    match record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &row.key,
        next_doc.clone(),
        row.version,
        &cmd,
    ) {
        Ok(rec) => {
            row.doc = next_doc;
            row.version = rec.get("version").and_then(Value::as_u64);
        }
        Err(err) => {
            eprintln!(
                "persist_dependent_launch_failure: failed updating assignment={dep_asgn_id}: {err}"
            );
            row.doc = next_doc;
        }
    }
}

fn launch_claimed_dependent_assignment(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    row: &mut AssignmentRow,
    prereq_docs: &[Value],
    data_root: &Path,
) -> LaunchClaimOutcome {
    let dep_doc = row.doc.clone();
    let dep_asgn_id = dep_doc["assignment_id"]
        .as_str()
        .unwrap_or(&row.key)
        .to_owned();
    let pending = &dep_doc["pending_launch"];
    let project_path = dep_doc["project_path"].as_str().unwrap_or("").to_owned();
    let worker_conv_id = dep_doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    if worker_conv_id.is_empty() {
        persist_dependent_launch_failure(
            client,
            owner,
            row,
            &dep_asgn_id,
            "launchfail",
            "Missing worker_conversation_id on dependent assignment".to_owned(),
        );
        return LaunchClaimOutcome::Failed;
    }
    let objective = pending["objective"]
        .as_str()
        .or_else(|| dep_doc["objective"].as_str())
        .unwrap_or("")
        .to_owned();
    let context_note = pending["context"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let acceptance = pending["acceptance_criteria"]
        .as_str()
        .or_else(|| dep_doc["acceptance_criteria"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = pending["title"]
        .as_str()
        .or_else(|| dep_doc["title"].as_str())
        .unwrap_or(&dep_asgn_id)
        .to_owned();
    let role_label = pending["role"]
        .as_str()
        .or_else(|| dep_doc["role"].as_str())
        .unwrap_or("implementer")
        .to_owned();
    let tier = pending["tier"]
        .as_str()
        .or_else(|| dep_doc["tier"].as_str())
        .unwrap_or("standard")
        .to_owned();
    let read_only = pending["read_only"]
        .as_bool()
        .or_else(|| dep_doc["read_only"].as_bool())
        .unwrap_or(false);
    let use_worktree = pending["use_worktree"].as_bool().unwrap_or(!read_only);
    let worker_model = pending["worker_model"]
        .as_str()
        .or_else(|| dep_doc["model"].as_str())
        .unwrap_or("default")
        .to_owned();
    let parent_task_id = pending["parent_task_id"].as_str().unwrap_or("");
    let resource_hints: Vec<String> = pending
        .get("resource_hints")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let project_dir = PathBuf::from(&project_path);
    let chained_base_ref = match resolve_prereq_base_ref(&project_dir, &project_path, prereq_docs) {
        Ok(base_ref) => base_ref,
        Err(conflict_detail) => {
            let mut next_doc = row.doc.clone();
            next_doc["status"] = json!("blocked");
            next_doc["error_code"] = json!("dependency_merge_conflict");
            next_doc["error_detail"] = json!(conflict_detail);
            next_doc["updated_at"] = json!(now_iso());
            next_doc["updated_at_ms"] = json!(now_unix_ms());
            if let Some(obj) = next_doc.as_object_mut() {
                obj.remove("pending_launch");
                obj.remove("waiting_on");
            }
            let cmd = format!(
                "delegate-dep-merge-conflict:{dep_asgn_id}:v{}",
                row.version.unwrap_or(0)
            );
            if let Ok(rec) = record_put(
                client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &row.key,
                next_doc.clone(),
                row.version,
                &cmd,
            ) {
                row.doc = next_doc;
                row.version = rec.get("version").and_then(Value::as_u64);
            } else {
                row.doc = next_doc;
            }
            return LaunchClaimOutcome::Failed;
        }
    };
    let (worker_workspace, branch, base_sha) = match prepare_worker_workspace_from_ref(
        &project_dir,
        Some(data_root),
        &dep_asgn_id,
        use_worktree,
        read_only,
        chained_base_ref.as_deref(),
    ) {
        Ok(ws) => ws,
        Err(err) => {
            persist_dependent_launch_failure(client, owner, row, &dep_asgn_id, "wsfail", err);
            return LaunchClaimOutcome::Failed;
        }
    };
    let worker_workspace_str = normalize_project_path(&worker_workspace.to_string_lossy());

    let mut prompt = format!("# Delegated Assignment ({dep_asgn_id})\n\n## Objective\n{objective}");
    if let Some(ctx_text) = context_note {
        prompt.push_str(&format!("\n\n## Context\n{ctx_text}"));
    }
    if let Some(acc) = acceptance {
        prompt.push_str(&format!("\n\n## Acceptance & Verification\n{acc}"));
    }
    append_completed_prereqs_to_prompt(&mut prompt, prereq_docs);
    prompt.push_str(&format!(
        "\n\n## Workspace\n- Working directory: `{worker_workspace_str}`\n- Canonical project: `{project_path}`"
    ));
    if let Some(ref b) = branch {
        prompt.push_str(&format!("\n- Isolated git branch: `{b}`"));
    }
    if !resource_hints.is_empty() {
        prompt.push_str(&format!(
            "\n\n## Resource Hints from Coordinator\nProactively leverage these attached resources (inspect live details via `resource_brief`): {}",
            resource_hints.join(", ")
        ));
    }

    let launch_now_ms = now_unix_ms();
    let scope = json!({
        "owner": owner,
        "assignmentId": dep_asgn_id,
        "parentConversationId": parent_conv_id,
        "parentTaskId": parent_task_id,
        "projectPath": project_path,
        "workspace": worker_workspace_str,
        "branch": branch,
        "baseCommit": base_sha,
        "title": title,
        "role": role_label,
        "readOnly": read_only,
        "createdAtMs": launch_now_ms,
    });
    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if let Some(wc) = pending.get("work_class").and_then(Value::as_str) {
        worker_cfg.insert("workClass".into(), json!(wc));
    }
    if !resource_hints.is_empty() {
        worker_cfg.insert("resourceHints".into(), json!(resource_hints));
    }
    let ext_sel = pending
        .get("external_runtime_selection")
        .filter(|v| v.is_object())
        .cloned();
    if pending["use_opencode"].as_bool() == Some(true) || ext_sel.is_some() {
        if let Some(ref sel) = ext_sel {
            worker_cfg.insert("externalRuntime".into(), sel.clone());
        }
        if let Some(acct) = pending
            .get("external_antigravity_account")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            worker_cfg.insert(tofu_oauth::antigravity::ATTEMPT_ACCOUNT.into(), json!(acct));
        }
        if let Some(nf) = pending.get("native_fallback_model").and_then(Value::as_str) {
            worker_cfg.insert("nativeFallbackModel".into(), json!(nf));
        }
        worker_cfg.insert(
            "autoFallbackOnFreeFailure".into(),
            json!(pending["auto_fallback_on_free_failure"]
                .as_bool()
                .unwrap_or(true)),
        );
        if let Some(fb) = pending
            .get("external_fallback_models")
            .or_else(|| pending.get("opencode_fallback_models"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            worker_cfg.insert("externalFallbackModels".into(), Value::Array(fb.clone()));
            if pending["use_opencode"].as_bool() == Some(true) {
                worker_cfg.insert("opencodeFallbackModels".into(), Value::Array(fb.clone()));
            }
        }
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(worker_workspace_str));
    worker_cfg.insert("workspace".into(), json!(worker_workspace_str));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    worker_cfg.insert("codeExecEnabled".into(), json!(!read_only));
    worker_cfg.insert("workerReadOnly".into(), json!(read_only));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    let native_hint = pending.get("native_fallback_model").and_then(Value::as_str);
    if let Err(err) = apply_worker_external_runtime_admission(
        &mut worker_cfg,
        native_hint,
        client,
        owner,
        &[parent_conv_id, worker_conv_id.as_str()],
        &role_label,
        &tier,
        Some(data_root),
    ) {
        let cleanup = cleanup_managed_worker_worktree(
            &project_dir,
            &worker_workspace,
            branch.as_deref(),
            false,
            true,
        );
        if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
            eprintln!(
                "[coordination] failed cleaning up dependent worktree assignment={dep_asgn_id}: {cleanup}"
            );
        }
        persist_dependent_launch_failure(client, owner, row, &dep_asgn_id, "routefail", err);
        return LaunchClaimOutcome::Failed;
    }
    let effective_model = worker_cfg
        .get("model")
        .cloned()
        .unwrap_or_else(|| json!(worker_model));
    let effective_external_runtime = worker_cfg.get("externalRuntime").cloned();
    let mut defaults_settings = json!({
        "model": effective_model,
        "projectPath": worker_workspace_str,
        "canonicalProjectPath": project_path,
        "sessionRole": "task_worker_l2",
        "workerAssignmentId": dep_asgn_id,
        "parentConversationId": parent_conv_id,
        "_coordinatorSource": parent_conv_id,
        "codeExecEnabled": !read_only,
        "workerReadOnly": read_only,
        DELEGATED_WORKER_SCOPE_KEY: scope,
    });
    if let Some(ref sel) = effective_external_runtime {
        defaults_settings["externalRuntime"] = sel.clone();
    }
    if let Some(nf) = worker_cfg
        .get("nativeFallbackModel")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or(native_hint.filter(|s| !s.trim().is_empty()))
    {
        defaults_settings["nativeFallbackModel"] = json!(nf);
    }
    if let Some(auto_fb) = worker_cfg.get("autoFallbackOnFreeFailure") {
        defaults_settings["autoFallbackOnFreeFailure"] = auto_fb.clone();
    }
    if let Some(oc_fbs) = worker_cfg.get("opencodeFallbackModels") {
        defaults_settings["opencodeFallbackModels"] = oc_fbs.clone();
    }
    let defaults = json!({
        "allowCreate": true,
        "title": title,
        "createdAt": launch_now_ms,
        "settings": defaults_settings,
    });

    let turn_cmd = format!("delegate-dep-turn:{dep_asgn_id}");
    match enqueue_live_turn(
        client,
        owner,
        &worker_conv_id,
        &prompt,
        "virtual_user",
        worker_cfg,
        Some(defaults),
        None,
        true,
        false,
        &turn_cmd,
    ) {
        Ok(created) => {
            let attempt_id = created["attempt"]["attemptId"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let turn_id = created["turn"]["turnId"]
                .as_str()
                .or_else(|| created["outputTurn"]["turnId"].as_str())
                .unwrap_or("")
                .to_owned();
            let task_id = created["attempt"]["taskId"]
                .as_str()
                .unwrap_or("")
                .to_owned();

            let running_now_ms = now_unix_ms();
            let running_iso = now_iso();
            let mut next_doc = row.doc.clone();
            next_doc["status"] = json!("running");
            next_doc["workspace"] = json!(worker_workspace_str);
            next_doc["branch"] = json!(branch);
            next_doc["base_commit"] = json!(base_sha);
            next_doc["turn_id"] = json!(turn_id);
            next_doc["attempt_id"] = json!(attempt_id);
            next_doc["task_id"] = json!(task_id);
            next_doc["updated_at"] = json!(running_iso);
            next_doc["updated_at_ms"] = json!(running_now_ms);
            if let Some(obj) = next_doc.as_object_mut() {
                obj.remove("pending_launch");
                obj.remove("waiting_on");
            }
            let running_cmd = format!(
                "delegate-dep-running:{dep_asgn_id}:v{}",
                row.version.unwrap_or(0)
            );
            match record_put(
                client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &row.key,
                next_doc.clone(),
                row.version,
                &running_cmd,
            ) {
                Ok(rec) => {
                    row.doc = next_doc;
                    row.version = rec.get("version").and_then(Value::as_u64);
                }
                Err(_) => {
                    if let Ok(Some((_, mut live_doc, live_ver))) =
                        find_assignment(client, owner, &dep_asgn_id)
                    {
                        merge_enqueued_assignment_doc(
                            &mut live_doc,
                            &turn_id,
                            &attempt_id,
                            &task_id,
                            &running_iso,
                            running_now_ms,
                        );
                        if live_doc["workspace"].as_str().is_none_or(str::is_empty) {
                            live_doc["workspace"] = json!(worker_workspace_str);
                            live_doc["branch"] = json!(branch);
                            live_doc["base_commit"] = json!(base_sha);
                        }
                        if let Some(obj) = live_doc.as_object_mut() {
                            obj.remove("pending_launch");
                            obj.remove("waiting_on");
                        }
                        let merge_cmd = format!(
                            "delegate-dep-merge:{dep_asgn_id}:v{}",
                            live_ver.unwrap_or(0)
                        );
                        if let Ok(rec) = record_put(
                            client,
                            owner,
                            WORKER_ASSIGNMENT_NAMESPACE,
                            &row.key,
                            live_doc.clone(),
                            live_ver,
                            &merge_cmd,
                        ) {
                            row.doc = live_doc;
                            row.version = rec.get("version").and_then(Value::as_u64);
                        }
                    }
                }
            }

            let dep_board_keys = extract_board_task_keys(&row.doc);
            if !dep_board_keys.is_empty() {
                sync_board_for_assignment_lifecycle(
                    client,
                    owner,
                    &project_path,
                    parent_conv_id,
                    &dep_asgn_id,
                    &dep_board_keys,
                    BoardLifecycleSync::Dispatched,
                );
            }

            // Initialize optional independent review loop if configured.
            let mut review_loop_init_error: Option<String> = None;
            if let (Some(spec), Some(loop_id)) = (
                pending.get("review_spec").filter(|v| v.is_object()),
                pending
                    .get("review_loop_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
            ) {
                let subject = spec["subject"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&objective);
                let binding_rev = record_get(
                    client,
                    owner,
                    COORDINATION_BINDING_NAMESPACE,
                    &binding_key(owner, &project_path),
                )
                .ok()
                .and_then(|r| r.get("version").and_then(Value::as_u64));
                let loop_record = json!({
                    "loopId": loop_id,
                    "owner": owner,
                    "projectPath": project_path,
                    "coordinatorId": parent_conv_id,
                    "tenantId": client.tenant_id(),
                    "bindingRevision": binding_rev,
                    "title": title,
                    "subject": subject,
                    "reviewers": spec["reviewers"],
                    "authorAssignmentId": dep_asgn_id,
                    "rounds": [],
                    "outcome": Value::Null,
                    "createdAt": launch_now_ms,
                    "updatedAt": launch_now_ms,
                });
                let loop_key = review_loop_key(owner, &project_path, loop_id);
                if let Err(err) = record_put(
                    client,
                    owner,
                    REVIEW_LOOP_NAMESPACE,
                    &loop_key,
                    loop_record,
                    None,
                    &format!("review-loop-dep-init:{loop_id}"),
                ) {
                    eprintln!(
                        "launch_claimed_dependent_assignment: review loop init persistence failed assignment={dep_asgn_id} loop={loop_id}: {err}"
                    );
                    review_loop_init_error = Some(err);
                }
            }

            let mut launched = json!({
                "assignment_id": dep_asgn_id,
                "worker_conversation_id": worker_conv_id,
                "title": title,
                "branch": branch,
                "workspace": worker_workspace_str,
                "turn_id": turn_id,
            });
            if let Some(err) = review_loop_init_error {
                launched["review_loop_init_error"] = json!(err);
            }
            LaunchClaimOutcome::Launched(launched)
        }
        Err(err) if is_command_id_reused_error(&err) => {
            // A prior process already committed `delegate-dep-turn:{dep_asgn_id}`;
            // never delete its worktree or falsely mark it failed.
            eprintln!(
                "launch_claimed_dependent_assignment: assignment={dep_asgn_id} turn already committed ({turn_cmd}): {err}"
            );
            LaunchClaimOutcome::AlreadySubmitted
        }
        Err(err) => {
            let cleanup = cleanup_managed_worker_worktree(
                &project_dir,
                &worker_workspace,
                branch.as_deref(),
                false,
                true,
            );
            if cleanup.get("ok").and_then(Value::as_bool) == Some(false) {
                eprintln!(
                    "[coordination] failed cleaning up dependent worktree on launch error assignment={dep_asgn_id}: {cleanup}"
                );
            }
            persist_dependent_launch_failure(
                client,
                owner,
                row,
                &dep_asgn_id,
                "launchfail",
                format!(
                    "Failed auto-launching dependent worker after prerequisites completed: {err}"
                ),
            );
            LaunchClaimOutcome::Failed
        }
    }
}

fn claim_and_launch_waiting_assignment(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    row: &mut AssignmentRow,
    prereq_docs: &[Value],
    data_root: &Path,
) -> Option<LaunchClaimOutcome> {
    let dep_asgn_id = row.doc["assignment_id"]
        .as_str()
        .unwrap_or(&row.key)
        .to_owned();
    // Atomically claim the launch with expected_version CAS so concurrent
    // settlements or sweeps never double-launch the same dependent assignment.
    let mut claiming_doc = row.doc.clone();
    claiming_doc["status"] = json!("launching");
    claiming_doc["updated_at"] = json!(now_iso());
    claiming_doc["updated_at_ms"] = json!(now_unix_ms());
    let claim_cmd = format!(
        "delegate-dep-claim:{dep_asgn_id}:v{}",
        row.version.unwrap_or(0)
    );
    match record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &row.key,
        claiming_doc.clone(),
        row.version,
        &claim_cmd,
    ) {
        Ok(rec) => {
            row.doc = claiming_doc;
            row.version = rec.get("version").and_then(Value::as_u64);
        }
        Err(_) => return None,
    }
    Some(launch_claimed_dependent_assignment(
        client,
        owner,
        parent_conv_id,
        row,
        prereq_docs,
        data_root,
    ))
}

#[allow(clippy::too_many_arguments)]
fn advance_waiting_assignment(
    client: &StorageV2Client,
    owner: u64,
    snapshot: &mut AssignmentSnapshot,
    idx: usize,
    data_root: &Path,
    queue: &mut std::collections::VecDeque<(String, String)>,
    launched: &mut Vec<Value>,
    blocked: &mut Vec<Value>,
) -> bool {
    let Some((dep_asgn_id, parent_conv_id, deps, existing_waiting_on)) =
        snapshot.rows.get(idx).and_then(|row| {
            if row.doc["status"].as_str() != Some("waiting_dependencies") {
                return None;
            }
            let aid = row.doc["assignment_id"]
                .as_str()
                .unwrap_or(&row.key)
                .to_owned();
            let parent = row.doc["parent_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let deps = assignment_dependencies(&row.doc);
            let waiting_on: Vec<String> = row
                .doc
                .get("waiting_on")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Some((aid, parent, deps, waiting_on))
        })
    else {
        return false;
    };

    match evaluate_assignment_dependencies(client, owner, snapshot, &deps) {
        DepEval::Blocked { dep_id, reason } => {
            if let Some(row) = snapshot.rows.get_mut(idx) {
                if block_dependent_assignment(client, owner, row, &dep_id, &reason) {
                    blocked.push(json!({
                        "assignment_id": dep_asgn_id,
                        "blocked_by": dep_id,
                        "status": "blocked",
                    }));
                    queue.push_back((dep_asgn_id, "blocked".to_owned()));
                    return true;
                }
            }
            false
        }
        DepEval::StillWaiting(still_waiting) => {
            if still_waiting != existing_waiting_on {
                if let Some(row) = snapshot.rows.get_mut(idx) {
                    let mut next_doc = row.doc.clone();
                    next_doc["waiting_on"] = json!(still_waiting);
                    next_doc["updated_at"] = json!(now_iso());
                    next_doc["updated_at_ms"] = json!(now_unix_ms());
                    let cmd = format!(
                        "delegate-dep-progress:{dep_asgn_id}:v{}",
                        row.version.unwrap_or(0)
                    );
                    if let Ok(rec) = record_put(
                        client,
                        owner,
                        WORKER_ASSIGNMENT_NAMESPACE,
                        &row.key,
                        next_doc.clone(),
                        row.version,
                        &cmd,
                    ) {
                        row.doc = next_doc;
                        row.version = rec.get("version").and_then(Value::as_u64);
                    }
                }
            }
            false
        }
        DepEval::Ready(prereq_docs) => {
            let Some(row) = snapshot.rows.get_mut(idx) else {
                return false;
            };
            match claim_and_launch_waiting_assignment(
                client,
                owner,
                &parent_conv_id,
                row,
                &prereq_docs,
                data_root,
            ) {
                Some(LaunchClaimOutcome::Launched(entry)) => {
                    launched.push(entry);
                    true
                }
                Some(LaunchClaimOutcome::Failed) => {
                    queue.push_back((dep_asgn_id, "failed".to_owned()));
                    true
                }
                Some(LaunchClaimOutcome::AlreadySubmitted) | None => false,
            }
        }
    }
}

fn propagate_dependent_assignments(
    client: &StorageV2Client,
    owner: u64,
    parent_filter: Option<&str>,
    snapshot: &mut AssignmentSnapshot,
    mut queue: std::collections::VecDeque<(String, String)>,
    data_root: &Path,
) -> (Vec<Value>, Vec<Value>, usize) {
    let mut launched = Vec::new();
    let mut blocked = Vec::new();
    let mut transitioned = 0usize;

    while let Some((cur_id, cur_status)) = queue.pop_front() {
        let candidate_indices: Vec<usize> = snapshot
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, row)| {
                if let Some(want_parent) = parent_filter {
                    if row.doc["parent_conversation_id"].as_str() != Some(want_parent) {
                        return None;
                    }
                }
                if row.doc["status"].as_str() != Some("waiting_dependencies") {
                    return None;
                }
                let depends_on_cur = row
                    .doc
                    .get("dependencies")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().filter_map(Value::as_str).any(|d| d == cur_id));
                depends_on_cur.then_some(idx)
            })
            .collect();

        for idx in candidate_indices {
            if cur_status != "completed" {
                let Some(row) = snapshot.rows.get_mut(idx) else {
                    continue;
                };
                if row.doc["status"].as_str() != Some("waiting_dependencies") {
                    continue;
                }
                let dep_asgn_id = row.doc["assignment_id"]
                    .as_str()
                    .unwrap_or(&row.key)
                    .to_owned();
                if block_dependent_assignment(client, owner, row, &cur_id, &cur_status) {
                    blocked.push(json!({
                        "assignment_id": dep_asgn_id,
                        "blocked_by": cur_id,
                        "status": "blocked",
                    }));
                    queue.push_back((dep_asgn_id, "blocked".to_owned()));
                    transitioned += 1;
                }
                continue;
            }
            if advance_waiting_assignment(
                client,
                owner,
                snapshot,
                idx,
                data_root,
                &mut queue,
                &mut launched,
                &mut blocked,
            ) {
                transitioned += 1;
            }
        }
    }
    (launched, blocked, transitioned)
}

/// Inspect parked `waiting_dependencies` assignments owned by `parent_conv_id`
/// whenever a prerequisite `settled_assignment_id` reaches a terminal status.
/// - Reuses a single `list_owned_assignments` snapshot across the entire BFS
///   cascade and updates rows in memory as they transition.
/// - On `"completed"`: atomically CAS-claims ready dependents whose prerequisites
///   are all `"completed"`, prepares a fresh worktree (chaining off a single
///   unlanded same-repo prerequisite commit when applicable), injects upstream
///   evidence, and launches their live Worker Turn automatically.
/// - On non-`"completed"` (`"failed"` / `"cancelled"` / `"blocked"` / missing):
///   marks dependents `"blocked"` and cascades through any transitive dependents.
fn release_dependent_assignments(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    settled_assignment_id: &str,
    settled_status: &str,
    data_root: &Path,
) -> (Vec<Value>, Vec<Value>) {
    let rows = match list_owned_assignments(client, owner) {
        Ok(rows) => rows,
        Err(err) => {
            eprintln!(
                "release_dependent_assignments: failed listing owned assignments for owner={owner} settled={settled_assignment_id}: {err}"
            );
            return (Vec::new(), Vec::new());
        }
    };
    let mut snapshot = AssignmentSnapshot::from_rows(rows);
    let queue = std::collections::VecDeque::from([(
        settled_assignment_id.to_owned(),
        settled_status.to_owned(),
    )]);
    let (launched, blocked, _) = propagate_dependent_assignments(
        client,
        owner,
        Some(parent_conv_id),
        &mut snapshot,
        queue,
        data_root,
    );
    (launched, blocked)
}

/// Called by `execute_job.rs` / `composition.rs` after a delegated Worker
/// (`_delegatedWorkerScope`) commits its terminal Turn state. Updates the
/// durable assignment record and automatically enqueues (or steers/queues when
/// busy) an idempotent completion wake Turn on the parent Coordinator.
pub fn settle_delegated_worker_turn(
    client: &StorageV2Client,
    owner: u64,
    worker_conv_id: &str,
    scope: &Value,
    terminal_status: &str,
    final_content: &str,
    error_detail: Option<&str>,
    data_root: &Path,
) {
    settle_delegated_worker_attempt(
        client,
        owner,
        worker_conv_id,
        None,
        scope,
        terminal_status,
        final_content,
        error_detail,
        data_root,
        None,
    );
}

fn is_terminal_assignment_status(status: Option<&str>) -> bool {
    tofu_contracts::worker_assignment::is_terminal_status(status)
}

fn worker_restart_handoff_command_id(
    owner: u64,
    assignment_id: &str,
    successor_attempt_id: &str,
) -> String {
    let mut envelope = json!({
        "operation": "worker-restart-handoff",
        "owner_user_id": owner,
        "assignment_id": assignment_id,
        "successor_attempt_id": successor_attempt_id,
    });
    envelope.sort_all_objects();
    let digest = sha256_hex(&serde_json::to_vec(&envelope).unwrap_or_default());
    let short_digest = digest.get(..16).unwrap_or(&digest);
    let candidate =
        format!("worker-restart-handoff:{assignment_id}:{successor_attempt_id}:{short_digest}");
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("worker-restart-handoff:{owner}:{digest}")
    }
}

fn push_restart_predecessor(predecessors: &mut Vec<String>, attempt_id: &str) {
    let attempt_id = attempt_id.trim();
    if !attempt_id.is_empty() && !predecessors.iter().any(|known| known == attempt_id) {
        predecessors.push(attempt_id.to_owned());
    }
}

/// Every attempt id a restart chain replaced, oldest first. `restart_predecessors`
/// is the durable append-only list; records written before that list existed
/// carry only `restart_resumed_from`, which also names a replaced attempt and is
/// therefore treated as a member.
fn restart_predecessor_attempts(doc: &Value) -> Vec<String> {
    let mut predecessors = Vec::new();
    if let Some(list) = doc.get("restart_predecessors").and_then(Value::as_array) {
        for attempt_id in list.iter().filter_map(Value::as_str) {
            push_restart_predecessor(&mut predecessors, attempt_id);
        }
    }
    if let Some(latest) = doc.get("restart_resumed_from").and_then(Value::as_str) {
        push_restart_predecessor(&mut predecessors, latest);
    }
    predecessors
}

/// Update a delegated Worker's assignment record when a planned restart hands
/// execution off seamlessly to a storage-issued successor attempt, keeping the
/// assignment `running` without emitting a spurious `status=cancelled` notice.
pub fn record_delegated_worker_restart_handoff(
    client: &StorageV2Client,
    owner: u64,
    scope: &Value,
    previous_attempt_id: &str,
    successor_attempt_id: &str,
) -> Result<(), String> {
    let Some(assignment_id) = scope["assignmentId"].as_str() else {
        return Ok(());
    };
    if successor_attempt_id.is_empty() || successor_attempt_id == previous_attempt_id {
        return Ok(());
    }
    let expected_task_id = format!("conversation-attempt:{successor_attempt_id}");
    let handoff_record_converged = |doc: &Value| -> bool {
        let current_status = doc.get("status").and_then(Value::as_str);
        if is_terminal_assignment_status(current_status) {
            return true;
        }
        if let Some(current_attempt) = doc
            .get("attempt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if current_attempt != previous_attempt_id && current_attempt != successor_attempt_id {
                return true;
            }
            if current_attempt == successor_attempt_id
                && current_status == Some("running")
                && doc.get("task_id").and_then(Value::as_str) == Some(expected_task_id.as_str())
                && doc.get("restart_resumed_from").and_then(Value::as_str)
                    == Some(previous_attempt_id)
                && restart_predecessor_attempts(doc)
                    .iter()
                    .any(|predecessor| predecessor == previous_attempt_id)
                && doc
                    .get("settled_attempt_id")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                && doc
                    .get("parent_notified_status")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                && doc
                    .get("parent_notified_attempt_id")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                return true;
            }
        }
        false
    };
    // Exhausted CAS conflicts still accept a record already owned by this
    // successor: unrelated writers may keep bumping the version forever, so
    // repairing cosmetic/derived fields cannot converge, but the handoff
    // itself is durably satisfied and must not surface as a failure.
    let handoff_already_resolved = |doc: &Value| -> bool {
        let current_status = doc.get("status").and_then(Value::as_str);
        if is_terminal_assignment_status(current_status) {
            return true;
        }
        match doc
            .get("attempt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(current_attempt)
                if current_attempt != previous_attempt_id
                    && current_attempt != successor_attempt_id =>
            {
                true
            }
            Some(current_attempt)
                if current_attempt == successor_attempt_id && current_status == Some("running") =>
            {
                true
            }
            _ => false,
        }
    };
    let mut last_conflict: Option<String> = None;
    // CAS retry on `expected_version` conflicts (`mark_parent_notified_cas`
    // uses the same bounded loop). Re-read and re-validate the fetched record
    // on every attempt: a concurrent terminal settlement or newer attempt makes
    // the handoff a no-op, while an unrelated concurrent field write is
    // preserved and the successor handoff still lands.
    for _ in 0..4u32 {
        let (stored_key, mut doc, version) = match find_assignment(client, owner, assignment_id) {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(()),
            Err(err) => {
                return Err(format!(
                    "delegated worker restart handoff persistence failed assignment={assignment_id} successor={successor_attempt_id}: {err}"
                ));
            }
        };
        if handoff_record_converged(&doc) {
            return Ok(());
        }
        let mut restart_predecessors = restart_predecessor_attempts(&doc);
        push_restart_predecessor(&mut restart_predecessors, previous_attempt_id);
        if let Some(obj) = doc.as_object_mut() {
            obj.entry("owner".to_owned())
                .or_insert_with(|| json!(owner));
            obj.insert("status".into(), json!("running"));
            obj.insert("attempt_id".into(), json!(successor_attempt_id));
            obj.insert("task_id".into(), json!(expected_task_id));
            obj.insert("restart_resumed_from".into(), json!(previous_attempt_id));
            obj.insert("restart_predecessors".into(), json!(restart_predecessors));
            obj.insert("updated_at".into(), json!(now_iso()));
            obj.insert("updated_at_ms".into(), json!(now_unix_ms()));
            // The successor is now the live attempt: a previous attempt's
            // settlement or notification markers must not linger and let a
            // stale late settlement pass or suppress the successor's wake.
            obj.remove("settled_attempt_id");
            obj.remove("settled_empty");
            obj.remove("parent_notified_status");
            obj.remove("parent_notified_attempt_id");
        }
        let cmd = worker_restart_handoff_command_id(owner, assignment_id, successor_attempt_id);
        match record_put(
            client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &stored_key,
            doc,
            version,
            &cmd,
        ) {
            Ok(_) => return Ok(()),
            Err(err) if err.contains("database_conflict") => {
                last_conflict = Some(err);
            }
            Err(err) => {
                return Err(format!(
                    "delegated worker restart handoff persistence failed assignment={assignment_id} successor={successor_attempt_id}: {err}"
                ));
            }
        }
    }
    // Exhausted CAS conflicts: reconcile against the latest record before
    // surfacing an error, so a concurrently applied successor/terminal or
    // newer-attempt row is recognized as satisfied rather than cancelled.
    if let Ok(Some((_, doc, _))) = find_assignment(client, owner, assignment_id) {
        if handoff_already_resolved(&doc) {
            return Ok(());
        }
    }
    Err(format!(
        "delegated worker restart handoff persistence failed assignment={assignment_id} successor={successor_attempt_id}: {}",
        last_conflict.unwrap_or_else(|| "database_conflict".to_owned())
    ))
}

fn worker_wake_command_id(assignment_id: &str, attempt_token: &str, mapped_status: &str) -> String {
    format!("worker-wake:{assignment_id}:{attempt_token}:{mapped_status}")
}

/// Per-dispatch token binding a re-dispatch command id to the attempt it
/// supersedes and the exact instruction it carries. Storage rejects a reused
/// `command_id` whose request payload changed (`is_command_id_reused_error`),
/// so a fixed `dispatch-asgn:{assignment_id}` made every dispatch after a
/// completed attempt fail (or silently replay the old receipt). Including the
/// prior settled/active attempt id and an instruction digest keeps an identical
/// retry idempotent while giving a changed instruction/attempt a fresh receipt.
fn dispatch_attempt_token(doc: &Value, instruction: &str) -> String {
    let prior_attempt = doc
        .get("settled_attempt_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            doc.get("attempt_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("initial");
    let digest = sha256_hex(instruction.as_bytes());
    format!("{prior_attempt}-{}", &digest[..16])
}

fn needs_parent_wake(doc: &Value) -> bool {
    let status = doc["status"].as_str().unwrap_or("");
    if !matches!(status, "completed" | "failed" | "cancelled") {
        return false;
    }
    if doc
        .get("auto_retry_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return false;
    }
    if doc["parent_conversation_id"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
    {
        return false;
    }
    if doc["assignment_id"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty())
    {
        return false;
    }
    // Only retry rows settled by `settle_delegated_worker_attempt` (which stamps
    // `settled_attempt_id`), never coordinator-initiated `cancel_project_work`
    // rows or pre-contract historical records.
    let Some(settled_attempt) = doc["settled_attempt_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let notified_status = doc["parent_notified_status"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    let notified_attempt = doc["parent_notified_attempt_id"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    if notified_status != status {
        return true;
    }
    !(notified_attempt == settled_attempt || matches!(status, "completed" | "cancelled"))
}

/// One structured, correlatable worker-settlement trace record. The deferral
/// emission (`serve/execute_job.rs`) and the later settlement/orphan
/// classification share this exact field set and the same correlation ids so a
/// deferred attempt can be followed from `worker.deferred` to `worker.settled`.
///
/// `reason`, `error_detail` and `cancellation` are structured codes only: a
/// compact identifier token or a closed-set cancellation cause. Free-form
/// error/cancellation prose is classified to its code or omitted (`none` in
/// the log line, `null` in the record), so a trace line never leaks or breaks
/// on provider/caller prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSettlementTrace {
    pub event: &'static str,
    pub owner: u64,
    pub assignment_id: String,
    pub attempt_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub task_id: String,
    pub target_state: String,
    pub wake_queued: bool,
    pub reason: Option<String>,
    pub error_detail: Option<String>,
    pub cancellation: Option<String>,
}

impl WorkerSettlementTrace {
    pub fn record(&self) -> Value {
        json!({
            "event": self.event,
            "owner": self.owner,
            "assignment_id": self.assignment_id,
            "attempt_id": self.attempt_id,
            "conversation_id": self.conversation_id,
            "turn_id": self.turn_id,
            "task_id": self.task_id,
            "target_state": self.target_state,
            "wake_queued": self.wake_queued,
            "reason": self.reason,
            "error_detail": self.error_detail,
            "cancellation": self.cancellation,
        })
    }

    /// Stable `key=value` engine log line; no new log subsystem, just fields.
    pub fn log_line(&self) -> String {
        format!(
            "event={} owner={} assignment_id={} attempt_id={} conversation_id={} turn_id={} task_id={} target_state={} wake_queued={} reason={} error_detail={} cancellation={}",
            self.event,
            self.owner,
            self.assignment_id,
            self.attempt_id,
            self.conversation_id,
            self.turn_id,
            self.task_id,
            self.target_state,
            if self.wake_queued { "yes" } else { "no" },
            self.reason.as_deref().unwrap_or("none"),
            self.error_detail.as_deref().unwrap_or("none"),
            self.cancellation.as_deref().unwrap_or("none"),
        )
    }
}

/// A trace code is a compact ASCII identifier (`snake_case`, dotted, dashed,
/// path- or colon-qualified), never free prose: whitespace or punctuation
/// outside the identifier alphabet means the caller supplied prose, which is
/// not emitted into the structured log record.
fn structured_trace_token(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ':' | '/'))
    {
        return None;
    }
    Some(raw.to_owned())
}

/// The closed cancellation-cause token carried by a `ParentWakeContext`
/// cancellation line, never its prose note or legacy caller sentence.
fn cancellation_trace_token(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(record) = cancel_cause::parse(raw) {
        return Some(record.cause);
    }
    let candidate = raw
        .strip_prefix("cancelled (")
        .and_then(|rest| rest.split_once(')'))
        .map(|(cause, _)| cause)
        .unwrap_or(raw);
    if crate::engine::stop_attribution::is_stop_cause(candidate)
        || tofu_contracts::cancel_cause::CANCEL_CAUSES.contains(&candidate)
    {
        return Some(candidate.to_owned());
    }
    None
}

/// Classify the settlement's structured reason from the same fields the
/// parent wake context carries. Completion is always `completed`; a
/// cancellation prefers its closed-set cause, then a structured error code;
/// a failure prefers its structured error code. Free prose falls back to the
/// mapped target state, never to prose.
fn settlement_trace_reason(
    mapped_status: &str,
    error_detail: Option<&str>,
    cancellation: Option<&str>,
) -> String {
    if mapped_status == "completed" {
        return mapped_status.to_owned();
    }
    let error_code = structured_trace_token(error_detail);
    let cancel_code = cancellation_trace_token(cancellation);
    if mapped_status == "cancelled" {
        return cancel_code
            .or(error_code)
            .unwrap_or_else(|| mapped_status.to_owned());
    }
    error_code
        .or(cancel_code)
        .unwrap_or_else(|| mapped_status.to_owned())
}

#[allow(clippy::too_many_arguments)]
pub fn worker_settlement_trace(
    event: &'static str,
    owner: u64,
    assignment_id: &str,
    attempt_id: &str,
    conversation_id: &str,
    turn_id: &str,
    task_id: &str,
    target_state: &str,
    wake_queued: bool,
    reason: Option<&str>,
    error_detail: Option<&str>,
    cancellation: Option<&str>,
) -> WorkerSettlementTrace {
    WorkerSettlementTrace {
        event,
        owner,
        assignment_id: assignment_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        conversation_id: conversation_id.to_owned(),
        turn_id: turn_id.to_owned(),
        task_id: task_id.to_owned(),
        target_state: target_state.to_owned(),
        wake_queued,
        reason: reason.map(str::to_owned),
        error_detail: error_detail.map(str::to_owned),
        cancellation: cancellation.map(str::to_owned),
    }
}

pub fn emit_worker_settlement_trace(trace: &WorkerSettlementTrace) {
    eprintln!("tofu-engine serve: {}", trace.log_line());
}

#[cfg(test)]
mod message_decision_tests {
    use super::*;

    #[test]
    fn malformed_stored_message_returns_typed_error_without_panicking() {
        let mut malformed = json!("corrupt-message");
        assert_eq!(
            apply_message_decision(&mut malformed, "deferred", "note", 2),
            Err("invalid_message_record")
        );
        assert_eq!(malformed, json!("corrupt-message"));

        let mut stored = json!({"id": "m1", "revision": 2});
        let updated = apply_message_decision(&mut stored, "deferred", "note", 2).unwrap();
        assert_eq!(updated["decision"], json!("deferred"));
        assert_eq!(updated["decisionNote"], json!("note"));
        assert_eq!(updated["decisionAuto"], json!(false));
        assert_eq!(updated["revision"], json!(3));
        assert_eq!(stored["decision"], json!("deferred"));
    }
}

#[cfg(test)]
mod settlement_trace_tests {
    use super::*;

    #[test]
    fn worker_settlement_trace_carries_correlation_fields_for_deferral_and_settlement() {
        let deferred = worker_settlement_trace(
            "worker.deferred",
            7,
            "asgn-1",
            "att-1",
            "conv-worker",
            "turn-1",
            "conversation-attempt:att-1",
            "suspended",
            false,
            None,
            None,
            None,
        );
        let settled = worker_settlement_trace(
            "worker.settled",
            7,
            "asgn-1",
            "att-1",
            "conv-worker",
            "turn-1",
            "conversation-attempt:att-1",
            "failed",
            true,
            Some("quota_exhausted"),
            Some("quota_exhausted"),
            None,
        );
        for trace in [&deferred, &settled] {
            let rec = trace.record();
            assert_eq!(rec["assignment_id"], json!("asgn-1"));
            assert_eq!(rec["attempt_id"], json!("att-1"));
            assert_eq!(rec["conversation_id"], json!("conv-worker"));
            assert_eq!(rec["turn_id"], json!("turn-1"));
            assert_eq!(rec["task_id"], json!("conversation-attempt:att-1"));
            assert_eq!(rec["owner"], json!(7));
        }
        assert_eq!(deferred.record()["target_state"], json!("suspended"));
        assert_eq!(deferred.record()["wake_queued"], json!(false));
        assert_eq!(settled.record()["target_state"], json!("failed"));
        assert_eq!(settled.record()["wake_queued"], json!(true));
        assert_eq!(settled.record()["reason"], json!("quota_exhausted"));
        assert_eq!(settled.record()["error_detail"], json!("quota_exhausted"));
        assert_eq!(settled.record()["cancellation"], Value::Null);
        let line = settled.log_line();
        assert!(line.contains("event=worker.settled"), "{line}");
        assert!(line.contains("assignment_id=asgn-1"), "{line}");
        assert!(line.contains("attempt_id=att-1"), "{line}");
        assert!(line.contains("conversation_id=conv-worker"), "{line}");
        assert!(line.contains("turn_id=turn-1"), "{line}");
        assert!(line.contains("target_state=failed"), "{line}");
        assert!(line.contains("wake_queued=yes"), "{line}");
        assert!(line.contains("reason=quota_exhausted"), "{line}");
        assert!(line.contains("error_detail=quota_exhausted"), "{line}");
        assert!(line.contains("cancellation=none"), "{line}");
        assert!(deferred.log_line().contains("wake_queued=no"));
        assert!(deferred.log_line().contains("reason=none"), "{line}");
    }

    #[test]
    fn settlement_trace_classifies_structured_reason_and_drops_free_prose() {
        // Structured failure reason comes from ParentWakeContext's structured
        // error detail, while free provider prose never reaches the log line.
        let failure_prose =
            "Provider request delivery is unknown. Automatic replay stopped. secret@example.com";
        assert_eq!(structured_trace_token(Some(failure_prose)), None);
        assert_eq!(
            settlement_trace_reason("failed", Some(failure_prose), None),
            "failed"
        );
        assert_eq!(
            settlement_trace_reason("failed", Some("storage_unavailable"), None),
            "storage_unavailable"
        );

        // Cancellation uses the closed-set cause only; caller notes/legacy
        // prose are parsed away rather than copied into the trace.
        let coordinator = "cancelled (coordinator_cancel) by conversation=coord turn=turn-1 tool=cancel_project_work note=please stop, sensitive prose";
        assert_eq!(
            cancellation_trace_token(Some(coordinator)),
            Some("coordinator_cancel".into())
        );
        let planned = "cancelled (planned_restart) by restart=r-1 actor=supervisor cause=ship passed-by=supervisor_record forced=false";
        assert_eq!(
            cancellation_trace_token(Some(planned)),
            Some("planned_restart".into())
        );
        assert_eq!(
            cancellation_trace_token(Some("legacy caller note: do not leak this sentence")),
            None
        );
        assert_eq!(
            cancellation_trace_token(Some("unstructured prose words")),
            None
        );
        assert_eq!(
            settlement_trace_reason("cancelled", None, Some(coordinator)),
            "coordinator_cancel"
        );
        assert_eq!(
            settlement_trace_reason("cancelled", Some("restarted"), None),
            "restarted"
        );
        assert_eq!(
            settlement_trace_reason("cancelled", None, None),
            "cancelled"
        );
        assert_eq!(
            settlement_trace_reason("completed", None, None),
            "completed"
        );

        let trace = worker_settlement_trace(
            "worker.settled",
            7,
            "asgn-1",
            "att-1",
            "conv-worker",
            "turn-1",
            "conversation-attempt:att-1",
            "cancelled",
            true,
            Some("coordinator_cancel"),
            None,
            Some("coordinator_cancel"),
        );
        let rec = trace.record();
        assert_eq!(rec["reason"], json!("coordinator_cancel"));
        assert_eq!(rec["cancellation"], json!("coordinator_cancel"));
        let line = trace.log_line();
        assert!(line.contains("reason=coordinator_cancel"), "{line}");
        assert!(line.contains("error_detail=none"), "{line}");
        assert!(line.contains("cancellation=coordinator_cancel"), "{line}");
        assert!(!line.contains("secret@example.com"), "{line}");
        assert!(!line.contains("sensitive prose"), "{line}");
    }
}

struct ParentWakeContext<'a> {
    assignment_id: &'a str,
    worker_conv_id: &'a str,
    parent_conv_id: &'a str,
    scope_project_path: &'a str,
    workspace: &'a str,
    branch: Option<&'a str>,
    title: &'a str,
    mapped_status: &'a str,
    attempt_token: &'a str,
    head_sha: Option<&'a str>,
    diff_stat: Option<&'a str>,
    final_content: &'a str,
    error_detail: Option<&'a str>,
    cancellation: Option<&'a str>,
    auto_launched_deps: &'a [Value],
    blocked_deps: &'a [Value],
    advanced_review_loops: &'a [Value],
    settled_empty: bool,
}

fn mark_parent_notified_cas(
    client: &StorageV2Client,
    owner: u64,
    assignment_id: &str,
    attempt_token: &str,
    mapped_status: &str,
    initial_record: Option<(String, Value, Option<u64>)>,
) -> Option<(String, Value, Option<u64>)> {
    let mut current = match initial_record {
        Some(rec) => rec,
        None => find_assignment(client, owner, assignment_id)
            .ok()
            .flatten()?,
    };
    for _ in 0..4u32 {
        let (key, mut doc, version) = current;
        if doc.get("status").and_then(Value::as_str) != Some(mapped_status)
            || doc.get("settled_attempt_id").and_then(Value::as_str) != Some(attempt_token)
        {
            // Assignment moved on (e.g. reworked to a newer attempt); do not overwrite.
            return Some((key, doc, version));
        }
        if doc.get("parent_notified_status").and_then(Value::as_str) == Some(mapped_status)
            && doc
                .get("parent_notified_attempt_id")
                .and_then(Value::as_str)
                == Some(attempt_token)
        {
            return Some((key, doc, version));
        }
        if let Some(obj) = doc.as_object_mut() {
            obj.insert("parent_notified_attempt_id".into(), json!(attempt_token));
            obj.insert("parent_notified_status".into(), json!(mapped_status));
            obj.insert("parent_notified".into(), json!(true));
            obj.insert("updated_at".into(), json!(now_iso()));
            obj.insert("updated_at_ms".into(), json!(now_unix_ms()));
        }
        let ack_cmd = format!(
            "worker-wake-ack:{assignment_id}:{attempt_token}:{mapped_status}:v{}",
            version.unwrap_or(0)
        );
        match record_put(
            client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &key,
            doc.clone(),
            version,
            &ack_cmd,
        ) {
            Ok(rec) => {
                let next_ver = rec.get("version").and_then(Value::as_u64);
                return Some((key, doc, next_ver));
            }
            Err(err) if err.contains("database_conflict") => {
                current = find_assignment(client, owner, assignment_id)
                    .ok()
                    .flatten()?;
            }
            Err(err) => {
                eprintln!(
                    "mark_parent_notified_cas: failed stamping parent_notified_status assignment={assignment_id} status={mapped_status}: {err}"
                );
                return None;
            }
        }
    }
    None
}

fn send_and_record_parent_wake(
    client: &StorageV2Client,
    owner: u64,
    data_root: &Path,
    ctx: &ParentWakeContext<'_>,
    initial_record: Option<(String, Value, Option<u64>)>,
) -> Option<(String, Value, Option<u64>)> {
    let parent_model =
        resolve_conversation_model(client, owner, ctx.parent_conv_id, None, Some(data_root))
            .unwrap_or_else(|| "default".to_owned());
    let parent_doc = read_conversation_doc(client, owner, ctx.parent_conv_id, false).ok();
    let parent_project = parent_doc
        .as_ref()
        .and_then(|d| {
            d.get("settings")
                .or_else(|| d.get("metadata").and_then(|m| m.get("settings")))
        })
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .unwrap_or_else(|| ctx.scope_project_path.to_owned());

    let role = if parent_project == router_home_path(data_root, owner) {
        "global_router_l0"
    } else if parent_project == watchdog_home_path(data_root, owner) {
        "watchdog"
    } else {
        "project_coordinator_l1"
    };

    let wake_cfg = build_wake_execution_config(
        client,
        owner,
        &parent_model,
        role,
        &parent_project,
        parent_doc.as_ref(),
        Some(data_root),
    );

    let excerpt: String = ctx.final_content.chars().take(3000).collect();
    let mut notice = format!(
        "[Worker Settlement Notice · assignment_id={aid} · worker={worker} · status={status}]\n\
         Title: {title}\n\
         Workspace: {workspace}",
        aid = ctx.assignment_id,
        worker = ctx.worker_conv_id,
        status = ctx.mapped_status,
        title = ctx.title,
        workspace = ctx.workspace,
    );
    if let Some(b) = ctx.branch {
        notice.push_str(&format!("\nBranch: {b}"));
    }
    if let Some(sha) = ctx.head_sha {
        notice.push_str(&format!("\nHEAD commit: {sha}"));
    }
    if let Some(ds) = ctx.diff_stat {
        if !ds.is_empty() {
            notice.push_str(&format!("\nDiff stat:\n{ds}"));
        }
    }
    if let Some(err) = ctx.error_detail {
        notice.push_str(&format!("\nError: {err}"));
    }
    if let Some(cancellation) = ctx.cancellation {
        notice.push_str(&format!("\nCancellation: {cancellation}"));
    }
    if !excerpt.is_empty() {
        notice.push_str(&format!("\n\nWorker final output:\n{excerpt}"));
    }
    if !ctx.auto_launched_deps.is_empty() {
        let lines: Vec<String> = ctx
            .auto_launched_deps
            .iter()
            .map(|item| {
                format!(
                    "- {} (`{}` branch `{}`)",
                    item["assignment_id"].as_str().unwrap_or(""),
                    item["title"].as_str().unwrap_or(""),
                    item["branch"].as_str().unwrap_or("none"),
                )
            })
            .collect();
        notice.push_str(&format!(
            "\n\nAuto-launched ready dependent assignments:\n{}",
            lines.join("\n")
        ));
    }
    if !ctx.blocked_deps.is_empty() {
        let lines: Vec<String> = ctx
            .blocked_deps
            .iter()
            .map(|item| {
                format!(
                    "- {} (blocked by prerequisite `{}` = `{}`)",
                    item["assignment_id"].as_str().unwrap_or(""),
                    ctx.assignment_id,
                    ctx.mapped_status
                )
            })
            .collect();
        notice.push_str(&format!(
            "\n\nBlocked dependent assignments:\n{}",
            lines.join("\n")
        ));
    }
    if !ctx.advanced_review_loops.is_empty() {
        let lines: Vec<String> = ctx
            .advanced_review_loops
            .iter()
            .map(|lp| {
                let lid = lp["loop_id"].as_str().unwrap_or("");
                let st = lp["status"].as_str().unwrap_or("");
                let next = lp["next_step"].as_str().unwrap_or("");
                if next.is_empty() {
                    format!("- {lid}: status={st}")
                } else {
                    format!("- {lid}: status={st} — {next}")
                }
            })
            .collect();
        notice.push_str(&format!(
            "\n\nAuto-advanced review loops on settlement:\n{}",
            lines.join("\n")
        ));
    }
    if role == "global_router_l0" {
        notice.push_str("\n\nReview the Worker's evidence (`review_project_work` / `get_project_assignment`), update board state (`update_task_progress` — use `prune_terminal: true`, `prune_orphaned_dispatches: true`, or patch-mode `remove_titles` to keep the active board crisp while preserving 100% of durable task history), fan out ALL ready independent follow-up/recovery tasks in parallel in ONE turn (`ResourceClass::Unlimited`, picking cost-optimal `work_class`: `bulk_free` for inspection/search, `standard_coding`/`deep_reasoning` for complex implementation, `independent_review` for review), or reply concisely to tell the owner (non-`[SILENT]` replies on the Global Router are delivered to the owner's connected command chat; output `[SILENT]` alone when nothing needs to disturb the owner, and use `report_to_user` with kind `progress|decision|blocked|delivery` for durable Tofu deliverable cards).");
    } else if ctx.mapped_status != "completed" {
        notice.push_str("\n\nThis Worker ended without completing its deliverable. Immediately reconcile the task board (`update_task_progress` — never leave a dead worker masquerading as in_progress; use `prune_terminal: true`, `prune_orphaned_dispatches: true`, or patch-mode `remove_titles` to clear finished/orphaned rows while preserving durable task history), and if live Workers = 0 while ready or orphaned tasks remain, fan out ALL independent ready/recovery tasks in parallel in ONE turn (`delegate_project_work` with explicit `board_task_keys` and cost-optimal `work_class`: `bulk_free` for simple checks/search, `standard_coding`/`deep_reasoning` for complex architecture/coding, `independent_review` for review), or report a verified blocker to the owner (`report_to_user`).");
    } else {
        notice.push_str("\n\nReview the Worker's evidence (`review_project_work` / `get_project_assignment`), update the task board (`update_task_progress` — use `prune_terminal: true`, `prune_orphaned_dispatches: true`, or patch-mode `remove_titles` to keep the active board uncluttered while preserving durable task history), fan out ALL remaining ready independent tasks in parallel in ONE turn (`ResourceClass::Unlimited` with explicit `board_task_keys` and cost-optimal `work_class`), or report verified delivery to the owner (`report_to_user` with kind `progress|decision|blocked|delivery`).");
    }
    if ctx.settled_empty {
        notice.push_str("\n\nThis Worker ended with an empty result: the attempt reported completion but its final output was empty. Inspect the assignment evidence (`review_project_work` / `get_project_assignment`) and re-dispatch the assignment with a concrete instruction (`dispatch_project_assignment`) when the deliverable is still missing, rather than treating this settlement as delivery.");
    }
    if !parent_project.is_empty() {
        if let Some(hygiene) =
            board_hygiene_wake_notice(client, owner, &parent_project, ctx.parent_conv_id)
        {
            notice.push_str("\n\n");
            notice.push_str(&hygiene);
        }
    }

    let wake_cmd = worker_wake_command_id(ctx.assignment_id, ctx.attempt_token, ctx.mapped_status);
    let now_ms = now_unix_ms() as i64;
    let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
        owner_user_id: owner as i64,
        target_conv_id: ctx.parent_conv_id.to_owned(),
        semantic_key: format!("worker_settled:{}", ctx.assignment_id),
        kind: tofu_contracts::lead_inbox::LeadInboxKind::WorkerSettled,
        priority: tofu_contracts::lead_inbox::LeadInboxKind::WorkerSettled.default_priority(),
        source_conv_id: Some(ctx.worker_conv_id.to_owned()),
        subject_id: ctx.assignment_id.to_owned(),
        title: format!(
            "Worker {} ({}): {}",
            ctx.assignment_id, ctx.mapped_status, ctx.title
        ),
        summary: notice.clone(),
        payload: json!({
            "assignmentId": ctx.assignment_id,
            "workerConversationId": ctx.worker_conv_id,
            "attemptId": ctx.attempt_token,
            "status": ctx.mapped_status,
            "title": ctx.title,
            "workspace": ctx.workspace,
            "branch": ctx.branch,
            "headSha": ctx.head_sha,
            "settledEmpty": ctx.settled_empty,
            "errorDetail": ctx.error_detail,
        }),
        coalesced_count: 1,
        first_seen_ms: now_ms,
        last_seen_ms: now_ms,
        state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
        consumed_by_turn_id: None,
        consumed_at_ms: None,
    };
    let wake_res = super::lead_inbox::deliver_or_coalesce_lead_wake(
        client,
        owner,
        ctx.parent_conv_id,
        inbox_item,
        &format!(
            "Worker {} settled ({}): {}",
            ctx.assignment_id, ctx.mapped_status, ctx.title
        ),
        &notice,
        wake_cfg,
        &wake_cmd,
    );
    let delivered = match wake_res {
        Ok(_) => true,
        // `wake_cmd` is unique per `(assignment_id, attempt_token, mapped_status)`;
        // a receipt conflict proves an earlier crash/sweep already committed the wake.
        Err(ref err) if is_command_id_reused_error(err) => true,
        Err(ref err) => {
            eprintln!(
                "send_and_record_parent_wake: parent wake failed assignment={} parent={} cmd={wake_cmd}: {err}",
                ctx.assignment_id, ctx.parent_conv_id
            );
            false
        }
    };
    if !delivered {
        return None;
    }
    mark_parent_notified_cas(
        client,
        owner,
        ctx.assignment_id,
        ctx.attempt_token,
        ctx.mapped_status,
        initial_record,
    )
}

fn is_auto_checkpoint_excluded_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return true;
    }
    let p = Path::new(trimmed);
    for comp in p.components() {
        let Some(name) = comp.as_os_str().to_str() else {
            continue;
        };
        if matches!(
            name,
            ".git" | "scratch" | ".tofu-scratch" | "target" | "node_modules" | ".DS_Store"
        ) || name.starts_with(".removing-")
        {
            return true;
        }
    }
    let file_name = p.file_name().and_then(|s| s.to_str()).unwrap_or(trimmed);
    file_name == ".lock"
        || file_name.ends_with(".lock")
        || file_name.ends_with(".tmp")
        || file_name.ends_with(".swp")
        || file_name.ends_with(".pid")
}

/// Automatically stage and commit uncommitted verified edits inside a writable
/// isolated worker worktree on `completed` settlement (respecting `.gitignore`
/// and excluding `.git`/lockfiles/scratch) so `review_project_work(accept, land=true)`
/// never fails with `uncommitted_worktree_changes`.
fn auto_checkpoint_worker_worktree(
    project_path: &Path,
    workspace: &Path,
    assignment_id: &str,
) -> Option<String> {
    if !is_managed_worker_worktree(project_path, workspace) || !is_git_repo(workspace) {
        return None;
    }
    let raw_out = Command::new("git")
        .current_dir(workspace)
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=normal"])
        .output()
        .ok()?;
    if !raw_out.status.success() || raw_out.stdout.is_empty() {
        return None;
    }
    let mut allowed: Vec<String> = Vec::new();
    let mut entries = raw_out.stdout.split(|&b| b == 0).peekable();
    while let Some(rec) = entries.next() {
        if rec.len() < 4 {
            continue;
        }
        let x = rec[0];
        let y = rec[1];
        if let Ok(path) = std::str::from_utf8(&rec[3..]) {
            if !is_auto_checkpoint_excluded_path(path) && !allowed.iter().any(|p| p == path) {
                allowed.push(path.to_owned());
            }
        }
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            if let Some(orig) = entries.next() {
                if let Ok(orig_path) = std::str::from_utf8(orig) {
                    if !is_auto_checkpoint_excluded_path(orig_path)
                        && !allowed.iter().any(|p| p == orig_path)
                    {
                        allowed.push(orig_path.to_owned());
                    }
                }
            }
        }
    }
    if allowed.is_empty() {
        return None;
    }
    let mut add_cmd = Command::new("git");
    add_cmd.current_dir(workspace).args(["add", "-A", "--"]);
    for path in &allowed {
        add_cmd.arg(path);
    }
    if !add_cmd.output().ok()?.status.success() {
        return None;
    }
    let has_staged = Command::new("git")
        .current_dir(workspace)
        .args(["diff", "--cached", "--quiet"])
        .status()
        .ok()
        .is_some_and(|st| !st.success());
    if !has_staged {
        return None;
    }
    let mut commit_cmd = Command::new("git");
    commit_cmd.current_dir(workspace);
    let has_name = git_output(workspace, &["config", "--get", "user.name"])
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    let has_email = git_output(workspace, &["config", "--get", "user.email"])
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_name {
        commit_cmd.args(["-c", "user.name=ToFu Worker"]);
    }
    if !has_email {
        commit_cmd.args(["-c", "user.email=worker@tofu.local"]);
    }
    commit_cmd.args([
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        &format!("chore(worker): auto-checkpoint verified edits for {assignment_id}"),
    ]);
    if !commit_cmd.output().ok()?.status.success() {
        return None;
    }
    git_output(workspace, &["rev-parse", "HEAD"]).ok()
}

/// Wire `tofu_turn_lifecycle::review_loops::ready_to_advance_on_settlement`
/// directly into worker settlement so open review loops immediately spawn
/// independent reviewers, trigger rework rounds, or settle without waiting for
/// a manual Coordinator `poll` turn.
fn auto_advance_review_loops_on_settlement(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    assignment_id: &str,
    review_loop_id_hint: Option<&str>,
    data_root: &Path,
) -> Vec<Value> {
    use tofu_turn_lifecycle::review_loops;

    let mut candidate_loops: Vec<(String, Value)> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    if let Some(hint) = review_loop_id_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok((_, obj, _)) = find_validated_review_loop(client, owner, parent_conv_id, hint) {
            if obj.get("outcome").is_none_or(Value::is_null) && seen_ids.insert(hint.to_owned()) {
                candidate_loops.push((hint.to_owned(), obj));
            }
        }
    }
    if candidate_loops.is_empty() {
        let prefix = format!("{owner}:");
        if let Ok(rows) = record_list_all(client, owner, REVIEW_LOOP_NAMESPACE, Some(&prefix)) {
            for row in rows {
                let obj = &row["value"];
                if !obj.is_object() || obj.get("outcome").is_some_and(|v| !v.is_null()) {
                    continue;
                }
                if obj.get("coordinatorId").and_then(Value::as_str) != Some(parent_conv_id) {
                    continue;
                }
                let active = review_loops::active_workers(obj);
                if !active.contains_key(assignment_id) {
                    continue;
                }
                if let Some(lid) = obj
                    .get("loopId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if seen_ids.insert(lid.to_owned()) {
                        candidate_loops.push((lid.to_owned(), obj.clone()));
                    }
                }
            }
        }
    }

    let mut advanced = Vec::new();
    for (loop_id, loop_obj) in candidate_loops {
        let active = review_loops::active_workers(&loop_obj);
        let mut views = Map::new();
        for aid in active.keys() {
            if let Ok(Some((_, doc, _))) = find_assignment(client, owner, aid) {
                views.insert(aid.clone(), assignment_to_review_worker_view(&doc));
            }
        }
        if !review_loops::ready_to_advance_on_settlement(&loop_obj, assignment_id, &views) {
            continue;
        }
        if let Ok(summary) = advance_and_summarize_review_loop(
            client,
            owner,
            parent_conv_id,
            Some(data_root),
            &loop_id,
        ) {
            advanced.push(summary);
        }
    }
    advanced
}

#[allow(clippy::too_many_arguments)]
pub fn settle_delegated_worker_attempt(
    client: &StorageV2Client,
    owner: u64,
    worker_conv_id: &str,
    worker_attempt_id: Option<&str>,
    scope: &Value,
    terminal_status: &str,
    final_content: &str,
    error_detail: Option<&str>,
    data_root: &Path,
    // The stop that settled this attempt, when a stop of this process is what
    // cancelled it (`engine::stop_attribution`). Its cause, the restart that
    // asked for it and whether the attempt was force-settled are written into the
    // assignment record, so the Worker's own record names why it ended instead of
    // reading as a bare `cancelled`.
    stop_attribution: Option<&crate::engine::stop_attribution::StopAttribution>,
) {
    let Some(assignment_id) = scope["assignmentId"].as_str() else {
        return;
    };
    let Some(parent_conv_id) = scope["parentConversationId"].as_str() else {
        return;
    };
    let workspace = scope["workspace"].as_str().unwrap_or("");
    let scope_project_path = scope["projectPath"].as_str().unwrap_or("");
    let read_only = scope["readOnly"].as_bool().unwrap_or(false);
    let branch = scope["branch"].as_str();
    let base_commit = scope["baseCommit"].as_str();
    let title = scope["title"].as_str().unwrap_or(assignment_id);

    let declared_status = match terminal_status {
        "done" | "completed" => "completed",
        "aborted" | "cancelled" => "cancelled",
        _ => "failed",
    };

    // Auto-stage and commit verified worker changes in writable isolated
    // worktrees on `completed` settlement so `review_project_work(accept, land=true)`
    // never hits `uncommitted_worktree_changes`.
    let auto_checkpoint_commit = if declared_status == "completed"
        && !read_only
        && !workspace.is_empty()
        && !scope_project_path.is_empty()
    {
        auto_checkpoint_worker_worktree(
            Path::new(scope_project_path),
            Path::new(workspace),
            assignment_id,
        )
    } else {
        None
    };

    let head_sha = (!workspace.is_empty())
        .then(|| git_output(Path::new(workspace), &["rev-parse", "HEAD"]).ok())
        .flatten();
    let diff_stat = match (workspace.is_empty(), base_commit) {
        (false, Some(base)) => {
            git_output(Path::new(workspace), &["diff", "--stat", base, "HEAD"]).ok()
        }
        (false, None) => git_output(Path::new(workspace), &["status", "--short"]).ok(),
        _ => None,
    };
    // A Worker that reported `done`/`completed` with an empty final answer and
    // no new commit or diff produced nothing: settle it as an explicit
    // `failed` (`worker_empty_settlement`) instead of silently consuming the
    // assignment as `completed`. A real final answer or any new commit/diff
    // (`head != base` or non-empty diff stat) keeps the ordinary `completed`
    // path.
    let no_new_commit_or_diff = diff_stat
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
        && match (head_sha.as_deref(), base_commit) {
            (Some(head), Some(base)) if !base.trim().is_empty() => head.trim() == base.trim(),
            _ => true,
        };
    let mut settled_empty =
        declared_status == "completed" && final_content.trim().is_empty() && no_new_commit_or_diff;
    let mapped_status = if settled_empty {
        "failed"
    } else {
        declared_status
    };
    let error_detail = if settled_empty {
        Some("worker_empty_settlement")
    } else {
        error_detail
    };

    let mut cancellation: Option<String> = stop_attribution.map(|stop| stop.render());
    let explicit_attempt = worker_attempt_id.map(str::trim).filter(|s| !s.is_empty());
    let mut resolved_attempt_key = explicit_attempt.map(str::to_owned);
    let mut proj_for_cleanup = scope["projectPath"].as_str().unwrap_or("").to_owned();
    let mut just_settled = true;
    let mut auto_retry_requested = false;
    let mut settled_record: Option<(String, Value, Option<u64>)> = None;
    let mut trace_turn_id = String::new();
    let mut trace_task_id = String::new();

    if let Ok(Some((stored_key, mut doc, version))) = find_assignment(client, owner, assignment_id)
    {
        if let Some(p) = doc["project_path"].as_str().filter(|s| !s.is_empty()) {
            proj_for_cleanup = p.to_owned();
        }
        trace_turn_id = doc["turn_id"].as_str().unwrap_or("").to_owned();
        trace_task_id = doc["task_id"].as_str().unwrap_or("").to_owned();
        cancellation = cancellation.or_else(|| cancellation_attribution(&doc));
        if resolved_attempt_key.is_none() {
            resolved_attempt_key = doc
                .get("attempt_id")
                .or_else(|| doc.get("turn_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        let attempt_token = resolved_attempt_key.as_deref().unwrap_or("initial");
        // Idempotent terminal settlement fence: if this assignment is already
        // in the exact terminal status AND this attempt was already notified to
        // the parent Lead, do not re-emit a duplicate `[Worker Settlement Notice]`.
        // Never short-circuit when `doc["status"]` is still `"running"` (e.g.
        // a reworked or re-dispatched assignment)!
        let current_status = doc.get("status").and_then(Value::as_str);
        // Stale-attempt fence: ignore a settlement whose explicit
        // `worker_attempt_id` is neither the current attempt, the attempt that
        // already settled this row (idempotent terminal replay/retry), nor a
        // storage-issued restart successor of the current attempt that settled
        // before the assignment's handoff record was updated. This blocks a
        // late predecessor settlement from overwriting a live successor while
        // still letting the successor complete first and wake the parent.
        // Rework/re-dispatch resets `status` to `"running"` with a fresh
        // `attempt_id`, and `worker_attempt_id == None` (legacy / orphan
        // reconciliation callers) is never blocked here.
        if let Some(caller_attempt) = explicit_attempt {
            let current_attempt = doc
                .get("attempt_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let settled_attempt = doc
                .get("settled_attempt_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let stale_against_settled = settled_attempt
                .is_some_and(|settled| settled != caller_attempt && settled != "initial");
            let caller_is_current = current_attempt == Some(caller_attempt);
            let caller_already_settled_row = settled_attempt == Some(caller_attempt);
            let caller_already_notified_row = doc
                .get("parent_notified_attempt_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                == Some(caller_attempt);
            let current_is_terminal = is_terminal_assignment_status(current_status);
            // A handoff records every attempt it replaced in the append-only
            // `restart_predecessors` list (with `restart_resumed_from` naming
            // the latest one) and clears the predecessor's `settled_attempt_id`
            // / `parent_notified_*` markers, so the marker fence alone cannot
            // recognize a late predecessor settlement. Any recorded predecessor
            // is never the live successor (the handoff refuses
            // `successor == previous`), so a caller named by that history while
            // another attempt is current is stale.
            let caller_is_handoff_predecessor = !caller_is_current
                && restart_predecessor_attempts(&doc)
                    .iter()
                    .any(|predecessor| predecessor == caller_attempt);
            // A non-terminal row keeps the base settlement behavior: rework and
            // re-dispatch reset `status = "running"` with a fresh attempt, and a
            // pending row with an empty `attempt_id` accepts its first explicit
            // attempt settlement. Only a predecessor that already settled or
            // notified this row, or that the handoff recorded as replaced, may
            // not replay over the live attempt that replaced it. Once the
            // assignment is terminal (including coordinator-cancelled rows whose
            // `settled_attempt_id` was cleared), replay/retry is limited to
            // `current == caller` or `settled == caller`, so an unrecorded
            // successor can never overwrite the terminal outcome or wake the
            // parent.
            let caller_is_stale_settled_predecessor =
                !caller_is_current && (caller_already_settled_row || caller_already_notified_row);
            let caller_owns_terminal_row = caller_is_current || caller_already_settled_row;
            if current_is_terminal {
                if !caller_owns_terminal_row || stale_against_settled {
                    return;
                }
            } else if caller_is_stale_settled_predecessor || caller_is_handoff_predecessor {
                return;
            }
        }
        // Same-attempt terminal finality fence: once this exact attempt has a
        // durable terminal outcome, a later settlement of the same attempt must
        // not rewrite that outcome (status, error, final answer, commit
        // evidence) or emit another parent wake. The worker job's own terminal
        // path, orphan reconciliation and admission/refusal settling race on one
        // attempt and can label it differently (`failed` vs `cancelled`); the
        // first observed outcome is authoritative. The one exception is an
        // orphan-inferred fallback (`orphaned_no_live_worker` /
        // `orphaned_launching_no_payload`), which is not an observed attempt
        // outcome: a later observed settlement for the same attempt supersedes it
        // so completed work is not lost. Same-status replays still fall through
        // to the idempotent parent-wake retry below, and rework/re-dispatch
        // resets `status` to `"running"` with a fresh `attempt_id`.
        let settled_this_attempt = doc
            .get("settled_attempt_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            == Some(attempt_token);
        let inferred_orphan_settlement = matches!(
            doc.get("error_detail").and_then(Value::as_str),
            Some("orphaned_no_live_worker" | "orphaned_launching_no_payload")
        );
        let incoming_inferred_orphan = matches!(
            error_detail,
            Some("orphaned_no_live_worker" | "orphaned_launching_no_payload")
        );
        if is_terminal_assignment_status(current_status)
            && settled_this_attempt
            && current_status != Some(mapped_status)
            && !(inferred_orphan_settlement && !incoming_inferred_orphan)
        {
            return;
        }
        let already_notified_status = doc.get("parent_notified_status").and_then(Value::as_str);
        let already_notified_attempt = doc
            .get("parent_notified_attempt_id")
            .and_then(Value::as_str);
        if current_status == Some(mapped_status)
            && already_notified_status == Some(mapped_status)
            && (already_notified_attempt == Some(attempt_token)
                || matches!(mapped_status, "completed" | "cancelled"))
        {
            return;
        }
        let already_settled_this_attempt = current_status == Some(mapped_status)
            && doc.get("settled_attempt_id").and_then(Value::as_str) == Some(attempt_token);
        if already_settled_this_attempt {
            // Terminal state already persisted, but the prior parent wake failed
            // or crashed before acknowledgment; retry the idempotent wake below.
            just_settled = false;
            settled_empty = doc
                .get("settled_empty")
                .and_then(Value::as_bool)
                .unwrap_or(settled_empty);
            auto_retry_requested = settled_empty
                && doc
                    .get("auto_retry_requested")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            settled_record = Some((stored_key, doc, version));
        } else {
            let now_ms = now_unix_ms();
            let now_str = now_iso();
            let prior_retry_count = doc
                .get("auto_retry_decision")
                .and_then(|d| d.get("retry_count"))
                .and_then(Value::as_u64)
                .or_else(|| doc.get("auto_retry_count").and_then(Value::as_u64))
                .unwrap_or(0);
            let (decision_eligible, decision_reason, decision_retry_count, decision_requested) =
                if declared_status == "completed" {
                    if settled_empty {
                        if prior_retry_count == 0 {
                            (true, "empty_settlement_retry_requested", 1u64, true)
                        } else {
                            (false, "retry_attempt_also_empty", prior_retry_count, false)
                        }
                    } else {
                        (false, "valid_completion", prior_retry_count, false)
                    }
                } else {
                    (false, "not_empty_settlement", prior_retry_count, false)
                };
            auto_retry_requested = settled_empty && decision_requested;
            if let Some(obj) = doc.as_object_mut() {
                obj.entry("owner".to_owned())
                    .or_insert_with(|| json!(owner));
                obj.insert("status".into(), json!(mapped_status));
                obj.insert("settled_attempt_id".into(), json!(attempt_token));
                if settled_empty {
                    obj.insert("settled_empty".into(), json!(true));
                } else {
                    obj.remove("settled_empty");
                }
                if declared_status == "completed" {
                    obj.insert(
                        "auto_retry_decision".into(),
                        json!({
                            "eligible": decision_eligible,
                            "reason": decision_reason,
                            "retry_count": decision_retry_count,
                        }),
                    );
                    obj.insert("auto_retry_count".into(), json!(decision_retry_count));
                    obj.insert("auto_retry_requested".into(), json!(decision_requested));
                }
                // Do NOT stamp `parent_notified_*` until `enqueue_or_steer_live_turn`
                // durably succeeds below; clear any stale markers from prior attempts.
                obj.remove("parent_notified_attempt_id");
                obj.remove("parent_notified_status");
                if declared_status == "completed" {
                    obj.insert("parent_notified".into(), json!(false));
                }
                obj.remove("pending_launch");
                obj.remove("waiting_on");
                obj.insert("updated_at".into(), json!(now_str));
                obj.insert("updated_at_ms".into(), json!(now_ms));
                obj.insert("completed_at".into(), json!(now_str));
                obj.insert("head_commit".into(), json!(head_sha));
                obj.insert("diff_stat".into(), json!(diff_stat));
                if let Some(ref cp_sha) = auto_checkpoint_commit {
                    obj.insert("auto_checkpoint_commit".into(), json!(cp_sha));
                }
                let summary: String = final_content
                    .chars()
                    .take(FINAL_ANSWER_SUMMARY_CHARS)
                    .collect();
                obj.insert("final_answer".into(), json!(summary));
                if let Some(err) = error_detail {
                    obj.insert("error_detail".into(), json!(err));
                } else {
                    // A clean outcome carries no error code; never leave a
                    // previous attempt's or an orphan inference's code behind.
                    obj.remove("error_detail");
                }
                // The stop that ended this attempt, in the attempt's own record: the
                // closed-set cause, the restart that asked for it (or the fact that
                // none was passed) and whether it was force-settled.
                if let Some(stop) = stop_attribution {
                    obj.insert("cancel_stop".into(), stop.to_json());
                }
            }
            let cmd = format!("worker-settle:{assignment_id}:{attempt_token}:{mapped_status}");
            let Ok(rec) = record_put(
                client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &stored_key,
                doc.clone(),
                version,
                &cmd,
            ) else {
                // Another concurrent settlement call already won the version CAS on
                // this assignment record; skip emitting a duplicate parent wake.
                return;
            };
            let settled_ver = rec.get("version").and_then(Value::as_u64);
            settled_record = Some((stored_key, doc, settled_ver));
        }
    }

    // First empty settlement requests an automatic retry decision and stays
    // silent to the parent; only a subsequent empty (or non-retryable)
    // settlement emits the ordinary single parent failure notice.
    if auto_retry_requested {
        return;
    }

    if just_settled
        && matches!(mapped_status, "failed" | "cancelled")
        && !proj_for_cleanup.is_empty()
        && !workspace.is_empty()
    {
        let _ = cleanup_settled_worker_worktree_if_merged(
            Path::new(&proj_for_cleanup),
            Path::new(workspace),
            branch,
            true,
        );
    }

    let settled_board_keys = settled_record
        .as_ref()
        .map(|(_, doc, _)| extract_board_task_keys(doc))
        .unwrap_or_default();
    let review_loop_id_hint = settled_record
        .as_ref()
        .and_then(|(_, doc, _)| doc.get("review_loop_id").and_then(Value::as_str))
        .or_else(|| scope.get("reviewLoopId").and_then(Value::as_str))
        .map(str::to_owned);
    if just_settled && !proj_for_cleanup.is_empty() {
        sync_board_for_assignment_lifecycle(
            client,
            owner,
            &proj_for_cleanup,
            parent_conv_id,
            assignment_id,
            &settled_board_keys,
            BoardLifecycleSync::Settled {
                status: mapped_status,
                head_commit: head_sha.as_deref(),
                error_detail,
            },
        );
    }

    let (auto_launched_deps, blocked_deps) = if just_settled {
        release_dependent_assignments(
            client,
            owner,
            parent_conv_id,
            assignment_id,
            mapped_status,
            data_root,
        )
    } else {
        (Vec::new(), Vec::new())
    };

    let advanced_review_loops = if just_settled {
        auto_advance_review_loops_on_settlement(
            client,
            owner,
            parent_conv_id,
            assignment_id,
            review_loop_id_hint.as_deref(),
            data_root,
        )
    } else {
        Vec::new()
    };

    let attempt_token = resolved_attempt_key.as_deref().unwrap_or("initial");
    let wake_ctx = ParentWakeContext {
        assignment_id,
        worker_conv_id,
        parent_conv_id,
        scope_project_path,
        workspace,
        branch,
        title,
        mapped_status,
        attempt_token,
        head_sha: head_sha.as_deref(),
        diff_stat: diff_stat.as_deref(),
        final_content,
        error_detail,
        cancellation: cancellation.as_deref(),
        auto_launched_deps: &auto_launched_deps,
        blocked_deps: &blocked_deps,
        advanced_review_loops: &advanced_review_loops,
        settled_empty,
    };
    let trace_reason = settlement_trace_reason(
        wake_ctx.mapped_status,
        wake_ctx.error_detail,
        wake_ctx.cancellation,
    );
    let trace_error_detail = structured_trace_token(wake_ctx.error_detail);
    let trace_cancellation = cancellation_trace_token(wake_ctx.cancellation);
    let wake_queued =
        send_and_record_parent_wake(client, owner, data_root, &wake_ctx, settled_record).is_some();
    emit_worker_settlement_trace(&worker_settlement_trace(
        "worker.settled",
        owner,
        assignment_id,
        attempt_token,
        worker_conv_id,
        &trace_turn_id,
        &trace_task_id,
        mapped_status,
        wake_queued,
        Some(&trace_reason),
        trace_error_detail.as_deref(),
        trace_cancellation.as_deref(),
    ));
}

/// Inspect the bound Coordinator's current `project.coordinator.progress.v1`
/// board and live Worker jobs, returning a concise proactive board-hygiene
/// wake notice whenever orphaned `active_dispatch` rows or any finished
/// (`completed`/`cancelled`) rows exist on the active board.
pub(crate) fn board_hygiene_wake_notice(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
) -> Option<String> {
    let norm = normalize_project_path(project_path);
    if norm.is_empty() {
        return None;
    }
    let head_key = tofu_turn_lifecycle::progress::head_key(owner as i64, &norm);
    let row = record_get(
        client,
        owner,
        tofu_contracts::coordinator_board::namespace(),
        &head_key,
    )
    .ok()?;
    let head = row.get("value").filter(|v| v.is_object())?;
    if head.pointer("/scope/coordinatorId").and_then(Value::as_str) != Some(coordinator_id) {
        return None;
    }
    let board = head.get("board").filter(|v| v.is_object())?;
    let tasks = board.get("tasks").and_then(Value::as_array)?;

    // Identify candidate open `active_dispatch` rows and cross-check liveness
    // against authoritative `worker_job.active.list` and assignment records.
    let mut dispatch_ids: Vec<&str> = Vec::new();
    for task in tasks {
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "pending" | "in_progress") {
            continue;
        }
        if task.pointer("/blocker/kind").and_then(Value::as_str) == Some("active_dispatch") {
            if let Some(aid) = task
                .pointer("/blocker/assignmentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                dispatch_ids.push(aid);
            }
        }
    }

    let orphaned_count = if dispatch_ids.is_empty() {
        0
    } else {
        let (jobs_ok, live_tasks, live_convs) =
            match list_active_conversation_jobs(client, owner, None) {
                Ok(jobs) => {
                    let mut lt = HashSet::new();
                    let mut lc = HashSet::new();
                    for job in &jobs {
                        if let Some(tid) = job_task_id(job) {
                            lt.insert(tid.to_owned());
                        }
                        if let Some(cid) = job_conversation_id(job) {
                            lc.insert(cid.to_owned());
                        }
                    }
                    (true, lt, lc)
                }
                Err(_) => (false, HashSet::new(), HashSet::new()),
            };
        let mut count = 0usize;
        for aid in dispatch_ids {
            let is_orphan = match find_assignment(client, owner, aid) {
                Ok(Some((_, doc, _))) => {
                    let st = doc["status"].as_str().unwrap_or("");
                    if matches!(
                        st,
                        "completed"
                            | "done"
                            | "failed"
                            | "cancelled"
                            | "aborted"
                            | "revoked"
                            | "rejected"
                    ) {
                        true
                    } else if jobs_ok {
                        let wconv = doc["worker_conversation_id"].as_str().unwrap_or("");
                        let tid = doc["task_id"].as_str().unwrap_or("");
                        let is_live = (!tid.is_empty() && live_tasks.contains(tid))
                            || (!wconv.is_empty() && live_convs.contains(wconv));
                        !is_live
                    } else {
                        false
                    }
                }
                Ok(None) => {
                    let in_dispatch =
                        project_dispatch_get(client, owner, &norm, "assignments", aid)
                            .ok()
                            .and_then(|r| r.get("value").cloned())
                            .is_some_and(|v| v.is_object());
                    !in_dispatch
                }
                Err(_) => false,
            };
            if is_orphan {
                count += 1;
            }
        }
        count
    };

    tofu_turn_lifecycle::continuation::board_hygiene_notice(board, orphaned_count)
}

/// Durable per-`(conversation_id, board_revision)` record for Coordinator
/// settlement revival: proves one typed continuation was enqueued and, when the
/// same revision settles again unchanged, carries the typed stalled-board signal.
pub const BOARD_REVIVAL_NAMESPACE: &str = "project.coordinator.board_revival.v1";
pub const BOARD_REVIVAL_KIND: &str = "coordinator_board_revival";
pub const BOARD_STALLED_SIGNAL_KIND: &str = "coordinator_board_stalled";

/// Outcome of the settlement board-revival pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorBoardRevivalOutcome {
    NoAction,
    Enqueued {
        board_revision: u64,
        actionable: usize,
        command_id: String,
    },
    StalledSignal {
        board_revision: u64,
        actionable: usize,
        signal_key: String,
    },
}

impl CoordinatorBoardRevivalOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoAction => "no_action",
            Self::Enqueued { .. } => "revival_enqueued",
            Self::StalledSignal { .. } => "stalled_board_signal",
        }
    }
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn active_question_ids_for_coordinator(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
) -> HashSet<String> {
    let mut ids = HashSet::new();
    if owner == 0 || coordinator_id.is_empty() {
        return ids;
    }
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(client, owner, QUESTIONS_NAMESPACE, Some(&prefix)) else {
        return ids;
    };
    for row in rows {
        let val = &row["value"];
        if val
            .get("owner")
            .and_then(Value::as_i64)
            .is_some_and(|row_owner| row_owner != owner as i64)
        {
            continue;
        }
        let cid = val
            .get("coordinatorId")
            .or_else(|| val.get("conversationId"))
            .or_else(|| val.get("conv_id"))
            .and_then(Value::as_str);
        if cid != Some(coordinator_id) {
            continue;
        }
        if json_truthy(val.get("answeredAt"))
            || json_truthy(val.get("withdrawnAt"))
            || json_truthy(val.get("defaultAcceptedAt"))
            || val
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| !matches!(s, "open" | "pending"))
        {
            continue;
        }
        if let Some(qid) = val
            .get("guidanceId")
            .or_else(|| val.get("questionId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ids.insert(qid.to_owned());
        }
    }
    ids
}

fn live_assignment_ids_for_project(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    live_tasks: &HashSet<String>,
    live_convs: &HashSet<String>,
) -> HashSet<String> {
    let mut live = HashSet::new();
    let norm = normalize_project_path(project_path);
    let Ok(rows) = list_owned_assignments(client, owner) else {
        return live;
    };
    for (_, doc, _) in rows {
        let row_proj = doc
            .get("project_path")
            .or_else(|| doc.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        let parent = doc
            .get("parent_conversation_id")
            .or_else(|| doc.get("parentConversationId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if row_proj != norm && parent != coordinator_id {
            continue;
        }
        let Some(aid) = doc
            .get("assignment_id")
            .or_else(|| doc.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let task_id = doc
            .get("task_id")
            .or_else(|| doc.get("taskId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let attempt_id = doc
            .get("attempt_id")
            .or_else(|| doc.get("attemptId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let worker_conv = doc
            .get("worker_conversation_id")
            .or_else(|| doc.get("workerConversationId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let attempt_task = format!("conversation-attempt:{attempt_id}");
        let has_live_job = (!task_id.is_empty() && live_tasks.contains(task_id))
            || (!attempt_id.is_empty() && live_tasks.contains(&attempt_task))
            || (!worker_conv.is_empty() && live_convs.contains(worker_conv));
        if has_live_job {
            live.insert(aid.to_owned());
        }
    }
    live
}

fn render_board_revival_prompt(
    project_path: &str,
    board_revision: u64,
    board_updated_at: u64,
    assessment: &tofu_turn_lifecycle::progress::BoardRevivalAssessment,
    task_keys: &[String],
    board: &Value,
) -> String {
    let title_for = |key: &str| -> String {
        task_keys
            .iter()
            .position(|k| k == key)
            .and_then(|idx| {
                board
                    .get("tasks")
                    .and_then(Value::as_array)
                    .and_then(|t| t.get(idx))
            })
            .and_then(|task| task.get("title").and_then(Value::as_str))
            .map(|title| title.chars().take(160).collect())
            .unwrap_or_else(|| key.to_owned())
    };
    let mut lines = vec![
        "[Coordinator board revival]".to_owned(),
        format!("Project: {project_path}"),
        format!(
            "Board revision: {board_revision} (updatedAt {board_updated_at}); no live Worker or Turn is running.",
        ),
        format!(
            "The board still has {} actionable row(s) that need Coordinator action:",
            assessment.actionable_count()
        ),
    ];
    let mut add = |heading: &str, keys: &[String]| {
        if keys.is_empty() {
            return;
        }
        lines.push(format!("{heading}:"));
        for key in keys {
            lines.push(format!("- {} ({})", title_for(key), key));
        }
    };
    add("Ready to dispatch", &assessment.ready_task_keys);
    add("Orphaned dispatch", &assessment.orphaned_task_keys);
    add("Dangling decision", &assessment.dangling_decision_task_keys);
    add(
        "Actionable external wait (recheck)",
        &assessment.recheckable_external_wait_task_keys,
    );
    add(
        "Unverified in_progress (no linked live Worker)",
        &assessment.unverified_in_progress_task_keys,
    );
    lines.push(String::new());
    lines.push(
        "Take concrete action now and update the task board (`update_task_progress`): dispatch independent ready work in parallel with `delegate_project_work` passing `board_task_keys`, resume or replace orphaned dispatches, link a live Worker or close/cancel unverified in_progress rows, run read-only readiness probes for external waits, and open a real ask_human card or unblock dangling decisions. If nothing can proceed, record a verified blocker. Leaving the board unchanged will emit a stalled-board signal instead of re-waking this conversation.".to_owned(),
    );
    lines.join("\n")
}

/// Settlement-time Coordinator board revival shared by `tofu-engine serve` and
/// embedded `tofu-server` settlement observers.
///
/// Evaluates the bound Coordinator's board only when no live Worker, active
/// Coordinator Turn, or queued Turn exists. When actionable rows remain, it
/// enqueues exactly one typed continuation keyed by `(conversation_id,
/// board_revision)`; settling again with the same unchanged revision never
/// re-wakes and instead records a typed stalled-board signal.
pub fn maybe_revive_coordinator_board(
    client: &StorageV2Client,
    owner: u64,
    conversation_id: &str,
    project_path_hint: Option<&str>,
    data_root: Option<&Path>,
) -> CoordinatorBoardRevivalOutcome {
    if owner == 0 || conversation_id.trim().is_empty() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let conv_id = conversation_id.trim();
    let mut project_path = project_path_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if project_path.is_none() {
        if let Ok(doc) = read_conversation_doc(client, owner, conv_id, false) {
            project_path = doc
                .get("settings")
                .or_else(|| doc.pointer("/metadata/settings"))
                .and_then(|s| s.get("projectPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    let Some(raw_project) = project_path else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let mut project_path = normalize_project_path(&raw_project);
    if project_path.is_empty() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    if let Some(root) = data_root {
        let norm = normalize_project_path(&project_path);
        if norm == router_home_path(root, owner) || norm == watchdog_home_path(root, owner) {
            return CoordinatorBoardRevivalOutcome::NoAction;
        }
    }
    let binding_row = match record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &project_path),
    ) {
        Ok(row) => row,
        Err(_) => return CoordinatorBoardRevivalOutcome::NoAction,
    };
    let binding = &binding_row["value"];
    if binding
        .get("availability")
        .and_then(Value::as_str)
        .unwrap_or("available")
        != "available"
    {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    if binding.get("conversationId").and_then(Value::as_str) != Some(conv_id) {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let binding_revision = binding_row
        .get("version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if binding_revision == 0 {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    if let Some(declared) = binding
        .get("projectPath")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|p| !p.is_empty())
    {
        project_path = declared;
    }
    let active_jobs = match list_active_conversation_jobs(client, owner, None) {
        Ok(jobs) => jobs,
        Err(_) => return CoordinatorBoardRevivalOutcome::NoAction,
    };
    let mut live_tasks: HashSet<String> = HashSet::new();
    let mut live_convs: HashSet<String> = HashSet::new();
    for job in &active_jobs {
        if let Some(tid) = job_task_id(job) {
            live_tasks.insert(tid.to_owned());
        }
        if let Some(cid) = job_conversation_id(job) {
            live_convs.insert(cid.to_owned());
        }
    }
    if live_convs.contains(conv_id) {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    match has_queued_turn_or_skip(client, owner, conv_id) {
        Ok(false) => {}
        _ => return CoordinatorBoardRevivalOutcome::NoAction,
    }

    let head_key = tofu_turn_lifecycle::progress::head_key(owner as i64, &project_path);
    let head_row = match record_get(
        client,
        owner,
        tofu_contracts::coordinator_board::namespace(),
        &head_key,
    ) {
        Ok(row) => row,
        Err(_) => return CoordinatorBoardRevivalOutcome::NoAction,
    };
    let head = &head_row["value"];
    if !head.is_object() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let Some(scope) = head.get("scope").filter(|v| v.is_object()) else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let scope_ok = scope.get("owner").and_then(Value::as_i64) == Some(owner as i64)
        && scope
            .get("projectPath")
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .as_deref()
            == Some(project_path.as_str())
        && scope.get("coordinatorId").and_then(Value::as_str) == Some(conv_id)
        && scope.get("bindingRevision").and_then(Value::as_u64) == Some(binding_revision);
    if !scope_ok {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let Some(board) = head.get("board").filter(|v| v.is_object()) else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let Some(tasks) = board.get("tasks").and_then(Value::as_array) else {
        return CoordinatorBoardRevivalOutcome::NoAction;
    };
    let board_revision = board.get("revision").and_then(Value::as_u64).unwrap_or(0);
    if board_revision == 0 {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let task_keys: Vec<String> = match head
        .get("taskKeys")
        .and_then(Value::as_array)
        .filter(|arr| arr.len() == tasks.len())
    {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        None => tofu_turn_lifecycle::task_history::plan_transition_in_memory(
            &Value::Null,
            &[],
            board,
            &Map::new(),
            false,
        ),
    };
    if task_keys.len() != tasks.len() {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }

    let live_ids = live_assignment_ids_for_project(
        client,
        owner,
        &project_path,
        conv_id,
        &live_tasks,
        &live_convs,
    );
    let active_question_ids = active_question_ids_for_coordinator(client, owner, conv_id);
    let evidence_rows = tofu_turn_lifecycle::progress::build_board_evidence_rows(
        board,
        &task_keys,
        &live_ids,
        &active_question_ids,
    );
    let now_ms = now_unix_ms() as i64;
    if !tofu_turn_lifecycle::progress::board_needs_revival(board, &live_ids, &evidence_rows, now_ms)
    {
        return CoordinatorBoardRevivalOutcome::NoAction;
    }
    let assessment = tofu_turn_lifecycle::progress::board_revival_assessment(
        board,
        &live_ids,
        &evidence_rows,
        now_ms,
    );
    let board_updated_at = board.get("updatedAt").and_then(Value::as_u64).unwrap_or(0);
    let record_key = format!("{owner}:{conv_id}:{board_revision}");
    let facts_key = format!("{owner}:{conv_id}:revival_facts");
    let existing = record_get(client, owner, BOARD_REVIVAL_NAMESPACE, &record_key)
        .ok()
        .filter(|row| row["value"].is_object());
    // Fact-level idempotency across board revisions: a read-only probe loop
    // that rewrites summary/progress prose (bumping `board_revision`) but
    // leaves the actionable row facts unchanged never receives a second wake.
    // Only a changed fact signature (new/changed actionable row, or an arrived
    // time point) or a new `(conversation_id, board_revision)` may enqueue.
    let facts_unchanged = record_get(client, owner, BOARD_REVIVAL_NAMESPACE, &facts_key)
        .ok()
        .filter(|row| row["value"].is_object())
        .is_some_and(|row| {
            row["value"]["outcome"].as_str() == Some("revival_enqueued")
                && row["value"]["factSignature"].as_str()
                    == Some(assessment.fact_signature.as_str())
        });
    let mut base_record = json!({
        "kind": BOARD_REVIVAL_KIND,
        "owner": owner,
        "projectPath": project_path,
        "coordinatorId": conv_id,
        "bindingRevision": binding_revision,
        "boardRevision": board_revision,
        "boardUpdatedAt": board_updated_at,
        "actionable": assessment.actionable_count(),
        "factSignature": assessment.fact_signature.clone(),
        "assessment": assessment.to_json(),
    });
    if existing.is_some() || facts_unchanged {
        // Same `(conversation_id, board_revision)` (or a new revision with
        // identical actionable facts) already received its one typed
        // continuation. Emit a typed stalled-board signal AND a durable
        // `router.owner.attention.v1` record so the Owner Attention Center &
        // Global Router surface the stall immediately instead of silent
        // dead-lettering; never re-wake the stalled Coordinator itself.
        base_record["outcome"] = json!("stalled_board");
        base_record["signalKind"] = json!(BOARD_STALLED_SIGNAL_KIND);
        base_record["status"] = json!("stalled");
        let _ = record_put(
            client,
            owner,
            BOARD_REVIVAL_NAMESPACE,
            &record_key,
            base_record,
            None,
            &format!("board-revival-stalled:{conv_id}:{board_revision}"),
        );
        emit_board_stalled_owner_attention(
            client,
            owner,
            &project_path,
            conv_id,
            binding_revision,
            board_revision,
            board_updated_at,
            &assessment,
            &task_keys,
            board,
            data_root,
        );
        return CoordinatorBoardRevivalOutcome::StalledSignal {
            board_revision,
            actionable: assessment.actionable_count(),
            signal_key: record_key,
        };
    }

    let prompt = render_board_revival_prompt(
        &project_path,
        board_revision,
        board_updated_at,
        &assessment,
        &task_keys,
        board,
    );
    let model = resolve_conversation_model(client, owner, conv_id, None, data_root)
        .unwrap_or_else(|| "default".to_owned());
    let conv_doc = read_conversation_doc(client, owner, conv_id, false).ok();
    let mut config = build_wake_execution_config(
        client,
        owner,
        &model,
        "project_coordinator_l1",
        &project_path,
        conv_doc.as_ref(),
        data_root,
    );
    config.insert("dagCoordinatorWake".into(), json!(true));
    let rev_text = board_revision.to_string();
    let command_id = bounded_receipt_command_id(
        "board-revival",
        owner,
        format!("board-revival:{conv_id}:{board_revision}"),
        &[conv_id, rev_text.as_str()],
    );
    let mut projection = Map::new();
    projection.insert("role".into(), json!("user"));
    projection.insert("content".into(), json!(prompt));
    // Deterministic timestamp keeps the storage command id replay-identical.
    projection.insert("timestamp".into(), Value::from(board_updated_at));
    projection.insert("_msgId".into(), json!(command_id));
    projection.insert("origin".into(), canonical_nonhuman_origin(&prompt, ""));
    match enqueue_live_turn(
        client,
        owner,
        conv_id,
        &prompt,
        "virtual_user",
        config,
        None,
        Some(Value::Object(projection)),
        false,
        true,
        &command_id,
    ) {
        Ok(_) => {}
        Err(err) if is_command_id_reused_error(&err) => {}
        Err(err) => {
            if !is_turn_in_progress_error(&err) {
                eprintln!(
                    "maybe_revive_coordinator_board: enqueue failed conv={conv_id} rev={board_revision}: {err}"
                );
            }
            return CoordinatorBoardRevivalOutcome::NoAction;
        }
    }
    base_record["outcome"] = json!("revival_enqueued");
    base_record["commandId"] = json!(command_id);
    base_record["status"] = json!("enqueued");
    let facts_record = json!({
        "kind": BOARD_REVIVAL_KIND,
        "owner": owner,
        "coordinatorId": conv_id,
        "boardRevision": board_revision,
        "boardUpdatedAt": board_updated_at,
        "factSignature": assessment.fact_signature.clone(),
        "actionable": assessment.actionable_count(),
        "assessment": assessment.to_json(),
        "outcome": "revival_enqueued",
        "commandId": command_id,
        "status": "enqueued",
    });
    let _ = record_put(
        client,
        owner,
        BOARD_REVIVAL_NAMESPACE,
        &record_key,
        base_record.clone(),
        None,
        &format!("board-revival-enqueued:{conv_id}:{board_revision}"),
    );
    let _ = record_put(
        client,
        owner,
        BOARD_REVIVAL_NAMESPACE,
        &facts_key,
        facts_record,
        None,
        &format!("board-revival-facts:{conv_id}:{board_revision}"),
    );
    CoordinatorBoardRevivalOutcome::Enqueued {
        board_revision,
        actionable: assessment.actionable_count(),
        command_id,
    }
}

/// Emit one deterministic durable `router.owner.attention.v1` record keyed by
/// `(owner, coordinator_id, fact_signature)` whenever a Coordinator board stalls
/// across revival attempts so the Owner Attention Center & L0 always see the
/// exact actionable diagnosis instead of silently dead-lettering.
#[allow(clippy::too_many_arguments)]
fn emit_board_stalled_owner_attention(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    coordinator_id: &str,
    binding_revision: u64,
    board_revision: u64,
    board_updated_at: u64,
    assessment: &tofu_turn_lifecycle::progress::BoardRevivalAssessment,
    task_keys: &[String],
    board: &Value,
    data_root: Option<&Path>,
) {
    let attn_hash =
        sha256_hex(format!("{owner}:{coordinator_id}:{}", assessment.fact_signature).as_bytes());
    let attn_id = format!("board-stalled-{}", &attn_hash[..20]);
    let attn_key = format!("{owner}:{attn_id}");
    let ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    if record_get(client, owner, ns, &attn_key)
        .ok()
        .is_some_and(|row| row["value"].is_object())
    {
        return;
    }

    let title_for = |key: &str| -> String {
        task_keys
            .iter()
            .position(|k| k == key)
            .and_then(|idx| {
                board
                    .get("tasks")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(idx))
            })
            .and_then(|task| task.get("title").and_then(Value::as_str))
            .map(|t| t.chars().take(160).collect())
            .unwrap_or_else(|| key.to_owned())
    };
    let mut stalled_tasks: Vec<Value> = Vec::new();
    let mut push_tasks = |category: &str, keys: &[String]| {
        for k in keys {
            stalled_tasks.push(json!({
                "taskKey": k,
                "title": title_for(k),
                "category": category,
            }));
        }
    };
    push_tasks("ready_to_dispatch", &assessment.ready_task_keys);
    push_tasks("orphaned_dispatch", &assessment.orphaned_task_keys);
    push_tasks("dangling_decision", &assessment.dangling_decision_task_keys);
    push_tasks(
        "recheckable_external_wait",
        &assessment.recheckable_external_wait_task_keys,
    );
    push_tasks(
        "unverified_in_progress",
        &assessment.unverified_in_progress_task_keys,
    );

    let diagnosis = format!(
        "Coordinator {coordinator_id} ({project_path}) stalled at board revision {board_revision} with unchanged actionable facts: ready={}, orphaned={}, dangling_decision={}, external_wait={}, unverified_in_progress={}",
        assessment.ready_to_dispatch,
        assessment.orphaned_dispatch,
        assessment.dangling_decision,
        assessment.recheckable_external_wait,
        assessment.unverified_in_progress,
    );
    let now_ms = now_unix_ms();
    let record = json!({
        "id": attn_id,
        "owner": owner,
        "kind": BOARD_STALLED_SIGNAL_KIND,
        "namespace": ns,
        "projectPath": project_path,
        "coordinatorId": coordinator_id,
        "bindingRevision": binding_revision,
        "boardRevision": board_revision,
        "boardUpdatedAt": board_updated_at,
        "factSignature": assessment.fact_signature,
        "actionable": assessment.actionable_count(),
        "terminalTaskCount": assessment.actionable_count(),
        "assessment": assessment.to_json(),
        "tasks": stalled_tasks,
        "diagnosis": diagnosis,
        "createdAt": now_iso(),
        "createdAtMs": now_ms,
        "status": "open",
    });
    if record_put(
        client,
        owner,
        ns,
        &attn_key,
        record,
        None,
        &format!("owner-attention:{attn_id}"),
    )
    .is_err()
    {
        return;
    }

    // Wake Global Router once (never the stalled Coordinator) if bound.
    let Some(root) = data_root else {
        return;
    };
    let home = router_home_path(root, owner);
    let Ok(router_binding) = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    ) else {
        return;
    };
    let Some(router_conv_id) = router_binding["value"]["conversationId"]
        .as_str()
        .filter(|id| !id.is_empty() && *id != coordinator_id)
    else {
        return;
    };
    let router_model = resolve_conversation_model(client, owner, router_conv_id, None, Some(root))
        .unwrap_or_else(|| "default".to_owned());
    let router_doc = read_conversation_doc(client, owner, router_conv_id, false).ok();
    let cfg = build_wake_execution_config(
        client,
        owner,
        &router_model,
        "global_router_l0",
        &home,
        router_doc.as_ref(),
        Some(root),
    );
    let notice = format!(
        "[Coordinator Board Stalled · attention_id={attn_id}]\n{diagnosis}\nInspect the stalled Coordinator board and unblock or escalate to the owner."
    );
    let now_ms = now_unix_ms() as i64;
    let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
        owner_user_id: owner as i64,
        target_conv_id: router_conv_id.to_owned(),
        semantic_key: format!(
            "board_stalled:{coordinator_id}:{}",
            assessment.fact_signature
        ),
        kind: tofu_contracts::lead_inbox::LeadInboxKind::LeadBlocked,
        priority: tofu_contracts::lead_inbox::LeadInboxKind::LeadBlocked.default_priority(),
        source_conv_id: Some(coordinator_id.to_owned()),
        subject_id: attn_id.clone(),
        title: format!("Coordinator board stalled ({project_path})"),
        summary: notice.clone(),
        payload: json!({
            "attentionId": attn_id,
            "projectPath": project_path,
            "coordinatorId": coordinator_id,
            "boardRevision": board_revision,
            "factSignature": assessment.fact_signature,
        }),
        coalesced_count: 1,
        first_seen_ms: now_ms,
        last_seen_ms: now_ms,
        state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
        consumed_by_turn_id: None,
        consumed_at_ms: None,
    };
    if super::lead_inbox::upsert_lead_inbox_item(client, inbox_item).is_ok() {
        let _ = super::lead_inbox::ensure_coalesced_inbox_wake(
            client,
            owner as i64,
            router_conv_id,
            &format!("Coordinator board stalled ({project_path})"),
        );
    } else {
        let _ = enqueue_or_steer_live_turn(
            client,
            owner,
            router_conv_id,
            &notice,
            "virtual_user",
            cfg,
            None,
            None,
            false,
            true,
            "peer_msg",
            &format!("board-stalled-attention:{attn_id}"),
        );
    }
}

fn infer_model_family(model_id: &str) -> Option<String> {
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("claude") {
        Some("anthropic".to_owned())
    } else if lower.contains("gpt")
        || lower.contains("o1")
        || lower.contains("o3")
        || lower.contains("o4")
    {
        Some("openai".to_owned())
    } else if lower.contains("gemini") {
        Some("google".to_owned())
    } else if lower.contains("deepseek") {
        Some("deepseek".to_owned())
    } else if lower.contains("qwen") {
        Some("alibaba".to_owned())
    } else if lower.contains("glm") {
        Some("zhipu".to_owned())
    } else if lower.contains("kimi") || lower.contains("moonshot") {
        Some("moonshot".to_owned())
    } else {
        None
    }
}

fn native_supply_model_id(unit: &tofu_resource_fabric::supply::SupplyUnit) -> Option<String> {
    if unit.runtime.as_deref() != Some("tofu_native") {
        return None;
    }
    if unit.id.starts_with("opencode:") {
        return None;
    }
    unit.model_id
        .as_deref()
        .map(str::trim)
        .filter(|m| {
            !m.is_empty()
                && (*m != "auto"
                    || unit.tier == tofu_resource_fabric::supply::SupplyTier::LocalHosted)
        })
        .map(str::to_owned)
}

/// Static delegation-time mirror of `serve::antigravity::admitted`: external CLI
/// runtimes (OpenCode ACP) only admit on a unix personal host owned by owner 1.
fn delegate_external_runtime_admitted(
    data_root: Option<&std::path::Path>,
    owner_user_id: u64,
) -> bool {
    cfg!(unix)
        && owner_user_id == 1
        && data_root.is_some_and(tofu_oauth::antigravity::personal_host_enabled)
}

fn worker_config_selects_external_runtime(config: &Map<String, Value>) -> bool {
    config.get("externalRuntime").is_some_and(Value::is_object)
        || config
            .get(tofu_oauth::antigravity::ATTEMPT_ACCOUNT)
            .is_some_and(|value| !value.is_null())
}

fn worker_config_external_runtime_known(config: &Map<String, Value>) -> bool {
    let Some(raw) = config.get("externalRuntime").and_then(Value::as_object) else {
        return false;
    };
    let Some(driver) = raw.get("runtime").and_then(Value::as_str) else {
        return false;
    };
    let subscription = raw.get("subscription").and_then(Value::as_str);
    tofu_agent_runtime::registry::resolve_pair(driver, subscription).is_some()
}

/// Predicate used at worker turn construction time, before any durable Attempt
/// exists. Mirrors `serve::antigravity::admitted` for the static worker-scope
/// gates (host mode, interactive-only, worker scope) so an unadmitted external
/// runtime never becomes a claimed/running Attempt that only fails at
/// settlement time.
fn worker_external_runtime_admitted(
    config: &Map<String, Value>,
    data_root: Option<&Path>,
    owner: u64,
) -> bool {
    if !worker_config_selects_external_runtime(config) {
        return true;
    }
    if !delegate_external_runtime_admitted(data_root, owner)
        || !worker_config_external_runtime_known(config)
        || config
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(|model| model.trim().is_empty())
        || config.get("sessionRole").and_then(Value::as_str) != Some("task_worker_l2")
        || tofu_tasks::external_runtime::check_external_runtime_interactive_only(
            config, false, false,
        )
    {
        return false;
    }
    let Some(scope) = config
        .get(DELEGATED_WORKER_SCOPE_KEY)
        .and_then(Value::as_object)
    else {
        return false;
    };
    let read_only = scope
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || config
            .get("workerReadOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let ext = config.get("externalRuntime").and_then(Value::as_object);
    let spec = ext.and_then(|obj| {
        tofu_agent_runtime::registry::resolve_pair(
            obj.get("runtime").and_then(Value::as_str)?,
            obj.get("subscription").and_then(Value::as_str),
        )
    });
    let read_only_ok = !read_only || spec.is_some_and(|s| s.supports_read_only_worker);
    let account_ok = !spec.is_some_and(|s| s.requires_verified_account)
        || config
            .get(tofu_oauth::antigravity::ATTEMPT_ACCOUNT)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    read_only_ok
        && account_ok
        && scope.get("owner").and_then(Value::as_u64) == Some(1)
        && scope
            .get("assignmentId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        && scope
            .get("parentConversationId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
}

fn is_native_worker_model_candidate(model: &str) -> bool {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed == "default" {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower.starts_with("opencode/")
        || lower.starts_with("opencode:")
        || lower.starts_with("local_cli:"))
}

fn select_worker_native_fallback_model(
    config: &Map<String, Value>,
    doc_hint: Option<&str>,
    client: &StorageV2Client,
    owner: u64,
    conversation_ids: &[&str],
    role_label: &str,
    tier: &str,
    data_root: Option<&Path>,
) -> Option<String> {
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(hint) = doc_hint {
        candidates.push(hint);
    }
    for key in [
        "nativeFallbackModel",
        "native_fallback_model",
        "fallbackModel",
        "fallback_model",
    ] {
        if let Some(model) = config.get(key).and_then(Value::as_str) {
            candidates.push(model);
        }
    }
    if let Some(model) = config.get("model").and_then(Value::as_str) {
        candidates.push(model);
    }
    for candidate in candidates {
        if is_native_worker_model_candidate(candidate) {
            return Some(candidate.trim().to_owned());
        }
    }
    for conversation_id in conversation_ids {
        if conversation_id.trim().is_empty() {
            continue;
        }
        if let Some(model) =
            resolve_worker_model(client, owner, conversation_id, role_label, tier, data_root)
        {
            if is_native_worker_model_candidate(&model) {
                return Some(model.trim().to_owned());
            }
        }
    }
    let root = data_root?;
    let cfg_dir = if root.join("config").is_dir() {
        root.join("config")
    } else {
        root.to_path_buf()
    };
    let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
    let fallback = tofu_core_utils::server_config::default_fallback_model(&saved);
    is_native_worker_model_candidate(&fallback).then(|| fallback.trim().to_owned())
}

fn rewrite_worker_config_to_native(config: &mut Map<String, Value>, native_model: &str) {
    config.remove("externalRuntime");
    config.remove(tofu_oauth::antigravity::ATTEMPT_ACCOUNT);
    for stale_pin in ["offeringId", "offering_id", "deploymentId", "deployment_id"] {
        config.remove(stale_pin);
    }
    for provider_key in ["preferredProviderId", "providerId", "provider_id"] {
        if config
            .get(provider_key)
            .and_then(Value::as_str)
            .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
        {
            config.remove(provider_key);
        }
    }
    let stale_model_ref = config
        .get("modelRef")
        .and_then(Value::as_object)
        .is_some_and(|model_ref| {
            model_ref
                .get("provider_id")
                .or_else(|| model_ref.get("providerId"))
                .and_then(Value::as_str)
                .is_some_and(tofu_model_routing::subscriptions::is_local_cli_provider)
                || model_ref
                    .get("model_id")
                    .or_else(|| model_ref.get("modelId"))
                    .and_then(Value::as_str)
                    .is_some_and(|model_id| !model_id.is_empty() && model_id != native_model)
        });
    if stale_model_ref {
        config.remove("modelRef");
    }
    config.insert("model".into(), json!(native_model));
}

/// Admit or convert one worker turn config BEFORE any Attempt is enqueued.
///
/// - Admitted external runtime: keep it, and ensure a native fallback model is
///   present so execution-time admission failure still continues natively.
/// - Unadmitted external runtime with an available native candidate: rewrite the
///   config to the admitted native route and return the skip record.
/// - Unadmitted external runtime without any native candidate: return a typed
///   refusal so callers fail before creating an Attempt.
#[allow(clippy::too_many_arguments)]
fn apply_worker_external_runtime_admission(
    config: &mut Map<String, Value>,
    doc_hint: Option<&str>,
    client: &StorageV2Client,
    owner: u64,
    conversation_ids: &[&str],
    role_label: &str,
    tier: &str,
    data_root: Option<&Path>,
) -> Result<Option<Value>, String> {
    if !worker_config_selects_external_runtime(config) {
        return Ok(None);
    }
    let runtime = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("runtime"))
        .and_then(Value::as_str)
        .unwrap_or("external_runtime")
        .to_owned();
    let subscription = config
        .get("externalRuntime")
        .and_then(Value::as_object)
        .and_then(|ext| ext.get("subscription"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let native_fallback = select_worker_native_fallback_model(
        config,
        doc_hint,
        client,
        owner,
        conversation_ids,
        role_label,
        tier,
        data_root,
    );
    if worker_external_runtime_admitted(config, data_root, owner) {
        if let Some(native_model) = native_fallback {
            let existing_valid = config
                .get("nativeFallbackModel")
                .and_then(Value::as_str)
                .is_some_and(is_native_worker_model_candidate);
            if !existing_valid {
                config.insert("nativeFallbackModel".into(), json!(native_model));
            }
        }
        return Ok(None);
    }
    let Some(native_model) = native_fallback else {
        return Err(format!(
            "external_runtime_admission_required: external runtime `{runtime}:{subscription}` is not admitted on this host and no admitted native worker model is available"
        ));
    };
    rewrite_worker_config_to_native(config, &native_model);
    Ok(Some(json!({
        "runtime": runtime,
        "subscription": subscription,
        "kind": "external_runtime",
        "reason": "external_runtime_admission_required",
        "continued_model": native_model,
    })))
}

fn opencode_admission_skipped_entry(
    source: &str,
    work_class: Option<tofu_resource_fabric::supply::WorkClass>,
) -> Value {
    json!({
        "runtime": "opencode_acp",
        "subscription": "opencode",
        "kind": "external_runtime",
        "reason": "external_runtime_admission_required",
        "source": source,
        "work_class": work_class.map(|w| w.as_str()),
    })
}

fn infer_worker_work_class(
    work_class: Option<tofu_resource_fabric::supply::WorkClass>,
    effective_role_label: &str,
    effective_tier: &str,
) -> tofu_resource_fabric::supply::WorkClass {
    use tofu_resource_fabric::supply::WorkClass;
    if let Some(explicit) = work_class {
        return explicit;
    }
    if effective_role_label.eq_ignore_ascii_case("reviewer") {
        return WorkClass::IndependentReview;
    }
    let trimmed_tier = effective_tier.trim();
    if trimmed_tier.eq_ignore_ascii_case("fast") {
        return WorkClass::BulkFree;
    }
    if trimmed_tier.eq_ignore_ascii_case("strong")
        || WorkClass::parse(trimmed_tier) == Some(WorkClass::DeepReasoning)
    {
        return WorkClass::DeepReasoning;
    }
    WorkClass::StandardCoding
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeSupplyChoice {
    model: String,
    unit_id: String,
    provider: String,
    tier: &'static str,
    runtime: Option<String>,
    fallbacks: Vec<String>,
}

fn select_native_supply_choice(
    units: &[tofu_resource_fabric::supply::SupplyUnit],
    work_class: tofu_resource_fabric::supply::WorkClass,
    strategy: tofu_resource_fabric::supply::ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
    known_credentials: Option<&std::collections::BTreeMap<String, Vec<String>>>,
    now_ms: i64,
) -> Option<NativeSupplyChoice> {
    let native_units: Vec<_> = units
        .iter()
        .filter(|u| native_supply_model_id(u).is_some())
        .cloned()
        .collect();
    if native_units.is_empty() {
        return None;
    }
    let plan = tofu_resource_fabric::supply::plan_supply_with_credentials(
        &native_units,
        work_class,
        strategy,
        exclude_family,
        ledger,
        known_credentials,
        now_ms,
    );
    let primary = plan.primary.as_ref()?;
    let model = native_supply_model_id(primary)?;
    let fallbacks = plan
        .fallbacks
        .iter()
        .filter_map(native_supply_model_id)
        .filter(|m| m != &model)
        .collect();
    Some(NativeSupplyChoice {
        model,
        unit_id: primary.id.clone(),
        provider: primary.provider.clone(),
        tier: primary.tier.as_str(),
        runtime: primary.runtime.clone(),
        fallbacks,
    })
}

#[cfg(test)]
fn select_native_supply_models(
    units: &[tofu_resource_fabric::supply::SupplyUnit],
    work_class: tofu_resource_fabric::supply::WorkClass,
    strategy: tofu_resource_fabric::supply::ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &tofu_resource_fabric::supply::SupplyHealthLedger,
    known_credentials: Option<&std::collections::BTreeMap<String, Vec<String>>>,
    now_ms: i64,
) -> (Option<String>, Vec<String>) {
    match select_native_supply_choice(
        units,
        work_class,
        strategy,
        exclude_family,
        ledger,
        known_credentials,
        now_ms,
    ) {
        Some(choice) => (Some(choice.model), choice.fallbacks),
        None => (None, Vec::new()),
    }
}

fn merge_enqueued_assignment_doc(
    live_doc: &mut Value,
    turn_id: &str,
    attempt_id: &str,
    task_id: &str,
    updated_at: &str,
    updated_at_ms: u64,
) {
    let live_status = live_doc["status"].as_str();
    let premature_orphan_kill = live_status == Some("failed")
        && live_doc["error_detail"].as_str() == Some("orphaned_no_live_worker")
        && live_doc["attempt_id"].as_str().is_none_or(str::is_empty)
        && live_doc["settled_attempt_id"]
            .as_str()
            .is_none_or(|s| s.is_empty() || s == "initial");
    if premature_orphan_kill || !matches!(live_status, Some("completed" | "failed" | "cancelled")) {
        live_doc["status"] = json!("running");
        if premature_orphan_kill {
            if let Some(obj) = live_doc.as_object_mut() {
                obj.remove("error_detail");
                obj.remove("completed_at");
                obj.remove("settled_attempt_id");
                obj.remove("settled_empty");
                obj.remove("parent_notified_status");
                obj.remove("parent_notified_attempt_id");
            }
        }
    }
    if live_doc["turn_id"].as_str().is_none_or(str::is_empty) {
        live_doc["turn_id"] = json!(turn_id);
    }
    if live_doc["attempt_id"].as_str().is_none_or(str::is_empty) {
        live_doc["attempt_id"] = json!(attempt_id);
    }
    if live_doc["task_id"].as_str().is_none_or(str::is_empty) {
        live_doc["task_id"] = json!(task_id);
    }
    live_doc["updated_at"] = json!(updated_at);
    live_doc["updated_at_ms"] = json!(updated_at_ms);
}

/// Returns `true` when an assignment in `"pending"` with an empty `attempt_id`
/// may still be inside its parent's `delegate_project_work` launch window
/// (parent task/conversation still live, or within `WORKER_LEASE_MS` from
/// `contracts/durable_worker_runtime_v1.json`, or lacking a timestamp to prove
/// lease expiry).
fn is_pending_mid_launch(
    doc: &Value,
    parent_conv_id: &str,
    now_ms: u64,
    live_tasks: &HashSet<String>,
    live_convs: &HashSet<String>,
) -> bool {
    let parent_task_id = doc["parent_task_id"].as_str().unwrap_or("");
    let parent_live = if !parent_task_id.is_empty() {
        live_tasks.contains(parent_task_id)
    } else {
        !parent_conv_id.is_empty() && live_convs.contains(parent_conv_id)
    };
    if parent_live {
        return true;
    }
    let stamp_ms = doc["updated_at_ms"]
        .as_u64()
        .or_else(|| doc["created_at_ms"].as_u64());
    stamp_ms.is_none_or(|ts| now_ms.saturating_sub(ts) < crate::engine::serve::WORKER_LEASE_MS)
}

/// Fail-closed check for queued turns on `conv_id`: returns `Err` on any
/// storage failure or unexpected response shape so callers never mistake an
/// unavailable queue for an empty one.
pub(super) fn has_queued_turn_or_skip(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
) -> Result<bool, String> {
    if conv_id.is_empty() {
        return Ok(false);
    }
    let raw = client
        .query(
            "queue.list",
            json!({"user_id": owner, "conv_id": conv_id}).as_object(),
            None,
            None,
        )
        .map_err(|e| e.diagnostic())?;
    match raw {
        Value::Array(items) => Ok(!items.is_empty()),
        Value::Object(obj) => obj
            .get("items")
            .and_then(Value::as_array)
            .map(|items| !items.is_empty())
            .ok_or_else(|| "unexpected queue.list object shape".to_owned()),
        other => Err(format!("unexpected queue.list response shape: {other}")),
    }
}

fn load_dispatchable_conversation_ids(
    client: &StorageV2Client,
    owner: u64,
    now_ms: u64,
) -> Result<HashSet<String>, String> {
    // Protocol cap from `contracts/tofudb_ir_v1.json` (`MAX_DISPATCHABLE_ATTEMPTS_PER_QUERY`).
    const DISPATCHABLE_PAGE_LIMIT: usize = 32;
    let raw = client
        .query(
            "turn.attempt.dispatchable.list",
            json!({
                "created_before_ms": now_ms.saturating_add(1),
                "limit": DISPATCHABLE_PAGE_LIMIT,
            })
            .as_object(),
            None,
            None,
        )
        .map_err(|e| e.diagnostic())?;
    let rows = raw
        .as_array()
        .ok_or_else(|| "unexpected turn.attempt.dispatchable.list response shape".to_owned())?;
    if rows.len() >= DISPATCHABLE_PAGE_LIMIT {
        return Err("turn.attempt.dispatchable.list reached protocol page cap".to_owned());
    }
    let mut convs = HashSet::new();
    for row in rows {
        let row_owner = row
            .get("ownerUserId")
            .or_else(|| row.get("userId"))
            .and_then(Value::as_u64);
        if row_owner != Some(owner) {
            continue;
        }
        if let Some(cid) = row
            .pointer("/attempt/conversationId")
            .or_else(|| row.get("conversationId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            convs.insert(cid.to_owned());
        }
    }
    Ok(convs)
}

fn assignment_scope_from_doc(doc: &Value, assignment_id: &str, parent_conv_id: &str) -> Value {
    json!({
        "assignmentId": assignment_id,
        "parentConversationId": parent_conv_id,
        "projectPath": doc["project_path"].as_str().unwrap_or(""),
        "workspace": doc["workspace"].as_str().unwrap_or(""),
        "branch": doc["branch"],
        "baseCommit": doc["base_commit"],
        "title": doc["title"].as_str().unwrap_or(assignment_id),
    })
}

/// Deterministic Board <-> Live Worker liveness reconciliation.
///
/// Scans all owned `project.worker.assignment.v1` records (including legacy
/// unprefixed `asgn-*` keys via `list_owned_assignments`) in a single snapshot:
/// 1. Cross-checks `"running"` and `"pending"` records against authoritative
///    live execution (`worker_job.active.list`, `ActiveTurnRegistry`,
///    fail-closed `queue.list`, and `turn.attempt.get`). Skips mid-launch
///    `"pending"` rows with empty `attempt_id` and unbound `"pending"` attempts
///    awaiting the dispatchable backstop; settles truly orphaned rows.
/// 2. Re-drives deterministic idempotent parent wakes (`worker-wake:...`) for
///    terminal assignments whose `parent_notified_status` was not yet stamped.
/// 3. Advances stranded `"waiting_dependencies"` rows (including blocking on
///    verified missing prerequisites) and recovers stale `"launching"` rows
///    past `WORKER_LEASE_MS` whose worker conversation was never created.
pub fn reconcile_orphaned_delegated_workers(
    client: &StorageV2Client,
    owner: u64,
    data_root: &Path,
    active_registry: Option<&ActiveTurnRegistry>,
) -> usize {
    if owner == 0 {
        return 0;
    }
    let active_jobs = match list_active_conversation_jobs(client, owner, None) {
        Ok(jobs) => jobs,
        Err(_) => return 0,
    };
    let mut live_tasks: HashSet<String> = HashSet::new();
    let mut live_convs: HashSet<String> = HashSet::new();
    for job in &active_jobs {
        // Every row in `worker_job.active.list` is non-terminal: `queued` (fresh
        // dispatch awaiting its first claim), `running` (claimed executor), or
        // `suspended` (parked by `worker_job.defer` after its execution returned
        // without committing a terminal state, e.g. `terminal_committed=false`
        // in `execute_job`, while the bound Turn/attempt stays `running` by
        // design). A suspended job is waiting, queue-owned execution — it will
        // be reclaimed and resumed — so it names live work for its task and
        // conversation; only when no queued, running, or suspended job remains
        // may reconciliation settle the assignment.
        if let Some(tid) = job["taskId"]
            .as_str()
            .or_else(|| job["task_id"].as_str())
            .filter(|s| !s.is_empty())
        {
            live_tasks.insert(tid.to_owned());
        }
        if let Some(cid) = job["conversationId"]
            .as_str()
            .or_else(|| job["conversation_id"].as_str())
            .or_else(|| job["payload"]["conversationId"].as_str())
            .filter(|s| !s.is_empty())
        {
            live_convs.insert(cid.to_owned());
        }
    }

    if let Some(reg) = active_registry {
        for active in reg.list_owned(owner) {
            if let Some(tid) = active["taskId"]
                .as_str()
                .or_else(|| active["task_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                live_tasks.insert(tid.to_owned());
            }
            if let Some(cid) = active["conversationId"]
                .as_str()
                .or_else(|| active["conversation_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                live_convs.insert(cid.to_owned());
            }
        }
    }

    let rows = match list_owned_assignments(client, owner) {
        Ok(rows) => rows,
        Err(err) => {
            eprintln!(
                "reconcile_orphaned_delegated_workers: list_owned_assignments failed for owner={owner}: {err}"
            );
            return 0;
        }
    };
    let mut snapshot = AssignmentSnapshot::from_rows(rows);
    let now_ms = now_unix_ms();
    let mut dispatchable_cache: Option<Result<HashSet<String>, String>> = None;
    let mut reconciled = 0usize;
    let mut phase1_settled: HashSet<String> = HashSet::new();
    let row_count = snapshot.rows.len();

    // Phase 1: reconcile `running` and `pending` assignments against live execution.
    for idx in 0..row_count {
        let Some(doc) = snapshot.rows.get(idx).map(|r| r.doc.clone()) else {
            continue;
        };
        let status = doc["status"].as_str().unwrap_or("");
        if !matches!(status, "running" | "pending") {
            continue;
        }
        let Some(assignment_id) = doc["assignment_id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(parent_conv_id) = doc["parent_conversation_id"]
            .as_str()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let worker_conv_id = doc["worker_conversation_id"].as_str().unwrap_or("");
        let attempt_id = doc["attempt_id"].as_str().unwrap_or("");
        let task_id = doc["task_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if attempt_id.is_empty() {
                    String::new()
                } else {
                    format!("conversation-attempt:{attempt_id}")
                }
            });

        // Authoritative live check: active worker job OR active in-process turn.
        let job_live = (!task_id.is_empty() && live_tasks.contains(&task_id))
            || (!worker_conv_id.is_empty() && live_convs.contains(worker_conv_id));
        if job_live {
            continue;
        }

        if attempt_id.is_empty() {
            if worker_conv_id.is_empty() {
                continue;
            }
            if status == "pending"
                && is_pending_mid_launch(&doc, parent_conv_id, now_ms, &live_tasks, &live_convs)
            {
                continue;
            }
            let dispatchable = dispatchable_cache
                .get_or_insert_with(|| load_dispatchable_conversation_ids(client, owner, now_ms));
            match dispatchable {
                Ok(convs) if convs.contains(worker_conv_id) => continue,
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping assignment={assignment_id}; dispatchable check failed: {err}"
                    );
                    continue;
                }
                Ok(_) => {}
            }
        }

        // Fail-closed check for a queued turn waiting to drain on `worker_conv_id`.
        if !worker_conv_id.is_empty() {
            match has_queued_turn_or_skip(client, owner, worker_conv_id) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping assignment={assignment_id} conv={worker_conv_id}; queue.list failed: {err}"
                    );
                    continue;
                }
            }
        }

        // Inspect actual attempt terminal status/error when available.
        let (terminal_status, reason, final_content) = if !attempt_id.is_empty() {
            match client.query(
                "turn.attempt.get",
                json!({
                    "user_id": owner,
                    "attempt_id": attempt_id,
                    "include_execution_config": false,
                })
                .as_object(),
                None,
                None,
            ) {
                Ok(att) if att.is_object() => {
                    let att_st = att["status"].as_str().unwrap_or("");
                    let att_task_id = att["taskId"]
                        .as_str()
                        .or_else(|| att["task_id"].as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    if !att_task_id.is_empty() && live_tasks.contains(att_task_id) {
                        continue;
                    }
                    // An accepted, unbound `pending` attempt awaits the
                    // `turn.attempt.dispatchable.list` backstop; do not kill it.
                    if att_st == "pending" && att_task_id.is_empty() {
                        continue;
                    }
                    let err_detail = att
                        .pointer("/error/detail")
                        .or_else(|| att.pointer("/error/message"))
                        .or_else(|| att.pointer("/error/code"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let err_code = att
                        .pointer("/error/code")
                        .or_else(|| att.pointer("/error/kind"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let lower_err = format!(
                        "{} {}",
                        err_code.to_ascii_lowercase(),
                        err_detail.to_ascii_lowercase()
                    );
                    let classified_reason = if lower_err.contains("insufficient_quota")
                        || lower_err.contains("quota")
                    {
                        "quota_exhausted".to_owned()
                    } else if lower_err.contains("server_restart")
                        || lower_err.contains("planned_restart")
                    {
                        "restarted".to_owned()
                    } else if !err_code.is_empty() {
                        err_code.to_owned()
                    } else {
                        "orphaned_no_live_worker".to_owned()
                    };
                    match att_st {
                        "completed" => {
                            let turn_id = att
                                .get("turnId")
                                .or_else(|| att.get("turn_id"))
                                .or_else(|| doc.get("turn_id"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let conv_id = if !worker_conv_id.is_empty() {
                                worker_conv_id
                            } else {
                                att.get("conversationId")
                                    .or_else(|| att.get("conversation_id"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or("")
                            };
                            let content = read_completed_attempt_final_content(
                                client,
                                owner,
                                assignment_id,
                                conv_id,
                                turn_id,
                                attempt_id,
                            );
                            ("completed", None, content)
                        }
                        "interrupted" | "cancelled" => {
                            ("cancelled", Some(classified_reason), String::new())
                        }
                        "failed" | "truncated" => {
                            ("failed", Some(classified_reason), String::new())
                        }
                        // Stored attempt still says bound-pending/running yet 0 live worker jobs exist:
                        _ => (
                            "failed",
                            Some("orphaned_no_live_worker".to_owned()),
                            String::new(),
                        ),
                    }
                }
                Ok(_) => (
                    "failed",
                    Some("orphaned_no_live_worker".to_owned()),
                    String::new(),
                ),
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping assignment={assignment_id} attempt={attempt_id}; turn.attempt.get failed: {}",
                        err.diagnostic()
                    );
                    continue;
                }
            }
        } else {
            (
                "failed",
                Some("orphaned_no_live_worker".to_owned()),
                String::new(),
            )
        };

        let scope = assignment_scope_from_doc(&doc, assignment_id, parent_conv_id);
        settle_delegated_worker_attempt(
            client,
            owner,
            worker_conv_id,
            (!attempt_id.is_empty()).then_some(attempt_id),
            &scope,
            terminal_status,
            &final_content,
            reason.as_deref(),
            data_root,
            None,
        );
        phase1_settled.insert(assignment_id.to_owned());
        if let Ok(Some((k, refreshed_doc, v))) = find_assignment(client, owner, assignment_id) {
            snapshot.upsert(k, refreshed_doc, v);
        }
        reconciled += 1;
    }

    // Phase 2: retry pending idempotent parent wakes for terminal assignments.
    for idx in 0..snapshot.rows.len() {
        let Some((key, doc, version)) = snapshot
            .rows
            .get(idx)
            .map(|r| (r.key.clone(), r.doc.clone(), r.version))
        else {
            continue;
        };
        if !needs_parent_wake(&doc) {
            continue;
        }
        let Some(assignment_id) = doc["assignment_id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if phase1_settled.contains(assignment_id) {
            continue;
        }
        let Some(parent_conv_id) = doc["parent_conversation_id"]
            .as_str()
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(mapped_status) = doc["status"].as_str() else {
            continue;
        };
        let Some(attempt_token) = doc["settled_attempt_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let cancellation = cancellation_attribution(&doc);
        let wake_ctx = ParentWakeContext {
            assignment_id,
            worker_conv_id: doc["worker_conversation_id"].as_str().unwrap_or(""),
            parent_conv_id,
            scope_project_path: doc["project_path"].as_str().unwrap_or(""),
            workspace: doc["workspace"].as_str().unwrap_or(""),
            branch: doc["branch"].as_str(),
            title: doc["title"].as_str().unwrap_or(assignment_id),
            mapped_status,
            attempt_token,
            head_sha: doc["head_commit"].as_str().filter(|s| !s.is_empty()),
            diff_stat: doc["diff_stat"].as_str().filter(|s| !s.is_empty()),
            final_content: doc["final_answer"].as_str().unwrap_or(""),
            error_detail: doc["error_detail"].as_str().filter(|s| !s.is_empty()),
            cancellation: cancellation.as_deref(),
            auto_launched_deps: &[],
            blocked_deps: &[],
            advanced_review_loops: &[],
            settled_empty: doc
                .get("settled_empty")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        if let Some((updated_key, updated_doc, updated_ver)) = send_and_record_parent_wake(
            client,
            owner,
            data_root,
            &wake_ctx,
            Some((key, doc.clone(), version)),
        ) {
            snapshot.upsert(updated_key, updated_doc, updated_ver);
            reconciled += 1;
        }
    }

    // Phase 3: advance stranded `waiting_dependencies` and recover stale `launching` rows.
    let mut cascade_queue: std::collections::VecDeque<(String, String)> =
        std::collections::VecDeque::new();
    let mut sweep_launched = Vec::new();
    let mut sweep_blocked = Vec::new();
    let phase3_count = snapshot.rows.len();
    for idx in 0..phase3_count {
        let Some(status) = snapshot
            .rows
            .get(idx)
            .and_then(|r| r.doc["status"].as_str())
            .map(str::to_owned)
        else {
            continue;
        };
        if status == "waiting_dependencies" {
            if advance_waiting_assignment(
                client,
                owner,
                &mut snapshot,
                idx,
                data_root,
                &mut cascade_queue,
                &mut sweep_launched,
                &mut sweep_blocked,
            ) {
                reconciled += 1;
            }
            continue;
        }
        if status != "launching" {
            continue;
        }
        let Some(doc) = snapshot.rows.get(idx).map(|r| r.doc.clone()) else {
            continue;
        };
        let Some(assignment_id) = doc["assignment_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let parent_conv_id = doc["parent_conversation_id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let worker_conv_id = doc["worker_conversation_id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let attempt_id = doc["attempt_id"].as_str().unwrap_or("");
        let task_id = doc["task_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if attempt_id.is_empty() {
                    String::new()
                } else {
                    format!("conversation-attempt:{attempt_id}")
                }
            });
        let job_live = (!task_id.is_empty() && live_tasks.contains(&task_id))
            || (!worker_conv_id.is_empty() && live_convs.contains(&worker_conv_id));
        if job_live {
            continue;
        }
        let stamp_ms = doc["updated_at_ms"]
            .as_u64()
            .or_else(|| doc["created_at_ms"].as_u64());
        if stamp_ms
            .is_some_and(|ts| now_ms.saturating_sub(ts) < crate::engine::serve::WORKER_LEASE_MS)
        {
            continue;
        }
        if !worker_conv_id.is_empty() {
            match has_queued_turn_or_skip(client, owner, &worker_conv_id) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping launching assignment={assignment_id}; queue.list failed: {err}"
                    );
                    continue;
                }
            }
            let dispatchable = dispatchable_cache
                .get_or_insert_with(|| load_dispatchable_conversation_ids(client, owner, now_ms));
            match dispatchable {
                Ok(convs) if convs.contains(&worker_conv_id) => continue,
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping launching assignment={assignment_id}; dispatchable check failed: {err}"
                    );
                    continue;
                }
                Ok(_) => {}
            }
            match read_conversation_doc(client, owner, &worker_conv_id, false) {
                Ok(conv_doc) if conv_doc.is_object() => {
                    // The prior launcher already created `worker_conv_id`, yet 0 live
                    // jobs/queued turns/dispatchable attempts exist; settle cleanly
                    // without force-deleting any unmerged worktree.
                    let scope = assignment_scope_from_doc(&doc, &assignment_id, &parent_conv_id);
                    settle_delegated_worker_attempt(
                        client,
                        owner,
                        &worker_conv_id,
                        (!attempt_id.is_empty()).then_some(attempt_id),
                        &scope,
                        "failed",
                        "",
                        Some("orphaned_no_live_worker"),
                        data_root,
                        None,
                    );
                    if let Ok(Some((k, refreshed, v))) =
                        find_assignment(client, owner, &assignment_id)
                    {
                        snapshot.upsert(k, refreshed, v);
                    }
                    reconciled += 1;
                    continue;
                }
                Ok(_) => {}
                Err(err) => {
                    eprintln!(
                        "reconcile_orphaned_delegated_workers: skipping launching assignment={assignment_id}; conversation.get failed: {err}"
                    );
                    continue;
                }
            }
        }
        if worker_conv_id.is_empty() || !doc["pending_launch"].is_object() {
            let scope = assignment_scope_from_doc(&doc, &assignment_id, &parent_conv_id);
            settle_delegated_worker_attempt(
                client,
                owner,
                &worker_conv_id,
                (!attempt_id.is_empty()).then_some(attempt_id),
                &scope,
                "failed",
                "",
                Some("orphaned_launching_no_payload"),
                data_root,
                None,
            );
            if let Ok(Some((k, refreshed, v))) = find_assignment(client, owner, &assignment_id) {
                snapshot.upsert(k, refreshed, v);
            }
            reconciled += 1;
            continue;
        }
        let deps = assignment_dependencies(&doc);
        match evaluate_assignment_dependencies(client, owner, &mut snapshot, &deps) {
            DepEval::Blocked { dep_id, reason } => {
                if let Some(row) = snapshot.rows.get_mut(idx) {
                    if block_dependent_assignment(client, owner, row, &dep_id, &reason) {
                        cascade_queue.push_back((assignment_id, "blocked".to_owned()));
                        reconciled += 1;
                    }
                }
            }
            DepEval::StillWaiting(still_waiting) => {
                if let Some(row) = snapshot.rows.get_mut(idx) {
                    let mut next_doc = row.doc.clone();
                    next_doc["status"] = json!("waiting_dependencies");
                    next_doc["waiting_on"] = json!(still_waiting);
                    next_doc["updated_at"] = json!(now_iso());
                    next_doc["updated_at_ms"] = json!(now_unix_ms());
                    let cmd = format!(
                        "delegate-dep-revert:{assignment_id}:v{}",
                        row.version.unwrap_or(0)
                    );
                    if let Ok(rec) = record_put(
                        client,
                        owner,
                        WORKER_ASSIGNMENT_NAMESPACE,
                        &row.key,
                        next_doc.clone(),
                        row.version,
                        &cmd,
                    ) {
                        row.doc = next_doc;
                        row.version = rec.get("version").and_then(Value::as_u64);
                        reconciled += 1;
                    }
                }
            }
            DepEval::Ready(prereq_docs) => {
                let Some(row) = snapshot.rows.get_mut(idx) else {
                    continue;
                };
                // CAS-bump the `launching` claim version so concurrent sweeps
                // never double-launch the same recovered assignment.
                let mut reclaim_doc = row.doc.clone();
                reclaim_doc["updated_at"] = json!(now_iso());
                reclaim_doc["updated_at_ms"] = json!(now_unix_ms());
                let reclaim_cmd = format!(
                    "delegate-dep-reclaim:{assignment_id}:v{}",
                    row.version.unwrap_or(0)
                );
                let Ok(rec) = record_put(
                    client,
                    owner,
                    WORKER_ASSIGNMENT_NAMESPACE,
                    &row.key,
                    reclaim_doc.clone(),
                    row.version,
                    &reclaim_cmd,
                ) else {
                    continue;
                };
                row.doc = reclaim_doc;
                row.version = rec.get("version").and_then(Value::as_u64);
                match launch_claimed_dependent_assignment(
                    client,
                    owner,
                    &parent_conv_id,
                    row,
                    &prereq_docs,
                    data_root,
                ) {
                    LaunchClaimOutcome::Launched(_) => reconciled += 1,
                    LaunchClaimOutcome::Failed => {
                        cascade_queue.push_back((assignment_id, "failed".to_owned()));
                        reconciled += 1;
                    }
                    LaunchClaimOutcome::AlreadySubmitted => {}
                }
            }
        }
    }
    if !cascade_queue.is_empty() {
        let (_, _, cascaded) = propagate_dependent_assignments(
            client,
            owner,
            None,
            &mut snapshot,
            cascade_queue,
            data_root,
        );
        reconciled += cascaded;
    }
    reconciled
}

/// The cancellation a Coordinator settlement reads: the stop that ended the
/// attempt (its closed-set cause, the restart that asked for it and whether it
/// was force-settled), the structured cause and actor recorded by
/// `cancel_project_work`, the persisted prose for a record written before that
/// contract, and nothing when the attempt was stopped by something other than a
/// cancellation.
fn cancellation_attribution(doc: &Value) -> Option<String> {
    if let Some(stop) = doc
        .get("cancel_stop")
        .and_then(crate::engine::stop_attribution::StopAttribution::from_json)
    {
        return Some(stop.render());
    }
    if let Some(cause) = doc.get("cancel_cause").and_then(Value::as_str) {
        let actor = doc
            .get("cancel_actor")
            .and_then(CancelActor::from_json)
            .unwrap_or_else(|| CancelActor::new("", "", cancel_cause::CANCEL_TOOL));
        let note = doc.get("cancel_note").and_then(Value::as_str).unwrap_or("");
        return Some(CancelRecord::new(cause, actor, note).render());
    }
    let raw = doc
        .get("cancel_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if let Some(record) = cancel_cause::parse(raw) {
        return Some(record.render());
    }
    // A legacy row carries prose where this contract carries a cause; label it
    // so a reader can never mistake a caller's sentence for a code-defined stop.
    (!raw.is_empty()).then(|| format!("legacy caller note: {raw}"))
}

pub(super) fn list_owned_assignments(
    client: &StorageV2Client,
    owner: u64,
) -> Result<Vec<(String, Value, Option<u64>)>, String> {
    let prefix = format!("{owner}:");
    let prefixed = record_list_all(client, owner, WORKER_ASSIGNMENT_NAMESPACE, Some(&prefix))?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in prefixed {
        let key = row["key"].as_str().unwrap_or("").to_owned();
        let val = row["value"].clone();
        if !val.is_object() {
            continue;
        }
        let aid = val["assignment_id"].as_str().unwrap_or(&key).to_owned();
        if seen.insert(aid) {
            out.push((key, val, row.get("version").and_then(Value::as_u64)));
        }
    }
    // Read fallback for legacy unprefixed `asgn-*` records.
    if let Ok(legacy) = record_list_all(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        Some(tofu_contracts::worker_assignment::LEGACY_KEY_PREFIX),
    ) {
        for row in legacy {
            let key = row["key"].as_str().unwrap_or("").to_owned();
            let val = row["value"].clone();
            if !val.is_object() {
                continue;
            }
            if let Some(rec_owner) = val.get("owner").and_then(Value::as_u64) {
                if rec_owner != owner {
                    continue;
                }
            }
            let aid = val["assignment_id"].as_str().unwrap_or(&key).to_owned();
            if seen.insert(aid) {
                out.push((key, val, row.get("version").and_then(Value::as_u64)));
            }
        }
    }
    Ok(out)
}

pub(super) fn tool_get_project_workers(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let scope = args
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("project");
    let include_completed = args
        .get("include_completed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 100) as usize;
    let target_project = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim);
    let filter_project = match target_project {
        Some("all") => None,
        Some(p) if !p.is_empty() => Some(normalize_project_path(p)),
        _ if scope == "all"
            || cc.role == SessionRole::GlobalRouterL0 && target_project.is_none() =>
        {
            None
        }
        _ => Some(effective_project_path(cc, args)),
    };

    let rows = match list_owned_assignments(cc.storage.client, cc.storage.owner_user_id) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing project workers: {err}"),
                is_error: true,
            };
        }
    };

    let mut workers: Vec<Value> = rows
        .into_iter()
        .map(|(_, doc, _)| doc)
        .filter(|doc| {
            if let Some(ref proj) = filter_project {
                let p = doc["project_path"].as_str().unwrap_or("");
                if normalize_project_path(p) != *proj
                    && doc["parent_conversation_id"].as_str() != Some(cc.storage.conversation_id)
                {
                    return false;
                }
            }
            let st = doc["status"].as_str().unwrap_or("");
            if scope == "active" || !include_completed {
                matches!(
                    st,
                    "running" | "pending" | "queued" | "waiting_dependencies"
                )
            } else {
                true
            }
        })
        .collect();
    workers.sort_by(|a, b| {
        let ta = a["created_at_ms"].as_u64().unwrap_or(0);
        let tb = b["created_at_ms"].as_u64().unwrap_or(0);
        tb.cmp(&ta)
    });
    workers.truncate(limit);

    ToolRun::Finished {
        output: json!({
            "count": workers.len(),
            "project_filter": filter_project,
            "workers": workers,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn find_assignment(
    client: &StorageV2Client,
    owner: u64,
    id_or_conv: &str,
) -> Result<Option<(String, Value, Option<u64>)>, String> {
    let prefixed_key = if id_or_conv.starts_with(&format!("{owner}:")) {
        id_or_conv.to_owned()
    } else {
        worker_assignment_key(owner, id_or_conv)
    };
    let direct_prefixed = record_get(client, owner, WORKER_ASSIGNMENT_NAMESPACE, &prefixed_key)?;
    if direct_prefixed.get("value").is_some_and(Value::is_object) {
        return Ok(Some((
            prefixed_key,
            direct_prefixed["value"].clone(),
            direct_prefixed.get("version").and_then(Value::as_u64),
        )));
    }
    // Legacy unprefixed fallback (`asgn-*`).
    if prefixed_key != id_or_conv {
        let direct_legacy = record_get(client, owner, WORKER_ASSIGNMENT_NAMESPACE, id_or_conv)?;
        if direct_legacy.get("value").is_some_and(Value::is_object) {
            return Ok(Some((
                id_or_conv.to_owned(),
                direct_legacy["value"].clone(),
                direct_legacy.get("version").and_then(Value::as_u64),
            )));
        }
    }
    for (key, val, ver) in list_owned_assignments(client, owner)? {
        if val["worker_conversation_id"].as_str() == Some(id_or_conv)
            || val["assignment_id"].as_str() == Some(id_or_conv)
            || key == id_or_conv
        {
            return Ok(Some((key, val, ver)));
        }
    }
    Ok(None)
}

pub(super) fn tool_get_project_assignment(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: get_project_assignment requires `assignment_id` or `worker_conversation_id`"
                    .into(),
            is_error: true,
        };
    };
    let include_diff = args
        .get("include_diff")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let found = match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
        Ok(Some((_, doc, _))) => doc,
        Ok(None) => {
            return ToolRun::Finished {
                output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                is_error: true,
            };
        }
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading assignment: {err}"),
                is_error: true,
            };
        }
    };

    let mut result = found.clone();
    if include_diff {
        if let Some(ws) = found["workspace"]
            .as_str()
            .filter(|s| Path::new(s).is_dir())
        {
            let ws_path = Path::new(ws);
            if is_git_repo(ws_path) {
                let status = git_output(ws_path, &["status", "--short"]).ok();
                let log = match found["base_commit"].as_str() {
                    Some(base) => {
                        git_output(ws_path, &["log", "--oneline", &format!("{base}..HEAD")]).ok()
                    }
                    None => git_output(ws_path, &["log", "--oneline", "-n", "10"]).ok(),
                };
                let diff_stat = match found["base_commit"].as_str() {
                    Some(base) => git_output(ws_path, &["diff", "--stat", base, "HEAD"]).ok(),
                    None => git_output(ws_path, &["diff", "--stat"]).ok(),
                };
                result["git"] = json!({
                    "status": status,
                    "commits": log,
                    "diff_stat": diff_stat,
                });
            }
        }
    }
    ToolRun::Finished {
        output: result.to_string(),
        is_error: false,
    }
}

pub(super) fn tool_dispatch_project_assignment(
    cc: &CoordinationContext<'_>,
    args: &Value,
) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: dispatch_project_assignment requires `assignment_id`".into(),
            is_error: true,
        };
    };
    let Some(instruction) = args
        .get("instruction")
        .or_else(|| args.get("brief"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: dispatch_project_assignment requires `instruction`".into(),
            is_error: true,
        };
    };
    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                };
            }
        };
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let workspace = doc["workspace"].as_str().unwrap_or("").to_owned();
    let project_path = doc["project_path"].as_str().unwrap_or("").to_owned();
    let assignment_id = doc["assignment_id"].as_str().unwrap_or(&key).to_owned();
    let read_only = doc["read_only"].as_bool().unwrap_or(false);
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| doc["model"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "default".to_owned());

    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    cfg.insert("projectPath".into(), json!(workspace));
    cfg.insert("workspace".into(), json!(workspace));
    cfg.insert("canonicalProjectPath".into(), json!(project_path));
    cfg.insert("codeExecEnabled".into(), json!(!read_only));
    cfg.insert("workerReadOnly".into(), json!(read_only));
    if let Some(ext) = doc.get("external_runtime").filter(|v| v.is_object()) {
        cfg.insert("externalRuntime".into(), ext.clone());
    }
    cfg.insert(
        DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "owner": cc.storage.owner_user_id,
            "assignmentId": assignment_id,
            "parentConversationId": doc["parent_conversation_id"],
            "projectPath": project_path,
            "workspace": workspace,
            "branch": doc["branch"],
            "baseCommit": doc["base_commit"],
            "title": doc["title"],
            "readOnly": read_only,
        }),
    );
    let parent_conversation_id = doc["parent_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let role_label = doc["role"].as_str().unwrap_or("implementer");
    let tier = doc["tier"].as_str().unwrap_or("standard");
    let native_hint = doc
        .get("native_fallback_model")
        .and_then(Value::as_str)
        .or_else(|| {
            doc.pointer("/pending_launch/native_fallback_model")
                .and_then(Value::as_str)
        });
    let route_admission = match apply_worker_external_runtime_admission(
        &mut cfg,
        native_hint,
        cc.storage.client,
        cc.storage.owner_user_id,
        &[parent_conversation_id.as_str(), worker_conv.as_str()],
        role_label,
        tier,
        cc.data_root,
    ) {
        Ok(skipped) => skipped,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error dispatching follow-up to worker {worker_conv}: {err}"),
                is_error: true,
            };
        }
    };

    let dispatch_token = dispatch_attempt_token(&doc, instruction);
    let cmd_id = cc
        .storage
        .cmd_id(&format!("dispatch-asgn:{assignment_id}:{dispatch_token}"));
    match enqueue_or_steer_live_turn(
        cc.storage.client,
        cc.storage.owner_user_id,
        &worker_conv,
        instruction,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        true,
        "peer_msg",
        &cmd_id,
    ) {
        Ok(res) => {
            doc["status"] = json!("running");
            doc["updated_at"] = json!(now_iso());
            doc["updated_at_ms"] = json!(now_unix_ms());
            if let Some(new_att) = res["attempt"]["attemptId"]
                .as_str()
                .or_else(|| res["attempt_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                doc["attempt_id"] = json!(new_att);
                doc["task_id"] = json!(format!("conversation-attempt:{new_att}"));
            }
            if let Some(new_turn) = res["turn"]["turnId"]
                .as_str()
                .or_else(|| res["turn_id"].as_str())
                .filter(|s| !s.is_empty())
            {
                doc["turn_id"] = json!(new_turn);
            }
            if let Some(ref skipped) = route_admission {
                doc["dispatch_route_admission"] = skipped.clone();
            }
            if let Some(obj) = doc.as_object_mut() {
                obj.remove("settled_attempt_id");
                obj.remove("settled_empty");
                obj.remove("parent_notified_status");
                obj.remove("parent_notified_attempt_id");
            }
            if let Err(err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!(
                    "dispatch-asgn-rec:{assignment_id}:{dispatch_token}"
                )),
            ) {
                return ToolRun::Finished {
                    output: format!(
                        "Follow-up dispatched to worker {worker_conv} but assignment record update failed: {err}"
                    ),
                    is_error: true,
                };
            }
            ToolRun::Finished {
                output: {
                    let mut out = json!({
                    "ok": true,
                    "assignment_id": assignment_id,
                    "worker_conversation_id": worker_conv,
                    "status": "running",
                    "delivery": res["delivery"],
                    "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                    "queue_id": res["queue_id"],
                    });
                    if let Some(ref skipped) = route_admission {
                        out["route_admission"] = skipped.clone();
                    }
                    out.to_string()
                },
                is_error: false,
            }
        }
        Err(err) => ToolRun::Finished {
            output: format!("Error dispatching follow-up to worker {worker_conv}: {err}"),
            is_error: true,
        },
    }
}

pub(super) fn cancel_conversation_execution(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
    registry: Option<&ActiveTurnRegistry>,
    reason: &str,
    cmd_tag: &str,
) -> Result<Value, String> {
    let mut cancelled_local = 0usize;
    let mut cancelled_jobs = Vec::new();
    let mut cancel_errors = Vec::new();
    let jobs = list_active_conversation_jobs(client, owner, Some(conv_id))?;
    let now_ms = now_unix_ms();
    for job in jobs {
        if let Some(task_id) = job_task_id(&job) {
            if let Some(reg) = registry {
                if reg.abort_owned(owner, task_id, reason).is_some() {
                    cancelled_local += 1;
                }
            }
            let cancel_p = json!({
                "user_id": owner,
                "task_id": task_id,
                "now_ms": now_ms,
                "reason": reason,
            });
            match client.command(
                "worker_job.request_cancel",
                cancel_p.as_object(),
                Some(&format!("{cmd_tag}:{task_id}")),
                None,
            ) {
                Ok(_) => cancelled_jobs.push(task_id.to_owned()),
                Err(err) => cancel_errors.push(json!({
                    "task_id": task_id,
                    "error": err.diagnostic(),
                })),
            }
        }
    }
    Ok(json!({
        "conversation_id": conv_id,
        "cancelled_local": cancelled_local,
        "cancelled_jobs": cancelled_jobs,
        "errors": cancel_errors,
    }))
}

pub(super) fn tool_cancel_project_work(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output:
                "Error: cancel_project_work requires `assignment_id` or `worker_conversation_id`"
                    .into(),
            is_error: true,
        };
    };
    // A cancellation is machine-readable: a closed cause set, the actor the
    // runtime already knows, and the caller's prose kept as a separate note.
    // `reason` stays optional and a bare prose call records `unspecified`
    // rather than an absent cause.
    let cause = match cancel_cause::normalize_cause(args.get("cause").and_then(Value::as_str)) {
        Ok(cause) => cause,
        Err(refused) => {
            return ToolRun::Finished {
                output: format!("Error: cancel_project_work {refused}"),
                is_error: true,
            };
        }
    };
    let note = args
        .get("reason")
        .or_else(|| args.get("note"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let record = CancelRecord::new(cause, cc.actor(cancel_cause::CANCEL_TOOL), note);
    // The abort reason the attempt and every reader resolve: cause plus actor,
    // never the caller's sentence.
    let reason = record.encode();
    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return match cancel_conversation_execution(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    lookup.trim(),
                    cc.registry,
                    &reason,
                    &cc.storage.cmd_id("cancel-work"),
                ) {
                    Ok(res) => ToolRun::Finished {
                        output: json!({
                            "ok": true,
                            "status": "cancelled",
                            "cancel_cause": record.cause,
                            "cancel_actor": record.actor.to_json(),
                            "cancel_note": record.note,
                            "cancel": res,
                        })
                        .to_string(),
                        is_error: false,
                    },
                    Err(err) => ToolRun::Finished {
                        output: format!("Error cancelling conversation {}: {err}", lookup.trim()),
                        is_error: true,
                    },
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                };
            }
        };
    let assignment_id = doc["assignment_id"].as_str().unwrap_or(&key).to_owned();
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or(lookup.trim())
        .to_owned();
    let parent_conv = doc["parent_conversation_id"]
        .as_str()
        .unwrap_or(cc.storage.conversation_id)
        .to_owned();
    let was_parked = doc["status"].as_str() == Some("waiting_dependencies");
    let cancel_res = if was_parked {
        json!({
            "conversation_id": worker_conv,
            "cancelled_local": 0,
            "cancelled_jobs": [],
            "parked_before_launch": true,
        })
    } else {
        match cancel_conversation_execution(
            cc.storage.client,
            cc.storage.owner_user_id,
            &worker_conv,
            cc.registry,
            &reason,
            &cc.storage.cmd_id(&format!("cancel-work:{assignment_id}")),
        ) {
            Ok(res) => res,
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error cancelling worker {worker_conv}: {err}"),
                    is_error: true,
                };
            }
        }
    };
    doc["status"] = json!("cancelled");
    if let Some(obj) = doc.as_object_mut() {
        obj.remove("pending_launch");
        obj.remove("waiting_on");
        obj.remove("settled_attempt_id");
        obj.remove("settled_empty");
    }
    // Additive: the rendered structured reason keeps the existing `cancel_reason`
    // key readable, while `cancel_cause`/`cancel_actor`/`cancel_note` make the
    // who and the why machine-readable. Rows written before this contract keep
    // their prose in `cancel_reason` and read back as legacy.
    doc["cancel_reason"] = json!(reason);
    doc["cancel_cause"] = json!(record.cause);
    doc["cancel_actor"] = record.actor.to_json();
    doc["cancel_note"] = json!(record.note);
    doc["updated_at"] = json!(now_iso());
    let proj_for_cleanup = doc["project_path"].as_str().unwrap_or("").to_owned();
    let ws_for_cleanup = doc["workspace"].as_str().unwrap_or("").to_owned();
    let branch_for_cleanup = doc["branch"].as_str().map(str::to_owned);
    let cancel_board_keys = extract_board_task_keys(&doc);
    let cancel_persist = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        WORKER_ASSIGNMENT_NAMESPACE,
        &key,
        doc,
        version,
        &cc.storage
            .cmd_id(&format!("cancel-work-rec:{assignment_id}")),
    );
    if cancel_persist.is_ok() && !proj_for_cleanup.is_empty() {
        sync_board_for_assignment_lifecycle(
            cc.storage.client,
            cc.storage.owner_user_id,
            &proj_for_cleanup,
            &parent_conv,
            &assignment_id,
            &cancel_board_keys,
            BoardLifecycleSync::Cancelled { reason: &reason },
        );
    }
    let worktree_cleanup = if !was_parked
        && cancel_res["cancelled_local"].as_u64() == Some(0)
        && !proj_for_cleanup.is_empty()
        && !ws_for_cleanup.is_empty()
    {
        cleanup_settled_worker_worktree_if_merged(
            Path::new(&proj_for_cleanup),
            Path::new(&ws_for_cleanup),
            branch_for_cleanup.as_deref(),
            true,
        )
    } else {
        Value::Null
    };
    let (_, blocked_deps) = if let Some(root) = cc.data_root {
        release_dependent_assignments(
            cc.storage.client,
            cc.storage.owner_user_id,
            &parent_conv,
            &assignment_id,
            "cancelled",
            root,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    if let Err(err) = cancel_persist {
        eprintln!(
            "tool_cancel_project_work: assignment cancellation persistence failed assignment={assignment_id} worker={worker_conv}: {err}"
        );
        return ToolRun::Finished {
            output: format!(
                "Worker {worker_conv} cancellation was issued but assignment {assignment_id} record update failed: {err}"
            ),
            is_error: true,
        };
    }
    ToolRun::Finished {
        output: json!({
            "ok": true,
            "assignment_id": assignment_id,
            "worker_conversation_id": worker_conv,
            "status": "cancelled",
            "cancel_cause": record.cause,
            "cancel_actor": record.actor.to_json(),
            "cancel_note": record.note,
            "blocked_dependents": blocked_deps,
            "cancel": cancel_res,
            "worktree_cleanup": worktree_cleanup,
        })
        .to_string(),
        is_error: false,
    }
}

fn review_refusal(error: tofu_project::error::ProjectError) -> ToolRun {
    ToolRun::Finished {
        output: error.to_json_string(),
        is_error: true,
    }
}

fn review_input_error(code: &str, message: impl Into<String>) -> ToolRun {
    ToolRun::Finished {
        output: json!({
            "ok": false,
            "error": code,
            "detail": message.into(),
        })
        .to_string(),
        is_error: true,
    }
}

/// Acceptance checks declared on a delegated assignment. Newer dispatch
/// records carry `request.acceptance` (numbered checks); legacy flat records
/// carry `acceptance_criteria` (one concrete requirement string).
fn assignment_acceptance_checks(doc: &Value) -> Vec<String> {
    let mut checks: Vec<String> = Vec::new();
    for pointer in ["/request/acceptance", "/acceptance"] {
        if let Some(items) = doc.pointer(pointer).and_then(Value::as_array) {
            for item in items {
                if let Some(text) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    checks.push(text.to_owned());
                }
            }
            if !checks.is_empty() {
                return checks;
            }
        }
    }
    for key in ["acceptance_criteria", "acceptance"] {
        if let Some(text) = doc
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            checks.push(text.to_owned());
            break;
        }
    }
    checks
}

fn parse_acceptance_results(args: &Value) -> Result<Vec<Value>, String> {
    let Some(raw) = args.get("acceptance_results") else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| "acceptance_results must be an array".to_owned())?;
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("acceptance_results[{idx}] must be an object"))?;
        if let Some(extra) = obj
            .keys()
            .find(|key| !matches!(key.as_str(), "check" | "verdict" | "evidence"))
        {
            return Err(format!(
                "acceptance_results[{idx}] has unknown field {extra:?}"
            ));
        }
        let check = obj
            .get("check")
            .and_then(Value::as_i64)
            .filter(|n| *n >= 1)
            .ok_or_else(|| format!("acceptance_results[{idx}].check must be an integer >= 1"))?;
        let verdict = obj
            .get("verdict")
            .and_then(Value::as_str)
            .filter(|v| matches!(*v, "met" | "unmet" | "unknown"))
            .ok_or_else(|| {
                format!("acceptance_results[{idx}].verdict must be one of met, unmet, unknown")
            })?;
        let evidence = obj
            .get("evidence")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("acceptance_results[{idx}].evidence must be a nonblank string")
            })?;
        if evidence.chars().count() > 2048 {
            return Err(format!(
                "acceptance_results[{idx}].evidence exceeds 2048 characters"
            ));
        }
        out.push(json!({
            "check": check,
            "verdict": verdict,
            "evidence": evidence,
        }));
    }
    Ok(out)
}

fn finish_board_gaps(tasks: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut missing_evidence = Vec::new();
    let mut incomplete_tasks = Vec::new();
    for task in tasks {
        let title = task.get("title").and_then(Value::as_str).unwrap_or("");
        let status = task.get("status").and_then(Value::as_str).unwrap_or("");
        if status != "completed" {
            incomplete_tasks.push(json!({"title": title, "status": status}));
            continue;
        }
        if !tofu_turn_lifecycle::progress::task_completion_evidence_valid(task) {
            missing_evidence.push(json!({
                "title": title,
                "detail": "completed row has no evidence (changed files, commit SHA, verification/test result, or `verified-free: <reason>`)",
            }));
        }
    }
    (missing_evidence, incomplete_tasks)
}

fn assignment_timestamp_ms(doc: &Value) -> u64 {
    for field in ["completed_at_ms", "updated_at_ms", "created_at_ms"] {
        if let Some(n) = doc.get(field).and_then(Value::as_u64).filter(|&n| n > 0) {
            return n;
        }
    }
    for field in ["completed_at", "updated_at", "created_at"] {
        if let Some(raw) = doc.get(field).and_then(Value::as_str) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
                if let Ok(ms) = u64::try_from(dt.timestamp_millis()) {
                    return ms;
                }
            }
        }
    }
    0
}

fn latest_finished_request_ms(client: &StorageV2Client, owner: u64, coordinator_id: &str) -> u64 {
    let prefix = format!("req:{coordinator_id}:");
    let Ok(rows) = record_list_all(client, owner, "project.request.outcomes.v1", Some(&prefix))
    else {
        return 0;
    };
    let mut latest = 0u64;
    for row in rows {
        if let Some(key) = row.get("key").and_then(Value::as_str) {
            if let Some(raw_ms) = key.strip_prefix(&prefix) {
                if let Ok(ms) = raw_ms.trim().parse::<u64>() {
                    latest = latest.max(ms);
                }
            }
        }
        if let Some(raw) = row.pointer("/value/finished_at").and_then(Value::as_str) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
                if let Ok(ms) = u64::try_from(dt.timestamp_millis()) {
                    latest = latest.max(ms);
                }
            }
        }
    }
    latest
}

/// Completed assignments belonging to the **current request / active board**
/// carrying acceptance checks need recorded verdicts with non-empty evidence
/// for every check before the request can finish complete. Historical closed
/// assignments from prior requests (or legacy pre-`acceptance_results` accepted
/// assignments not linked to the active board) never brick completion.
fn acceptance_evidence_gaps(
    assignments: &[(String, Value, Option<u64>)],
    coordinator_id: &str,
    project_path: &str,
    active_board_tasks: &[Value],
    active_board_task_keys: &[String],
    explicit_assignment_ids: &HashSet<String>,
    last_finished_ms: u64,
) -> Vec<Value> {
    let norm_proj = normalize_project_path(project_path);
    let mut board_linked_aids: HashSet<String> = HashSet::new();
    let mut board_key_or_title: HashSet<String> = active_board_task_keys.iter().cloned().collect();
    for task in active_board_tasks {
        if let Some(title) = task
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            board_key_or_title.insert(title.to_owned());
        }
        if let Some(aid) = task
            .pointer("/blocker/assignmentId")
            .or_else(|| task.get("assignmentId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            board_linked_aids.insert(aid.to_owned());
        }
    }

    let mut gaps = Vec::new();
    for (_, doc, _) in assignments {
        if doc.get("parent_conversation_id").and_then(Value::as_str) != Some(coordinator_id)
            || doc.get("status").and_then(Value::as_str) != Some("completed")
        {
            continue;
        }
        let doc_proj = doc
            .get("project_path")
            .or_else(|| doc.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path)
            .unwrap_or_default();
        if !norm_proj.is_empty() && !doc_proj.is_empty() && doc_proj != norm_proj {
            continue;
        }
        let aid = doc
            .get("assignment_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let is_explicit =
            !explicit_assignment_ids.is_empty() && explicit_assignment_ids.contains(aid);
        let is_board_linked = board_linked_aids.contains(aid)
            || extract_board_task_keys(doc)
                .iter()
                .any(|k| board_key_or_title.contains(k));
        if !explicit_assignment_ids.is_empty() && !is_explicit && !is_board_linked {
            continue;
        }
        if !is_explicit && !is_board_linked {
            // Historical assignment from a previous completed request.
            let ts = assignment_timestamp_ms(doc);
            if last_finished_ms > 0 && ts > 0 && ts <= last_finished_ms {
                continue;
            }
            // Legacy closed/reviewed assignment predating the `acceptance_results` contract.
            let already_reviewed_closed = matches!(
                doc.get("review_status").and_then(Value::as_str),
                Some("accepted" | "rejected" | "landed")
            );
            let missing_acceptance_results_field = doc.get("acceptance_results").is_none();
            if already_reviewed_closed && missing_acceptance_results_field {
                continue;
            }
        }
        let checks = assignment_acceptance_checks(doc);
        if checks.is_empty() {
            continue;
        }
        let results = doc
            .get("acceptance_results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let missing: Vec<i64> = (1..=checks.len())
            .filter(|idx| {
                !results.iter().any(|item| {
                    item.get("check").and_then(Value::as_i64) == Some(*idx as i64)
                        && item
                            .get("verdict")
                            .and_then(Value::as_str)
                            .is_some_and(|v| matches!(v, "met" | "unknown"))
                        && item
                            .get("evidence")
                            .and_then(Value::as_str)
                            .is_some_and(|e| !e.trim().is_empty())
                })
            })
            .map(|idx| idx as i64)
            .collect();
        if !missing.is_empty() {
            gaps.push(json!({
                "assignment_id": aid,
                "title": doc.get("title").and_then(Value::as_str).unwrap_or(""),
                "missing_checks": missing,
            }));
        }
    }
    gaps
}

fn joined_row_names(items: &[Value], key: &str) -> String {
    items
        .iter()
        .filter_map(|item| item.get(key).and_then(Value::as_str))
        .filter(|name| !name.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Gate for `finish_project_request(outcome="complete")`: every owned board row
/// must be completed with evidence, and completed assignments with acceptance
/// checks must have verdict evidence. A non-blank `override_reason` records an
/// explicit, reviewable owner override instead of bypassing silently.
fn finish_board_gate(cc: &CoordinationContext<'_>, args: &Value) -> Result<Option<Value>, ToolRun> {
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("complete");
    if outcome != "complete" {
        return Ok(None);
    }
    let project_path = effective_project_path(cc, args);
    if project_path.is_empty() {
        return Ok(None);
    }
    let quoted = serde_json::to_string(&project_path).unwrap_or_else(|_| project_path.clone());
    let head_key = format!(
        "{}:{}",
        cc.storage.owner_user_id,
        sha256_hex(quoted.as_bytes())
    );
    let row = match record_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        tofu_contracts::coordinator_board::namespace(),
        &head_key,
    ) {
        Ok(row) => row,
        Err(err) => {
            return Err(ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "completion_evidence_unverifiable",
                    "detail": format!("Could not read the Coordinator task board before completing: {err}"),
                })
                .to_string(),
                is_error: true,
            });
        }
    };
    let head = &row["value"];
    let scope = &head["scope"];
    let owns_board = scope["owner"] == json!(cc.storage.owner_user_id)
        && scope["projectPath"] == json!(project_path)
        && scope["coordinatorId"] == json!(cc.storage.conversation_id);
    let (tasks, active_task_keys) = if owns_board {
        let tasks = head["board"]["tasks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let keys = head["taskKeys"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        (tasks, keys)
    } else {
        (Vec::new(), Vec::new())
    };
    let explicit_assignment_ids: HashSet<String> = args
        .get("assignment_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let last_finished_ms = latest_finished_request_ms(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
    );
    let (missing_evidence, incomplete_tasks) = finish_board_gaps(&tasks);
    let assignments = match list_owned_assignments(cc.storage.client, cc.storage.owner_user_id) {
        Ok(rows) => rows,
        Err(err) => {
            return Err(ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "completion_evidence_unverifiable",
                    "detail": format!("Could not read worker assignments before completing: {err}"),
                })
                .to_string(),
                is_error: true,
            });
        }
    };
    let missing_acceptance = acceptance_evidence_gaps(
        &assignments,
        cc.storage.conversation_id,
        &project_path,
        &tasks,
        &active_task_keys,
        &explicit_assignment_ids,
        last_finished_ms,
    );
    if missing_evidence.is_empty() && incomplete_tasks.is_empty() && missing_acceptance.is_empty() {
        return Ok(None);
    }
    let override_reason = args
        .get("override_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    let gaps = json!({
        "reason": override_reason,
        "missing_evidence": missing_evidence,
        "incomplete_tasks": incomplete_tasks,
        "missing_acceptance": missing_acceptance,
    });
    if override_reason.is_some() {
        return Ok(Some(gaps));
    }
    let mut details = Vec::new();
    if !missing_evidence.is_empty() {
        details.push(format!(
            "{} completed task(s) carry no verification evidence: {}",
            missing_evidence.len(),
            joined_row_names(&missing_evidence, "title")
        ));
    }
    if !incomplete_tasks.is_empty() {
        details.push(format!(
            "{} task(s) are not completed: {}",
            incomplete_tasks.len(),
            joined_row_names(&incomplete_tasks, "title")
        ));
    }
    if !missing_acceptance.is_empty() {
        details.push(format!(
            "{} completed assignment(s) have missing acceptance evidence: {} ({})",
            missing_acceptance.len(),
            joined_row_names(&missing_acceptance, "title"),
            joined_row_names(&missing_acceptance, "assignment_id")
        ));
    }
    let error_code = if !missing_evidence.is_empty() {
        "completion_evidence_missing"
    } else if !missing_acceptance.is_empty() {
        "acceptance_evidence_missing"
    } else {
        "tasks_not_completed"
    };
    Err(ToolRun::Finished {
        output: json!({
            "ok": false,
            "error": error_code,
            "detail": format!(
                "Cannot finish the project request as complete: {}. Add evidence/acceptance results or record an explicit `override_reason`.",
                details.join("; ")
            ),
            "missing_evidence": missing_evidence,
            "incomplete_tasks": incomplete_tasks,
            "missing_acceptance": missing_acceptance,
        })
        .to_string(),
        is_error: true,
    })
}

fn accept_diff_evidence(doc: &Value, workspace_str: &str, dirty_files: &[String]) -> Option<Value> {
    if !dirty_files.is_empty() {
        return Some(json!({
            "kind": "worktree_diff",
            "dirty_file_count": dirty_files.len(),
            "detail": format!("{} uncommitted changed file(s): {}", dirty_files.len(), dirty_files.join(", ")),
        }));
    }
    if let Some(stat) = doc
        .get("diff_stat")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|stat| !stat.is_empty())
    {
        return Some(json!({"kind": "settled_diff_stat", "detail": stat}));
    }
    let project_path = doc
        .get("project_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let base = doc
        .get("base_commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|sha| !sha.is_empty());
    let branch = doc
        .get("branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|branch| !branch.is_empty());
    if let (Some(project_path), Some(base)) = (project_path, base) {
        let target = branch.unwrap_or("HEAD");
        if let Ok(stat) = git_output(
            Path::new(project_path),
            &["diff", "--stat", &format!("{base}..{target}")],
        ) {
            let stat = stat.trim();
            if !stat.is_empty() {
                return Some(json!({
                    "kind": "commit_diff",
                    "base": base,
                    "target": target,
                    "detail": stat,
                }));
            }
        }
    }
    if let (true, Some(base)) = (!workspace_str.trim().is_empty(), base) {
        if let Ok(stat) = git_output(
            Path::new(workspace_str),
            &["diff", "--stat", &format!("{base}..HEAD")],
        ) {
            let stat = stat.trim();
            if !stat.is_empty() {
                return Some(json!({
                    "kind": "workspace_commit_diff",
                    "base": base,
                    "detail": stat,
                }));
            }
        }
    }
    let head_commit = doc
        .get("head_commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|sha| !sha.is_empty());
    if let (Some(head), Some(base)) = (head_commit, base) {
        if head != base {
            return Some(json!({
                "kind": "head_commit",
                "head_commit": head,
                "base": base,
                "detail": format!("worker commit {head} differs from base {base}"),
            }));
        }
    }
    None
}

fn review_accept_evidence(
    doc: &Value,
    workspace_str: &str,
    dirty_files: &[String],
    landed_sha: Option<&str>,
    reviewer_evidence: Option<&str>,
    no_change_reason: Option<&str>,
) -> Option<Value> {
    if let Some(evidence) = accept_diff_evidence(doc, workspace_str, dirty_files) {
        return Some(evidence);
    }
    if let Some(sha) = landed_sha.filter(|sha| !sha.trim().is_empty()) {
        return Some(json!({
            "kind": "landed_commit",
            "detail": format!("landed commit {sha}"),
        }));
    }
    if let Some(evidence) = reviewer_evidence {
        return Some(json!({"kind": "reviewer_evidence", "detail": evidence}));
    }
    if let Some(reason) = no_change_reason {
        return Some(json!({"kind": "no_change", "detail": reason}));
    }
    None
}

fn review_accept_evidence_missing(assignment_id: &str, doc: &Value, dirty: &[String]) -> ToolRun {
    ToolRun::Finished {
        output: json!({
            "ok": false,
            "error": "accept_evidence_missing",
            "detail": format!(
                "Refusing to accept {assignment_id}: no worktree diff/commit evidence was found. Supply non-empty `evidence` (verification/test result) or record `no_change_reason` for an intentional no-change assignment."
            ),
            "assignment_id": assignment_id,
            "dirty_files": dirty,
            "branch": doc.get("branch").cloned().unwrap_or(Value::Null),
            "base": doc.get("base_commit").cloned().unwrap_or(Value::Null),
        })
        .to_string(),
        is_error: true,
    }
}

pub(super) fn tool_review_project_work(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(lookup) = args
        .get("assignment_id")
        .or_else(|| args.get("worker_conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: review_project_work requires `assignment_id`".into(),
            is_error: true,
        };
    };
    let action = args
        .get("action")
        .or_else(|| args.get("decision"))
        .and_then(Value::as_str)
        .unwrap_or("inspect");
    let feedback = args
        .get("feedback")
        .or_else(|| args.get("note"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let reviewer_evidence = args
        .get("evidence")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let no_change_reason = args
        .get("no_change_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let land = args.get("land").and_then(Value::as_bool).unwrap_or(false);

    let (key, mut doc, version) =
        match find_assignment(cc.storage.client, cc.storage.owner_user_id, lookup.trim()) {
            Ok(Some(v)) => v,
            Ok(None) => {
                return ToolRun::Finished {
                    output: json!({"error": "assignment_not_found", "id": lookup}).to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error reading assignment: {err}"),
                    is_error: true,
                };
            }
        };
    let assignment_id = doc["assignment_id"].as_str().unwrap_or(&key).to_owned();
    let acceptance_checks = assignment_acceptance_checks(&doc);
    let has_raw_acceptance_results = args.get("acceptance_results").is_some();
    let acceptance_results = match parse_acceptance_results(args) {
        Ok(results) => results,
        Err(message) => return review_input_error("acceptance_results_invalid", message),
    };
    let judged_acceptance = if action == "accept" || has_raw_acceptance_results {
        match tofu_project::dispatch_core::acc_judged(
            &acceptance_checks,
            action,
            &acceptance_results,
        ) {
            Ok(items) => items,
            Err(error) => return review_refusal(error),
        }
    } else {
        Vec::new()
    };

    match action {
        "inspect" => tool_get_project_assignment(
            cc,
            &json!({"assignment_id": assignment_id, "include_diff": true}),
        ),
        "rework" => {
            if feedback.trim().is_empty() {
                return ToolRun::Finished {
                    output: "Error: review_project_work(action=\"rework\") requires `feedback`"
                        .into(),
                    is_error: true,
                };
            }
            tool_dispatch_project_assignment(
                cc,
                &json!({
                    "assignment_id": assignment_id,
                    "instruction": format!("[Coordinator Review — Rework Requested]\n{feedback}"),
                }),
            )
        }
        "reject" => {
            doc["review_status"] = json!("rejected");
            doc["review_feedback"] = json!(feedback);
            if !judged_acceptance.is_empty() {
                doc["acceptance_results"] = json!(judged_acceptance);
            }
            doc["updated_at"] = json!(now_iso());
            let proj_for_cleanup = doc["project_path"].as_str().unwrap_or("").to_owned();
            let ws_for_cleanup = doc["workspace"].as_str().unwrap_or("").to_owned();
            let branch_for_cleanup = doc["branch"].as_str().map(str::to_owned);
            let reject_parent_conv = doc["parent_conversation_id"]
                .as_str()
                .unwrap_or(cc.storage.conversation_id)
                .to_owned();
            let reject_worker_conv = doc["worker_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let reject_board_keys = extract_board_task_keys(&doc);
            if let Err(err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("review-reject:{assignment_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!("Error persisting rejection for {assignment_id}: {err}"),
                    is_error: true,
                };
            }
            if !reject_worker_conv.is_empty() {
                super::router_channel_watchdog::auto_resolve_conversation_fault_signals(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &reject_worker_conv,
                    "auto_resolved_on_assignment_rejected",
                );
            }
            if !proj_for_cleanup.is_empty() {
                sync_board_for_assignment_lifecycle(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &proj_for_cleanup,
                    &reject_parent_conv,
                    &assignment_id,
                    &reject_board_keys,
                    BoardLifecycleSync::Reviewed {
                        action: "reject",
                        landed: false,
                        landed_sha: None,
                        landed_tier: None,
                        evidence: None,
                        read_only: false,
                        no_change_reason: None,
                    },
                );
            }
            let worktree_cleanup = if !proj_for_cleanup.is_empty() && !ws_for_cleanup.is_empty() {
                cleanup_managed_worker_worktree(
                    Path::new(&proj_for_cleanup),
                    Path::new(&ws_for_cleanup),
                    branch_for_cleanup.as_deref(),
                    false,
                    false,
                )
            } else {
                Value::Null
            };
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "assignment_id": assignment_id,
                    "review_status": "rejected",
                    "worktree_cleanup": worktree_cleanup,
                })
                .to_string(),
                is_error: false,
            }
        }
        "accept" => {
            let mut landed = false;
            let mut already_merged = false;
            let mut landed_sha = None;
            let mut branch_tip = None;
            let mut land_base = None;
            let mut land_reason = None;
            let mut land_note = None;
            let mut landed_tier: Option<&'static str> = None;
            let mut integration_ref: Option<String> = None;
            let mut canonical_synced = false;
            let mut canonical_overlap_paths: Vec<String> = Vec::new();
            let workspace_str = doc["workspace"].as_str().unwrap_or("").to_owned();
            let dirty_in_worktree = if !workspace_str.is_empty() {
                worktree_dirty_paths(Path::new(&workspace_str))
            } else {
                Vec::new()
            };
            let pre_land_evidence = accept_diff_evidence(&doc, &workspace_str, &dirty_in_worktree);
            if land {
                let targets = match land_targets(&doc) {
                    Ok(targets) => targets,
                    Err(detail) => {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": false,
                                "error": "land_target_missing",
                                "detail": detail,
                                "assignment_id": assignment_id,
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                };
                let proj_path = Path::new(&targets.project_path);
                if !is_git_repo(proj_path) {
                    return ToolRun::Finished {
                        output: json!({
                            "ok": false,
                            "error": "not_a_git_repo",
                            "detail": format!(
                                "{} is not a git work tree; nothing can be landed from `{}`",
                                targets.project_path, targets.branch
                            ),
                            "assignment_id": assignment_id,
                            "branch": targets.branch,
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
                let owner = worker_landing_owner(&doc, &assignment_id);
                let user_id = match i64::try_from(cc.storage.owner_user_id) {
                    Ok(id) if id > 0 => id,
                    _ => {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": false,
                                "error": "owner_user_out_of_range",
                                "detail": format!(
                                    "owner user id {} cannot own a landing queue record",
                                    cc.storage.owner_user_id
                                ),
                                "assignment_id": assignment_id,
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                };
                match land_worker_branch(
                    proj_path,
                    &targets.branch,
                    &assignment_id,
                    &owner,
                    user_id,
                ) {
                    Ok(outcome) => {
                        if !outcome.landed && !dirty_in_worktree.is_empty() {
                            return ToolRun::Finished {
                                output: json!({
                                    "ok": false,
                                    "error": "uncommitted_worktree_changes",
                                    "detail": format!(
                                        "Refusing to accept+land {assignment_id}: branch `{}` has no commits beyond base ({}), while the worker worktree still has {} uncommitted file(s). Request rework so the Worker commits its changes before landing.",
                                        targets.branch,
                                        outcome.base,
                                        dirty_in_worktree.len(),
                                    ),
                                    "assignment_id": assignment_id,
                                    "branch": targets.branch,
                                    "branch_tip": outcome.branch_tip,
                                    "base": outcome.base,
                                    "dirty_files": dirty_in_worktree,
                                })
                                .to_string(),
                                is_error: true,
                            };
                        }
                        landed = outcome.landed;
                        already_merged = outcome.already_merged;
                        landed_sha = outcome.landed_sha;
                        branch_tip = Some(outcome.branch_tip);
                        land_base = Some(outcome.base);
                        land_reason = outcome.reason;
                        land_note = Some(outcome.note);
                        landed_tier = Some(outcome.landed_tier);
                        integration_ref = outcome.integration_ref;
                        canonical_synced = outcome.canonical_synced;
                        canonical_overlap_paths = outcome.canonical_overlap_paths;
                    }
                    Err(fail) => {
                        return ToolRun::Finished {
                            output: json!({
                                "ok": false,
                                "error": fail.error,
                                "detail": fail.detail,
                                "assignment_id": assignment_id,
                                "branch": targets.branch,
                                "branch_tip": fail.branch_tip,
                                "base": fail.base,
                            })
                            .to_string(),
                            is_error: true,
                        };
                    }
                }
            }
            let review_evidence = pre_land_evidence.or_else(|| {
                review_accept_evidence(
                    &doc,
                    &workspace_str,
                    &dirty_in_worktree,
                    landed_sha.as_deref(),
                    reviewer_evidence,
                    no_change_reason,
                )
            });
            let Some(review_evidence) = review_evidence else {
                return review_accept_evidence_missing(&assignment_id, &doc, &dirty_in_worktree);
            };
            let proj_for_cleanup = doc["project_path"].as_str().unwrap_or("").to_owned();
            let branch_for_cleanup = doc["branch"].as_str().map(str::to_owned);
            let accept_parent_conv = doc["parent_conversation_id"]
                .as_str()
                .unwrap_or(cc.storage.conversation_id)
                .to_owned();
            let accept_worker_conv = doc["worker_conversation_id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let accept_board_keys = extract_board_task_keys(&doc);
            let accept_read_only = doc["read_only"].as_bool().unwrap_or(false);
            let doc_acceptance_results = judged_acceptance.clone();
            doc["review_status"] = json!("accepted");
            doc["review_feedback"] = json!(feedback);
            doc["landed"] = json!(landed);
            doc["landed_sha"] = json!(landed_sha);
            if let Some(tier) = landed_tier {
                doc["landed_tier"] = json!(tier);
            }
            if let Some(ref int_ref) = integration_ref {
                doc["integration_ref"] = json!(int_ref);
            }
            if land {
                doc["canonical_synced"] = json!(canonical_synced);
                if !canonical_overlap_paths.is_empty() {
                    doc["canonical_overlap_paths"] = json!(canonical_overlap_paths);
                }
            }
            doc["review_evidence"] = review_evidence.clone();
            if let Some(evidence) = reviewer_evidence {
                doc["review_verification"] = json!(evidence);
            }
            if let Some(reason) = no_change_reason {
                doc["review_no_change_reason"] = json!(reason);
            }
            doc["acceptance_results"] = json!(judged_acceptance);
            doc["acceptance_counts"] = tofu_project::dispatch_core::acc_counts(
                acceptance_checks.len(),
                &judged_acceptance,
            );
            doc["updated_at"] = json!(now_iso());
            if let Err(err) = record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &key,
                doc,
                version,
                &cc.storage.cmd_id(&format!("review-accept:{assignment_id}")),
            ) {
                return ToolRun::Finished {
                    output: format!(
                        "Error persisting acceptance for {assignment_id} (landed={landed}): {err}"
                    ),
                    is_error: true,
                };
            }
            if !accept_worker_conv.is_empty() {
                super::router_channel_watchdog::auto_resolve_conversation_fault_signals(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &accept_worker_conv,
                    "auto_resolved_on_assignment_accepted",
                );
            }
            if !proj_for_cleanup.is_empty() {
                let ev_detail = reviewer_evidence
                    .or_else(|| review_evidence.get("detail").and_then(Value::as_str));
                sync_board_for_assignment_lifecycle(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &proj_for_cleanup,
                    &accept_parent_conv,
                    &assignment_id,
                    &accept_board_keys,
                    BoardLifecycleSync::Reviewed {
                        action: "accept",
                        landed: landed || already_merged,
                        landed_sha: landed_sha.as_deref(),
                        landed_tier,
                        evidence: ev_detail,
                        read_only: accept_read_only,
                        no_change_reason,
                    },
                );
            }
            let worktree_cleanup = if !proj_for_cleanup.is_empty() && !workspace_str.is_empty() {
                if landed && landed_tier == Some("integration_ref") {
                    // Safely reclaim clean worktree once commit is verified on the integration ref;
                    // keep branch until canonical HEAD catches up.
                    let merged_into_int = integration_ref.as_deref().is_some_and(|int_ref| {
                        git_output(
                            Path::new(&workspace_str),
                            &["rev-parse", "--verify", "HEAD^{commit}"],
                        )
                        .ok()
                        .is_some_and(|wt_head| {
                            git_is_ancestor(Path::new(&proj_for_cleanup), &wt_head, int_ref)
                                .unwrap_or(false)
                        })
                    });
                    if merged_into_int {
                        cleanup_managed_worker_worktree(
                            Path::new(&proj_for_cleanup),
                            Path::new(&workspace_str),
                            branch_for_cleanup.as_deref(),
                            false,
                            false,
                        )
                    } else {
                        Value::Null
                    }
                } else {
                    let is_already_merged = already_merged
                        || (!land
                            && dirty_in_worktree.is_empty()
                            && matches!(
                                worker_worktree_is_merged_into_head(
                                    Path::new(&proj_for_cleanup),
                                    Path::new(&workspace_str),
                                    branch_for_cleanup.as_deref(),
                                ),
                                Ok(true)
                            ));
                    if landed || is_already_merged {
                        cleanup_settled_worker_worktree_if_merged(
                            Path::new(&proj_for_cleanup),
                            Path::new(&workspace_str),
                            branch_for_cleanup.as_deref(),
                            true,
                        )
                    } else {
                        Value::Null
                    }
                }
            } else {
                Value::Null
            };
            ToolRun::Finished {
                output: json!({
                    "ok": true,
                    "assignment_id": assignment_id,
                    "review_status": "accepted",
                    // `ok` means "the review operation was carried out"; `landed`
                    // is the only claim that the work reached the project branch or integration ref.
                    "landed": landed,
                    "landed_sha": landed_sha,
                    "landed_tier": landed_tier,
                    "integration_ref": integration_ref,
                    "canonical_synced": canonical_synced,
                    "canonical_overlap_paths": canonical_overlap_paths,
                    "branch_tip": branch_tip,
                    "base": land_base,
                    "reason": land_reason,
                    "land_note": land_note,
                    "dirty_worktree_files": dirty_in_worktree.len(),
                    "worktree_cleanup": worktree_cleanup,
                    "review_evidence": review_evidence,
                    "review_verification": reviewer_evidence,
                    "review_no_change_reason": no_change_reason,
                    "acceptance_results": judged_acceptance,
                    "acceptance_counts": tofu_project::dispatch_core::acc_counts(
                        acceptance_checks.len(),
                        &doc_acceptance_results,
                    ),
                })
                .to_string(),
                is_error: false,
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported review action {other:?}"),
            is_error: true,
        },
    }
}

pub(super) fn tool_finish_project_request(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let board_override = match finish_board_gate(cc, args) {
        Ok(override_record) => override_record,
        Err(refusal) => return refusal,
    };
    let outcome = args
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("complete");
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let project_path = effective_project_path(cc, args);
    let key = format!("req:{}:{}", cc.storage.conversation_id, now_unix_ms());
    let rec = json!({
        "conversation_id": cc.storage.conversation_id,
        "project_path": project_path,
        "outcome": outcome,
        "summary": summary,
        "assignment_ids": args.get("assignment_ids").cloned().unwrap_or_else(|| json!([])),
        "override": board_override,
        "finished_at": now_iso(),
    });
    match record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        "project.request.outcomes.v1",
        &key,
        rec.clone(),
        None,
        &cc.storage.cmd_id("finish-req"),
    ) {
        Ok(_) => ToolRun::Finished {
            output: json!({"ok": true, "record": rec}).to_string(),
            is_error: false,
        },
        Err(err) => ToolRun::Finished {
            output: format!("Error recording finished project request: {err}"),
            is_error: true,
        },
    }
}

fn subscriber_watches_waiting_for_user(
    client: &StorageV2Client,
    owner: u64,
    subscriber_conv_id: &str,
    target_conv_id: &str,
) -> bool {
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(
        client,
        owner,
        tofu_contracts::conversation_supervision::WATCH_NAMESPACE,
        Some(&prefix),
    ) else {
        return false;
    };
    rows.iter().any(|row| {
        let watch = &row["value"];
        if watch.get("active").and_then(Value::as_bool) != Some(true) {
            return false;
        }
        if watch.get("subscriberConvId").and_then(Value::as_str) != Some(subscriber_conv_id) {
            return false;
        }
        let target_match = watch
            .get("targets")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.is_empty()
                    || arr
                        .iter()
                        .any(|t| t.as_str() == Some("*") || t.as_str() == Some(target_conv_id))
            });
        let event_match = watch
            .get("events")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|e| {
                    e.as_str()
                        .and_then(tofu_contracts::conversation_supervision::WatchEvent::parse)
                        == Some(
                            tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
                        )
                })
            });
        target_match && event_match
    })
}

pub(super) fn tool_request_user_decision(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let blocking = args
        .get("blocking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // ProjectCoordinatorL1 may open non-blocking owner decisions (`blocking: false`)
    // that relay once to Global Router and dedup via `topicKey`; blocking gates
    // remain refused on L1 (and all human gates remain refused on L2 / Watchdog).
    if let Some(reason) = human_gate_refusal(cc.role) {
        if !(cc.role == SessionRole::ProjectCoordinatorL1 && !blocking) {
            return ToolRun::RefusedBeforeEntry {
                reason: reason.to_owned(),
            };
        }
    }
    let Some(question) = args
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: request_user_decision requires `question`".into(),
            is_error: true,
        };
    };
    let now_ms = now_unix_ms();
    let project_path = effective_project_path(cc, args);
    let normalized_q: String = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let topic_key = args
        .get("topic_key")
        .or_else(|| args.get("topicKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "topic:{}",
                &sha256_hex(format!("{project_path}:{normalized_q}").as_bytes())[..16]
            )
        });

    // Dedup against an already-open proactive question for this Coordinator with
    // the same `topicKey` so retries or repeated probes never leak open questions
    // or double-wake Global Router.
    let coord_prefix = format!(
        "{}:{}:",
        cc.storage.owner_user_id, cc.storage.conversation_id
    );
    if let Ok(existing_rows) = record_list_all(
        cc.storage.client,
        cc.storage.owner_user_id,
        QUESTIONS_NAMESPACE,
        Some(&coord_prefix),
    ) {
        for row in existing_rows {
            let val = &row["value"];
            if !val.is_object() {
                continue;
            }
            let is_open = val.get("status").and_then(Value::as_str) == Some("open")
                && !json_truthy(val.get("answeredAt"))
                && !json_truthy(val.get("withdrawnAt"));
            if is_open && val.get("topicKey").and_then(Value::as_str) == Some(topic_key.as_str()) {
                let existing_id = val["guidanceId"].as_str().unwrap_or("");
                return ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "deduped": true,
                        "topic_key": topic_key,
                        "question_id": existing_id,
                        "guidance_id": existing_id,
                        "relayed_to_router": false,
                        "decision": val,
                    })
                    .to_string(),
                    is_error: false,
                };
            }
        }
    }

    let seed = format!(
        "{}:{}:{}:{}",
        cc.storage.owner_user_id, cc.storage.conversation_id, cc.storage.call_id, now_ms
    );
    let guidance_id = format!("hg_{}", &sha256_hex(seed.as_bytes())[..12]);
    let options = args.get("options").cloned().unwrap_or_else(|| json!([]));
    let recommendation = args.get("recommendation").cloned().unwrap_or(Value::Null);
    let default_text = args
        .get("default")
        .or_else(|| args.get("defaultText"))
        .or_else(|| args.get("recommendation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let turn_id = args
        .get("turn_id")
        .or_else(|| args.get("turnId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(cc.storage.turn_id);
    let storage_key = format!(
        "{}:{}:{}",
        cc.storage.owner_user_id, cc.storage.conversation_id, guidance_id
    );
    let rec = json!({
        "owner": cc.storage.owner_user_id,
        "guidanceId": guidance_id,
        "topicKey": topic_key,
        "coordinatorId": cc.storage.conversation_id,
        "projectPath": project_path,
        "turnId": turn_id,
        "question": question,
        "defaultText": default_text,
        "recommendation": recommendation,
        "options": options,
        "blocking": blocking,
        "status": "open",
        "createdAt": now_iso(),
        "createdAtMs": now_ms,
    });
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        QUESTIONS_NAMESPACE,
        &storage_key,
        rec.clone(),
        None,
        &cc.storage.cmd_id(&format!("user-decision:{guidance_id}")),
    ) {
        return ToolRun::Finished {
            output: format!("Error storing user decision request: {err}"),
            is_error: true,
        };
    }

    // Resolve Global Router first so we can unify watch + relay delivery and
    // NEVER double-wake the Global Router when it already watches this Coordinator
    // for `WaitingForUser`.
    let router_target: Option<(String, String)> = if cc.role != SessionRole::GlobalRouterL0 {
        cc.data_root.and_then(|root| {
            let home = router_home_path(root, cc.storage.owner_user_id);
            let binding = record_get(
                cc.storage.client,
                cc.storage.owner_user_id,
                COORDINATION_BINDING_NAMESPACE,
                &binding_key(cc.storage.owner_user_id, &home),
            )
            .ok()?;
            let rcid = binding["value"]["conversationId"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != cc.storage.conversation_id)?;
            Some((home, rcid.to_owned()))
        })
    } else {
        None
    };
    let router_already_watched = router_target.as_ref().is_some_and(|(_, rcid)| {
        subscriber_watches_waiting_for_user(
            cc.storage.client,
            cc.storage.owner_user_id,
            rcid,
            cc.storage.conversation_id,
        )
    });

    // Wake any event-driven conversation_watch subscribers immediately.
    let watch_woken = super::conversation_supervision::dispatch_conversation_watch_transition(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
        (!turn_id.is_empty()).then_some(turn_id),
        Some(&guidance_id),
        json!({
            "guidance_id": guidance_id,
            "topic_key": topic_key,
            "source": "decision_question",
            "tool_name": "request_user_decision",
            "question": question,
            "options": options,
            "recommendation": recommendation,
            "blocking": blocking,
        }),
        cc.data_root,
    );

    // Relay notice to Global Router ONLY when it did not already receive the
    // unified `WaitingForUser` watch notification (eliminating double-wake).
    let mut relayed = router_already_watched && watch_woken > 0;
    let mut relay_channel = if relayed {
        "conversation_watch"
    } else {
        "none"
    };
    if !relayed {
        if let Some((home, router_conv_id)) = router_target {
            let active_accounts: Vec<(String, Value)> =
                tofu_channels_router::channels::registry::active_channels()
                    .into_iter()
                    .filter(|spec| spec.command_chat)
                    .filter_map(|spec| {
                        let row = record_get(
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            "channels.v1",
                            &format!("u{}/account/{}", cc.storage.owner_user_id, spec.channel),
                        )
                        .ok()?;
                        let acc = row.get("value").filter(|v| v.is_object())?.clone();
                        Some((spec.channel.to_owned(), acc))
                    })
                    .collect();
            let command_chats =
                tofu_channels_router::channels::policy::select_healthy_command_chats(
                    &active_accounts,
                );
            let command_chat = command_chats.first().map(|target| target.thread.clone());
            let notice = tofu_channels_router::router::relay_forwarding::render_question_notice(
                &rec,
                command_chat.as_deref(),
                false,
            );
            let router_model = resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_conv_id,
                None,
                cc.data_root,
            )
            .unwrap_or_else(|| "default".to_owned());
            let router_doc = read_conversation_doc(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_conv_id,
                false,
            )
            .ok();
            let cfg = build_wake_execution_config(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_model,
                "global_router_l0",
                &home,
                router_doc.as_ref(),
                cc.data_root,
            );
            let cmd = cc.storage.cmd_id(&format!("relay-question:{guidance_id}"));
            let now_ms = now_unix_ms() as i64;
            let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
                owner_user_id: cc.storage.owner_user_id as i64,
                target_conv_id: router_conv_id.clone(),
                semantic_key: format!("question_relay:{guidance_id}"),
                kind: tofu_contracts::lead_inbox::LeadInboxKind::QuestionRelay,
                priority: tofu_contracts::lead_inbox::LeadInboxKind::QuestionRelay
                    .default_priority(),
                source_conv_id: Some(cc.storage.conversation_id.to_owned()),
                subject_id: guidance_id.clone(),
                title: format!("Decision needed ({guidance_id})"),
                summary: notice.clone(),
                payload: json!({
                    "guidanceId": guidance_id,
                    "topicKey": topic_key,
                    "coordinatorId": cc.storage.conversation_id,
                    "projectPath": project_path,
                    "question": question,
                    "blocking": blocking,
                }),
                coalesced_count: 1,
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
                consumed_by_turn_id: None,
                consumed_at_ms: None,
            };
            if let Ok(res) = super::lead_inbox::deliver_or_coalesce_lead_wake(
                cc.storage.client,
                cc.storage.owner_user_id,
                &router_conv_id,
                inbox_item,
                &format!(
                    "Decision needed from {}: {question}",
                    cc.storage.conversation_id
                ),
                &notice,
                cfg,
                &cmd,
            ) {
                relayed = true;
                relay_channel = if res.get("coalesced").and_then(Value::as_bool) == Some(true) {
                    "lead_inbox"
                } else {
                    "direct_relay"
                };
            }
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "deduped": false,
            "topic_key": topic_key,
            "question_id": guidance_id,
            "guidance_id": guidance_id,
            "relayed_to_router": relayed,
            "relay_channel": relay_channel,
            "decision": rec,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_list_project_leads(cc: &CoordinationContext<'_>) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let rows = match record_list_all(
        cc.storage.client,
        cc.storage.owner_user_id,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{}:", cc.storage.owner_user_id)),
    ) {
        Ok(r) => r,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error listing project leads: {err}"),
                is_error: true,
            };
        }
    };
    let router_home = cc
        .data_root
        .map(|r| router_home_path(r, cc.storage.owner_user_id));
    let watchdog_home = cc
        .data_root
        .map(|r| watchdog_home_path(r, cc.storage.owner_user_id));
    let mut leads = Vec::new();
    for row in rows {
        let val = &row["value"];
        let proj = val["projectPath"].as_str().unwrap_or("");
        let conv_id = val["conversationId"].as_str().unwrap_or("");
        if proj.is_empty() || conv_id.is_empty() {
            continue;
        }
        let kind = if router_home.as_deref() == Some(proj) {
            "global_router"
        } else if watchdog_home.as_deref() == Some(proj) {
            "watchdog"
        } else {
            "project_coordinator"
        };
        leads.push(json!({
            "project_path": proj,
            "conversation_id": conv_id,
            "kind": kind,
            "status": val.get("lifecycleState").and_then(Value::as_str).unwrap_or("active"),
            "version": row.get("version"),
        }));
    }
    ToolRun::Finished {
        output: json!({"count": leads.len(), "leads": leads}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_repair_project(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let project_path = effective_project_path(cc, args);
    let prune = args
        .get("prune_worktrees")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut actions = Vec::new();
    let dir = Path::new(&project_path);
    if prune && dir.is_dir() && is_git_repo(dir) {
        match git_output(dir, &["worktree", "prune"]) {
            Ok(_) => actions.push("git worktree prune: ok".to_owned()),
            Err(err) => actions.push(format!("git worktree prune failed: {err}")),
        }
    }

    // Validate and repair `project.coordination.binding.v1` entry.
    let key = binding_key(cc.storage.owner_user_id, &project_path);
    let binding_row = record_get(
        cc.storage.client,
        cc.storage.owner_user_id,
        COORDINATION_BINDING_NAMESPACE,
        &key,
    )
    .ok();
    let existing_val = binding_row
        .as_ref()
        .and_then(|r| r.get("value"))
        .filter(|v| v.is_object())
        .cloned();
    let existing_ver = binding_row
        .as_ref()
        .and_then(|r| r.get("version"))
        .and_then(Value::as_u64);
    let existing_conv_id = existing_val
        .as_ref()
        .and_then(|v| v.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let conv_exists = !existing_conv_id.is_empty()
        && read_conversation_doc(
            cc.storage.client,
            cc.storage.owner_user_id,
            existing_conv_id,
            false,
        )
        .is_ok_and(|d| !d.is_null());

    let mut binding_repaired = false;
    let mut repaired_conv_id = existing_conv_id.to_owned();
    if dir.is_dir() && (existing_val.is_none() || !conv_exists) {
        let now_ms = now_unix_ms();
        let new_conv_id = if !existing_conv_id.is_empty() {
            existing_conv_id.to_owned()
        } else {
            short_id(
                "proj",
                &format!(
                    "repair:{}:{}:{now_ms}",
                    cc.storage.owner_user_id, project_path
                ),
            )
        };
        let title = dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| format!("Project: {n}"))
            .unwrap_or_else(|| "Project Coordinator".to_owned());
        let create_p = json!({
            "conv_id": new_conv_id,
            "user_id": cc.storage.owner_user_id,
            "title": title,
            "created_at": now_ms,
            "updated_at": now_ms,
            "settings": {
                "projectPath": project_path,
                "sessionRole": "project_coordinator_l1",
            },
        });
        let create_ok = conv_exists
            || cc
                .storage
                .client
                .command(
                    "conversation.create",
                    create_p.as_object(),
                    Some(&cc.storage.cmd_id(&format!("repair-conv:{new_conv_id}"))),
                    None,
                )
                .is_ok();
        if create_ok {
            let mut next_binding = existing_val.unwrap_or_else(|| json!({}));
            next_binding["owner"] = json!(cc.storage.owner_user_id);
            next_binding["projectPath"] = json!(project_path);
            next_binding["conversationId"] = json!(new_conv_id);
            if next_binding
                .get("lifecycleState")
                .and_then(Value::as_str)
                .is_none()
            {
                next_binding["lifecycleState"] = json!("active");
            }
            next_binding["updatedAt"] = json!(now_iso());
            match record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                COORDINATION_BINDING_NAMESPACE,
                &key,
                next_binding,
                existing_ver,
                &cc.storage.cmd_id(&format!("repair-binding:{new_conv_id}")),
            ) {
                Ok(_) => {
                    binding_repaired = true;
                    repaired_conv_id = new_conv_id.clone();
                    actions.push(format!(
                        "repaired project.coordination.binding.v1 -> conversationId={new_conv_id}"
                    ));
                }
                Err(err) => {
                    actions.push(format!("failed to repair coordination binding: {err}"));
                }
            }
        } else {
            actions.push(format!(
                "failed to provision missing coordinator conversation {new_conv_id}"
            ));
        }
    }

    // Detect and repair orphaned/stale running worker assignments for this project.
    let mut repaired_assignments = Vec::new();
    if let (Ok(assignments), Ok(active_jobs)) = (
        list_owned_assignments(cc.storage.client, cc.storage.owner_user_id),
        list_active_conversation_jobs(cc.storage.client, cc.storage.owner_user_id, None),
    ) {
        let active_convs: std::collections::HashSet<&str> =
            active_jobs.iter().filter_map(job_conversation_id).collect();
        for (asgn_key, mut doc, ver) in assignments {
            let p = normalize_project_path(doc["project_path"].as_str().unwrap_or(""));
            if p != project_path {
                continue;
            }
            let status = doc["status"].as_str().unwrap_or("");
            if !matches!(status, "running" | "pending" | "queued") {
                continue;
            }
            let worker_conv = doc["worker_conversation_id"].as_str().unwrap_or("");
            if !worker_conv.is_empty() && active_convs.contains(worker_conv) {
                continue;
            }
            let aid = doc["assignment_id"]
                .as_str()
                .unwrap_or(&asgn_key)
                .to_owned();
            doc["status"] = json!("interrupted");
            doc["interrupted_reason"] = json!("orphaned_assignment_repaired");
            doc["updated_at"] = json!(now_iso());
            if record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                WORKER_ASSIGNMENT_NAMESPACE,
                &asgn_key,
                doc,
                ver,
                &cc.storage.cmd_id(&format!("repair-asgn:{aid}")),
            )
            .is_ok()
            {
                repaired_assignments.push(aid.clone());
                actions.push(format!(
                    "marked orphaned running assignment {aid} interrupted"
                ));
            }
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "project_path": project_path,
            "directory_exists": dir.is_dir(),
            "is_git_repo": dir.is_dir() && is_git_repo(dir),
            "binding_present": binding_repaired || (!repaired_conv_id.is_empty() && conv_exists),
            "binding_repaired": binding_repaired,
            "coordinator_conversation_id": repaired_conv_id,
            "repaired_assignments": repaired_assignments,
            "actions": actions,
        })
        .to_string(),
        is_error: false,
    }
}

/// Verify that the owner's standing delegation to leads (`docs/ROUTER.md` R9,
/// R11, R12) authorizes `required_scope` for the current caller in
/// `lifecycle_approvals.json`. Fails closed when `data_root` is missing, when
/// the file is malformed, when `state != "granted"`, when `required_scope` is
/// absent from `scopes`, or when a bound Global Router `grantee` mismatches.
pub(super) fn check_owner_standing_delegation(
    cc: &CoordinationContext<'_>,
    required_scope: &str,
) -> Result<(), String> {
    let Some(root) = cc.data_root else {
        return Err(
            "Owner delegation store (data_root) is unavailable; refusing delegated action"
                .to_owned(),
        );
    };
    let owner = cc.storage.owner_user_id;
    let path = root.join("lifecycle_approvals.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "Could not read owner delegation file {}: {err}",
                path.display()
            ));
        }
    };
    let doc: Value = serde_json::from_str(&text)
        .map_err(|err| format!("Malformed lifecycle_approvals.json: {err}"))?;
    let owner_key = owner.to_string();
    let Some(delegations) = doc.get("delegations") else {
        return Ok(());
    };
    let Some(delegations_obj) = delegations.as_object() else {
        return Err("Malformed lifecycle_approvals.json: delegations must be an object".to_owned());
    };
    let Some(raw_rec) = delegations_obj.get(&owner_key) else {
        return Ok(());
    };
    let Some(rec) = raw_rec.as_object() else {
        return Err(format!(
            "Malformed lifecycle_approvals.json: delegation for owner {owner} must be an object"
        ));
    };
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "granted" {
        return Err(format!(
            "Owner standing lead delegation is not active (state={state:?}) in lifecycle_approvals.json"
        ));
    }
    if let Some(scopes) = rec.get("scopes").and_then(Value::as_array) {
        if !scopes.iter().any(|s| s.as_str() == Some(required_scope)) {
            return Err(format!(
                "Owner standing delegation does not grant required scope `{required_scope}`"
            ));
        }
    }
    if cc.role == SessionRole::GlobalRouterL0 {
        if let Some(grantee) = rec.get("grantee").and_then(Value::as_object) {
            if let Some(grantee_conv) = grantee
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if grantee_conv != cc.storage.conversation_id {
                    return Err(format!(
                        "Owner standing delegation grantee `{grantee_conv}` does not match caller conversation `{}`",
                        cc.storage.conversation_id
                    ));
                }
            }
            if let Some(expected_rev) = grantee.get("bindingRevision").and_then(Value::as_u64) {
                let home = router_home_path(root, owner);
                let live_rev = record_get(
                    cc.storage.client,
                    owner,
                    COORDINATION_BINDING_NAMESPACE,
                    &binding_key(owner, &home),
                )
                .ok()
                .and_then(|row| row.get("version").and_then(Value::as_u64));
                if live_rev != Some(expected_rev) {
                    return Err(format!(
                        "Owner standing delegation bindingRevision {expected_rev} does not match current router binding revision {live_rev:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Verify that an explicit, unexpired owner lifecycle approval record exists in
/// `lifecycle_approvals.json` before a live server restart (`docs/ROUTER.md` R9).
fn verify_restart_lifecycle_approval(
    data_root: &Path,
    approval_id: Option<&str>,
) -> Result<String, String> {
    let path = data_root.join("lifecycle_approvals.json");
    let text = std::fs::read_to_string(&path).map_err(|err| {
        format!(
            "Live server restart requires an owner lifecycle approval in {}: {err}",
            path.display()
        )
    })?;
    let doc: Value = serde_json::from_str(&text)
        .map_err(|err| format!("Malformed lifecycle_approvals.json: {err}"))?;
    let records = doc
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "Live server restart requires an owner lifecycle approval record".to_owned()
        })?;
    let now_sec = (now_unix_ms() as f64) / 1000.0;
    for rec in records {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        if obj.get("status").and_then(Value::as_str) != Some("approved") {
            continue;
        }
        let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
        if !matches!(action, "restart" | "server_restart" | "reload") {
            continue;
        }
        let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(wanted) = approval_id.filter(|s| !s.trim().is_empty()) {
            if id != wanted.trim() {
                continue;
            }
        }
        if let Some(expires_at) = obj.get("expires_at").and_then(Value::as_f64) {
            if expires_at.is_finite() && expires_at <= now_sec {
                continue;
            }
        }
        return Ok(id.to_owned());
    }
    Err(
        "Live server restart requires an unexpired owner-approved lifecycle approval record (docs/ROUTER.md R9)"
            .to_owned(),
    )
}

fn resolve_restart_project_path(cc: &CoordinationContext<'_>) -> String {
    let sep = if cfg!(windows) { ';' } else { ':' };
    if let Ok(raw) = std::env::var("TOFU_SUPERVISOR_PROJECTS") {
        if let Some(first) = raw.split(sep).map(str::trim).find(|part| !part.is_empty()) {
            return std::fs::canonicalize(first)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| first.to_owned());
        }
    }
    if let Some(parent) = cc
        .data_root
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return std::fs::canonicalize(parent)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| parent.to_string_lossy().into_owned());
    }
    std::fs::canonicalize(cc.workspace)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| cc.workspace.to_string_lossy().into_owned())
}

/// Record an audited owner-delegated lead action in `router.audit.v1` and
/// append to `lifecycle_approvals.delegated-history.jsonl`.
pub(super) fn append_owner_delegation_audit(
    cc: &CoordinationContext<'_>,
    action: &str,
    target: &str,
    reason: &str,
    outcome: &str,
    details: Value,
) {
    let now_ms = now_unix_ms();
    let audit_id = format!("{action}-{now_ms}");
    let record = json!({
        "id": audit_id,
        "owner": cc.storage.owner_user_id,
        "action": action,
        "target": target,
        "conversationId": cc.storage.conversation_id,
        "role": cc.role.as_str(),
        "reason": reason,
        "outcome": outcome,
        "details": details,
        "at": now_iso(),
        "atMs": now_ms,
    });
    let key = format!(
        "{}:{action}:{now_ms}:{}",
        cc.storage.owner_user_id, cc.storage.call_id
    );
    if let Err(err) = record_put(
        cc.storage.client,
        cc.storage.owner_user_id,
        ROUTER_AUDIT_NAMESPACE,
        &key,
        record.clone(),
        None,
        &cc.storage.cmd_id(&format!("audit-{action}:{now_ms}")),
    ) {
        eprintln!(
            "tofu-engine serve: delegated action audit persistence failed action={action} target={target} outcome={outcome}: {err}"
        );
    }
    if let Some(root) = cc.data_root {
        let history_path = root.join("lifecycle_approvals.delegated-history.jsonl");
        let written = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&history_path)?;
            writeln!(file, "{record}")?;
            file.flush()
        })();
        if let Err(error) = written {
            eprintln!(
                "tofu-engine serve: delegated history append failed path={} action={action}: {error}",
                history_path.display()
            );
        }
    }
}

fn append_restart_audit_record(
    cc: &CoordinationContext<'_>,
    reason: &str,
    interrupt: bool,
    active_others: &[String],
    outcome: &str,
) {
    append_owner_delegation_audit(
        cc,
        "restart",
        "server",
        reason,
        outcome,
        json!({
            "interrupt": interrupt,
            "activeOtherConversations": active_others,
        }),
    );
}

pub(super) fn tool_restart_server(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    if cc.role != SessionRole::GlobalRouterL0 {
        return ToolRun::RefusedBeforeEntry {
            reason: "restart_server requires GlobalRouterL0".into(),
        };
    }
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("global_router_restart");
    let interrupt = args
        .get("interrupt")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Enforce owner delegation grant (revoked/missing-scope/mismatched delegation refuses restart).
    if let Err(detail) = check_owner_standing_delegation(cc, "restart") {
        append_restart_audit_record(cc, reason, interrupt, &[], "refused_delegation_revoked");
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "restart_delegation_revoked",
                "detail": detail,
            })
            .to_string(),
            is_error: true,
        };
    }

    // Enforce R9 lifecycle approval gate: a live server restart still requires
    // an explicit, unexpired owner lifecycle approval record.
    let approval_id = args
        .get("approval_id")
        .or_else(|| args.get("approvalId"))
        .and_then(Value::as_str);
    let Some(data_root) = cc.data_root else {
        append_restart_audit_record(cc, reason, interrupt, &[], "refused_approval_required");
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "restart_approval_required",
                "detail": "Owner delegation store (data_root) is unavailable for restart approval check.",
            })
            .to_string(),
            is_error: true,
        };
    };
    let verified_approval_id = match verify_restart_lifecycle_approval(data_root, approval_id) {
        Ok(id) => id,
        Err(detail) => {
            append_restart_audit_record(cc, reason, interrupt, &[], "refused_approval_required");
            return ToolRun::Finished {
                output: json!({
                    "ok": false,
                    "error": "restart_approval_required",
                    "detail": detail,
                })
                .to_string(),
                is_error: true,
            };
        }
    };

    // Enforce active-other-conversations check unless `interrupt: true`.
    let active_jobs =
        match list_active_conversation_jobs(cc.storage.client, cc.storage.owner_user_id, None) {
            Ok(jobs) => jobs,
            Err(err) => {
                return ToolRun::Finished {
                    output: json!({
                        "ok": false,
                        "error": "active_jobs_check_failed",
                        "detail": err,
                    })
                    .to_string(),
                    is_error: true,
                };
            }
        };
    let mut active_others: Vec<String> = active_jobs
        .iter()
        .filter_map(job_conversation_id)
        .filter(|cid| *cid != cc.storage.conversation_id)
        .map(str::to_owned)
        .collect();
    active_others.sort();
    active_others.dedup();
    if !active_others.is_empty() && !interrupt {
        append_restart_audit_record(
            cc,
            reason,
            interrupt,
            &active_others,
            "refused_active_conversations",
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "active_conversations_running",
                "active_conversations": active_others,
                "detail": "Other conversations are currently running; wait for them to finish or pass interrupt=true if the owner explicitly asked to interrupt active work.",
            })
            .to_string(),
            is_error: true,
        };
    }

    let port = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok());
    let Some(port) = port else {
        append_restart_audit_record(
            cc,
            reason,
            interrupt,
            &active_others,
            "supervisor_unavailable",
        );
        return ToolRun::Finished {
            output: json!({
                "ok": false,
                "error": "supervisor_unavailable",
                "detail": "TOFU_SUPERVISOR_PORT is not configured in this process.",
            })
            .to_string(),
            is_error: true,
        };
    };
    use std::io::Write;
    use std::net::{SocketAddr, TcpStream};
    let project_path = resolve_restart_project_path(cc);
    let body = json!({
        "projectPath": project_path,
        "source": "global_router_tool",
        "reason": reason,
        "interrupt": interrupt,
        "conversationId": cc.storage.conversation_id,
        "approvalId": verified_approval_id,
    })
    .to_string();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = std::time::Duration::from_secs(10);
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(s) => s,
        Err(err) => {
            append_restart_audit_record(cc, reason, interrupt, &active_others, "connect_error");
            return ToolRun::Finished {
                output: format!("Error contacting supervisor at 127.0.0.1:{port}: {err}"),
                is_error: true,
            };
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "POST /restart HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    if let Err(err) = stream.write_all(req.as_bytes()) {
        append_restart_audit_record(cc, reason, interrupt, &active_others, "write_error");
        return ToolRun::Finished {
            output: format!("Error writing supervisor restart request: {err}"),
            is_error: true,
        };
    }
    let status_line = read_supervisor_restart_status_line(&mut stream);
    let ok = status_line.contains(" 200 ") || status_line.contains(" 202 ");
    append_restart_audit_record(
        cc,
        reason,
        interrupt,
        &active_others,
        if ok {
            "requested"
        } else {
            "supervisor_rejected"
        },
    );
    ToolRun::Finished {
        output: json!({
            "ok": ok,
            "status_line": status_line,
            "reason": reason,
            "interrupt": interrupt,
            "audited": true,
        })
        .to_string(),
        is_error: !ok,
    }
}

fn read_supervisor_restart_status_line(reader: &mut impl std::io::Read) -> String {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let _ = reader
        .take(tofu_core_utils::network_auth::sync_http::MAX_HEADER_BYTES as u64)
        .read_to_end(&mut buf);
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap_or("")
        .to_owned()
}

// ── Conversation inspection & control ────────────────────────────────────────

/// One conversation catalog row as this tool reports it. Storage wraps each
/// header in `metadata`, so identity, title and timestamps live there rather
/// than at the row's top level; a row without an id cannot be named by the
/// caller and is dropped.
fn conversation_catalog_row(
    row: &Value,
    project_filter: Option<&str>,
    prefix: Option<&str>,
) -> Option<Value> {
    let meta = row.get("metadata").unwrap_or(row);
    let id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    if prefix.is_some_and(|prefix| !id.starts_with(prefix)) {
        return None;
    }
    let settings = meta.get("settings").or_else(|| row.get("settings"));
    let proj = settings
        .and_then(|settings| settings.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if project_filter.is_some_and(|filter| normalize_project_path(proj) != filter) {
        return None;
    }
    Some(json!({
        "id": id,
        "title": meta.get("title").and_then(Value::as_str).unwrap_or(""),
        "project_path": proj,
        "updated_at": meta
            .get("updated_at")
            .and_then(Value::as_u64)
            .or_else(|| meta.get("updatedAt").and_then(Value::as_u64)),
        "rev": meta.get("rev").and_then(Value::as_u64),
    }))
}

/// The exclusive cursor after a catalog page's last row, or `None` when the
/// row cannot position the next page.
fn catalog_page_cursor(items: &[Value]) -> Option<(u64, String)> {
    let last = items.last()?;
    let meta = last.get("metadata").unwrap_or(last);
    let updated_at_ms = meta.get("updated_at").and_then(Value::as_u64)?;
    let id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    Some((updated_at_ms, id.to_owned()))
}

pub(super) fn tool_list_conversations(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(40)
        .clamp(1, 100) as usize;
    let page_limit = limit.min(MAX_CONVERSATION_CATALOG_PAGE);
    let project_filter = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let prefix = args.get("prefix").and_then(Value::as_str);

    // Page through the byte-bounded catalog with bounded page size (`<= 50`)
    // so large conversation catalogs never hit `database_resource_exhausted`.
    let mut items = Vec::new();
    let mut cursor: Option<(u64, String)> = None;
    loop {
        let mut payload = json!({
            "user_id": cc.storage.owner_user_id,
            "catalog_page": true,
            "include_messages": false,
            "order_by": "updated_at_desc",
            "limit": page_limit,
            "settings_keys": ["projectPath"],
        });
        if let Some((before_updated_at, before_id)) = &cursor {
            payload["before_updated_at"] = json!(before_updated_at);
            payload["before_id"] = json!(before_id);
        }
        let raw =
            match cc
                .storage
                .client
                .query("conversation.list", payload.as_object(), None, None)
            {
                Ok(v) => v,
                Err(err) => return storage_err_run("list_conversations", err),
            };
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
            if let Some(item) = conversation_catalog_row(row, project_filter.as_deref(), prefix) {
                items.push(item);
                if items.len() >= limit {
                    break;
                }
            }
        }
        if items.len() >= limit || !has_more {
            break;
        }
        let Some(next_cursor) = catalog_page_cursor(&rows) else {
            break;
        };
        if cursor.as_ref() == Some(&next_cursor) {
            break;
        }
        cursor = Some(next_cursor);
    }
    ToolRun::Finished {
        output: json!({"count": items.len(), "conversations": items}).to_string(),
        is_error: false,
    }
}

pub(super) fn tool_get_conversation(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: get_conversation requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let tail = args
        .get("tail")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;
    let doc = match read_conversation_doc_window(
        cc.storage.client,
        cc.storage.owner_user_id,
        conv_id.trim(),
        tail,
    ) {
        Ok(d) if !d.is_null() => d,
        Ok(_) => {
            return ToolRun::Finished {
                output: json!({"error": "conversation_not_found", "conversation_id": conv_id})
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
    let returned_messages = doc.get("messages").and_then(Value::as_array);
    let total_messages = doc
        .get("message_page")
        .and_then(|page| page.get("total_count").or_else(|| page.get("total")))
        .and_then(Value::as_u64)
        .or_else(|| doc.get("total_count").and_then(Value::as_u64))
        .or_else(|| doc.get("msg_count").and_then(Value::as_u64))
        .or_else(|| {
            doc.get("metadata")
                .and_then(|m| m.get("msg_count"))
                .and_then(Value::as_u64)
        })
        .unwrap_or_else(|| returned_messages.map_or(0, |arr| arr.len() as u64));
    let messages = returned_messages
        .map(|arr| {
            let start = arr.len().saturating_sub(tail);
            arr[start..]
                .iter()
                .map(|m| {
                    let content = m["content"].as_str().unwrap_or("");
                    let truncated: String = content.chars().take(2000).collect();
                    json!({
                        "role": m["role"],
                        "content": truncated,
                        "timestamp": m["timestamp"],
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ToolRun::Finished {
        output: json!({
            "conversation_id": conv_id.trim(),
            "title": doc["title"].as_str().or_else(|| doc["metadata"]["title"].as_str()).unwrap_or(""),
            "rev": doc["rev"].as_u64().or_else(|| doc["metadata"]["rev"].as_u64()),
            "settings": doc.get("settings").or_else(|| doc["metadata"].get("settings")),
            "total_messages": total_messages,
            "messages": messages,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_get_conversation_status(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .or_else(|| args.get("conv_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: get_conversation_status requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let conv_id = conv_id.trim();
    let doc =
        match read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false) {
            Ok(d) if !d.is_null() => d,
            Ok(_) => {
                return ToolRun::Finished {
                    output: json!({"error": "conversation_not_found", "conversation_id": conv_id})
                        .to_string(),
                    is_error: true,
                };
            }
            Err(err) => {
                return ToolRun::Finished {
                    output: format!("Error inspecting conversation {conv_id}: {err}"),
                    is_error: true,
                };
            }
        };
    let active_jobs = match list_active_conversation_jobs(
        cc.storage.client,
        cc.storage.owner_user_id,
        Some(conv_id),
    ) {
        Ok(jobs) => jobs,
        Err(err) => {
            return ToolRun::Finished {
                output: format!(
                    "Error querying active worker jobs for conversation {conv_id}: {err}"
                ),
                is_error: true,
            };
        }
    };
    let active = !active_jobs.is_empty();
    ToolRun::Finished {
        output: json!({
            "conversation_id": conv_id,
            "title": doc["title"].as_str().or_else(|| doc["metadata"]["title"].as_str()).unwrap_or(""),
            "rev": doc["rev"].as_u64().or_else(|| doc["metadata"]["rev"].as_u64()),
            "running": active,
            "active_jobs": active_jobs,
            "settings": doc.get("settings").or_else(|| doc["metadata"].get("settings")),
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_create_conversation(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let conv_id = short_id(
        "conv",
        &format!(
            "{}:{}:{}",
            cc.storage.owner_user_id,
            cc.storage.call_id,
            now_unix_ms()
        ),
    );
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("New conversation");
    let project_path = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            resolve_conversation_model(
                cc.storage.client,
                cc.storage.owner_user_id,
                cc.storage.conversation_id,
                None,
                cc.data_root,
            )
        });
    let now_ms = now_unix_ms();
    let parent_folder_id = read_conversation_doc(
        cc.storage.client,
        cc.storage.owner_user_id,
        cc.storage.conversation_id,
        false,
    )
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
    let mut settings = Map::new();
    if let Some(ref p) = project_path {
        settings.insert("projectPath".into(), json!(p));
    }
    if let Some(ref m) = model {
        settings.insert("model".into(), json!(m));
    }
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

    if let Some(initial) = args
        .get("initial_message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut cfg = settings.clone();
        if let Some(ref p) = project_path {
            cfg.insert("workspace".into(), json!(p));
        }
        let defaults = json!({
            "allowCreate": true,
            "title": title,
            "createdAt": now_ms,
            "settings": Value::Object(settings),
        });
        match enqueue_live_turn(
            cc.storage.client,
            cc.storage.owner_user_id,
            &conv_id,
            initial,
            "virtual_user",
            cfg,
            Some(defaults),
            None,
            true,
            false,
            &cc.storage.cmd_id(&format!("create-conv:{conv_id}")),
        ) {
            Ok(res) => ToolRun::Finished {
                output: json!({"ok": true, "conversation_id": conv_id, "dispatched": true, "turn": res["turn"]}).to_string(),
                is_error: false,
            },
            Err(err) => ToolRun::Finished {
                output: format!("Error creating conversation: {err}"),
                is_error: true,
            },
        }
    } else {
        let create_p = json!({
            "conv_id": conv_id,
            "user_id": cc.storage.owner_user_id,
            "title": title,
            "created_at": now_ms,
            "updated_at": now_ms,
            "settings": Value::Object(settings),
        });
        match cc.storage.client.command(
            "conversation.create",
            create_p.as_object(),
            Some(&cc.storage.cmd_id(&format!("create-conv:{conv_id}"))),
            None,
        ) {
            Ok(_) => ToolRun::Finished {
                output: json!({"ok": true, "conversation_id": conv_id, "title": title}).to_string(),
                is_error: false,
            },
            Err(err) => storage_err_run("create_conversation", err),
        }
    }
}

pub(super) fn tool_control_conversation(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(conv_id) = args
        .get("conversation_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: control_conversation requires `conversation_id`".into(),
            is_error: true,
        };
    };
    let conv_id = conv_id.trim();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
        "status" => tool_get_conversation_status(cc, args),
        "answer" | "resume" => {
            super::conversation_supervision::tool_conversation_intervene(cc, args)
        }
        "stop" | "abort" => {
            let raw_cause = args
                .get("cause")
                .and_then(Value::as_str)
                .or_else(|| args.get("reason").and_then(Value::as_str));
            let (reason_kind, note) = cancel_cause::control_cause_and_note(raw_cause);
            let actor = cc.actor("control_conversation");
            let record = CancelRecord::new(reason_kind, actor.clone(), note.clone());
            let reason = record.encode();
            let trace = cancel_cause::TurnControlRecord::new(
                cc.storage.owner_user_id,
                action,
                conv_id,
                actor,
                reason_kind,
                note,
            );
            eprintln!("tofu-engine serve: {}", trace.log_line());
            match cancel_conversation_execution(
                cc.storage.client,
                cc.storage.owner_user_id,
                conv_id,
                cc.registry,
                &reason,
                &cc.storage.cmd_id(&format!("ctrl-stop:{conv_id}")),
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({"ok": true, "action": action, "cancel_cause": reason_kind, "result": res}).to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error stopping conversation {conv_id}: {err}"),
                    is_error: true,
                },
            }
        }
        "steer" | "follow_up" => {
            let Some(instruction) = args
                .get("instruction")
                .or_else(|| args.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: format!(
                        "Error: control_conversation(action={action:?}) requires `instruction`"
                    ),
                    is_error: true,
                };
            };
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    resolve_conversation_model(
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        conv_id,
                        Some(cc.storage.conversation_id),
                        cc.data_root,
                    )
                })
                .unwrap_or_else(|| "default".to_owned());
            let mut cfg = Map::new();
            cfg.insert("model".into(), json!(model));
            if let Ok(doc) =
                read_conversation_doc(cc.storage.client, cc.storage.owner_user_id, conv_id, false)
            {
                if let Some(settings) = doc
                    .get("settings")
                    .or_else(|| doc["metadata"].get("settings"))
                    .and_then(Value::as_object)
                {
                    if let Some(proj) = settings
                        .get("projectPath")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        cfg.insert("projectPath".into(), json!(proj));
                        cfg.insert("workspace".into(), json!(proj));
                    }
                    if let Some(role) = settings
                        .get("sessionRole")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        cfg.insert("sessionRole".into(), json!(role));
                    } else if settings.get("_globalRouter") == Some(&Value::Bool(true)) {
                        cfg.insert("sessionRole".into(), json!("global_router_l0"));
                    } else if settings.get("_routerWatchdog") == Some(&Value::Bool(true)) {
                        cfg.insert("sessionRole".into(), json!("watchdog"));
                    } else if settings
                        .get("_coordinatorProvision")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
                    } else if let Some(proj) = settings
                        .get("projectPath")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let norm = normalize_project_path(proj);
                        if cc.data_root.is_some_and(|root| {
                            norm == router_home_path(root, cc.storage.owner_user_id)
                        }) {
                            cfg.insert("sessionRole".into(), json!("global_router_l0"));
                        } else if cc.data_root.is_some_and(|root| {
                            norm == watchdog_home_path(root, cc.storage.owner_user_id)
                        }) {
                            cfg.insert("sessionRole".into(), json!("watchdog"));
                        } else if let Ok(binding_row) = record_get(
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            COORDINATION_BINDING_NAMESPACE,
                            &binding_key(cc.storage.owner_user_id, &norm),
                        ) {
                            let val = &binding_row["value"];
                            let avail = val
                                .get("availability")
                                .and_then(Value::as_str)
                                .unwrap_or("available");
                            if avail == "available"
                                && val["conversationId"].as_str() == Some(conv_id)
                            {
                                cfg.insert("sessionRole".into(), json!("project_coordinator_l1"));
                                if let Some(rev) =
                                    binding_row.get("version").and_then(Value::as_u64)
                                {
                                    cfg.insert("coordinatorBindingRevision".into(), json!(rev));
                                }
                            }
                        }
                    }
                }
            }
            let cmd = args
                .get("idempotency_key")
                .and_then(Value::as_str)
                .map(|k| format!("ctrl-follow:{conv_id}:{k}"))
                .unwrap_or_else(|| cc.storage.cmd_id(&format!("ctrl-follow:{conv_id}")));
            match enqueue_or_steer_live_turn(
                cc.storage.client,
                cc.storage.owner_user_id,
                conv_id,
                instruction,
                "virtual_user",
                cfg,
                None,
                None,
                false,
                action == "steer",
                "peer_msg",
                &cmd,
            ) {
                Ok(res) => ToolRun::Finished {
                    output: json!({
                        "ok": true,
                        "action": action,
                        "conversation_id": conv_id,
                        "delivery": res["delivery"],
                        "attempt_id": res["attempt"]["attemptId"].as_str().or_else(|| res["attempt_id"].as_str()),
                        "queue_id": res["queue_id"],
                    })
                    .to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error sending {action} to {conv_id}: {err}"),
                    is_error: true,
                },
            }
        }
        other => ToolRun::Finished {
            output: format!("Error: unsupported control_conversation action {other:?}"),
            is_error: true,
        },
    }
}

// ── Canonical Project Mailbox (`project.conversation_messages.v1`) ────────────

struct StorageV2MailboxStore<'a> {
    client: &'a StorageV2Client,
    owner: u64,
}

#[derive(Debug)]
struct MailboxStoreError {
    code: String,
    detail: String,
    retryable: bool,
}

impl MailboxStoreError {
    fn diagnostic(&self) -> String {
        format!("{}: {}", self.code, self.detail)
    }
}

impl tofu_turn_lifecycle::project_mailbox_write::MailboxStore for StorageV2MailboxStore<'_> {
    type Error = MailboxStoreError;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, Self::Error> {
        let payload = json!({
            "namespace": namespace,
            "key": key,
            "user_id": self.owner,
        });
        self.client
            .query("record.get", payload.as_object(), None, None)
            .map_err(|e| MailboxStoreError {
                code: e.code.clone(),
                detail: e.diagnostic(),
                retryable: e.code.contains("timeout") || e.code.contains("unavailable"),
            })
    }

    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, Self::Error> {
        let mut payload = json!({
            "namespace": namespace,
            "key": key,
            "user_id": self.owner,
            "value": value,
        });
        if let Some(ver) = expected {
            payload["expected_version"] = json!(ver);
        }
        match self
            .client
            .command("record.put", payload.as_object(), command, None)
        {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.code == "database_conflict" => Ok(None),
            Err(e) => Err(MailboxStoreError {
                code: e.code.clone(),
                detail: e.diagnostic(),
                retryable: e.code.contains("timeout") || e.code.contains("unavailable"),
            }),
        }
    }

    fn retryable(error: &Self::Error) -> bool {
        error.retryable
    }

    fn error(&self, code: &str, detail: &str) -> Self::Error {
        MailboxStoreError {
            code: code.to_owned(),
            detail: detail.to_owned(),
            retryable: false,
        }
    }
}

fn mailbox_binding_value(owner: u64, project_path: &str, recipient_conv_id: &str) -> Value {
    json!({
        "owner": owner as i64,
        "project": project_path,
        "recipient": recipient_conv_id,
    })
}

fn default_mailbox_head(binding: &Value) -> Value {
    json!({
        "binding": binding,
        "sealed": 0,
        "open": [],
        "ticketBase": 0,
        "tickets": 0,
        "voided": [],
        "stalled": Value::Null,
    })
}

/// Absorb any unabsorbed arrival tickets (`{mailbox}:arrival:{t}`) into the
/// mailbox head's `open` segment (sealing when `messagesPerSegment` is reached)
/// so readers, `consider_project_message`, and `drain_pending_project_mailbox`
/// operate on one consistent canonical history.
fn absorb_mailbox_arrivals(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
) -> Result<(String, Value, u64), String> {
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let per_segment = tofu_turn_lifecycle::project_mailbox_write::limit("messagesPerSegment");
    let cas_attempts = tofu_turn_lifecycle::project_mailbox_write::limit("casAttempts").max(2);
    let norm_project = normalize_project_path(project_path);
    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        owner as i64,
        &norm_project,
        recipient_conv_id,
    );
    let binding = mailbox_binding_value(owner, &norm_project, recipient_conv_id);

    for attempt in 0..cas_attempts {
        let head_row = record_get(client, owner, ns, &mailbox)?;
        let head_ver = head_row.get("version").and_then(Value::as_u64).unwrap_or(0);
        let mut head = if head_row.get("value").is_some_and(Value::is_object) {
            head_row["value"].clone()
        } else {
            default_mailbox_head(&binding)
        };
        let tickets_row = record_get(client, owner, ns, &format!("{mailbox}:tickets"))?;
        let max_ticket = tickets_row
            .get("version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let absorbed = head.get("tickets").and_then(Value::as_u64).unwrap_or(0);
        if max_ticket <= absorbed {
            return Ok((mailbox, head, head_ver));
        }

        let mut open = head
            .get("open")
            .or_else(|| head.get("messages"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut sealed = head.get("sealed").and_then(Value::as_u64).unwrap_or(0);
        let mut voided: Vec<u64> = head
            .get("voided")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        let mut seen_ids: std::collections::HashSet<String> = open
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let mut next_tickets = absorbed;
        let mut changed = false;

        for ticket in (absorbed + 1)..=max_ticket {
            let arrival_row =
                record_get(client, owner, ns, &format!("{mailbox}:arrival:{ticket}"))?;
            if arrival_row.is_null() || !arrival_row.get("value").is_some_and(Value::is_object) {
                // Arrival not yet materialized; stop advancing past gap.
                break;
            }
            let val = &arrival_row["value"];
            if val.get("void").and_then(Value::as_bool) == Some(true) {
                if !voided.contains(&ticket) {
                    voided.push(ticket);
                }
                next_tickets = ticket;
                changed = true;
                continue;
            }
            let msg_id = val.get("id").and_then(Value::as_str).unwrap_or("");
            if !msg_id.is_empty() && !seen_ids.contains(msg_id) {
                if open.len() >= per_segment {
                    let seg_key = format!("{mailbox}:segment:{sealed}");
                    let seg_doc = json!({
                        "binding": binding,
                        "segment": sealed,
                        "messages": open,
                    });
                    record_put(
                        client,
                        owner,
                        ns,
                        &seg_key,
                        seg_doc,
                        Some(0),
                        &format!("mbox-seal:{mailbox}:{sealed}"),
                    )
                    .map_err(|err| {
                        format!(
                            "mailbox segment seal persistence failed mailbox={mailbox} segment={sealed}: {err}"
                        )
                    })?;
                    open = Vec::new();
                    seen_ids.clear();
                    sealed += 1;
                }
                open.push(val.clone());
                seen_ids.insert(msg_id.to_owned());
                let loc_key = format!("{mailbox}:message:{msg_id}");
                if let Ok(loc_row) = record_get(client, owner, ns, &loc_key) {
                    let loc_ver = loc_row.get("version").and_then(Value::as_u64);
                    record_put(
                        client,
                        owner,
                        ns,
                        &loc_key,
                        json!({"segment": sealed}),
                        loc_ver,
                        &format!("mbox-loc:{mailbox}:{msg_id}:{sealed}"),
                    )
                    .map_err(|err| {
                        format!(
                            "mailbox message location persistence failed mailbox={mailbox} message={msg_id}: {err}"
                        )
                    })?;
                }
            }
            next_tickets = ticket;
            changed = true;
        }

        if !changed {
            return Ok((mailbox, head, head_ver));
        }

        head["binding"] = binding.clone();
        head["sealed"] = json!(sealed);
        head["open"] = Value::Array(open);
        head["tickets"] = json!(next_tickets);
        head["voided"] = json!(voided);
        head["stalled"] = Value::Null;
        if let Some(obj) = head.as_object_mut() {
            obj.remove("messages");
        }

        let cmd = format!(
            "mbox-absorb:{mailbox}:{next_tickets}:{attempt}:{}",
            now_unix_ms()
        );
        match record_put(
            client,
            owner,
            ns,
            &mailbox,
            head.clone(),
            Some(head_ver),
            &cmd,
        ) {
            Ok(receipt) => {
                let new_ver = receipt
                    .get("version")
                    .and_then(Value::as_u64)
                    .unwrap_or(head_ver + 1);
                return Ok((mailbox, head, new_ver));
            }
            Err(err) if err.contains("database_conflict") && attempt + 1 < cas_attempts => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err("mailbox arrival absorption CAS did not converge".to_owned())
}

fn resolve_lead_binding_for_conversation(
    client: &StorageV2Client,
    owner: u64,
    conv_id: &str,
) -> Option<(String, Value)> {
    let rows = record_list_all(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        Some(&format!("{owner}:")),
    )
    .ok()?;
    for row in rows {
        let val = &row["value"];
        if val.get("conversationId").and_then(Value::as_str) == Some(conv_id) {
            if let Some(proj) = val.get("projectPath").and_then(Value::as_str) {
                return Some((normalize_project_path(proj), val.clone()));
            }
        }
    }
    None
}

fn load_all_mailbox_messages(
    client: &StorageV2Client,
    owner: u64,
    mailbox: &str,
    head: &Value,
) -> Vec<Value> {
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let sealed = head.get("sealed").and_then(Value::as_u64).unwrap_or(0);
    let mut all = Vec::new();
    for seg in 0..sealed {
        if let Ok(seg_row) = record_get(client, owner, ns, &format!("{mailbox}:segment:{seg}")) {
            if let Some(arr) = seg_row["value"]["messages"].as_array() {
                all.extend(arr.iter().cloned());
            }
        }
    }
    if let Some(open) = head
        .get("open")
        .or_else(|| head.get("messages"))
        .and_then(Value::as_array)
    {
        all.extend(open.iter().cloned());
    }
    all
}

/// Append a non-waking canonical `project.conversation_messages.v1` reference
/// note to `recipient_conv_id`'s mailbox (Layer 4 context on its next Turn).
/// Idempotent on `idempotency_key`; best-effort and never starts a Turn.
pub(crate) fn record_non_waking_mailbox_note(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
    sender_id: &str,
    idempotency_key: &str,
    content: &str,
) -> Result<(), String> {
    let norm_project = normalize_project_path(project_path);
    if norm_project.is_empty() || recipient_conv_id.trim().is_empty() || content.trim().is_empty() {
        return Ok(());
    }
    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        owner as i64,
        &norm_project,
        recipient_conv_id,
    );
    let binding = mailbox_binding_value(owner, &norm_project, recipient_conv_id);
    let max_chars = tofu_turn_lifecycle::project_mailbox_write::limit("messageChars");
    let max_bytes = tofu_turn_lifecycle::project_mailbox_write::limit("messageBytes");
    let submit_args = json!({
        "content": content,
        "idempotency_key": idempotency_key,
        "kind": "reference",
    });
    let prepared = tofu_turn_lifecycle::project_domain::prepare_submit_message(
        &mailbox,
        sender_id,
        &submit_args,
        idempotency_key,
        "",
        now_unix_ms() as i64,
        max_chars,
        max_bytes,
    )
    .map_err(|err| err.message)?;
    let store = StorageV2MailboxStore { client, owner };
    tofu_turn_lifecycle::project_mailbox_write::append(&store, &mailbox, &binding, &prepared)
        .map(|_| ())
        .map_err(|err| err.diagnostic())
}

/// Drain unread (`state == "submitted"`) project mailbox messages for a
/// Coordinator/Router conversation, marking them `input_confirmed` and
/// auto-accepted on delivery per `contracts/project_messages_v1.json`, and
/// returning rendered `<project-message ...>` blocks ready for prompt injection.
pub fn drain_pending_project_mailbox(
    client: &StorageV2Client,
    owner: u64,
    project_path: &str,
    recipient_conv_id: &str,
) -> Vec<String> {
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
    let batch_size = tofu_turn_lifecycle::project_mailbox_write::limit("batchSize");
    let cas_attempts = tofu_turn_lifecycle::project_mailbox_write::limit("casAttempts").max(2);
    let norm_project = normalize_project_path(project_path);

    for attempt in 0..cas_attempts {
        let Ok((mailbox, mut head, head_ver)) =
            absorb_mailbox_arrivals(client, owner, &norm_project, recipient_conv_id)
        else {
            return Vec::new();
        };
        let Some(open) = head.get_mut("open").and_then(Value::as_array_mut) else {
            return Vec::new();
        };
        let mut delivered = Vec::new();
        for msg in open.iter_mut() {
            if delivered.len() >= batch_size {
                break;
            }
            if msg.get("state").and_then(Value::as_str) != Some("submitted") {
                continue;
            }
            let rev = msg.get("revision").and_then(Value::as_i64).unwrap_or(1);
            if let Some(obj) = msg.as_object_mut() {
                obj.insert("state".into(), json!("input_confirmed"));
                obj.insert("decision".into(), json!("accepted"));
                obj.insert("decisionAuto".into(), json!(true));
                obj.insert("deliveredRevision".into(), json!(rev));
                obj.insert("revision".into(), json!(rev + 1));
            }
            delivered.push(msg.clone());
        }
        if delivered.is_empty() {
            return Vec::new();
        }
        let cmd = format!("mbox-drain:{mailbox}:{}:{attempt}", now_unix_ms());
        match record_put(client, owner, ns, &mailbox, head, Some(head_ver), &cmd) {
            Ok(_) => {
                return delivered
                    .iter()
                    .map(|msg| {
                        tofu_turn_lifecycle::project_domain::render_project_message_block(
                            msg,
                            CROSS_PROJECT_MAILBOX_LABEL,
                            None,
                        )
                    })
                    .collect();
            }
            Err(err) if err.contains("database_conflict") && attempt + 1 < cas_attempts => {
                continue;
            }
            Err(_) => return Vec::new(),
        }
    }
    Vec::new()
}

pub(super) fn tool_send_project_message(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(content) = args
        .get("content")
        .or_else(|| args.get("body"))
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: send_project_message requires non-empty `content`".into(),
            is_error: true,
        };
    };

    let sender_project = effective_project_path(cc, &json!({}));
    let explicit_target_project = args
        .get("target_project_path")
        .or_else(|| args.get("project_path"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let explicit_target_conv = args
        .get("conversation_id")
        .or_else(|| args.get("target_conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    // Resolve recipient conversation + recipient project path.
    let (recipient_conv_id, recipient_project, recipient_is_lead) = match (
        explicit_target_conv,
        explicit_target_project,
    ) {
        (Some(conv_id), proj_opt) => {
            if let Some((bound_proj, _)) = resolve_lead_binding_for_conversation(
                cc.storage.client,
                cc.storage.owner_user_id,
                &conv_id,
            ) {
                (conv_id, proj_opt.unwrap_or(bound_proj), true)
            } else {
                let doc_proj = read_conversation_doc(
                    cc.storage.client,
                    cc.storage.owner_user_id,
                    &conv_id,
                    false,
                )
                .ok()
                .and_then(|d| {
                    d.get("settings")
                        .or_else(|| d.get("metadata").and_then(|m| m.get("settings")))
                        .and_then(|s| s.get("projectPath"))
                        .and_then(Value::as_str)
                        .map(normalize_project_path)
                        .filter(|s| !s.is_empty())
                });
                let proj = proj_opt
                    .or(doc_proj)
                    .unwrap_or_else(|| sender_project.clone());
                (conv_id, proj, false)
            }
        }
        (None, Some(proj)) => {
            let key = binding_key(cc.storage.owner_user_id, &proj);
            let conv = record_get(
                cc.storage.client,
                cc.storage.owner_user_id,
                COORDINATION_BINDING_NAMESPACE,
                &key,
            )
            .ok()
            .and_then(|r| {
                r["value"]["conversationId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            });
            let Some(conv_id) = conv else {
                return ToolRun::Finished {
                    output: json!({
                        "error": "recipient_not_found",
                        "detail": format!("No bound lead conversation found for project {proj}; provide `conversation_id`."),
                    })
                    .to_string(),
                    is_error: true,
                };
            };
            (conv_id, proj, true)
        }
        (None, None) => {
            return ToolRun::Finished {
                output: "Error: send_project_message requires `conversation_id` (or `target_project_path`)"
                    .into(),
                is_error: true,
            };
        }
    };

    // Cross-project lead rule (`contracts/project_messages_v1.json`):
    // Only the owner's LIVE current project leads (Global Router and Project
    // Routers) message each other across projects; a lead never addresses
    // another project's Worker, and a rebound sender sends nothing new across
    // projects.
    let cross_project = !sender_project.is_empty() && sender_project != recipient_project;
    if cross_project {
        let sender_is_lead = matches!(
            cc.role,
            SessionRole::GlobalRouterL0
                | SessionRole::AttendedCoordinator
                | SessionRole::ProjectCoordinatorL1
        );
        if !sender_is_lead {
            return ToolRun::RefusedBeforeEntry {
                reason: format!(
                    "{:?} cannot send cross-project messages; relay through your Project Coordinator lead",
                    cc.role
                ),
            };
        }
        let sender_live_binding = resolve_lead_binding_for_conversation(
            cc.storage.client,
            cc.storage.owner_user_id,
            cc.storage.conversation_id,
        );
        if sender_live_binding.is_none() {
            return ToolRun::RefusedBeforeEntry {
                reason: "Sender conversation is not the live bound project lead; rebound or ordinary conversations cannot send cross-project messages".into(),
            };
        }
        if !recipient_is_lead {
            return ToolRun::RefusedBeforeEntry {
                reason: "A project lead cannot address another project's Worker or non-lead conversation across projects; message that project's bound lead instead".into(),
            };
        }
        if let Some(root) = cc.data_root {
            let wd = watchdog_home_path(root, cc.storage.owner_user_id);
            if recipient_project == wd || sender_project == wd {
                return ToolRun::Finished {
                    output: "Error: Watchdog is not a project lead and cannot participate in cross-project mailbox messaging".into(),
                    is_error: true,
                };
            }
        }
    }

    let idempotency_key = args
        .get("idempotency_key")
        .or_else(|| args.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("call:{}", cc.storage.call_id));
    let kind = args
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("reference");
    let mut submit_args = json!({
        "content": content,
        "idempotency_key": idempotency_key,
        "kind": kind,
    });
    if let Some(rt) = args.get("reply_to").and_then(Value::as_str) {
        submit_args["reply_to"] = json!(rt);
    }
    if let Some(atts) = args.get("attachments") {
        submit_args["attachments"] = atts.clone();
    }

    let mailbox = tofu_turn_lifecycle::project_domain::mailbox_binding_key(
        cc.storage.owner_user_id as i64,
        &recipient_project,
        &recipient_conv_id,
    );
    let binding = mailbox_binding_value(
        cc.storage.owner_user_id,
        &recipient_project,
        &recipient_conv_id,
    );
    let max_chars = tofu_turn_lifecycle::project_mailbox_write::limit("messageChars");
    let max_bytes = tofu_turn_lifecycle::project_mailbox_write::limit("messageBytes");
    let prepared = match tofu_turn_lifecycle::project_domain::prepare_submit_message(
        &mailbox,
        cc.storage.conversation_id,
        &submit_args,
        cc.storage.task_id,
        if cross_project { &sender_project } else { "" },
        now_unix_ms() as i64,
        max_chars,
        max_bytes,
    ) {
        Ok(p) => p,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error preparing project message: {}", err.message),
                is_error: true,
            };
        }
    };

    let store = StorageV2MailboxStore {
        client: cc.storage.client,
        owner: cc.storage.owner_user_id,
    };
    let receipt = match tofu_turn_lifecycle::project_mailbox_write::append(
        &store, &mailbox, &binding, &prepared,
    ) {
        Ok(rec) => rec,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error appending project message: {}", err.diagnostic()),
                is_error: true,
            };
        }
    };

    // Safely wake/steer recipient lead (nonhuman `virtual_user`) when messaging
    // another project lead or Global Router.
    let mut wake_delivery = Value::Null;
    if recipient_is_lead && recipient_conv_id != cc.storage.conversation_id {
        let router_home = cc
            .data_root
            .map(|r| router_home_path(r, cc.storage.owner_user_id));
        let recipient_role = if router_home.as_deref() == Some(recipient_project.as_str()) {
            "global_router_l0"
        } else {
            "project_coordinator_l1"
        };
        let recipient_model = resolve_conversation_model(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_conv_id,
            Some(cc.storage.conversation_id),
            cc.data_root,
        )
        .unwrap_or_else(|| "default".to_owned());
        let recipient_doc = read_conversation_doc(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_conv_id,
            false,
        )
        .ok();
        let wake_cfg = build_wake_execution_config(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_model,
            recipient_role,
            &recipient_project,
            recipient_doc.as_ref(),
            cc.data_root,
        );
        let mut notice = tofu_turn_lifecycle::project_domain::render_wake_notice(1);
        if let Some(hygiene) = board_hygiene_wake_notice(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_project,
            &recipient_conv_id,
        ) {
            notice.push_str("\n\n");
            notice.push_str(&hygiene);
        }
        let msg_id = prepared["message_id"].as_str().unwrap_or("");
        let now_ms = now_unix_ms() as i64;
        let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
            owner_user_id: cc.storage.owner_user_id as i64,
            target_conv_id: recipient_conv_id.clone(),
            semantic_key: format!(
                "project_msg:{}:{recipient_conv_id}",
                cc.storage.conversation_id
            ),
            kind: tofu_contracts::lead_inbox::LeadInboxKind::ProjectMessage,
            priority: tofu_contracts::lead_inbox::LeadInboxKind::ProjectMessage.default_priority(),
            source_conv_id: Some(cc.storage.conversation_id.to_owned()),
            subject_id: msg_id.to_owned(),
            title: format!("Project message from {sender_project}"),
            summary: notice.clone(),
            payload: json!({
                "messageId": msg_id,
                "senderConversationId": cc.storage.conversation_id,
                "senderProjectPath": sender_project,
                "recipientProjectPath": recipient_project,
            }),
            coalesced_count: 1,
            first_seen_ms: now_ms,
            last_seen_ms: now_ms,
            state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
            consumed_by_turn_id: None,
            consumed_at_ms: None,
        };
        let wake_cmd = format!(
            "project-message-wake:{}",
            sha256_hex(
                format!("{}:{recipient_conv_id}:{msg_id}", cc.storage.owner_user_id).as_bytes()
            )
        );
        if let Ok(res) = super::lead_inbox::deliver_or_coalesce_lead_wake(
            cc.storage.client,
            cc.storage.owner_user_id,
            &recipient_conv_id,
            inbox_item,
            &format!("Project message from {sender_project}"),
            &notice,
            wake_cfg,
            &wake_cmd,
        ) {
            wake_delivery = res["delivery"].clone();
        }
    }

    ToolRun::Finished {
        output: json!({
            "ok": true,
            "namespace": PROJECT_MAILBOX_NAMESPACE,
            "message_id": prepared["message_id"],
            "conversation_id": recipient_conv_id,
            "project_path": recipient_project,
            "wake_delivery": wake_delivery,
            "message": receipt,
        })
        .to_string(),
        is_error: false,
    }
}

pub(super) fn tool_get_project_messages(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let direction = args
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("incoming");
    let message_id_filter = args
        .get("message_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let before_id = args
        .get("before_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let unread_only = args
        .get("unread_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 100) as usize;

    let (target_conv, target_project) = match direction {
        "outgoing" => {
            let Some(conv_id) = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ToolRun::Finished {
                    output: "Error: get_project_messages(direction=\"outgoing\") requires `conversation_id`"
                        .into(),
                    is_error: true,
                };
            };
            let proj = args
                .get("project_path")
                .and_then(Value::as_str)
                .map(normalize_project_path)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    resolve_lead_binding_for_conversation(
                        cc.storage.client,
                        cc.storage.owner_user_id,
                        conv_id,
                    )
                    .map(|(p, _)| p)
                })
                .unwrap_or_else(|| effective_project_path(cc, args));
            (conv_id.to_owned(), proj)
        }
        _ => {
            let conv_id = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cc.storage.conversation_id)
                .to_owned();
            let proj = effective_project_path(cc, args);
            (conv_id, proj)
        }
    };

    let (mailbox, head, _) = match absorb_mailbox_arrivals(
        cc.storage.client,
        cc.storage.owner_user_id,
        &target_project,
        &target_conv,
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading project messages: {err}"),
                is_error: true,
            };
        }
    };

    let mut msgs =
        load_all_mailbox_messages(cc.storage.client, cc.storage.owner_user_id, &mailbox, &head);
    if direction == "outgoing" {
        msgs.retain(|m| {
            m.get("sender").and_then(Value::as_str) == Some(cc.storage.conversation_id)
        });
    }
    if let Some(mid) = message_id_filter {
        msgs.retain(|m| m.get("id").and_then(Value::as_str) == Some(mid));
    }
    if unread_only {
        msgs.retain(|m| m.get("state").and_then(Value::as_str) == Some("submitted"));
    }
    if let Some(bid) = before_id {
        if let Some(pos) = msgs
            .iter()
            .position(|m| m.get("id").and_then(Value::as_str) == Some(bid))
        {
            msgs.truncate(pos);
        }
    }
    let total = msgs.len();
    let start = total.saturating_sub(limit);
    let slice = msgs[start..].to_vec();
    let next_before_id = if start > 0 {
        slice
            .first()
            .and_then(|m| m.get("id"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    ToolRun::Finished {
        output: json!({
            "namespace": PROJECT_MAILBOX_NAMESPACE,
            "direction": direction,
            "count": slice.len(),
            "messages": slice,
            "next_before_id": next_before_id,
        })
        .to_string(),
        is_error: false,
    }
}

/// Applies a decision to one stored mailbox message record. A malformed stored
/// record yields the typed `invalid_message_record` error instead of panicking
/// on a non-object message value.
fn apply_message_decision(
    msg: &mut Value,
    decision: &str,
    note: &str,
    current_rev: i64,
) -> std::result::Result<Value, &'static str> {
    let Some(obj) = msg.as_object_mut() else {
        return Err("invalid_message_record");
    };
    obj.insert("decision".into(), json!(decision));
    obj.insert("decisionNote".into(), json!(note));
    obj.insert("decisionAuto".into(), json!(false));
    obj.insert("revision".into(), json!(current_rev + 1));
    obj.insert("decidedAtMs".into(), json!(now_unix_ms()));
    Ok(Value::Object(obj.clone()))
}

pub(super) fn tool_consider_project_message(cc: &CoordinationContext<'_>, args: &Value) -> ToolRun {
    if let Err(refused) = cc.storage.verify_owner() {
        return refused;
    }
    let Some(msg_id) = args
        .get("message_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolRun::Finished {
            output: "Error: consider_project_message requires `message_id`".into(),
            is_error: true,
        };
    };
    let decision = args
        .get("decision")
        .or_else(|| args.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !matches!(decision, "accepted" | "rejected" | "deferred" | "conflict") {
        return ToolRun::Finished {
            output: format!(
                "Error: consider_project_message `decision` must be one of accepted, rejected, deferred, conflict (got {decision:?})"
            ),
            is_error: true,
        };
    }
    let note = args.get("note").and_then(Value::as_str).unwrap_or("");
    let expected_revision = args.get("expected_revision").and_then(Value::as_i64);
    let project_path = effective_project_path(cc, args);
    let ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();

    let (mailbox, mut head, head_ver) = match absorb_mailbox_arrivals(
        cc.storage.client,
        cc.storage.owner_user_id,
        &project_path,
        cc.storage.conversation_id,
    ) {
        Ok(v) => v,
        Err(err) => {
            return ToolRun::Finished {
                output: format!("Error reading mailbox: {err}"),
                is_error: true,
            };
        }
    };

    // Try open segment first.
    if let Some(open) = head.get_mut("open").and_then(Value::as_array_mut) {
        if let Some(msg) = open
            .iter_mut()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(msg_id))
        {
            let current_rev = msg.get("revision").and_then(Value::as_i64).unwrap_or(1);
            if let Some(exp) = expected_revision {
                if exp != current_rev {
                    return ToolRun::Finished {
                        output: json!({
                            "error": "revision_conflict",
                            "message_id": msg_id,
                            "expected_revision": exp,
                            "current_revision": current_rev,
                        })
                        .to_string(),
                        is_error: true,
                    };
                }
            }
            let updated_msg = match apply_message_decision(msg, decision, note, current_rev) {
                Ok(updated) => updated,
                Err(code) => {
                    return ToolRun::Finished {
                        output: json!({"error": code, "message_id": msg_id}).to_string(),
                        is_error: true,
                    }
                }
            };
            return match record_put(
                cc.storage.client,
                cc.storage.owner_user_id,
                ns,
                &mailbox,
                head,
                Some(head_ver),
                &cc.storage.cmd_id(&format!("consider-msg:{msg_id}")),
            ) {
                Ok(_) => ToolRun::Finished {
                    output: json!({"ok": true, "message": updated_msg}).to_string(),
                    is_error: false,
                },
                Err(err) => ToolRun::Finished {
                    output: format!("Error updating message: {err}"),
                    is_error: true,
                },
            };
        }
    }

    // Check sealed segments via locator.
    let loc_key = format!("{mailbox}:message:{msg_id}");
    if let Ok(loc_row) = record_get(cc.storage.client, cc.storage.owner_user_id, ns, &loc_key) {
        if let Some(seg) = loc_row["value"]["segment"].as_u64() {
            let seg_key = format!("{mailbox}:segment:{seg}");
            if let Ok(seg_row) =
                record_get(cc.storage.client, cc.storage.owner_user_id, ns, &seg_key)
            {
                let seg_ver = seg_row.get("version").and_then(Value::as_u64);
                let mut seg_doc = seg_row["value"].clone();
                if let Some(msgs) = seg_doc.get_mut("messages").and_then(Value::as_array_mut) {
                    if let Some(msg) = msgs
                        .iter_mut()
                        .find(|m| m.get("id").and_then(Value::as_str) == Some(msg_id))
                    {
                        let current_rev = msg.get("revision").and_then(Value::as_i64).unwrap_or(1);
                        if let Some(exp) = expected_revision {
                            if exp != current_rev {
                                return ToolRun::Finished {
                                    output: json!({
                                        "error": "revision_conflict",
                                        "message_id": msg_id,
                                        "expected_revision": exp,
                                        "current_revision": current_rev,
                                    })
                                    .to_string(),
                                    is_error: true,
                                };
                            }
                        }
                        let updated_msg =
                            match apply_message_decision(msg, decision, note, current_rev) {
                                Ok(updated) => updated,
                                Err(code) => {
                                    return ToolRun::Finished {
                                        output: json!({"error": code, "message_id": msg_id})
                                            .to_string(),
                                        is_error: true,
                                    }
                                }
                            };
                        return match record_put(
                            cc.storage.client,
                            cc.storage.owner_user_id,
                            ns,
                            &seg_key,
                            seg_doc,
                            seg_ver,
                            &cc.storage.cmd_id(&format!("consider-seg-msg:{msg_id}")),
                        ) {
                            Ok(_) => ToolRun::Finished {
                                output: json!({"ok": true, "message": updated_msg}).to_string(),
                                is_error: false,
                            },
                            Err(err) => ToolRun::Finished {
                                output: format!("Error updating sealed message: {err}"),
                                is_error: true,
                            },
                        };
                    }
                }
            }
        }
    }

    ToolRun::Finished {
        output: json!({"error": "message_not_found", "message_id": msg_id}).to_string(),
        is_error: true,
    }
}

fn review_loop_key(owner: u64, project_path: &str, loop_id: &str) -> String {
    let prefix = tofu_turn_lifecycle::domain_batch2_ops::review_loop_prefix(
        owner as i64,
        &normalize_project_path(project_path),
    );
    format!("{prefix}{loop_id}")
}

fn validate_review_config(review: &Value) -> Result<Value, String> {
    let validated =
        tofu_turn_lifecycle::review_loops::validate_spec(review).map_err(|e| e.message)?;
    let reviewers = validated["reviewers"]
        .as_array()
        .ok_or_else(|| "review.reviewers must be a non-empty list".to_owned())?;
    if reviewers.is_empty() {
        return Err("review.reviewers must contain at least one reviewer".to_owned());
    }
    for reviewer in reviewers {
        let role = reviewer["role"].as_str().unwrap_or("");
        if !matches!(role, "correctness" | "overclaim" | "references" | "custom") {
            return Err(format!(
                "review.reviewers: unsupported reviewer role {role:?} (expected correctness, overclaim, references, or custom)"
            ));
        }
    }
    Ok(validated)
}

fn build_review_loop_scope(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    project_path: &str,
) -> Value {
    let norm_proj = normalize_project_path(project_path);
    let binding_rev = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &norm_proj),
    )
    .ok()
    .and_then(|row| row.get("version").and_then(Value::as_u64));
    json!({
        "user_id": owner,
        "project_path": norm_proj,
        "conversation_id": coordinator_id,
        "tenant_id": client.tenant_id(),
        "binding_revision": binding_rev,
    })
}

fn assignment_to_review_worker_view(doc: &Value) -> Value {
    let status = doc["status"].as_str().unwrap_or("pending");
    let revoked = status == "cancelled";
    let attempt_id = doc
        .get("settled_attempt_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            doc.get("attempt_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    json!({
        "revoked": revoked,
        "checkpointSha": doc.get("head_commit").cloned().unwrap_or(Value::Null),
        "execution": {
            "status": status,
            "attemptId": if attempt_id.is_empty() { Value::Null } else { json!(attempt_id) },
            "result": {
                "content": doc.get("final_answer").and_then(Value::as_str).unwrap_or(""),
            }
        }
    })
}

fn verify_reviewer_facts_in_storage(
    client: &StorageV2Client,
    owner: u64,
    rev_conv_id: &str,
    facts: &[(String, i64)],
) -> Result<(), String> {
    if facts.is_empty() {
        return Ok(());
    }
    let tenant_str = client.tenant_id().map(|id| id.to_string());
    let scoped = tofu_contracts::working_facts_records::ScopedRecord::new(
        owner,
        tenant_str.as_deref(),
        rev_conv_id,
        sha256_hex,
    );
    let req = scoped.request();
    let Ok(row) = client.query("record.get", Some(&req), None, None) else {
        return Ok(());
    };
    let Ok(Some(view)) = scoped.view(&row) else {
        return Ok(());
    };
    let stored_facts = view.document.get("facts").and_then(Value::as_object);
    let Some(stored_facts) = stored_facts else {
        return Ok(());
    };
    let certified = facts.iter().any(|(id, rev)| {
        stored_facts.get(id).is_some_and(|fact| {
            let matches_rev = fact.get("revision").and_then(Value::as_i64) == Some(*rev);
            let is_observation = fact.get("kind").and_then(Value::as_str) != Some("derived");
            matches_rev && is_observation
        })
    });
    if !certified {
        return Err(
            "cited REVIEW_FACT id@revision does not match a current observed working fact in the reviewer conversation".to_owned(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn spawn_review_loop_reviewer(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    project_path: &str,
    data_root: Option<&Path>,
    loop_id: &str,
    round_number: i64,
    label: &str,
    role: &str,
    brief: &str,
) -> Result<(String, String), String> {
    let seed = format!("review-worker:{owner}:{coordinator_id}:{loop_id}:r{round_number}:{label}");
    let assignment_id = short_id("asgn", &seed);
    let assignment_key = worker_assignment_key(owner, &assignment_id);
    let worker_conv_id = tofu_contracts::worker_assignment::worker_conversation_id(&assignment_id);

    if let Ok(Some((_, existing, _))) = find_assignment(client, owner, &assignment_id) {
        let existing_conv = existing["worker_conversation_id"]
            .as_str()
            .unwrap_or(&worker_conv_id)
            .to_owned();
        return Ok((assignment_id, existing_conv));
    }

    let worker_model = resolve_worker_model(
        client,
        owner,
        coordinator_id,
        "reviewer",
        "standard",
        data_root,
    )
    .unwrap_or_else(|| "default".to_owned());
    let title = format!("Review ({label}) · round {round_number}");
    let now_ms = now_unix_ms();
    let scope = json!({
        "owner": owner,
        "assignmentId": assignment_id,
        "parentConversationId": coordinator_id,
        "projectPath": project_path,
        "workspace": project_path,
        "branch": Value::Null,
        "baseCommit": Value::Null,
        "title": title,
        "role": "reviewer",
        "readOnly": true,
        "reviewLoopId": loop_id,
        "reviewRound": round_number,
        "reviewerLabel": label,
        "createdAtMs": now_ms,
    });

    let worker_fallback_model = data_root.and_then(|root| {
        let cfg_dir = if root.join("config").is_dir() {
            root.join("config")
        } else {
            root.to_path_buf()
        };
        let saved = tofu_core_utils::server_config::read_saved(&cfg_dir);
        let fb = tofu_core_utils::server_config::default_fallback_model(&saved);
        (!fb.is_empty() && fb != worker_model).then_some(fb)
    });
    let mut worker_cfg = Map::new();
    worker_cfg.insert("model".into(), json!(worker_model));
    if let Some(ref fb) = worker_fallback_model {
        worker_cfg.insert("fallbackModel".into(), json!(fb));
    }
    worker_cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    worker_cfg.insert("projectPath".into(), json!(project_path));
    worker_cfg.insert("workspace".into(), json!(project_path));
    worker_cfg.insert("canonicalProjectPath".into(), json!(project_path));
    worker_cfg.insert("codeExecEnabled".into(), json!(false));
    worker_cfg.insert("workerReadOnly".into(), json!(true));
    worker_cfg.insert(DELEGATED_WORKER_SCOPE_KEY.into(), scope.clone());

    let defaults = json!({
        "allowCreate": true,
        "title": title,
        "createdAt": now_ms,
        "settings": {
            "model": worker_model,
            "projectPath": project_path,
            "canonicalProjectPath": project_path,
            "sessionRole": "task_worker_l2",
            "workerAssignmentId": assignment_id,
            "parentConversationId": coordinator_id,
            "_coordinatorSource": coordinator_id,
            "codeExecEnabled": false,
            "workerReadOnly": true,
            DELEGATED_WORKER_SCOPE_KEY: scope,
        }
    });

    let mut assignment_doc = json!({
        "owner": owner,
        "assignment_id": assignment_id,
        "worker_conversation_id": worker_conv_id,
        "parent_conversation_id": coordinator_id,
        "project_path": project_path,
        "workspace": project_path,
        "branch": Value::Null,
        "base_commit": Value::Null,
        "title": title,
        "objective": brief,
        "role": role,
        "reviewer_label": label,
        "review_loop_id": loop_id,
        "review_round": round_number,
        "tier": "standard",
        "model": worker_model,
        "runtime": "tofu",
        "external_runtime": Value::Null,
        "read_only": true,
        "status": "pending",
        "turn_id": "",
        "attempt_id": "",
        "task_id": "",
        "created_at": now_iso(),
        "updated_at": now_iso(),
        "created_at_ms": now_ms,
        "updated_at_ms": now_ms,
    });
    let init_rec = record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        assignment_doc.clone(),
        None,
        &format!("review-rev-init:{loop_id}:r{round_number}:{label}"),
    )?;
    let init_ver = init_rec.get("version").and_then(Value::as_u64);

    let created = match enqueue_live_turn(
        client,
        owner,
        &worker_conv_id,
        brief,
        "virtual_user",
        worker_cfg,
        Some(defaults),
        None,
        true,
        false,
        &format!("review-rev-turn:{loop_id}:r{round_number}:{label}"),
    ) {
        Ok(res) => res,
        Err(err) => {
            let _ = record_delete(
                client,
                owner,
                WORKER_ASSIGNMENT_NAMESPACE,
                &assignment_key,
                None,
                &format!("review-rev-rollback:{loop_id}:r{round_number}:{label}"),
            );
            return Err(format!(
                "failed to enqueue reviewer {label} for {loop_id} round {round_number}: {err}"
            ));
        }
    };

    let rev_turn_id = created["turn"]["turnId"]
        .as_str()
        .or_else(|| created["outputTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let rev_attempt_id = created["attempt"]["attemptId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let rev_task_id = created["attempt"]["taskId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let rev_now_iso = now_iso();
    let rev_now_ms = now_unix_ms();
    assignment_doc["status"] = json!("running");
    assignment_doc["turn_id"] = json!(rev_turn_id);
    assignment_doc["attempt_id"] = json!(rev_attempt_id);
    assignment_doc["task_id"] = json!(rev_task_id);
    assignment_doc["updated_at"] = json!(rev_now_iso);
    assignment_doc["updated_at_ms"] = json!(rev_now_ms);
    if let Err(initial_err) = record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &assignment_key,
        assignment_doc,
        init_ver,
        &format!("review-rev-run:{loop_id}:r{round_number}:{label}"),
    ) {
        let Some((_, mut live_doc, live_ver)) =
            find_assignment(client, owner, &assignment_id).map_err(|find_err| {
                format!(
                    "reviewer {label} assignment {assignment_id} update failed for {loop_id} round {round_number}: initial={initial_err}; reload={find_err}"
                )
            })?
        else {
            return Err(format!(
                "reviewer {label} assignment {assignment_id} update failed for {loop_id} round {round_number}: {initial_err}"
            ));
        };
        merge_enqueued_assignment_doc(
            &mut live_doc,
            &rev_turn_id,
            &rev_attempt_id,
            &rev_task_id,
            &rev_now_iso,
            rev_now_ms,
        );
        record_put(
            client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &assignment_key,
            live_doc,
            live_ver,
            &format!("review-rev-merge:{loop_id}:r{round_number}:{label}"),
        )
        .map_err(|merge_err| {
            format!(
                "reviewer {label} assignment {assignment_id} update failed for {loop_id} round {round_number}: initial={initial_err}; merge={merge_err}"
            )
        })?;
    }
    Ok((assignment_id, worker_conv_id))
}

fn dispatch_review_loop_rework(
    client: &StorageV2Client,
    owner: u64,
    author_aid: &str,
    loop_id: &str,
    round_number: i64,
    instruction: &str,
    data_root: Option<&Path>,
) -> Result<Option<String>, String> {
    let Some((key, mut doc, version)) = find_assignment(client, owner, author_aid)? else {
        return Err(format!("author assignment {author_aid} not found"));
    };
    let worker_conv = doc["worker_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let workspace = doc["workspace"].as_str().unwrap_or("").to_owned();
    let project_path = doc["project_path"].as_str().unwrap_or("").to_owned();
    let read_only = doc["read_only"].as_bool().unwrap_or(false);
    let model = doc["model"].as_str().unwrap_or("default").to_owned();
    let parent_conversation_id = doc["parent_conversation_id"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let role_label = doc["role"].as_str().unwrap_or("implementer");
    let tier = doc["tier"].as_str().unwrap_or("standard");

    let mut cfg = Map::new();
    cfg.insert("model".into(), json!(model));
    cfg.insert("sessionRole".into(), json!("task_worker_l2"));
    cfg.insert("projectPath".into(), json!(workspace));
    cfg.insert("workspace".into(), json!(workspace));
    cfg.insert("canonicalProjectPath".into(), json!(project_path));
    cfg.insert("codeExecEnabled".into(), json!(!read_only));
    cfg.insert("workerReadOnly".into(), json!(read_only));
    if let Some(ext) = doc.get("external_runtime").filter(|v| v.is_object()) {
        cfg.insert("externalRuntime".into(), ext.clone());
    }
    cfg.insert(
        DELEGATED_WORKER_SCOPE_KEY.into(),
        json!({
            "owner": owner,
            "assignmentId": author_aid,
            "parentConversationId": doc["parent_conversation_id"],
            "projectPath": project_path,
            "workspace": workspace,
            "branch": doc["branch"],
            "baseCommit": doc["base_commit"],
            "title": doc["title"],
            "readOnly": read_only,
            "reviewLoopId": loop_id,
            "reviewRound": round_number,
        }),
    );
    let native_hint = doc
        .get("native_fallback_model")
        .and_then(Value::as_str)
        .or_else(|| {
            doc.pointer("/pending_launch/native_fallback_model")
                .and_then(Value::as_str)
        });
    let _ = apply_worker_external_runtime_admission(
        &mut cfg,
        native_hint,
        client,
        owner,
        &[parent_conversation_id.as_str(), worker_conv.as_str()],
        role_label,
        tier,
        data_root,
    )?;

    let cmd_id = format!("review-rework:{loop_id}:r{round_number}:{author_aid}");
    let res = enqueue_or_steer_live_turn(
        client,
        owner,
        &worker_conv,
        instruction,
        "virtual_user",
        cfg,
        None,
        None,
        false,
        true,
        "peer_msg",
        &cmd_id,
    )?;

    let new_attempt_id = res["attempt"]["attemptId"]
        .as_str()
        .or_else(|| res["attempt_id"].as_str())
        .map(str::to_owned);
    doc["status"] = json!("running");
    if let Some(ref att) = new_attempt_id {
        doc["attempt_id"] = json!(att);
    }
    if let Some(obj) = doc.as_object_mut() {
        obj.remove("settled_attempt_id");
        obj.remove("settled_empty");
        obj.remove("parent_notified_status");
        obj.remove("parent_notified_attempt_id");
    }
    doc["updated_at"] = json!(now_iso());
    doc["updated_at_ms"] = json!(now_unix_ms());
    record_put(
        client,
        owner,
        WORKER_ASSIGNMENT_NAMESPACE,
        &key,
        doc,
        version,
        &format!("review-rework-rec:{loop_id}:r{round_number}:{author_aid}"),
    )
    .map_err(|err| {
        format!(
            "review rework assignment {author_aid} update failed for {loop_id} round {round_number}: {err}"
        )
    })?;
    Ok(new_attempt_id)
}

fn find_validated_review_loop(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    loop_id: &str,
) -> Result<(String, Value, Option<u64>), String> {
    let prefix = format!("{owner}:");
    let rows = record_list_all(client, owner, REVIEW_LOOP_NAMESPACE, Some(&prefix))?;
    let suffix = format!(":{loop_id}");
    let matched = rows.into_iter().find(|row| {
        row.get("key")
            .and_then(Value::as_str)
            .is_some_and(|k| k.ends_with(&suffix))
    });
    let Some(row) = matched else {
        return Err(format!(
            "{loop_id} is not a review loop of this lead; delegate_project_work with review returns review_loop_id"
        ));
    };
    let key = row["key"].as_str().unwrap_or("").to_owned();
    let project_path = row["value"]["projectPath"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let scope = build_review_loop_scope(client, owner, coordinator_id, &project_path);
    let validated = tofu_turn_lifecycle::domain_batch2_ops::validate_review_loop_record(&json!({
        "row": row,
        "scope": scope,
        "loop_id": loop_id,
    }))
    .map_err(|e| e.message)?;
    let version = validated.get("version").and_then(Value::as_u64);
    Ok((key, validated["value"].clone(), version))
}

fn changed_paths_between_checkpoints(
    project_path: &str,
    prev_cp: Option<&str>,
    curr_cp: Option<&str>,
) -> Option<Vec<String>> {
    let (Some(prev), Some(curr)) = (prev_cp, curr_cp) else {
        return None;
    };
    let dir = Path::new(project_path);
    if !dir.is_dir() || !is_git_repo(dir) {
        return None;
    }
    let out = git_output(dir, &["diff", "--name-only", prev, curr]).ok()?;
    Some(
        out.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Evaluate and advance one durable review loop (`review-loop-*`) via
/// `tofu_turn_lifecycle::review_loops` and return its updated summary.
pub(super) fn advance_and_summarize_review_loop(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    data_root: Option<&Path>,
    loop_id: &str,
) -> Result<Value, String> {
    use tofu_turn_lifecycle::review_loops;

    let (key, mut loop_obj, mut version) =
        find_validated_review_loop(client, owner, coordinator_id, loop_id)?;

    if loop_obj.get("outcome").is_some_and(|v| !v.is_null()) {
        return Ok(review_loops::loop_summary(&loop_obj, &[], &[]));
    }

    let load_views = |obj: &Value| -> (Map<String, Value>, Map<String, Value>, Vec<Value>) {
        let active = review_loops::active_workers(obj);
        let mut views = Map::new();
        let mut missing = Vec::new();
        for aid in active.keys() {
            match find_assignment(client, owner, aid) {
                Ok(Some((_, doc, _))) => {
                    views.insert(aid.clone(), assignment_to_review_worker_view(&doc));
                }
                _ => {
                    missing.push(json!(aid));
                }
            }
        }
        (active, views, missing)
    };

    let (active, views, missing) = load_views(&loop_obj);
    let pending = review_loops::pending_workers(&active, &views);
    if !pending.is_empty() {
        let pending_vals: Vec<Value> = pending.into_iter().map(Value::String).collect();
        return Ok(review_loops::loop_summary(
            &loop_obj,
            &pending_vals,
            &missing,
        ));
    }

    let project_path = loop_obj["projectPath"].as_str().unwrap_or("").to_owned();
    let rounds_len = loop_obj["rounds"].as_array().map_or(0, Vec::len);
    let in_author_phase = rounds_len == 0
        || loop_obj["rounds"][rounds_len - 1]
            .get("rework")
            .is_some_and(|v| v.is_object());

    if in_author_phase {
        let author_aid = if rounds_len == 0 {
            loop_obj["authorAssignmentId"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        } else {
            loop_obj["rounds"][rounds_len - 1]["rework"]["assignmentId"]
                .as_str()
                .or_else(|| loop_obj["authorAssignmentId"].as_str())
                .unwrap_or("")
                .to_owned()
        };
        let author_doc = find_assignment(client, owner, &author_aid)?
            .map(|(_, d, _)| d)
            .ok_or_else(|| format!("author assignment {author_aid} is missing"))?;
        let author_status = author_doc["status"].as_str().unwrap_or("unknown");
        let author_content = author_doc["final_answer"].as_str().unwrap_or("");
        let author_attempt_id = author_doc
            .get("settled_attempt_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| author_doc.get("attempt_id").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned();
        let checkpoint_sha = author_doc
            .get("head_commit")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if author_status != "completed" {
            loop_obj["outcome"] = json!({
                "status": "impasse",
                "reason": format!("author assignment {author_aid} ended {author_status}"),
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-author-end:{loop_id}:r{rounds_len}"),
            )?;
            return Ok(review_loops::loop_summary(&loop_obj, &[], &[]));
        }

        if review_loops::has_author_impasse(author_content) {
            loop_obj["outcome"] = json!({
                "status": "impasse",
                "reason": format!("author assignment {author_aid} reported AUTHOR_VERDICT: impasse"),
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-author-impasse:{loop_id}:r{rounds_len}"),
            )?;
            return Ok(review_loops::loop_summary(&loop_obj, &[], &[]));
        }

        // Start a new independent review round.
        let round_number = rounds_len as i64 + 1;
        let author_info = json!({
            "assignmentId": author_aid,
            "attemptId": author_attempt_id,
            "checkpointSha": checkpoint_sha,
            "resultRevision": round_number,
        });
        let configured_reviewers = loop_obj["reviewers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let prior_round = (rounds_len > 0).then(|| &loop_obj["rounds"][rounds_len - 1]);
        let prev_cp = prior_round
            .and_then(|r| r.get("author"))
            .and_then(|a| a.get("checkpointSha"))
            .and_then(Value::as_str);
        let changed =
            changed_paths_between_checkpoints(&project_path, prev_cp, checkpoint_sha.as_deref());
        let selected_reviewers = review_loops::select_reviewers_for_rework_round(
            &configured_reviewers,
            prior_round,
            changed.as_deref(),
        );

        let mut spawned_reviewers = Vec::with_capacity(selected_reviewers.len());
        for (idx, reviewer) in selected_reviewers.iter().enumerate() {
            let label = review_loops::reviewer_label(reviewer, idx);
            let role = reviewer["role"].as_str().unwrap_or("custom");
            let focus = reviewer["focus"].as_str().unwrap_or("");
            let brief =
                review_loops::reviewer_brief(&loop_obj, round_number, reviewer, &author_info);
            let (rev_aid, rev_conv_id) = spawn_review_loop_reviewer(
                client,
                owner,
                coordinator_id,
                &project_path,
                data_root,
                loop_id,
                round_number,
                &label,
                role,
                &brief,
            )?;
            spawned_reviewers.push(json!({
                "label": label,
                "role": role,
                "focus": focus,
                "assignmentId": rev_aid,
                "workerConversationId": rev_conv_id,
                "verdict": Value::Null,
                "findings": Value::Null,
            }));
        }

        let mut round_entry = json!({
            "round": round_number,
            "author": author_info,
            "reviewers": spawned_reviewers,
            "findings": Value::Null,
            "rework": Value::Null,
        });
        if checkpoint_sha.is_none() {
            round_entry["subjectDiagnostic"] = json!("exact_author_result_lookup_unsupported");
        }
        if let Some(arr) = loop_obj["rounds"].as_array_mut() {
            arr.push(round_entry);
        }
        loop_obj["updatedAt"] = json!(now_unix_ms());
        let saved = record_put(
            client,
            owner,
            REVIEW_LOOP_NAMESPACE,
            &key,
            loop_obj.clone(),
            version,
            &format!("review-loop-start-round:{loop_id}:r{round_number}"),
        )?;
        version = saved.get("version").and_then(Value::as_u64);
        let _ = version;
        let (next_active, next_views, next_missing) = load_views(&loop_obj);
        let next_pending: Vec<Value> = review_loops::pending_workers(&next_active, &next_views)
            .into_iter()
            .map(Value::String)
            .collect();
        return Ok(review_loops::loop_summary(
            &loop_obj,
            &next_pending,
            &next_missing,
        ));
    }

    // Reviewing phase settled: evaluate all reviewer verdicts.
    let last_idx = rounds_len - 1;
    let round_number = loop_obj["rounds"][last_idx]["round"]
        .as_i64()
        .unwrap_or(rounds_len as i64);
    let mut statuses: HashMap<String, String> = HashMap::new();
    let mut uncertified: HashMap<String, String> = HashMap::new();
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut evaluated_reviewers = loop_obj["rounds"][last_idx]["reviewers"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    for rev in &mut evaluated_reviewers {
        let label = rev["label"].as_str().unwrap_or("").to_owned();
        let rev_aid = rev["assignmentId"].as_str().unwrap_or("").to_owned();
        let rev_doc = find_assignment(client, owner, &rev_aid)?.map(|(_, d, _)| d);
        let status = rev_doc
            .as_ref()
            .and_then(|d| d["status"].as_str())
            .unwrap_or("unknown")
            .to_owned();
        let content = rev_doc
            .as_ref()
            .and_then(|d| d["final_answer"].as_str())
            .unwrap_or("")
            .to_owned();
        let rev_conv_id = rev_doc
            .as_ref()
            .and_then(|d| d["worker_conversation_id"].as_str())
            .or_else(|| rev["workerConversationId"].as_str())
            .unwrap_or("")
            .to_owned();
        statuses.insert(label.clone(), status.clone());

        let parsed_verdict = if status == "completed" {
            review_loops::reviewer_verdict(&content)
        } else {
            None
        };
        let facts = review_loops::extract_review_facts(&content);
        let final_verdict = match parsed_verdict.as_deref() {
            Some("pass") => {
                if let Err(reason) =
                    verify_reviewer_facts_in_storage(client, owner, &rev_conv_id, &facts)
                {
                    uncertified.insert(label.clone(), reason);
                    "missing".to_owned()
                } else {
                    "pass".to_owned()
                }
            }
            Some("fail") => {
                failures.push((label.clone(), content.clone()));
                "fail".to_owned()
            }
            Some("impasse") => "impasse".to_owned(),
            _ => "missing".to_owned(),
        };
        rev["verdict"] = json!(final_verdict);
        rev["findings"] = json!(content);
        if !facts.is_empty() {
            let fact_rows: Vec<Value> = facts
                .into_iter()
                .map(|(id, revision)| json!({"id": id, "revision": revision}))
                .collect();
            rev["reviewFacts"] = Value::Array(fact_rows);
        }
    }

    let prior_round = last_idx
        .checked_sub(1)
        .and_then(|idx| loop_obj["rounds"].get(idx))
        .cloned();
    let evaluation = review_loops::evaluate_review_round_verdicts_with_history(
        &evaluated_reviewers,
        &statuses,
        &uncertified,
        round_number,
        prior_round.as_ref(),
    );

    loop_obj["rounds"][last_idx]["reviewers"] = Value::Array(evaluated_reviewers);
    let decision = evaluation["decision"].as_str().unwrap_or("impasse");
    match decision {
        "passed" | "impasse" => {
            let reason = evaluation["reason"].as_str().unwrap_or(decision).to_owned();
            loop_obj["outcome"] = json!({
                "status": decision,
                "reason": reason,
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-settle:{loop_id}:r{round_number}:{decision}"),
            )?;
            Ok(review_loops::loop_summary(&loop_obj, &[], &[]))
        }
        _ => {
            let instruction = review_loops::rework_instruction(round_number, &failures);
            let combined_findings = failures
                .iter()
                .map(|(lbl, body)| format!("### {lbl} reviewer\n{}", body.trim()))
                .collect::<Vec<_>>()
                .join("\n\n");
            let author_aid = loop_obj["rounds"][last_idx]["author"]["assignmentId"]
                .as_str()
                .or_else(|| loop_obj["authorAssignmentId"].as_str())
                .unwrap_or("")
                .to_owned();
            let prev_attempt = loop_obj["rounds"][last_idx]["author"]["attemptId"].clone();
            let new_attempt = dispatch_review_loop_rework(
                client,
                owner,
                &author_aid,
                loop_id,
                round_number,
                &instruction,
                data_root,
            )?;
            loop_obj["rounds"][last_idx]["findings"] = json!(combined_findings);
            loop_obj["rounds"][last_idx]["rework"] = json!({
                "assignmentId": author_aid,
                "fromAttemptId": prev_attempt,
                "attemptId": new_attempt,
                "dispatchedAt": now_unix_ms(),
            });
            loop_obj["updatedAt"] = json!(now_unix_ms());
            record_put(
                client,
                owner,
                REVIEW_LOOP_NAMESPACE,
                &key,
                loop_obj.clone(),
                version,
                &format!("review-loop-rework:{loop_id}:r{round_number}"),
            )?;
            let (next_active, next_views, next_missing) = load_views(&loop_obj);
            let next_pending: Vec<Value> = review_loops::pending_workers(&next_active, &next_views)
                .into_iter()
                .map(Value::String)
                .collect();
            Ok(review_loops::loop_summary(
                &loop_obj,
                &next_pending,
                &next_missing,
            ))
        }
    }
}

/// Poll one or more `review-loop-*` handles, advancing each loop when its
/// active phase has settled.
pub(super) fn poll_review_loops(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    data_root: Option<&Path>,
    loop_ids: &[String],
) -> Value {
    let mut loops = Vec::new();
    let mut errors = Vec::new();
    for loop_id in loop_ids {
        match advance_and_summarize_review_loop(client, owner, coordinator_id, data_root, loop_id) {
            Ok(summary) => loops.push(summary),
            Err(err) => errors.push(json!({"loop_id": loop_id, "error": err})),
        }
    }
    let mut out = json!({
        "count": loops.len(),
        "review_loops": loops,
    });
    if !errors.is_empty() {
        out["errors"] = Value::Array(errors);
    }
    if loop_ids.len() == 1 {
        if let Some(single) = out["review_loops"].get(0).cloned() {
            out["review_loop"] = single;
        }
    }
    out
}

/// List all non-terminal independent review loops belonging to `(owner, coordinator_id)`
/// using `tofu_turn_lifecycle::domain_batch2_ops::filter_pending_review_loops`.
pub(super) fn list_pending_review_loops(
    client: &StorageV2Client,
    owner: u64,
    coordinator_id: &str,
    known_projects: &std::collections::BTreeSet<String>,
) -> Vec<Value> {
    let prefix = format!("{owner}:");
    let Ok(rows) = record_list_all(client, owner, REVIEW_LOOP_NAMESPACE, Some(&prefix)) else {
        return Vec::new();
    };
    if rows.is_empty() {
        return Vec::new();
    }
    let mut projects = known_projects.clone();
    for row in &rows {
        if row["value"]["coordinatorId"].as_str() == Some(coordinator_id) {
            if let Some(p) = row["value"]["projectPath"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                projects.insert(normalize_project_path(p));
            }
        }
    }
    let mut summaries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for proj in projects {
        let scope = build_review_loop_scope(client, owner, coordinator_id, &proj);
        let filtered =
            tofu_turn_lifecycle::domain_batch2_ops::filter_pending_review_loops(&json!({
                "rows": rows,
                "scope": scope,
            }));
        for item in filtered {
            if let Some(lid) = item["loop_id"].as_str() {
                if seen.insert(lid.to_owned()) {
                    summaries.push(item);
                }
            }
        }
    }
    summaries.sort_by(|a, b| {
        let ca = a.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        let la = a.get("loop_id").and_then(Value::as_str).unwrap_or("");
        let lb = b.get("loop_id").and_then(Value::as_str).unwrap_or("");
        (ca, la).cmp(&(cb, lb))
    });
    summaries
}

/// Inspect delegated Worker assignment status, `project.dispatch` DAG task
/// nodes, AND pending independent review loops for Coordinator `poll` calls.
pub(super) fn poll_delegated_workers(
    client: &StorageV2Client,
    owner: u64,
    parent_conv_id: &str,
    ids: &[String],
) -> Value {
    let mut items = Vec::new();
    let mut project_paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let Some((proj, _)) = resolve_lead_binding_for_conversation(client, owner, parent_conv_id) {
        project_paths.insert(proj);
    }
    if ids.is_empty() {
        if let Ok(rows) = list_owned_assignments(client, owner) {
            for (_, v, _) in rows {
                if v["parent_conversation_id"].as_str() == Some(parent_conv_id) {
                    if let Some(p) = v["project_path"].as_str().filter(|s| !s.is_empty()) {
                        project_paths.insert(normalize_project_path(p));
                    }
                    items.push(v);
                }
            }
        }
    } else {
        for id in ids {
            if let Ok(Some((_, doc, _))) = find_assignment(client, owner, id) {
                if let Some(p) = doc["project_path"].as_str().filter(|s| !s.is_empty()) {
                    project_paths.insert(normalize_project_path(p));
                }
                items.push(doc);
            }
        }
    }

    // Only scan `project.dispatch` DAG `task_nodes` when the caller asked for
    // unfiltered state (`ids.is_empty()`) or named an ID that is not a direct
    // delegated Worker (`asgn-*` / `worker-*`). This avoids up to 64 redundant
    // storage RPCs on every `poll` iteration for direct assignments.
    let need_dag_scan = ids.is_empty()
        || ids
            .iter()
            .any(|id| !id.starts_with("asgn-") && !id.starts_with("worker-"));
    let mut dag_nodes = Vec::new();
    if need_dag_scan {
        if project_paths.is_empty() {
            if let Ok(heads) = project_dispatch_projects(client, owner, 32) {
                for h in heads {
                    if let Some(p) = h["value"]["projectPath"].as_str().filter(|s| !s.is_empty()) {
                        project_paths.insert(normalize_project_path(p));
                    }
                }
            }
        }
        for proj in &project_paths {
            if let Ok(rows) = project_dispatch_list(client, owner, proj, "task_nodes", None, 64) {
                for row in rows {
                    let raw_key = row["key"].as_str().unwrap_or("");
                    let Some(node_id) = raw_key.rsplit(':').next().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    if !ids.is_empty() && !ids.iter().any(|wanted| wanted == node_id) {
                        continue;
                    }
                    if let Ok(doc) =
                        project_dispatch_get(client, owner, proj, "task_nodes", node_id)
                    {
                        if let Some(val) = doc.get("value").filter(|v| v.is_object()) {
                            dag_nodes.push(json!({
                                "project_path": proj,
                                "node_id": node_id,
                                "node": val,
                            }));
                        }
                    }
                }
            }
        }
    }

    let review_loops = if ids.is_empty() {
        list_pending_review_loops(client, owner, parent_conv_id, &project_paths)
    } else {
        Vec::new()
    };

    json!({
        "count": items.len(),
        "workers": items,
        "dag_node_count": dag_nodes.len(),
        "dag_nodes": dag_nodes,
        "review_loop_count": review_loops.len(),
        "review_loops": review_loops,
    })
}

/// Emit one durable owner-attention record and wake the Global Router home when a
/// Coordinator board transitions to all-terminal with no live Workers and no delivery
/// report covers that terminal transition. Idempotent per terminal transition: a repeated
/// settlement returns the stored attention receipt without writing again, counting twice
/// or re-enqueueing the wake. Never for empty boards, unbound Router homes, or the
/// Router/Watchdog home boards.
pub(super) fn emit_board_terminal_owner_attention(
    client: &StorageV2Client,
    scope: &tofu_contracts::coordinator_report::ReportScope,
    board: &Value,
    previous_board_updated_at: u64,
    data_root: Option<&Path>,
) -> Option<Value> {
    let root = data_root?;
    let owner = scope.owner;
    let norm_proj = normalize_project_path(&scope.project_path);
    if owner == 0 || norm_proj.is_empty() {
        return None;
    }
    let home = router_home_path(root, owner);
    if norm_proj == home || norm_proj == watchdog_home_path(root, owner) {
        return None;
    }
    let router_binding = record_get(
        client,
        owner,
        COORDINATION_BINDING_NAMESPACE,
        &binding_key(owner, &home),
    )
    .ok()?;
    let router_conv_id = router_binding["value"]["conversationId"]
        .as_str()
        .filter(|id| !id.is_empty() && *id != scope.coordinator_id)?
        .to_owned();
    let report_head = record_get(
        client,
        owner,
        tofu_contracts::coordinator_report::head_namespace(),
        &tofu_contracts::coordinator_report::head_key(owner, &scope.project_path, |input| {
            sha256_hex(input.as_bytes())
        }),
    )
    .ok()?;
    let head = &report_head["value"];
    if head["scope"] == json!(scope)
        && head["latest"]["kind"] == json!("delivery")
        && head["latest"]["createdAt"]
            .as_u64()
            .is_some_and(|at| at >= previous_board_updated_at)
    {
        return None;
    }
    let assignments = list_owned_assignments(client, owner).ok()?;
    let live_worker = assignments.iter().any(|(_, doc, _)| {
        let status = doc["status"].as_str().unwrap_or("");
        if !matches!(
            status,
            "running"
                | "pending"
                | "starting"
                | "queued"
                | "active"
                | "waiting"
                | "waiting_dependencies"
        ) {
            return false;
        }
        let parent = doc
            .get("parent_conversation_id")
            .or_else(|| doc.get("parentConversationId"))
            .and_then(Value::as_str);
        let project = doc
            .get("project_path")
            .or_else(|| doc.get("projectPath"))
            .and_then(Value::as_str)
            .map(normalize_project_path);
        parent == Some(scope.coordinator_id.as_str())
            || project.as_deref() == Some(norm_proj.as_str())
    });
    if live_worker {
        return None;
    }
    let tasks: Vec<Value> = board["tasks"].as_array().into_iter().flatten()
        .map(|t| json!({"title": t.get("title").cloned().unwrap_or(Value::Null), "status": t.get("status").cloned().unwrap_or(Value::Null)})).collect();
    if tasks.is_empty() {
        return None;
    }
    let revision = board["revision"].as_u64().unwrap_or(0);
    let updated_at = board["updatedAt"].as_u64().unwrap_or(0);
    let id = tofu_contracts::router_report_notice::board_terminal_attention_id(
        owner,
        &scope.project_path,
        &scope.coordinator_id,
        scope.binding_revision,
        revision,
        updated_at,
        |input| sha256_hex(input.as_bytes()),
    );
    let key = format!("{owner}:{id}");
    let ns = tofu_contracts::router_report_notice::OWNER_ATTENTION_NAMESPACE;
    if let Ok(existing) = record_get(client, owner, ns, &key) {
        if existing["value"].is_object() {
            return Some(existing["value"].clone());
        }
    }
    let record = json!({
        "id": id, "owner": owner,
        "kind": tofu_contracts::router_report_notice::BOARD_TERMINAL_ATTENTION_KIND,
        "namespace": ns, "projectPath": scope.project_path, "coordinatorId": scope.coordinator_id,
        "bindingRevision": scope.binding_revision, "boardRevision": revision, "boardUpdatedAt": updated_at,
        "terminalTaskCount": tasks.len(), "tasks": tasks, "routerConversationId": router_conv_id,
        "createdAt": now_iso(), "createdAtMs": now_unix_ms(), "status": "open",
    });
    record_put(
        client,
        owner,
        ns,
        &key,
        record.clone(),
        None,
        &format!("owner-attention:{id}"),
    )
    .ok()?;
    let router_model = resolve_conversation_model(client, owner, &router_conv_id, None, Some(root))
        .unwrap_or_else(|| "default".to_owned());
    let router_doc = read_conversation_doc(client, owner, &router_conv_id, false).ok();
    let cfg = build_wake_execution_config(
        client,
        owner,
        &router_model,
        "global_router_l0",
        &home,
        router_doc.as_ref(),
        Some(root),
    );
    let notice = tofu_contracts::router_report_notice::render_board_terminal_notice(&record);
    let now_ms = now_unix_ms() as i64;
    let inbox_item = tofu_contracts::lead_inbox::LeadInboxItem {
        owner_user_id: owner as i64,
        target_conv_id: router_conv_id.clone(),
        semantic_key: format!("board_terminal:{}:{revision}", scope.coordinator_id),
        kind: tofu_contracts::lead_inbox::LeadInboxKind::BoardAttention,
        priority: tofu_contracts::lead_inbox::LeadInboxKind::BoardAttention.default_priority(),
        source_conv_id: Some(scope.coordinator_id.clone()),
        subject_id: id.clone(),
        title: format!("Board terminal without delivery ({})", scope.project_path),
        summary: notice.clone(),
        payload: record.clone(),
        coalesced_count: 1,
        first_seen_ms: now_ms,
        last_seen_ms: now_ms,
        state: tofu_contracts::lead_inbox::LEAD_INBOX_STATE_UNREAD.to_owned(),
        consumed_by_turn_id: None,
        consumed_at_ms: None,
    };
    let _ = super::lead_inbox::deliver_or_coalesce_lead_wake(
        client,
        owner,
        &router_conv_id,
        inbox_item,
        &format!("Board terminal without delivery ({})", scope.project_path),
        &notice,
        cfg,
        &format!("board-terminal-attention:{id}"),
    );
    Some(record)
}

#[cfg(test)]
#[path = "coordination_runtime_tests.rs"]
mod coordination_runtime_tests;
