//! Native Rust v4 HTTP handlers for the five first-class multi-conversation
//! supervision primitives:
//! - `GET` / `HEAD` `/api/v4/conversations/snapshot`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/tail`
//! - `POST` `/api/v4/conversations`
//! - `POST` `/api/v4/conversations/{conv_id}/intervene`
//! - `GET` / `POST` `/api/v4/conversations/watches`
//! - `DELETE` `/api/v4/conversations/watches/{watch_id}`
//! - `GET` / `HEAD` `/api/v4/conversations/watch-events` (event-driven SSE stream, zero polling)
//!
//! All handlers enforce the existing default-deny authn/authz boundary and
//! explicit `owner_id` isolation, record persistent audits, enforce acyclic
//! supervision when a `caller_conv_id` is present, and reuse
//! `tofu_contracts::conversation_supervision` as the single source of truth.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, Notify};

use tofu_contracts::conversation_supervision::{
    audit_record_key, check_supervision_dag, classify_run_state, compute_snapshot_sig,
    compute_state_sig, compute_transition_sig, excerpt_text, extract_decision_pending_question,
    extract_turn_pending_questions, extract_turn_settlement_cause, has_blocking_pending_question,
    hex_prefix_16, parse_state_filters, parse_watch_events, summarize_turn_tools,
    supervision_edge_key, turn_ended_awaiting_human, turn_has_awaiting_stdin, watch_record_key,
    InterventionAction, PendingQuestion, RunState, RunStateInputs, SupervisionEdge,
    SupervisionGuardError, WatchEvent, AUDIT_NAMESPACE, EDGES_NAMESPACE,
    ERR_AMBIGUOUS_PENDING_QUESTION, ERR_NO_PENDING_QUESTION, PUSH_SUPERVISION_TASK_ID,
    WATCH_NAMESPACE, WATCH_WILDCARD,
};

use super::*;
use crate::routes::http_client::sse_channel_response;
use crate::routes::storage_port::{port_command_async, port_query_async};
use crate::routes::{normalize_project_path, query_param, ApiStoragePort};

fn query_param_bool(query: Option<&str>, key: &str, default: bool) -> bool {
    match query_param(query, key)
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        _ => default,
    }
}

const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";
const CONVERSATION_JOB_TASK_KINDS: &[&str] = &["conversation-attempt", "conversation-plan"];
const MAX_CATALOG_PAGE: usize = 50;
const DEFAULT_SNAPSHOT_LIMIT: usize = 50;
const MAX_SNAPSHOT_LIMIT: usize = 1000;
const DEFAULT_TAIL_TURNS: usize = 6;
const MAX_TAIL_TURNS: usize = 100;
const HEADER_CALLER_CONV_ID: &str = "x-tofu-caller-conversation-id";

// ── Reactive watch-stream wakeup registry (zero busy-polling) ───────────────

static NEXT_WATCH_STREAM_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn watch_stream_notifiers() -> &'static Mutex<HashMap<u64, Weak<Notify>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<u64, Weak<Notify>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

struct WatchStreamGuard {
    id: u64,
    notify: Arc<Notify>,
}

impl WatchStreamGuard {
    fn register() -> Self {
        let id = NEXT_WATCH_STREAM_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let notify = Arc::new(Notify::new());
        let mut guard = watch_stream_notifiers()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.insert(id, Arc::downgrade(&notify));
        Self { id, notify }
    }
}

impl Drop for WatchStreamGuard {
    fn drop(&mut self) {
        let mut guard = watch_stream_notifiers()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.remove(&self.id);
    }
}

/// Wake every active `/api/v4/conversations/watch-events` SSE stream immediately
/// upon a durable storage commit or `notify_conv_changed` invalidation.
pub(crate) fn wake_all_watch_streams() {
    let live: Vec<Arc<Notify>> = {
        let mut guard = watch_stream_notifiers()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard.is_empty() {
            return;
        }
        let mut out = Vec::with_capacity(guard.len());
        guard.retain(|_, weak| match weak.upgrade() {
            Some(notify) => {
                out.push(notify);
                true
            }
            None => false,
        });
        out
    };
    for notify in live {
        notify.notify_waiters();
    }
}

fn sup_edge_command_id(owner_id: i64, provenance: &str, sup: &str, tgt: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "sup-edge",
        owner_id,
        format!("sup-edge:{provenance}:{sup}:{tgt}"),
        &[provenance, sup, tgt],
    )
}

fn sup_idem_command_id(owner_id: i64, scope: &str, idem: &str, key: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "sup-idem",
        owner_id,
        format!("sup-idem:{key}"),
        &[scope, idem],
    )
}

fn sup_create_command_id(owner_id: i64, idempotency_key: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "sup-create",
        owner_id,
        format!("sup-create:{owner_id}:{idempotency_key}"),
        &[idempotency_key],
    )
}

fn sup_intervene_command_id(
    owner_id: i64,
    conv_id: &str,
    action: &str,
    idempotency_key: &str,
) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "sup-int",
        owner_id,
        format!("sup-int:{conv_id}:{action}:{idempotency_key}"),
        &[conv_id, action, idempotency_key],
    )
}

fn sup_derived_command_id(kind: &str, owner_id: i64, base_cmd_id: &str, suffix: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        kind,
        owner_id,
        format!("{base_cmd_id}:{suffix}"),
        &[base_cmd_id, suffix],
    )
}

fn sup_watch_delete_command_id(owner_id: i64, watch_id: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "cw-del",
        owner_id,
        format!("cw-del:{watch_id}"),
        &[watch_id],
    )
}

fn short_id(prefix: &str, seed: &str) -> String {
    let hex = hex_prefix_16(seed);
    format!("{prefix}-{}", &hex[..12])
}

fn owner_u64(owner_id: i64) -> Option<u64> {
    u64::try_from(owner_id).ok().filter(|v| *v > 0)
}

fn now_u64() -> u64 {
    now_millis().max(0) as u64
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_caller_conv_id(parsed: &Map<String, Value>, headers: &HeaderMap) -> Option<String> {
    parsed
        .get("caller_conv_id")
        .or_else(|| parsed.get("callerConvId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| header_str(headers, HEADER_CALLER_CONV_ID).map(str::to_owned))
}

fn resolve_idempotency_key(parsed: &Map<String, Value>, headers: &HeaderMap) -> Option<String> {
    parsed
        .get("idempotency_key")
        .or_else(|| parsed.get("idempotencyKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| header_str(headers, "idempotency-key").map(str::to_owned))
}

fn job_conv_id(job: &Value) -> Option<&str> {
    job.get("conversationId")
        .or_else(|| job.get("conversation_id"))
        .or_else(|| job.pointer("/payload/conversationId"))
        .or_else(|| job.pointer("/payload/conversation_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn job_task_id(job: &Value) -> Option<&str> {
    job.get("taskId")
        .or_else(|| job.get("task_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn job_attempt_id(job: &Value) -> Option<String> {
    job.get("attemptId")
        .or_else(|| job.get("attempt_id"))
        .or_else(|| job.pointer("/payload/attemptId"))
        .or_else(|| job.pointer("/payload/attempt_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            job_task_id(job)
                .and_then(|t| t.strip_prefix("conversation-attempt:"))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

use tofu_turn_lifecycle::supervision::is_job_expired;

async fn store_record_list_all(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    namespace: &str,
    prefix: &str,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut after_key: Option<String> = None;
    loop {
        let mut payload = Map::new();
        payload.insert("namespace".into(), json!(namespace));
        payload.insert("user_id".into(), json!(owner_id));
        payload.insert("prefix".into(), json!(prefix));
        payload.insert("limit".into(), json!(1000));
        if let Some(cursor) = &after_key {
            payload.insert("after_key".into(), json!(cursor));
        }
        let Ok(raw) = port_query_async(store, "record.list", payload).await else {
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
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.extend(rows);
        if count < 1000 {
            break;
        }
        match last_key {
            Some(next) if after_key.as_deref() != Some(next.as_str()) => after_key = Some(next),
            _ => break,
        }
    }
    out
}

async fn store_record_get(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    namespace: &str,
    key: &str,
) -> Option<Value> {
    let mut payload = Map::new();
    payload.insert("namespace".into(), json!(namespace));
    payload.insert("key".into(), json!(key));
    payload.insert("user_id".into(), json!(owner_id));
    let val = port_query_async(store, "record.get", payload).await.ok()?;
    (!val.is_null()).then_some(val)
}

async fn store_record_put(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    namespace: &str,
    key: &str,
    value: Value,
    expected_version: Option<u64>,
    cmd_id: String,
) -> Result<Value, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("namespace".into(), json!(namespace));
    payload.insert("key".into(), json!(key));
    payload.insert("user_id".into(), json!(owner_id));
    payload.insert("value".into(), value);
    if let Some(ver) = expected_version {
        payload.insert("expected_version".into(), json!(ver));
    }
    port_command_async(store, "record.put", payload, Some(cmd_id)).await
}

async fn store_record_delete(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    namespace: &str,
    key: &str,
    cmd_id: String,
) -> Result<Value, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("namespace".into(), json!(namespace));
    payload.insert("key".into(), json!(key));
    payload.insert("user_id".into(), json!(owner_id));
    port_command_async(store, "record.delete", payload, Some(cmd_id)).await
}

async fn list_active_jobs(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_filter: Option<&str>,
) -> Vec<Value> {
    let mut payload = Map::new();
    payload.insert("user_id".into(), json!(owner_id));
    payload.insert("task_kinds".into(), json!(CONVERSATION_JOB_TASK_KINDS));
    let Ok(raw) = port_query_async(store, "worker_job.active.list", payload).await else {
        return Vec::new();
    };
    let rows = match raw {
        Value::Array(items) => items,
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("jobs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    match conv_filter {
        Some(target) => rows
            .into_iter()
            .filter(|j| job_conv_id(j) == Some(target))
            .collect(),
        None => rows,
    }
}

async fn list_queued_conversations(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
) -> HashSet<String> {
    let mut payload = Map::new();
    payload.insert("user_id".into(), json!(owner_id));
    payload.insert(
        "reap_probe_contract".into(),
        json!("tofu.queue.reap-probe/v1"),
    );
    payload.insert("now_ms".into(), json!(now_u64()));
    let Ok(raw) = port_query_async(store, "queue.conversations.list_all", payload).await else {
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
            .and_then(Value::as_i64)
        {
            if uid != owner_id {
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

async fn read_tail_turns(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_id: &str,
    tail_turns: usize,
) -> (Vec<Value>, Option<usize>) {
    // 1. Bounded reverse-tail snapshot (`turn.sync.snapshot`), halving on
    //    `database_resource_exhausted` so long-lived Coordinator conversations
    //    never materialize full history (>64 MiB).
    let mut cur_limit = tail_turns.clamp(1, 256);
    let mut snapshot_exhausted = false;
    loop {
        let mut payload = Map::new();
        payload.insert("conversation_id".into(), json!(conv_id));
        payload.insert("user_id".into(), json!(owner_id));
        payload.insert("turn_limit".into(), json!(cur_limit));
        match port_query_async(store, "turn.sync.snapshot", payload).await {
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
            Err(err) if err.is_resource_bound_refusal() => {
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

    // 2. Bounded main-lane page (`turn.sync.page`) works even for branched
    //    non-linear Coordinator conversations where `turn.sync.snapshot` fell
    //    back to full scan.
    let mut page_limit = tail_turns.clamp(1, 96);
    let mut expected_seq = 0_u64;
    let mut stale_retries = 0_u8;
    loop {
        let mut payload = Map::new();
        payload.insert("conversation_id".into(), json!(conv_id));
        payload.insert("user_id".into(), json!(owner_id));
        payload.insert("lane_id".into(), json!("main"));
        payload.insert("before_ordinal".into(), json!(i64::MAX));
        payload.insert("limit".into(), json!(page_limit));
        payload.insert("sync_sequence".into(), json!(expected_seq));
        match port_query_async(store, "turn.sync.page", payload).await {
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
            Err(err) if err.is_resource_bound_refusal() && page_limit > 1 => {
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
    let mut payload = Map::new();
    payload.insert("conversation_id".into(), json!(conv_id));
    payload.insert("user_id".into(), json!(owner_id));
    payload.insert("include_projection".into(), json!(true));
    let Ok(raw) = port_query_async(store, "turn.list", payload).await else {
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

async fn read_turns(store: &Arc<dyn ApiStoragePort>, owner_id: i64, conv_id: &str) -> Vec<Value> {
    read_tail_turns(store, owner_id, conv_id, DEFAULT_TAIL_TURNS)
        .await
        .0
}

/// Bounded tail of legacy message-only conversations. `conversation.get`
/// with `derive_messages: true` and no `message_window` hydrates the complete
/// transcript and is refused as `database_resource_exhausted` once a long
/// history exceeds the authority response bound; a positive `message_window`
/// is the bounded tail contract. Halve the window on a resource-bound
/// refusal so the newest messages stay readable without dropping the tail.
async fn read_tail_messages(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_id: &str,
    tail_turns: usize,
) -> (Vec<Value>, Option<usize>) {
    let mut window = tail_turns
        .clamp(1, MAX_TAIL_TURNS)
        .min(super::MAX_WINDOW as usize);
    loop {
        let mut payload = Map::new();
        payload.insert("conv_id".into(), json!(conv_id));
        payload.insert("user_id".into(), json!(owner_id));
        payload.insert("derive_messages".into(), json!(true));
        payload.insert("message_window".into(), json!(window));
        match port_query_async(store, "conversation.get", payload).await {
            Ok(Value::Object(mut obj)) => {
                let messages = match obj.remove("messages") {
                    Some(Value::Array(items)) => items,
                    _ => Vec::new(),
                };
                let total = obj
                    .get("message_page")
                    .and_then(|page| page.get("total_count"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);
                return (messages, total);
            }
            Err(err) if err.is_resource_bound_refusal() && window > 1 => {
                window = (window / 2).max(1);
            }
            _ => return (Vec::new(), None),
        }
    }
}

async fn read_conv_docs_batch(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_ids: &[String],
    include_messages: bool,
) -> Vec<Option<Value>> {
    if conv_ids.is_empty() {
        return Vec::new();
    }
    let payloads: Vec<Map<String, Value>> = conv_ids
        .iter()
        .map(|conv_id| {
            let mut payload = Map::new();
            payload.insert("conv_id".into(), json!(conv_id));
            payload.insert("user_id".into(), json!(owner_id));
            payload.insert("derive_messages".into(), json!(include_messages));
            payload
        })
        .collect();
    crate::routes::storage_port::port_query_many_results_async(store, "conversation.get", payloads)
        .await
        .into_iter()
        .map(|res| res.ok().filter(|val| !val.is_null()))
        .collect()
}

/// Pipelined batch `turn.sync.snapshot` read for a set of conversations, falling
/// back individually to `read_tail_turns` only for entries that hit a resource
/// bound refusal, error, or empty non-zero response.
async fn read_tail_turns_batch(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_ids: &[String],
    tail_turns: usize,
) -> Vec<(Vec<Value>, Option<usize>)> {
    if conv_ids.is_empty() {
        return Vec::new();
    }
    let cur_limit = tail_turns.clamp(1, 256);
    let payloads: Vec<Map<String, Value>> = conv_ids
        .iter()
        .map(|conv_id| {
            let mut payload = Map::new();
            payload.insert("conversation_id".into(), json!(conv_id));
            payload.insert("user_id".into(), json!(owner_id));
            payload.insert("turn_limit".into(), json!(cur_limit));
            payload
        })
        .collect();
    let raw_results = crate::routes::storage_port::port_query_many_results_async(
        store,
        "turn.sync.snapshot",
        payloads,
    )
    .await;

    let mut out: Vec<Option<(Vec<Value>, Option<usize>)>> = Vec::with_capacity(conv_ids.len());
    let mut fallback_indices: Vec<usize> = Vec::new();
    for (idx, res) in raw_results.into_iter().enumerate() {
        match res {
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
                    out.push(Some((turns, total)));
                } else {
                    out.push(None);
                    fallback_indices.push(idx);
                }
            }
            Ok(Value::Null) => {
                out.push(Some((Vec::new(), Some(0))));
            }
            _ => {
                out.push(None);
                fallback_indices.push(idx);
            }
        }
    }

    if !fallback_indices.is_empty() {
        let fb_futs = fallback_indices.iter().map(|&idx| {
            let store = Arc::clone(store);
            let cid = conv_ids[idx].clone();
            async move {
                (
                    idx,
                    read_tail_turns(&store, owner_id, &cid, tail_turns).await,
                )
            }
        });
        for (idx, resolved) in futures_util::future::join_all(fb_futs).await {
            out[idx] = Some(resolved);
        }
    }

    out.into_iter()
        .map(|slot| slot.unwrap_or_else(|| (Vec::new(), None)))
        .collect()
}

async fn read_conv_doc(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_id: &str,
    include_messages: bool,
) -> Result<Option<Value>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("conv_id".into(), json!(conv_id));
    payload.insert("user_id".into(), json!(owner_id));
    payload.insert("derive_messages".into(), json!(include_messages));
    let val = port_query_async(store, "conversation.get", payload).await?;
    Ok((!val.is_null()).then_some(val))
}

async fn load_owner_edges(store: &Arc<dyn ApiStoragePort>, owner_id: i64) -> Vec<SupervisionEdge> {
    let prefix = format!("{owner_id}:");
    let mut edges = Vec::new();
    for row in store_record_list_all(store, owner_id, EDGES_NAMESPACE, &prefix).await {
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
    for row in store_record_list_all(store, owner_id, WATCH_NAMESPACE, &prefix).await {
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
    edges
}

async fn check_dag_guard(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    caller_conv_id: &str,
    target_conv_id: &str,
) -> Result<(), SupervisionGuardError> {
    let edges = load_owner_edges(store, owner_id).await;
    check_supervision_dag(caller_conv_id, target_conv_id, &edges)
}

async fn write_edge(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    supervisor_conv_id: &str,
    target_conv_id: &str,
    provenance: &str,
) {
    let Some(owner) = owner_u64(owner_id) else {
        return;
    };
    let sup = supervisor_conv_id.trim();
    let tgt = target_conv_id.trim();
    if sup.is_empty() || tgt.is_empty() || sup == tgt {
        return;
    }
    let key = supervision_edge_key(owner, sup, tgt);
    let _ = store_record_put(
        store,
        owner_id,
        EDGES_NAMESPACE,
        &key,
        json!({
            "owner": owner,
            "supervisorConvId": sup,
            "targetConvId": tgt,
            "provenance": provenance,
            "active": true,
            "updatedAtMs": now_u64(),
        }),
        None,
        sup_edge_command_id(owner_id, provenance, sup, tgt),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn write_audit(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    actor_conv_id: Option<&str>,
    target_conv_id: &str,
    action: &str,
    reason: &str,
    idempotency_key: Option<&str>,
    guidance_id: Option<&str>,
    outcome: &str,
    details: Value,
) -> String {
    let owner = owner_u64(owner_id).unwrap_or(0);
    let now_ms = now_u64();
    let seed = format!(
        "{owner}:{}:{target_conv_id}:{action}:{now_ms}:{}",
        actor_conv_id.unwrap_or(""),
        idempotency_key.unwrap_or("")
    );
    let audit_id = short_id("aud", &seed);
    let key = audit_record_key(owner, now_ms, &audit_id);
    let _ = store_record_put(
        store,
        owner_id,
        AUDIT_NAMESPACE,
        &key,
        json!({
            "audit_id": audit_id,
            "owner": owner,
            "actor_conv_id": actor_conv_id,
            "actor_role": "http_owner",
            "actor_source": "http",
            "target_conv_id": target_conv_id,
            "action": action,
            "reason": reason,
            "idempotency_key": idempotency_key,
            "guidance_id": guidance_id,
            "outcome": outcome,
            "details": details,
            "at_ms": now_ms,
        }),
        None,
        format!("sup-audit:{audit_id}"),
    )
    .await;
    audit_id
}

async fn read_idem_receipt(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    scope: &str,
    idempotency_key: Option<&str>,
) -> Option<Value> {
    let idem = idempotency_key.map(str::trim).filter(|s| !s.is_empty())?;
    let key = format!("{owner_id}:idem:{scope}:{idem}");
    let row = store_record_get(store, owner_id, AUDIT_NAMESPACE, &key).await?;
    row.get("value").filter(|v| v.is_object()).cloned()
}

async fn write_idem_receipt(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    scope: &str,
    idempotency_key: Option<&str>,
    receipt: Value,
) {
    let Some(idem) = idempotency_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let key = format!("{owner_id}:idem:{scope}:{idem}");
    let _ = store_record_put(
        store,
        owner_id,
        AUDIT_NAMESPACE,
        &key,
        receipt,
        None,
        sup_idem_command_id(owner_id, scope, idem, &key),
    )
    .await;
}

use tofu_turn_lifecycle::supervision::extract_turn_error;

fn extract_last_assistant_summary(turns: &[Value]) -> Option<String> {
    tofu_turn_lifecycle::supervision::extract_last_assistant_summary(turns, 240)
}

#[allow(clippy::too_many_arguments)]
async fn build_single_snapshot_item(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    caller_conv_id: Option<&str>,
    meta_row: &Value,
    active_jobs: &[Value],
    active_bg: &[Value],
    decision_questions: &[PendingQuestion],
    has_undrained_queue: bool,
    now_ms: u64,
    tail_turns: usize,
) -> Option<(Value, Vec<Value>, Option<usize>)> {
    let meta = meta_row.get("metadata").unwrap_or(meta_row);
    let conv_id = meta
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let (turns, total_turns_opt) = read_tail_turns(store, owner_id, conv_id, tail_turns).await;
    build_single_snapshot_item_with_turns(
        owner_id,
        caller_conv_id,
        meta_row,
        active_jobs,
        active_bg,
        decision_questions,
        has_undrained_queue,
        now_ms,
        turns,
        total_turns_opt,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_single_snapshot_item_with_turns(
    owner_id: i64,
    caller_conv_id: Option<&str>,
    meta_row: &Value,
    active_jobs: &[Value],
    active_bg: &[Value],
    decision_questions: &[PendingQuestion],
    has_undrained_queue: bool,
    now_ms: u64,
    turns: Vec<Value>,
    total_turns_opt: Option<usize>,
) -> Option<(Value, Vec<Value>, Option<usize>)> {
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
    let parent_conversation_id = settings
        .and_then(|s| {
            s.get("parentConversationId")
                .or_else(|| s.get("_coordinatorSource"))
        })
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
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

    let _ = owner_id;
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
        !active_jobs.is_empty() && active_jobs.iter().all(|j| is_job_expired(j, now_ms));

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

    let last_assistant_summary = extract_last_assistant_summary(&turns);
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

    let active_jobs_summary: Vec<Value> = active_jobs
        .iter()
        .map(|job| {
            json!({
                "task_id": job_task_id(job).unwrap_or(""),
                "attempt_id": job_attempt_id(job),
                "task_kind": job.get("taskKind").or_else(|| job.get("task_kind")).and_then(Value::as_str),
                "status": job.get("status").and_then(Value::as_str),
            })
        })
        .collect();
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

    let item = json!({
        "conv_id": conv_id,
        "title": title,
        "project_path": project_path,
        "parent_conversation_id": parent_conversation_id,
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
    });
    Some((item, turns, total_turns_opt))
}

async fn collect_bg_commands(routes: &NativeRoutes, owner_id: i64) -> HashMap<String, Vec<Value>> {
    let mut by_conv: HashMap<String, Vec<Value>> = HashMap::new();
    let Some(execution) = routes.task_execution().cloned() else {
        return by_conv;
    };
    let Ok(Ok(activity)) =
        crate::spawn_blocking(move || execution.background_activity(owner_id)).await
    else {
        return by_conv;
    };
    if let Some(arr) = activity["backgroundCommands"].as_array() {
        for bg in arr {
            if let Some(cid) = bg
                .get("conversation_id")
                .or_else(|| bg.get("conversationId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                by_conv.entry(cid.to_owned()).or_default().push(bg.clone());
            }
        }
    }
    by_conv
}

async fn collect_decision_questions(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
) -> HashMap<String, Vec<(PendingQuestion, String, Value, Option<u64>)>> {
    let prefix = format!("{owner_id}:");
    let mut by_conv: HashMap<String, Vec<(PendingQuestion, String, Value, Option<u64>)>> =
        HashMap::new();
    for row in store_record_list_all(store, owner_id, QUESTIONS_NAMESPACE, &prefix).await {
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
            let key = row
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let ver = row.get("version").and_then(Value::as_u64);
            by_conv
                .entry(conv_id.to_owned())
                .or_default()
                .push((q, key, val.clone(), ver));
        }
    }
    by_conv
}

async fn build_snapshot_data(
    store: &Arc<dyn ApiStoragePort>,
    routes: Option<&NativeRoutes>,
    owner_id: i64,
    caller_conv_id: Option<&str>,
    project_filter: Option<&str>,
    states: &BTreeSet<RunState>,
    conv_ids: &[String],
    prefix: Option<&str>,
    active_only: bool,
    limit: usize,
) -> Result<Value, RouteStorageError> {
    let now_ms = now_u64();
    let norm_proj = project_filter
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());

    // Run all 4 independent supervision pre-fetches concurrently.
    let (all_jobs, decision_qs_map, queued_convs, bg_by_conv) = tokio::join!(
        list_active_jobs(store, owner_id, None),
        collect_decision_questions(store, owner_id),
        list_queued_conversations(store, owner_id),
        async {
            match routes {
                Some(r) => collect_bg_commands(r, owner_id).await,
                None => HashMap::new(),
            }
        }
    );
    let mut jobs_by_conv: HashMap<String, Vec<Value>> = HashMap::new();
    for job in all_jobs {
        if let Some(cid) = job_conv_id(&job) {
            jobs_by_conv.entry(cid.to_owned()).or_default().push(job);
        }
    }

    let row_matches_filters = |row: &Value| -> Option<String> {
        let meta = row.get("metadata").unwrap_or(row);
        let id = meta
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        if prefix.is_some_and(|p| !p.is_empty() && !id.starts_with(p)) {
            return None;
        }
        let settings = meta.get("settings").or_else(|| row.get("settings"));
        let proj = settings
            .and_then(|s| {
                s.get("canonicalProjectPath")
                    .or_else(|| s.get("projectPath"))
            })
            .and_then(Value::as_str)
            .unwrap_or("");
        if norm_proj
            .as_deref()
            .is_some_and(|f| normalize_project_path(proj) != f)
        {
            return None;
        }
        Some(id.to_owned())
    };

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
    let mut evaluated_ids: HashSet<String> = HashSet::new();

    // Helper closure to evaluate a batch of metadata rows via ONE pipelined
    // `query_many("turn.sync.snapshot", ...)` batch instead of per-conversation RPCs.
    let evaluate_batch = |batch: Vec<Value>| {
        let store = Arc::clone(store);
        let jobs_by_conv = &jobs_by_conv;
        let bg_by_conv = &bg_by_conv;
        let decision_qs_map = &decision_qs_map;
        let queued_convs = &queued_convs;
        async move {
            let batch_ids: Vec<String> = batch
                .iter()
                .map(|row| {
                    row.get("metadata")
                        .unwrap_or(row)
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                })
                .collect();
            let batch_tails = read_tail_turns_batch(&store, owner_id, &batch_ids, 2).await;
            batch
                .into_iter()
                .zip(batch_ids)
                .zip(batch_tails)
                .map(|((row, cid), (turns, total_turns_opt))| {
                    let jobs = jobs_by_conv.get(&cid).map(Vec::as_slice).unwrap_or(&[]);
                    let bg = bg_by_conv.get(&cid).map(Vec::as_slice).unwrap_or(&[]);
                    let dec_qs: Vec<PendingQuestion> = decision_qs_map
                        .get(&cid)
                        .map(|list| list.iter().map(|(q, _, _, _)| q.clone()).collect())
                        .unwrap_or_default();
                    let queued = queued_convs.contains(&cid);
                    let built = build_single_snapshot_item_with_turns(
                        owner_id,
                        caller_conv_id,
                        &row,
                        jobs,
                        bg,
                        &dec_qs,
                        queued,
                        now_ms,
                        turns,
                        total_turns_opt,
                    );
                    (cid, built.map(|(item, _, _)| item))
                })
                .collect::<Vec<_>>()
        }
    };

    let accept_results = |results: Vec<(String, Option<Value>)>,
                          items: &mut Vec<Value>,
                          counts: &mut BTreeMap<&'static str, usize>,
                          sig_pairs: &mut Vec<(String, String)>| {
        for (cid, item_opt) in results {
            if items.len() >= limit {
                break;
            }
            let Some(item) = item_opt else {
                continue;
            };
            let parsed_state = item["run_state"]
                .as_str()
                .and_then(RunState::parse)
                .unwrap_or(RunState::Idle);
            if active_only && parsed_state == RunState::Idle {
                continue;
            }
            if !states.is_empty() && !states.contains(&parsed_state) {
                continue;
            }
            *counts.entry(parsed_state.as_str()).or_insert(0) += 1;
            sig_pairs.push((cid, item["state_sig"].as_str().unwrap_or("").to_owned()));
            items.push(item);
        }
    };

    if !conv_ids.is_empty() {
        let mut unique_ids = Vec::new();
        for cid in conv_ids {
            let trimmed = cid.trim();
            if !trimmed.is_empty() && evaluated_ids.insert(trimmed.to_owned()) {
                unique_ids.push(trimmed.to_owned());
            }
        }
        let batch: Vec<Value> = read_conv_docs_batch(store, owner_id, &unique_ids, false)
            .await
            .into_iter()
            .flatten()
            .collect();
        let results = evaluate_batch(batch).await;
        accept_results(results, &mut items, &mut counts, &mut sig_pairs);
    } else {
        // Fast path for `active_only` / non-idle queries: evaluate the exact
        // active candidate set (active jobs, active background commands, queued
        // turns, blocking pending questions) in two pipelined `query_many`
        // batches (`conversation.get` + `turn.sync.snapshot`).
        let needs_active_priority =
            active_only || (!states.is_empty() && !states.contains(&RunState::Idle));
        if needs_active_priority {
            let mut priority_ids: Vec<String> = Vec::new();
            for cid in jobs_by_conv
                .keys()
                .chain(bg_by_conv.keys())
                .chain(queued_convs.iter())
            {
                if prefix.is_some_and(|p| !p.is_empty() && !cid.starts_with(p)) {
                    continue;
                }
                if evaluated_ids.insert(cid.clone()) {
                    priority_ids.push(cid.clone());
                }
            }
            for (cid, list) in &decision_qs_map {
                let has_blocking = list.iter().any(|(q, _, _, _)| q.blocking);
                if !has_blocking {
                    continue;
                }
                if prefix.is_some_and(|p| !p.is_empty() && !cid.starts_with(p)) {
                    continue;
                }
                if evaluated_ids.insert(cid.clone()) {
                    priority_ids.push(cid.clone());
                }
            }
            if !priority_ids.is_empty() {
                let batch: Vec<Value> = read_conv_docs_batch(store, owner_id, &priority_ids, false)
                    .await
                    .into_iter()
                    .flatten()
                    .filter(|row| row_matches_filters(row).is_some())
                    .collect();
                if !batch.is_empty() {
                    let results = evaluate_batch(batch).await;
                    accept_results(results, &mut items, &mut counts, &mut sig_pairs);
                }
            }
        }

        // Exact-active direct return: when `active_only=true` (and the caller
        // did not explicitly ask for terminal historical states like `failed` or
        // `stalled`), return the exact active candidate set directly instead of
        // falling back to a full historical catalog scan of every idle thread.
        let needs_historical_catalog_scan = if active_only {
            states.contains(&RunState::Failed) || states.contains(&RunState::Stalled)
        } else {
            true
        };

        let page_limit = limit.min(MAX_CATALOG_PAGE);
        let mut cursor: Option<(u64, String)> = None;
        while needs_historical_catalog_scan && items.len() < limit {
            let mut payload = Map::new();
            payload.insert("user_id".into(), json!(owner_id));
            payload.insert("catalog_page".into(), json!(true));
            payload.insert("include_messages".into(), json!(false));
            payload.insert("order_by".into(), json!("updated_at_desc"));
            payload.insert("limit".into(), json!(page_limit));
            payload.insert(
                "settings_keys".into(),
                json!([
                    "projectPath",
                    "canonicalProjectPath",
                    "parentConversationId",
                    "_coordinatorSource",
                    "model",
                    "modelOverride",
                    "sessionRole"
                ]),
            );
            if let Some((ts, id)) = &cursor {
                payload.insert("before_updated_at".into(), json!(ts));
                payload.insert("before_id".into(), json!(id));
            }
            let raw = port_query_async(store, "conversation.list", payload).await?;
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
            let mut batch = Vec::new();
            for row in &rows {
                let Some(id) = row_matches_filters(row) else {
                    continue;
                };
                if !evaluated_ids.insert(id) {
                    continue;
                }
                batch.push(row.clone());
            }
            if !batch.is_empty() {
                let results = evaluate_batch(batch).await;
                accept_results(results, &mut items, &mut counts, &mut sig_pairs);
            }
            if items.len() >= limit || !has_more {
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

    let snapshot_sig = compute_snapshot_sig(&sig_pairs);
    Ok(json!({
        "owner_id": owner_id,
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

// ── 1. GET /api/v4/conversations/snapshot ───────────────────────────────────

pub(super) async fn handle_conversations_snapshot(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let project_path = query_param(query, "project_path").filter(|s| !s.trim().is_empty());
    let prefix = query_param(query, "prefix").filter(|s| !s.trim().is_empty());
    let active_only = query_param_bool(query, "active_only", false);
    let states = match query_param(query, "states").filter(|s| !s.trim().is_empty()) {
        Some(raw) => match parse_state_filters(&raw) {
            Ok(set) => set,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        },
        None => BTreeSet::new(),
    };
    let conv_ids: Vec<String> = query_param(query, "conv_ids")
        .map(|csv| {
            csv.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let limit = query_param(query, "limit")
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_SNAPSHOT_LIMIT)
        .clamp(1, MAX_SNAPSHOT_LIMIT);
    let caller_conv_id = header_str(headers, HEADER_CALLER_CONV_ID);

    match build_snapshot_data(
        &routes.store_arc(),
        Some(routes),
        owner_id,
        caller_conv_id,
        project_path.as_deref(),
        &states,
        &conv_ids,
        prefix.as_deref(),
        active_only,
        limit,
    )
    .await
    {
        Ok(data) => v4_conditional_read_response(method, headers, &data, request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

// ── 2. GET /api/v4/conversations/{conv_id}/tail ─────────────────────────────

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_conversation_tail(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let store = routes.store_arc();
    let doc = match read_conv_doc(&store, owner_id, conv_id, false).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return v4_not_found(method, "conversation_not_found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let tail_turns = query_param(query, "turns")
        .or_else(|| query_param(query, "tail"))
        .or_else(|| query_param(query, "limit"))
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_TAIL_TURNS)
        .clamp(1, MAX_TAIL_TURNS);
    let include_tool_details = query_param_bool(query, "include_tool_details", false);
    let caller_conv_id = header_str(headers, HEADER_CALLER_CONV_ID);

    let (active_jobs, mut dec_map, queued_set, mut bg_map) = tokio::join!(
        list_active_jobs(&store, owner_id, Some(conv_id)),
        collect_decision_questions(&store, owner_id),
        list_queued_conversations(&store, owner_id),
        collect_bg_commands(routes, owner_id),
    );
    let dec_qs: Vec<PendingQuestion> = dec_map
        .remove(conv_id)
        .map(|list| list.into_iter().map(|(q, _, _, _)| q).collect())
        .unwrap_or_default();
    let queued = queued_set.contains(conv_id);
    let active_bg = bg_map.remove(conv_id).unwrap_or_default();

    let (snap, turns, total_turns_opt) = build_single_snapshot_item(
        &store,
        owner_id,
        caller_conv_id,
        &doc,
        &active_jobs,
        &active_bg,
        &dec_qs,
        queued,
        now_u64(),
        tail_turns,
    )
    .await
    .unwrap_or_else(|| {
        (
            json!({"conv_id": conv_id, "run_state": "idle", "state_sig": ""}),
            Vec::new(),
            None,
        )
    });

    let (legacy_messages, legacy_total_opt) = if turns.is_empty() {
        read_tail_messages(&store, owner_id, conv_id, tail_turns).await
    } else {
        (Vec::new(), None)
    };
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
        legacy_messages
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
    };

    let blocking_point = if let Some(first_q) =
        snap["pending_questions"].as_array().and_then(|arr| {
            arr.iter()
                .find(|q| q.get("blocking").and_then(Value::as_bool).unwrap_or(true))
        }) {
        json!({
            "kind": "waiting_for_user",
            "guidance_id": first_q["guidance_id"],
            "tool_name": first_q["tool_name"],
            "question": first_q["question"],
            "options": first_q["options"],
            "source": first_q["source"],
        })
    } else if snap["run_state"] == "stalled" {
        json!({
            "kind": "stalled",
            "undrained_queue": queued,
            "latest_turn_id": snap["latest_turn_id"],
            "latest_attempt_id": snap["latest_attempt_id"],
            "last_error": snap["last_error"],
        })
    } else if snap["run_state"] == "failed" {
        json!({
            "kind": "failed",
            "latest_turn_id": snap["latest_turn_id"],
            "error": snap["last_error"],
        })
    } else if snap["run_state"] == "waiting_bg" {
        json!({
            "kind": "waiting_bg",
            "active_bg_commands": snap["active_bg_commands"],
        })
    } else {
        Value::Null
    };

    let data = json!({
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
        "total_turns": legacy_total_opt.or(total_turns_opt).unwrap_or(turns.len()),
        "turns": projected_turns,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

// ── 3. POST /api/v4/conversations ───────────────────────────────────────────

pub(super) async fn handle_create_conversation(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = if body.is_empty() {
        Map::new()
    } else {
        match parse_json_body(body, headers, false, false, None) {
            Ok(m) => m,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    };
    let store = routes.store_arc();
    let caller_conv_id = resolve_caller_conv_id(&parsed, headers);
    let idempotency_key = resolve_idempotency_key(&parsed, headers);

    if let Some(mut replay) =
        read_idem_receipt(&store, owner_id, "create", idempotency_key.as_deref()).await
    {
        if let Some(obj) = replay.as_object_mut() {
            obj.insert("idempotent_replay".into(), json!(true));
        }
        return v4_json_response(method, StatusCode::OK, &replay, request_id);
    }

    let now_ms = now_u64();
    let seed = if let Some(ref idem) = idempotency_key {
        format!("{owner_id}:idem-create:{idem}")
    } else {
        format!("{owner_id}:{request_id}:{now_ms}")
    };
    let conv_id = short_id("conv", &seed);
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("New conversation")
        .to_owned();
    let project_path = parsed
        .get("project_path")
        .or_else(|| parsed.get("projectPath"))
        .or_else(|| parsed.get("workspace"))
        .and_then(Value::as_str)
        .map(normalize_project_path)
        .filter(|s| !s.is_empty());
    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let initial_message = parsed
        .get("initial_message")
        .or_else(|| parsed.get("initialMessage"))
        .or_else(|| parsed.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let reason = parsed
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("conversation_create")
        .to_owned();

    let settings =
        tofu_contracts::conversation_supervision::normalize_headless_conversation_settings(
            &parsed,
            project_path.as_deref(),
            model.as_deref(),
        );
    let effective_profile = settings
        .get("toolProfile")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let cmd_id = idempotency_key
        .as_deref()
        .map(|k| sup_create_command_id(owner_id, k))
        .unwrap_or_else(|| {
            http_idempotency_command_id(
                "conversation.create",
                owner_id,
                &conv_id,
                headers,
                request_id,
            )
        });

    let mut receipt = if let Some(initial) = initial_message {
        let mut cfg = Map::new();
        cfg.insert("model".into(), json!(model.as_deref().unwrap_or("default")));
        tofu_contracts::conversation_supervision::apply_persisted_turn_settings(
            &mut cfg, &settings, None,
        );
        let mut payload = Map::new();
        payload.insert("conversation_id".into(), json!(conv_id));
        payload.insert("user_id".into(), json!(owner_id));
        payload.insert("command_id".into(), json!(cmd_id));
        payload.insert("lane_id".into(), json!("main"));
        payload.insert("output_actor".into(), json!("assistant"));
        payload.insert("kind".into(), json!("reply"));
        payload.insert("input_actor".into(), json!("virtual_user"));
        payload.insert("input_kind".into(), json!("input"));
        payload.insert("dispatch_worker".into(), json!(true));
        payload.insert(
            "dispatch_mode".into(),
            json!(tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE),
        );
        payload.insert("require_new_conversation".into(), json!(true));
        payload.insert("require_lane_idle".into(), json!(false));
        payload.insert("reject_if_human_queued".into(), json!(false));
        payload.insert(
            "input_projection".into(),
            json!({
                "role": "user",
                "content": initial,
                "timestamp": now_ms,
                "_msgId": cmd_id,
            }),
        );
        payload.insert(
            "conversation_defaults".into(),
            json!({
                "allowCreate": true,
                "title": title,
                "createdAt": now_ms,
                "settings": Value::Object(settings),
            }),
        );
        payload.insert("config".into(), Value::Object(cfg));
        match port_command_async(&store, "turn.create_pair", payload, Some(cmd_id)).await {
            Ok(res) => json!({
                "conv_id": conv_id,
                "title": title,
                "project_path": project_path.unwrap_or_default(),
                "model": model,
                "profile": effective_profile,
                "dispatched": true,
                "turn_id": res["turn"]["turnId"].as_str(),
                "attempt_id": res["attempt"]["attemptId"].as_str(),
                "run_state": "running",
                "idempotent_replay": false,
            }),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        }
    } else {
        let mut payload = Map::new();
        payload.insert("conv_id".into(), json!(conv_id));
        payload.insert("user_id".into(), json!(owner_id));
        payload.insert("title".into(), json!(title));
        payload.insert("created_at".into(), json!(now_ms));
        payload.insert("updated_at".into(), json!(now_ms));
        payload.insert("settings".into(), Value::Object(settings));
        if let Err(err) =
            port_command_async(&store, "conversation.create", payload, Some(cmd_id)).await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        json!({
            "conv_id": conv_id,
            "title": title,
            "project_path": project_path.unwrap_or_default(),
            "model": model,
            "profile": effective_profile,
            "dispatched": false,
            "turn_id": Value::Null,
            "attempt_id": Value::Null,
            "run_state": "idle",
            "idempotent_replay": false,
        })
    };

    if let Some(ref caller) = caller_conv_id {
        write_edge(&store, owner_id, caller, &conv_id, "create").await;
    }
    let audit_id = write_audit(
        &store,
        owner_id,
        caller_conv_id.as_deref(),
        &conv_id,
        "create",
        &reason,
        idempotency_key.as_deref(),
        None,
        "ok",
        json!({"dispatched": receipt["dispatched"], "title": title}),
    )
    .await;
    receipt["audit_id"] = json!(audit_id);
    write_idem_receipt(
        &store,
        owner_id,
        "create",
        idempotency_key.as_deref(),
        receipt.clone(),
    )
    .await;
    routes.notify_conv_changed(owner_id, &conv_id, None, false);
    v4_json_response(method, StatusCode::CREATED, &receipt, request_id)
}

// ── 4. POST /api/v4/conversations/{conv_id}/intervene ───────────────────────

async fn enqueue_or_steer_http(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
    conv_id: &str,
    text: &str,
    cfg: Map<String, Value>,
    prefer_steer: bool,
    cmd_id: &str,
) -> Result<Value, RouteStorageError> {
    let now_ms = now_u64();
    let mut payload = Map::new();
    payload.insert("conversation_id".into(), json!(conv_id));
    payload.insert("user_id".into(), json!(owner_id));
    payload.insert("command_id".into(), json!(cmd_id));
    payload.insert("lane_id".into(), json!("main"));
    payload.insert("output_actor".into(), json!("assistant"));
    payload.insert("kind".into(), json!("reply"));
    payload.insert("input_actor".into(), json!("virtual_user"));
    payload.insert("input_kind".into(), json!("input"));
    payload.insert("dispatch_worker".into(), json!(true));
    payload.insert(
        "dispatch_mode".into(),
        json!(tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE),
    );
    payload.insert("require_new_conversation".into(), json!(false));
    payload.insert("require_lane_idle".into(), json!(true));
    payload.insert("reject_if_human_queued".into(), json!(false));
    payload.insert(
        "input_projection".into(),
        json!({
            "role": "user",
            "content": text,
            "timestamp": now_ms,
            "_msgId": cmd_id,
        }),
    );
    payload.insert("config".into(), Value::Object(cfg.clone()));

    match port_command_async(store, "turn.create_pair", payload, Some(cmd_id.to_owned())).await {
        Ok(res) => Ok(json!({
            "delivery": "turn",
            "turn_id": res["turn"]["turnId"].as_str(),
            "attempt_id": res["attempt"]["attemptId"].as_str(),
        })),
        Err(err) => {
            let lower = format!("{} {}", err.code, err.message).to_ascii_lowercase();
            let busy = lower.contains("turn_in_progress")
                || lower.contains("active attempt")
                || lower.contains("lane is busy");
            if !busy {
                return Err(err);
            }
            if prefer_steer {
                let jobs = list_active_jobs(store, owner_id, Some(conv_id)).await;
                if let Some(attempt_id) = jobs.iter().find_map(job_attempt_id) {
                    let steer_cmd = sup_derived_command_id("sup-steer", owner_id, cmd_id, "steer");
                    let mut steer_p = Map::new();
                    steer_p.insert("conversation_id".into(), json!(conv_id));
                    steer_p.insert("user_id".into(), json!(owner_id));
                    steer_p.insert("attempt_id".into(), json!(attempt_id));
                    steer_p.insert("command_id".into(), json!(steer_cmd));
                    steer_p.insert("text".into(), json!(text));
                    steer_p.insert("images".into(), json!([]));
                    steer_p.insert(
                        "author".into(),
                        json!({"actor": "virtual_user", "text": text}),
                    );
                    if port_command_async(store, "turn.steer.commit", steer_p, Some(steer_cmd))
                        .await
                        .is_ok()
                    {
                        return Ok(json!({
                            "delivery": "steered",
                            "attempt_id": attempt_id,
                        }));
                    }
                }
            }
            let queue_id = format!("q:{}", hex_prefix_16(cmd_id));
            let mut q_payload = Map::new();
            q_payload.insert("conv_id".into(), json!(conv_id));
            q_payload.insert("user_id".into(), json!(owner_id));
            q_payload.insert("queue_id".into(), json!(queue_id));
            q_payload.insert("kind".into(), json!("peer_msg"));
            q_payload.insert(
                "priority".into(),
                json!(tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE),
            );
            q_payload.insert(
                "message".into(),
                json!({
                    "text": text,
                    "input_actor": "virtual_user",
                    "timestamp": now_ms,
                }),
            );
            q_payload.insert("config".into(), Value::Object(cfg));
            port_command_async(
                store,
                "queue.enqueue",
                q_payload,
                Some(sup_derived_command_id(
                    "sup-queue",
                    owner_id,
                    cmd_id,
                    "queue",
                )),
            )
            .await?;
            Ok(json!({
                "delivery": "queued",
                "queue_id": queue_id,
            }))
        }
    }
}

fn build_http_turn_config(
    doc: &Value,
    explicit_model: Option<&str>,
    overrides: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let settings = doc
        .get("settings")
        .or_else(|| doc["metadata"].get("settings"))
        .and_then(Value::as_object);
    let mut cfg = Map::new();
    let model = explicit_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .and_then(|s| s.get("model").or_else(|| s.get("modelOverride")))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("default");
    cfg.insert("model".into(), json!(model));
    let empty_settings = Map::new();
    tofu_contracts::conversation_supervision::apply_persisted_turn_settings(
        &mut cfg,
        settings.unwrap_or(&empty_settings),
        overrides,
    );
    cfg
}

/// Select the highest-fidelity in-place resume operation offered by a failed
/// or interrupted Turn (`checkpoint_resume` with a tool checkpoint first, then
/// `continue`), refusing turns awaiting explicit human guidance.
fn select_in_place_resume_operation_http(turn: &Value) -> Option<&'static str> {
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

async fn try_resume_failed_turn_in_place_http(
    store: &Arc<dyn ApiStoragePort>,
    owner_id: i64,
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
    let mut turn_q = Map::new();
    turn_q.insert("conversation_id".into(), json!(conv_id));
    turn_q.insert("turn_id".into(), json!(turn_id));
    turn_q.insert("user_id".into(), json!(owner_id));
    let turn_resp = port_query_async(store, "turn.get", turn_q).await.ok()?;
    let turn = turn_resp.get("turn").unwrap_or(&turn_resp);
    let operation = select_in_place_resume_operation_http(turn)?;
    let expected_revision = turn.get("projectionRevision").and_then(Value::as_u64)?;

    let create_cmd = sup_derived_command_id("sup-ckpt-resume", owner_id, cmd_id, "create");
    let mut create_p = Map::new();
    create_p.insert("conversation_id".into(), json!(conv_id));
    create_p.insert("turn_id".into(), json!(turn_id));
    create_p.insert("user_id".into(), json!(owner_id));
    create_p.insert("command_id".into(), json!(create_cmd));
    create_p.insert("operation".into(), json!(operation));
    create_p.insert("dispatch_mode".into(), json!("conversation_executor"));
    create_p.insert(
        "expected_projection_revision".into(),
        json!(expected_revision),
    );
    create_p.insert("config".into(), Value::Object(cfg.clone()));
    let created = port_command_async(
        store,
        "turn.attempt.create",
        create_p,
        Some(create_cmd.clone()),
    )
    .await
    .ok()?;
    let new_attempt_id = created
        .pointer("/attempt/attemptId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let dispatch_cmd = sup_derived_command_id("sup-ckpt-resume", owner_id, cmd_id, "dispatch");
    let mut dispatch_p = Map::new();
    dispatch_p.insert("attempt_id".into(), json!(new_attempt_id));
    dispatch_p.insert("user_id".into(), json!(owner_id));
    dispatch_p.insert(
        "principal".into(),
        json!({
            "kind": "user",
            "subject_id": format!("user:{owner_id}"),
            "owner_user_id": owner_id,
            "tenant_id": Value::Null,
            "scopes": [],
        }),
    );
    dispatch_p.insert("priority".into(), json!(100));
    dispatch_p.insert("now_ms".into(), json!(now_u64()));
    let _ = port_command_async(
        store,
        "turn.attempt.dispatch_worker",
        dispatch_p,
        Some(dispatch_cmd),
    )
    .await
    .ok()?;
    Some(json!({
        "action": "resume",
        "conv_id": conv_id,
        "status": "resumed",
        "delivery": operation,
        "turn_id": turn_id,
        "attempt_id": new_attempt_id,
        "queue_id": Value::Null,
        "idempotent_replay": false,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_intervene_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "action",
            "message",
            "instruction",
            "response",
            "guidance_id",
            "guidanceId",
            "reason",
            "model",
            "profile",
            "tool_profile",
            "toolProfile",
            "system_prompt",
            "systemPrompt",
            "system_prompt_mode",
            "systemPromptMode",
            "disabled_tools",
            "disabledTools",
            "reasoning_effort",
            "reasoningEffort",
            "thinking_depth",
            "thinkingDepth",
            "max_tokens",
            "maxTokens",
            "temperature",
            "caller_conv_id",
            "callerConvId",
            "idempotency_key",
            "idempotencyKey",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(action_raw) = parsed.get("action").and_then(Value::as_str) else {
        return v4_bad_request(method, "action is required", path, request_id);
    };
    let Some(action) = InterventionAction::parse(action_raw) else {
        return v4_bad_request(
            method,
            &format!("unsupported action `{action_raw}`"),
            path,
            request_id,
        );
    };
    let store = routes.store_arc();
    let caller_conv_id = resolve_caller_conv_id(&parsed, headers);
    let idempotency_key = resolve_idempotency_key(&parsed, headers);
    let reason = parsed
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(action.as_str())
        .to_owned();

    if let Some(ref caller) = caller_conv_id {
        if let Err(guard_err) = check_dag_guard(&store, owner_id, caller, conv_id).await {
            write_audit(
                &store,
                owner_id,
                Some(caller),
                conv_id,
                action.as_str(),
                &reason,
                idempotency_key.as_deref(),
                parsed.get("guidance_id").and_then(Value::as_str),
                guard_err.code(),
                json!({"detail": guard_err.message()}),
            )
            .await;
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                guard_err.code(),
                &guard_err.message(),
                path,
                request_id,
            );
        }
    }

    let idem_scope = format!("intervene:{conv_id}:{}", action.as_str());
    if let Some(mut replay) =
        read_idem_receipt(&store, owner_id, &idem_scope, idempotency_key.as_deref()).await
    {
        if let Some(obj) = replay.as_object_mut() {
            obj.insert("idempotent_replay".into(), json!(true));
        }
        return v4_json_response(method, StatusCode::OK, &replay, request_id);
    }

    let target_doc = match read_conv_doc(&store, owner_id, conv_id, false).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return v4_not_found(method, "conversation_not_found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let text_arg = parsed
        .get("message")
        .or_else(|| parsed.get("instruction"))
        .or_else(|| parsed.get("response"))
        .or_else(|| parsed.get("answer"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let explicit_model = parsed.get("model").and_then(Value::as_str);
    let cmd_id = idempotency_key
        .as_deref()
        .map(|k| sup_intervene_command_id(owner_id, conv_id, action.as_str(), k))
        .unwrap_or_else(|| {
            http_idempotency_command_id(
                &format!("conversation.intervene.{}", action.as_str()),
                owner_id,
                conv_id,
                headers,
                request_id,
            )
        });

    let (mut receipt, resolved_gid): (Value, Option<String>) = match action {
        InterventionAction::Stop | InterventionAction::Abort => {
            let stop_at = std::time::SystemTime::now();
            if let Err(resp) = crate::routes::conversations_ext::persist_conversation_stop_fence(
                routes, owner_id, conv_id, stop_at, method, path, request_id,
            )
            .await
            {
                return resp;
            }
            let jobs = list_active_jobs(&store, owner_id, Some(conv_id)).await;
            let mut cancelled_jobs = Vec::new();
            let now_ms = now_u64();
            for job in &jobs {
                if let Some(task_id) = job_task_id(job) {
                    if let Some(execution) = routes.task_execution().cloned() {
                        let tid = task_id.to_owned();
                        let _ = crate::spawn_blocking(move || execution.abort_task(owner_id, &tid))
                            .await;
                    }
                    let mut cancel_p = Map::new();
                    cancel_p.insert("user_id".into(), json!(owner_id));
                    cancel_p.insert("task_id".into(), json!(task_id));
                    cancel_p.insert("now_ms".into(), json!(now_ms));
                    cancel_p.insert("reason".into(), json!(reason));
                    if port_command_async(
                        &store,
                        "worker_job.request_cancel",
                        cancel_p,
                        Some(sup_derived_command_id(
                            "sup-task", owner_id, &cmd_id, task_id,
                        )),
                    )
                    .await
                    .is_ok()
                    {
                        cancelled_jobs.push(task_id.to_owned());
                    }
                }
            }
            if let Some(execution) = routes.task_execution().cloned() {
                let cid = conv_id.to_owned();
                let _ = crate::spawn_blocking(move || {
                    execution.abort_conversation_before(owner_id, &cid, stop_at)
                })
                .await;
            }
            (
                json!({
                    "action": action.as_str(),
                    "conv_id": conv_id,
                    "cancelled_jobs": cancelled_jobs,
                    "idempotent_replay": false,
                }),
                None,
            )
        }
        InterventionAction::FollowUp | InterventionAction::Steer => {
            let Some(instruction) = text_arg else {
                return v4_bad_request(
                    method,
                    &format!("action `{}` requires `message`", action.as_str()),
                    path,
                    request_id,
                );
            };
            let cfg = build_http_turn_config(&target_doc, explicit_model, Some(&parsed));
            match enqueue_or_steer_http(
                &store,
                owner_id,
                conv_id,
                &instruction,
                cfg,
                action == InterventionAction::Steer,
                &cmd_id,
            )
            .await
            {
                Ok(res) => (
                    json!({
                        "action": action.as_str(),
                        "conv_id": conv_id,
                        "delivery": res["delivery"],
                        "turn_id": res["turn_id"],
                        "attempt_id": res["attempt_id"],
                        "queue_id": res["queue_id"],
                        "idempotent_replay": false,
                    }),
                    None,
                ),
                Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
            }
        }
        InterventionAction::Resume => {
            let jobs = list_active_jobs(&store, owner_id, Some(conv_id)).await;
            let now_ms = now_u64();
            if jobs.iter().any(|j| !is_job_expired(j, now_ms)) {
                (
                    json!({
                        "action": "resume",
                        "conv_id": conv_id,
                        "status": "already_running",
                        "attempt_id": jobs.iter().find_map(job_attempt_id),
                        "idempotent_replay": false,
                    }),
                    None,
                )
            } else {
                let mut rec_p = Map::new();
                rec_p.insert("user_id".into(), json!(owner_id));
                rec_p.insert("max_rows".into(), json!(8));
                rec_p.insert("created_before_ms".into(), json!(now_ms.saturating_add(1)));
                rec_p.insert("exclude_task_ids".into(), json!([]));
                let _ = port_command_async(
                    &store,
                    "turn.recover",
                    rec_p,
                    Some(sup_derived_command_id(
                        "sup-recover",
                        owner_id,
                        &cmd_id,
                        "recover",
                    )),
                )
                .await;
                let cfg = build_http_turn_config(&target_doc, explicit_model, Some(&parsed));
                if let Some(resumed) = if text_arg.is_none() {
                    try_resume_failed_turn_in_place_http(
                        &store,
                        owner_id,
                        conv_id,
                        &target_doc,
                        &cfg,
                        &cmd_id,
                    )
                    .await
                } else {
                    None
                } {
                    (resumed, None)
                } else {
                    let prompt = text_arg.unwrap_or_else(|| {
                        format!(
                            "[Supervisor Resume]\nReason: {reason}\nContinue from where this conversation left off and complete the remaining work."
                        )
                    });
                    match enqueue_or_steer_http(
                        &store, owner_id, conv_id, &prompt, cfg, false, &cmd_id,
                    )
                    .await
                    {
                        Ok(res) => (
                            json!({
                                "action": "resume",
                                "conv_id": conv_id,
                                "status": "resumed",
                                "delivery": res["delivery"],
                                "turn_id": res["turn_id"],
                                "attempt_id": res["attempt_id"],
                                "queue_id": res["queue_id"],
                                "idempotent_replay": false,
                            }),
                            None,
                        ),
                        Err(err) => {
                            return v4_storage_problem(method, &err, path, request_id, false)
                        }
                    }
                }
            }
        }
        InterventionAction::Answer => {
            let Some(answer_text) = text_arg else {
                return v4_bad_request(
                    method,
                    "action `answer` requires `message` (or `response`)",
                    path,
                    request_id,
                );
            };
            let explicit_gid = parsed
                .get("guidance_id")
                .or_else(|| parsed.get("guidanceId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            let turns = read_turns(&store, owner_id, conv_id).await;
            let mut questions = Vec::new();
            let mut seen = HashSet::new();
            for turn in turns.iter().rev() {
                for q in extract_turn_pending_questions(turn) {
                    if seen.insert(q.guidance_id.clone()) {
                        questions.push(q);
                    }
                }
            }
            let decision_rows = collect_decision_questions(&store, owner_id)
                .await
                .remove(conv_id)
                .unwrap_or_default();
            for (q, _, _, _) in &decision_rows {
                if seen.insert(q.guidance_id.clone()) {
                    questions.push(q.clone());
                }
            }
            let ended_awaiting_human = turns.last().is_some_and(turn_ended_awaiting_human);

            let selected: Option<PendingQuestion> = if let Some(ref gid) = explicit_gid {
                questions
                    .iter()
                    .find(|q| q.guidance_id == *gid)
                    .cloned()
                    .or_else(|| {
                        Some(PendingQuestion {
                            guidance_id: gid.clone(),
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
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    ERR_AMBIGUOUS_PENDING_QUESTION,
                    "Multiple pending questions are open; pass `guidance_id` explicitly.",
                    path,
                    request_id,
                );
            } else if ended_awaiting_human {
                None
            } else {
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    ERR_NO_PENDING_QUESTION,
                    "Conversation has no pending question to answer.",
                    path,
                    request_id,
                );
            };

            if let Some(q) = selected {
                if q.source == "decision_question" {
                    if let Some((_, key, mut rec, version)) = decision_rows
                        .into_iter()
                        .find(|(dq, _, _, _)| dq.guidance_id == q.guidance_id)
                    {
                        rec["status"] = json!("answered");
                        rec["response"] = json!(answer_text);
                        rec["answeredByConvId"] = json!(caller_conv_id);
                        rec["answeredReason"] = json!(reason);
                        rec["answeredAtMs"] = json!(now_u64());
                        if let Err(err) = store_record_put(
                            &store,
                            owner_id,
                            QUESTIONS_NAMESPACE,
                            &key,
                            rec,
                            version,
                            sup_derived_command_id("sup-decision", owner_id, &cmd_id, "decision"),
                        )
                        .await
                        {
                            return v4_storage_problem(method, &err, path, request_id, false);
                        }
                    }
                    let cfg = build_http_turn_config(&target_doc, explicit_model, Some(&parsed));
                    let wake_text = format!(
                        "[Decision Answer for {}]\nQuestion: {}\nAnswer: {answer_text}\nReason: {reason}",
                        q.guidance_id, q.question
                    );
                    let wake_cmd = sup_derived_command_id("sup-wake", owner_id, &cmd_id, "wake");
                    let delivery = match enqueue_or_steer_http(
                        &store, owner_id, conv_id, &wake_text, cfg, true, &wake_cmd,
                    )
                    .await
                    {
                        Ok(d) => d,
                        Err(err) => {
                            return v4_storage_problem(method, &err, path, request_id, false)
                        }
                    };
                    (
                        json!({
                            "action": "answer",
                            "conv_id": conv_id,
                            "guidance_id": q.guidance_id,
                            "source": "decision_question",
                            "delivery": delivery["delivery"],
                            "resumed": true,
                            "idempotent_replay": false,
                        }),
                        Some(q.guidance_id),
                    )
                } else {
                    // Turn gate (`ask_human` / `ask_user_question` / `request_approval`):
                    // 1. Try waking the live execution host (in-process OR resident `tofu-engine`).
                    let live_answered = if let Some(execution) = routes.task_execution().cloned() {
                        let gid = q.guidance_id.clone();
                        let reply = answer_text.clone();
                        matches!(
                            crate::spawn_blocking(move || {
                                execution.answer_human_guidance(owner_id, &gid, &reply)
                            })
                            .await,
                            Ok(Ok(_))
                        )
                    } else {
                        false
                    };

                    if live_answered {
                        (
                            json!({
                                "action": "answer",
                                "conv_id": conv_id,
                                "guidance_id": q.guidance_id,
                                "source": "turn_gate",
                                "delivery": "live_gate",
                                "resumed": true,
                                "idempotent_replay": false,
                            }),
                            Some(q.guidance_id),
                        )
                    } else {
                        // 2. Detached/post-restart fallback: commit durable answer & wake conversation.
                        if let Some(turn_id) = q.turn_id.as_deref().filter(|s| !s.is_empty()) {
                            let mut proj_p = Map::new();
                            proj_p.insert("user_id".into(), json!(owner_id));
                            proj_p.insert("conversation_id".into(), json!(conv_id));
                            proj_p.insert("turn_id".into(), json!(turn_id));
                            proj_p.insert("expected_projection_revision".into(), json!(0));
                            let proj_cmd =
                                sup_derived_command_id("sup-proj", owner_id, &cmd_id, "proj");
                            proj_p.insert(
                                "human_guidance_answer".into(),
                                json!({
                                    "guidanceId": q.guidance_id,
                                    "response": answer_text,
                                    "commandId": proj_cmd,
                                }),
                            );
                            let _ = port_command_async(
                                &store,
                                "turn.projection.update",
                                proj_p,
                                Some(proj_cmd),
                            )
                            .await;
                        }
                        let cfg =
                            build_http_turn_config(&target_doc, explicit_model, Some(&parsed));
                        let wake_text = format!(
                            "[Answer to pending question {}]\n{answer_text}",
                            q.guidance_id
                        );
                        let wake_cmd =
                            sup_derived_command_id("sup-wake", owner_id, &cmd_id, "wake");
                        let delivery = match enqueue_or_steer_http(
                            &store, owner_id, conv_id, &wake_text, cfg, true, &wake_cmd,
                        )
                        .await
                        {
                            Ok(d) => d,
                            Err(err) => {
                                return v4_storage_problem(method, &err, path, request_id, false)
                            }
                        };
                        (
                            json!({
                                "action": "answer",
                                "conv_id": conv_id,
                                "guidance_id": q.guidance_id,
                                "source": "turn_gate",
                                "delivery": delivery["delivery"],
                                "resumed": true,
                                "idempotent_replay": false,
                            }),
                            Some(q.guidance_id),
                        )
                    }
                }
            } else {
                let cfg = build_http_turn_config(&target_doc, explicit_model, Some(&parsed));
                let reply_cmd = sup_derived_command_id("sup-reply", owner_id, &cmd_id, "reply");
                let delivery = match enqueue_or_steer_http(
                    &store,
                    owner_id,
                    conv_id,
                    &answer_text,
                    cfg,
                    false,
                    &reply_cmd,
                )
                .await
                {
                    Ok(d) => d,
                    Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
                };
                (
                    json!({
                        "action": "answer",
                        "conv_id": conv_id,
                        "guidance_id": Value::Null,
                        "source": "awaiting_human_turn",
                        "delivery": delivery["delivery"],
                        "resumed": true,
                        "idempotent_replay": false,
                    }),
                    None,
                )
            }
        }
    };

    if let Some(ref caller) = caller_conv_id {
        write_edge(&store, owner_id, caller, conv_id, "intervene").await;
    }
    let audit_id = write_audit(
        &store,
        owner_id,
        caller_conv_id.as_deref(),
        conv_id,
        action.as_str(),
        &reason,
        idempotency_key.as_deref(),
        resolved_gid.as_deref(),
        "ok",
        json!({"delivery": receipt.get("delivery"), "status": receipt.get("status")}),
    )
    .await;
    receipt["audit_id"] = json!(audit_id);
    write_idem_receipt(
        &store,
        owner_id,
        &idem_scope,
        idempotency_key.as_deref(),
        receipt.clone(),
    )
    .await;
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    if let Some(hub) = routes.push_hub() {
        let frame = json!({
            "type": "conversation.supervision.intervened",
            "convId": conv_id,
            "action": action.as_str(),
            "userId": owner_id,
            "channel": "notify",
            "taskId": PUSH_SUPERVISION_TASK_ID,
        });
        if let Ok(text) = serde_json::to_string(&frame) {
            hub.deliver(
                "notify",
                PUSH_SUPERVISION_TASK_ID,
                &owner_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }
    v4_json_response(method, StatusCode::OK, &receipt, request_id)
}

// ── 5a. GET / POST / DELETE /api/v4/conversations/watches ───────────────────

pub(super) async fn handle_list_watches(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let subscriber_filter =
        query_param(query, "subscriber_conv_id").filter(|s| !s.trim().is_empty());
    let store = routes.store_arc();
    let rows =
        store_record_list_all(&store, owner_id, WATCH_NAMESPACE, &format!("{owner_id}:")).await;
    let watches: Vec<Value> = rows
        .into_iter()
        .filter_map(|row| {
            let v = row.get("value")?.clone();
            if v.get("active").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            if let Some(ref sub) = subscriber_filter {
                if v.get("subscriberConvId").and_then(Value::as_str) != Some(sub.as_str()) {
                    return None;
                }
            }
            Some(v)
        })
        .collect();
    let data = json!({
        "count": watches.len(),
        "watches": watches,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

pub(super) async fn handle_create_watch(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = owner_u64(owner_id) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "subscriber_conv_id",
            "subscriberConvId",
            "conv_ids",
            "convIds",
            "targets",
            "events",
            "once",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let subscriber_conv_id = parsed
        .get("subscriber_conv_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if subscriber_conv_id.is_empty() {
        return v4_bad_request(method, "subscriber_conv_id is required", path, request_id);
    }
    let raw_targets: Vec<String> = parsed
        .get("conv_ids")
        .or_else(|| parsed.get("targets"))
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
    let raw_events: Option<Vec<String>> =
        parsed.get("events").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let events = match parse_watch_events(raw_events.as_deref()) {
        Ok(ev) => ev,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let once = parsed.get("once").and_then(Value::as_bool).unwrap_or(false);
    let store = routes.store_arc();

    for target in &targets {
        if let Err(guard_err) = check_dag_guard(&store, owner_id, subscriber_conv_id, target).await
        {
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                guard_err.code(),
                &guard_err.message(),
                path,
                request_id,
            );
        }
    }

    let now_ms = now_u64();
    let watch_id = short_id(
        "cw",
        &format!("{owner_id}:{subscriber_conv_id}:{request_id}:{now_ms}"),
    );
    let explicit_ids = if targets.iter().any(|t| t == WATCH_WILDCARD) {
        Vec::new()
    } else {
        targets.clone()
    };
    let mut current_matches = Vec::new();
    let mut seeded_sigs = Map::new();
    if let Ok(snap) = build_snapshot_data(
        &store,
        Some(routes),
        owner_id,
        Some(subscriber_conv_id),
        None,
        &BTreeSet::new(),
        &explicit_ids,
        None,
        false,
        DEFAULT_SNAPSHOT_LIMIT,
    )
    .await
    {
        if let Some(convs) = snap["conversations"].as_array() {
            let wildcard = targets.iter().any(|t| t == WATCH_WILDCARD);
            for c in convs {
                let cid = c["conv_id"].as_str().unwrap_or("");
                if cid.is_empty() || cid == subscriber_conv_id {
                    continue;
                }
                let rs = c["run_state"]
                    .as_str()
                    .and_then(RunState::parse)
                    .unwrap_or(RunState::Idle);
                if let Some(ev) = WatchEvent::from_run_state(rs) {
                    if events.contains(&ev) {
                        if !wildcard || ev != WatchEvent::Completed {
                            current_matches.push(json!({
                                "conv_id": cid,
                                "title": c["title"],
                                "event": ev.as_str(),
                                "run_state": rs.as_str(),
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
    let watch = json!({
        "watchId": watch_id,
        "owner": owner,
        "subscriberConvId": subscriber_conv_id,
        "subscriberRole": "http_owner",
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
    if let Err(err) = store_record_put(
        &store,
        owner_id,
        WATCH_NAMESPACE,
        &key,
        watch.clone(),
        None,
        format!("cw-sub:{watch_id}"),
    )
    .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "watch_id": watch_id,
            "watch": watch,
            "current_matches": current_matches,
        }),
        request_id,
    )
}

pub(super) async fn handle_delete_watch(
    routes: &NativeRoutes,
    watch_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner) = owner_u64(owner_id) else {
        return v4_unauthorized(method, path, request_id);
    };
    let store = routes.store_arc();
    let key = watch_record_key(owner, watch_id);
    if store_record_get(&store, owner_id, WATCH_NAMESPACE, &key)
        .await
        .is_none()
    {
        return v4_not_found(method, "watch_not_found", path, request_id);
    }
    if let Err(err) = store_record_delete(
        &store,
        owner_id,
        WATCH_NAMESPACE,
        &key,
        sup_watch_delete_command_id(owner_id, watch_id),
    )
    .await
    {
        return v4_storage_problem(method, &err, path, request_id, false);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"watch_id": watch_id, "deleted": true}),
        request_id,
    )
}

// ── 5b. GET /api/v4/conversations/watch-events (Event-driven SSE stream) ────

pub(super) async fn handle_watch_events_sse(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let conv_ids: Vec<String> = query_param(query, "conv_ids")
        .map(|csv| {
            csv.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && s != WATCH_WILDCARD)
                .collect()
        })
        .unwrap_or_default();
    let raw_events: Option<Vec<String>> = query_param(query, "events").map(|csv| {
        csv.split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let events = match parse_watch_events(raw_events.as_deref()) {
        Ok(ev) => ev,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let once = query_param_bool(query, "once", false);

    if *method == Method::HEAD {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(
            CONTENT_TYPE,
            http::header::HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        response.headers_mut().insert(
            CACHE_CONTROL,
            http::header::HeaderValue::from_static("no-cache"),
        );
        response.headers_mut().insert(
            http::header::HeaderName::from_static("x-accel-buffering"),
            http::header::HeaderValue::from_static("no"),
        );
        if let Ok(val) = http::header::HeaderValue::from_str(request_id) {
            response
                .headers_mut()
                .insert(http::header::HeaderName::from_static("x-request-id"), val);
        }
        return response;
    }

    let (tx, rx) = mpsc::channel::<Bytes>(32);
    let store = routes.store_arc();
    let mut shutdown_rx = routes.subscribe_shutdown();
    crate::spawn_task(async move {
        let guard = WatchStreamGuard::register();
        let mut seen_sigs: HashMap<String, String> = HashMap::new();
        let empty_states = BTreeSet::new();

        // Emit initial ready frame + immediate catch-up for already-blocked/matching targets.
        if let Ok(initial) = build_snapshot_data(
            &store,
            None,
            owner_id,
            None,
            None,
            &empty_states,
            &conv_ids,
            None,
            false,
            DEFAULT_SNAPSHOT_LIMIT,
        )
        .await
        {
            let ready_line = format!(
                "event: ready\ndata: {}\n\n",
                json!({
                    "type": "ready",
                    "owner_id": owner_id,
                    "snapshot_sig": initial["snapshot_sig"],
                    "counts": initial["counts"],
                })
            );
            if tx.send(Bytes::from(ready_line)).await.is_err() {
                return;
            }
            let wildcard = conv_ids.is_empty();
            if let Some(convs) = initial["conversations"].as_array() {
                for c in convs {
                    let cid = c["conv_id"].as_str().unwrap_or("");
                    let sig = c["state_sig"].as_str().unwrap_or("");
                    if cid.is_empty() {
                        continue;
                    }
                    seen_sigs.insert(cid.to_owned(), sig.to_owned());
                    let rs = c["run_state"]
                        .as_str()
                        .and_then(RunState::parse)
                        .unwrap_or(RunState::Idle);
                    if let Some(ev) = WatchEvent::from_run_state(rs) {
                        if events.contains(&ev) && (!wildcard || ev != WatchEvent::Completed) {
                            let frame = format!(
                                "event: transition\ndata: {}\n\n",
                                json!({
                                    "type": "transition",
                                    "event": ev.as_str(),
                                    "catch_up": true,
                                    "conversation": c,
                                })
                            );
                            if tx.send(Bytes::from(frame)).await.is_err() {
                                return;
                            }
                            if once {
                                return;
                            }
                        }
                    }
                }
            }
        }

        let heartbeat = Duration::from_secs(15);
        loop {
            if tx.is_closed() || *shutdown_rx.borrow() {
                break;
            }
            let notified = guard.notify.notified();
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = notified => {
                    let Ok(snap) = build_snapshot_data(
                        &store,
                        None,
                        owner_id,
                        None,
                        None,
                        &empty_states,
                        &conv_ids,
                        None,
                        false,
                        DEFAULT_SNAPSHOT_LIMIT,
                    ).await else {
                        continue;
                    };
                    if let Some(convs) = snap["conversations"].as_array() {
                        for c in convs {
                            let cid = c["conv_id"].as_str().unwrap_or("");
                            let sig = c["state_sig"].as_str().unwrap_or("");
                            if cid.is_empty() {
                                continue;
                            }
                            if seen_sigs.get(cid).map(String::as_str) == Some(sig) {
                                continue;
                            }
                            seen_sigs.insert(cid.to_owned(), sig.to_owned());
                            let rs = c["run_state"]
                                .as_str()
                                .and_then(RunState::parse)
                                .unwrap_or(RunState::Idle);
                            if let Some(ev) = WatchEvent::from_run_state(rs) {
                                if events.contains(&ev) {
                                    let frame = format!(
                                        "event: transition\ndata: {}\n\n",
                                        json!({
                                            "type": "transition",
                                            "event": ev.as_str(),
                                            "catch_up": false,
                                            "conversation": c,
                                        })
                                    );
                                    if tx.send(Bytes::from(frame)).await.is_err() {
                                        return;
                                    }
                                    if once {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(heartbeat) => {
                    if tx.send(Bytes::from_static(b": heartbeat\n\n")).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    sse_channel_response(rx, request_id, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct BoundedFallbackStore {
        turn_list_calls: AtomicUsize,
        page_calls: AtomicUsize,
    }

    impl ApiStoragePort for BoundedFallbackStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "turn.sync.snapshot" => Err(RouteStorageError::new(
                    "database_resource_exhausted",
                    "turn list exceeds its bounded streamed payload",
                    false,
                    None,
                    Some("turn.sync.snapshot".to_owned()),
                )),
                "turn.sync.page" => {
                    self.page_calls.fetch_add(1, Ordering::SeqCst);
                    let seq = payload
                        .get("sync_sequence")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if seq == 0 {
                        Ok(json!({ "stale": true, "syncSequence": 77 }))
                    } else {
                        assert_eq!(seq, 77);
                        assert_eq!(payload.get("lane_id").and_then(Value::as_str), Some("main"));
                        Ok(json!({
                            "turns": [{
                                "turnId": "t-77",
                                "actor": "assistant",
                                "kind": "reply",
                                "status": "completed",
                                "projection": { "role": "assistant", "content": "bounded tail ok" }
                            }],
                            "totalTurns": 412,
                            "syncSequence": 77,
                            "hasMore": true,
                        }))
                    }
                }
                "turn.list" => {
                    self.turn_list_calls.fetch_add(1, Ordering::SeqCst);
                    panic!("unbounded turn.list must never be called after snapshot resource exhaustion");
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _idempotency_key: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn read_tail_turns_uses_bounded_sync_page_handshake_and_skips_unbounded_turn_list() {
        let store = Arc::new(BoundedFallbackStore {
            turn_list_calls: AtomicUsize::new(0),
            page_calls: AtomicUsize::new(0),
        });
        let port: Arc<dyn ApiStoragePort> = store.clone();
        let (turns, total) = read_tail_turns(&port, 1, "coordinator-huge", 4).await;
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["turnId"], "t-77");
        assert_eq!(total, Some(412));
        assert_eq!(store.page_calls.load(Ordering::SeqCst), 2);
        assert_eq!(store.turn_list_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn build_http_turn_config_preserves_persisted_headless_settings_for_intervene() {
        let doc = json!({
            "convId": "conv-headless-1",
            "settings": {
                "model": "deepseek-v4.1-flash",
                "projectPath": "/tmp/ws",
                "toolProfile": "minimal",
                "presentationSurface": "headless",
                "systemPrompt": "Strict benchmark instructions",
                "systemPromptMode": "append",
                "disabledTools": ["web_search", "browser_open"],
                "reasoningEffort": "low",
                "thinkingDepth": "low",
                "maxTokens": 16384,
                "temperature": 0.2,
                "contextWindow": 131072,
                "memoryEnabled": false,
                "humanGuidanceEnabled": false
            }
        });
        let cfg = build_http_turn_config(&doc, None, None);
        assert_eq!(cfg.get("model"), Some(&json!("deepseek-v4.1-flash")));
        assert_eq!(cfg.get("projectPath"), Some(&json!("/tmp/ws")));
        assert_eq!(cfg.get("workspace"), Some(&json!("/tmp/ws")));
        assert_eq!(cfg.get("toolProfile"), Some(&json!("minimal")));
        assert_eq!(cfg.get("presentationSurface"), Some(&json!("headless")));
        assert_eq!(
            cfg.get("systemPrompt"),
            Some(&json!("Strict benchmark instructions"))
        );
        assert_eq!(cfg.get("systemPromptMode"), Some(&json!("append")));
        assert_eq!(
            cfg.get("disabledTools"),
            Some(&json!(["web_search", "browser_open"]))
        );
        assert_eq!(cfg.get("reasoningEffort"), Some(&json!("low")));
        assert_eq!(cfg.get("thinkingDepth"), Some(&json!("low")));
        assert_eq!(cfg.get("maxTokens"), Some(&json!(16384)));
        assert_eq!(cfg.get("temperature"), Some(&json!(0.2)));
        assert_eq!(cfg.get("contextWindow"), Some(&json!(131072)));
        assert_eq!(cfg.get("memoryEnabled"), Some(&json!(false)));
        assert_eq!(cfg.get("humanGuidanceEnabled"), Some(&json!(false)));
    }

    #[tokio::test]
    async fn handle_create_conversation_unifies_headless_defaults_and_forwards_config() {
        use std::sync::Mutex;

        struct CaptureStore {
            commands: Mutex<Vec<(String, Map<String, Value>)>>,
        }
        impl ApiStoragePort for CaptureStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _idempotency_key: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.commands
                    .lock()
                    .unwrap()
                    .push((operation.to_owned(), payload.clone()));
                Ok(json!({
                    "turn": { "turnId": "turn-1" },
                    "attempt": { "attemptId": "att-1" }
                }))
            }
        }

        let store = Arc::new(CaptureStore {
            commands: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let principal = AuthContext {
            key_id: "k-headless".into(),
            name: "headless-test".into(),
            scopes: ["conversations".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let body = serde_json::to_vec(&json!({
            "title": "tb41-arm-b-unified",
            "project_path": "/tmp/ws",
            "model": "deepseek-v4.1-flash",
            "reasoning_effort": "low",
            "initial_message": "Fix the bug"
        }))
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let resp = handle_create_conversation(
            &routes,
            &Method::POST,
            "/api/v4/conversations",
            &headers,
            &body,
            Some(&principal),
            "req-headless-1",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let cmds = store.commands.lock().unwrap();
        let (_, create_pair) = cmds
            .iter()
            .find(|(op, _)| op == "turn.create_pair")
            .expect("must dispatch turn.create_pair");
        let turn_cfg = create_pair["config"].as_object().expect("turn config");
        assert_eq!(turn_cfg.get("model"), Some(&json!("deepseek-v4.1-flash")));
        assert_eq!(turn_cfg.get("workspace"), Some(&json!("/tmp/ws")));
        assert_eq!(turn_cfg.get("toolProfile"), Some(&json!("minimal")));
        assert_eq!(
            turn_cfg.get("presentationSurface"),
            Some(&json!("headless"))
        );
        assert_eq!(turn_cfg.get("maxTokens"), Some(&json!(16384)));
        assert_eq!(turn_cfg.get("reasoningEffort"), Some(&json!("low")));
        assert_eq!(turn_cfg.get("humanGuidanceEnabled"), Some(&json!(false)));
        assert_eq!(turn_cfg.get("memoryEnabled"), Some(&json!(false)));

        let persisted = create_pair
            .get("conversation_defaults")
            .and_then(|d| d.get("settings"))
            .and_then(Value::as_object)
            .expect("persisted settings");
        assert_eq!(persisted.get("toolProfile"), Some(&json!("minimal")));
        assert_eq!(persisted.get("maxTokens"), Some(&json!(16384)));
        assert_eq!(persisted.get("reasoningEffort"), Some(&json!("low")));
    }

    fn assert_bounded_clean_cmd_id(id: &str, label: &str) {
        assert!(
            id.len() <= crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES,
            "{label}: len {} exceeds 200 ({id:?})",
            id.len()
        );
        assert!(
            !id.bytes().any(|b| b.is_ascii_control()),
            "{label}: contains ASCII control byte ({id:?})"
        );
    }

    #[test]
    fn supervision_command_ids_preserve_short_and_bound_overflow_or_control() {
        // Short ASCII candidates preserved verbatim.
        assert_eq!(
            sup_edge_command_id(7, "create", "s1", "t1"),
            "sup-edge:create:s1:t1"
        );
        assert_eq!(
            sup_idem_command_id(7, "create", "k1", "7:idem:create:k1"),
            "sup-idem:7:idem:create:k1"
        );
        assert_eq!(sup_create_command_id(7, "k1"), "sup-create:7:k1");
        assert_eq!(
            sup_intervene_command_id(7, "c1", "steer", "k1"),
            "sup-int:c1:steer:k1"
        );
        assert_eq!(
            sup_derived_command_id("sup-steer", 7, "base-1", "steer"),
            "base-1:steer"
        );
        assert_eq!(
            sup_derived_command_id("sup-queue", 7, "base-1", "queue"),
            "base-1:queue"
        );
        assert_eq!(
            sup_derived_command_id("sup-task", 7, "base-1", "task-1"),
            "base-1:task-1"
        );
        assert_eq!(
            sup_derived_command_id("sup-recover", 7, "base-1", "recover"),
            "base-1:recover"
        );
        assert_eq!(
            sup_derived_command_id("sup-decision", 7, "base-1", "decision"),
            "base-1:decision"
        );
        assert_eq!(
            sup_derived_command_id("sup-proj", 7, "base-1", "proj"),
            "base-1:proj"
        );
        assert_eq!(
            sup_derived_command_id("sup-wake", 7, "base-1", "wake"),
            "base-1:wake"
        );
        assert_eq!(
            sup_derived_command_id("sup-reply", 7, "base-1", "reply"),
            "base-1:reply"
        );
        assert_eq!(sup_watch_delete_command_id(7, "cw-abc"), "cw-del:cw-abc");

        // Oversized ASCII and multi-byte UTF-8 inputs are deterministically bounded and owner-scoped.
        let long_ascii = "a".repeat(220);
        let long_utf8 = "监".repeat(80);
        for (tag, val) in [("ascii", long_ascii.as_str()), ("utf8", long_utf8.as_str())] {
            let e7 = sup_edge_command_id(7, "create", val, "t1");
            assert_eq!(e7, sup_edge_command_id(7, "create", val, "t1"));
            assert_ne!(e7, sup_edge_command_id(8, "create", val, "t1"));
            assert_bounded_clean_cmd_id(&e7, tag);

            let key7 = format!("7:idem:create:{val}");
            let key8 = format!("8:idem:create:{val}");
            let i7 = sup_idem_command_id(7, "create", val, &key7);
            assert_eq!(i7, sup_idem_command_id(7, "create", val, &key7));
            assert_ne!(i7, sup_idem_command_id(8, "create", val, &key8));
            assert_bounded_clean_cmd_id(&i7, tag);

            let c7 = sup_create_command_id(7, val);
            assert_eq!(c7, sup_create_command_id(7, val));
            assert_ne!(c7, sup_create_command_id(8, val));
            assert_bounded_clean_cmd_id(&c7, tag);

            let int7 = sup_intervene_command_id(7, val, "steer", "k1");
            assert_eq!(int7, sup_intervene_command_id(7, val, "steer", "k1"));
            assert_ne!(int7, sup_intervene_command_id(8, val, "steer", "k1"));
            assert_bounded_clean_cmd_id(&int7, tag);

            let w7 = sup_watch_delete_command_id(7, val);
            assert_eq!(w7, sup_watch_delete_command_id(7, val));
            assert_ne!(w7, sup_watch_delete_command_id(8, val));
            assert_bounded_clean_cmd_id(&w7, tag);
        }

        // Control bytes trigger hashed fallback even when short.
        for bad in ["bad\r1", "bad\n1", "bad\x001"] {
            assert_bounded_clean_cmd_id(&sup_edge_command_id(7, "create", bad, "t1"), "edge-ctrl");
            let key = format!("7:idem:create:{bad}");
            assert_bounded_clean_cmd_id(&sup_idem_command_id(7, "create", bad, &key), "idem-ctrl");
            assert_bounded_clean_cmd_id(&sup_create_command_id(7, bad), "create-ctrl");
            assert_bounded_clean_cmd_id(
                &sup_intervene_command_id(7, "c1", "steer", bad),
                "int-ctrl",
            );
            assert_bounded_clean_cmd_id(
                &sup_derived_command_id("sup-steer", 7, bad, "steer"),
                "derived-ctrl",
            );
            assert_bounded_clean_cmd_id(
                &sup_derived_command_id("sup-task", 7, "base", bad),
                "task-ctrl",
            );
            assert_bounded_clean_cmd_id(&sup_watch_delete_command_id(7, bad), "watch-ctrl");
        }

        // Near-200-byte base cmd_id: all derived suffixes stay bounded and pairwise distinct.
        let near_limit = "x".repeat(crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES - 1);
        let derived = [
            sup_derived_command_id("sup-steer", 7, &near_limit, "steer"),
            sup_derived_command_id("sup-queue", 7, &near_limit, "queue"),
            sup_derived_command_id("sup-task", 7, &near_limit, "task-1"),
            sup_derived_command_id("sup-task", 7, &near_limit, "steer"),
            sup_derived_command_id("sup-recover", 7, &near_limit, "recover"),
            sup_derived_command_id("sup-decision", 7, &near_limit, "decision"),
            sup_derived_command_id("sup-proj", 7, &near_limit, "proj"),
            sup_derived_command_id("sup-wake", 7, &near_limit, "wake"),
            sup_derived_command_id("sup-reply", 7, &near_limit, "reply"),
        ];
        let unique: HashSet<&str> = derived.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), derived.len(), "derived IDs must not collide");
        for id in &derived {
            assert_bounded_clean_cmd_id(id, "derived-near-limit");
        }
        assert_ne!(
            sup_derived_command_id("sup-steer", 7, &near_limit, "steer"),
            sup_derived_command_id("sup-steer", 8, &near_limit, "steer")
        );
    }

    struct LegacyTailStore {
        conv_gets: Mutex<Vec<Map<String, Value>>>,
    }

    impl ApiStoragePort for LegacyTailStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => {
                    self.conv_gets.lock().unwrap().push(payload.clone());
                    let metadata = json!({
                        "id": "conv-legacy", "title": "Legacy", "msg_count": 3, "rev": 1,
                        "created_at": 1, "updated_at": 2, "settings": {},
                    });
                    if payload.get("derive_messages") == Some(&json!(true)) {
                        let window = payload
                            .get("message_window")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        assert!(
                            window > 0,
                            "unbounded derived conversation.get: {payload:?}"
                        );
                        if window > 2 {
                            return Err(RouteStorageError::new(
                                "database_resource_exhausted",
                                "turn list exceeds its bounded streamed payload",
                                false,
                                None,
                                Some("conversation.get".to_owned()),
                            ));
                        }
                        let messages: Vec<Value> = (3 - window..3)
                            .map(|i| {
                                json!({
                                    "role": "user",
                                    "_msgId": format!("m-{i}"),
                                    "content": format!("msg-{i}"),
                                    "timestamp": i,
                                })
                            })
                            .collect();
                        Ok(json!({
                            "metadata": metadata,
                            "messages": messages,
                            "message_page": {"total_count": 3, "start": 3 - window, "end": 3},
                        }))
                    } else {
                        assert_eq!(
                            payload.get("derive_messages"),
                            Some(&json!(false)),
                            "metadata conversation.get: {payload:?}"
                        );
                        Ok(json!({"metadata": metadata, "messages": []}))
                    }
                }
                "turn.sync.snapshot" => Ok(json!({
                    "turns": [],
                    "turnWindow": {"laneId": "main", "totalTurns": 0, "hasMore": false},
                })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _idempotency_key: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn supervision_handlers_align_and_bound_reused_command_ids() {
        struct CmdRecordStore {
            busy_turn_create: bool,
            commands: Mutex<Vec<(String, Map<String, Value>, Option<String>)>>,
        }
        impl ApiStoragePort for CmdRecordStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "worker_job.active.list" => Ok(json!([{
                        "conversationId": "conv-1",
                        "taskId": "task-1",
                        "attemptId": "att-1",
                        "status": "running",
                    }])),
                    "conversation.get" => Ok(json!({"conv_id": "conv-1", "settings": {}})),
                    "turn.sync.snapshot" => {
                        Ok(json!({"turns": [{"turnId": "turn-1", "status": "completed"}]}))
                    }
                    "turn.list" => Ok(json!([{"turnId": "turn-1", "status": "completed"}])),
                    "record.get" => Ok(Value::Null),
                    _ => Ok(Value::Null),
                }
            }
            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                idempotency_key: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.commands.lock().unwrap().push((
                    operation.to_owned(),
                    payload.clone(),
                    idempotency_key.map(str::to_owned),
                ));
                if operation == "turn.create_pair" && self.busy_turn_create {
                    return Err(RouteStorageError::new(
                        "turn_in_progress",
                        "lane is busy",
                        false,
                        None,
                        None,
                    ));
                }
                Ok(json!({
                    "turn": { "turnId": "turn-1" },
                    "attempt": { "attemptId": "att-1" }
                }))
            }
        }

        let principal = AuthContext {
            key_id: "k-sup".into(),
            name: "sup-test".into(),
            scopes: ["conversations".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        // 1. handle_create_conversation reuses bounded cmd_id across payload, _msgId, and RPC arg.
        let long_idem = "k".repeat(220);
        let expected_create = sup_create_command_id(7, &long_idem);
        let create_store = Arc::new(CmdRecordStore {
            busy_turn_create: false,
            commands: Mutex::new(Vec::new()),
        });
        let create_routes = NativeRoutes::with_store(create_store.clone());
        let body_with_msg = serde_json::to_vec(&json!({
            "idempotency_key": long_idem,
            "initial_message": "hello",
            "caller_conv_id": "s".repeat(220),
        }))
        .unwrap();
        let resp = handle_create_conversation(
            &create_routes,
            &Method::POST,
            "/api/v4/conversations",
            &headers,
            &body_with_msg,
            Some(&principal),
            "req-1",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        {
            let cmds = create_store.commands.lock().unwrap();
            let (_, payload, cmd_arg) = cmds
                .iter()
                .find(|(op, _, _)| op == "turn.create_pair")
                .expect("turn.create_pair recorded");
            assert_eq!(cmd_arg.as_deref(), Some(expected_create.as_str()));
            assert_eq!(
                payload["command_id"].as_str(),
                Some(expected_create.as_str())
            );
            assert_eq!(
                payload["input_projection"]["_msgId"].as_str(),
                Some(expected_create.as_str())
            );
            for (op, _, arg) in cmds.iter() {
                if let Some(id) = arg.as_deref() {
                    assert_bounded_clean_cmd_id(id, op);
                }
            }
        }

        // Without initial_message, conversation.create reuses the same bounded cmd_id.
        let create_bare_store = Arc::new(CmdRecordStore {
            busy_turn_create: false,
            commands: Mutex::new(Vec::new()),
        });
        let create_bare_routes = NativeRoutes::with_store(create_bare_store.clone());
        let body_bare = serde_json::to_vec(&json!({"idempotency_key": long_idem})).unwrap();
        let resp = handle_create_conversation(
            &create_bare_routes,
            &Method::POST,
            "/api/v4/conversations",
            &headers,
            &body_bare,
            Some(&principal),
            "req-2",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        {
            let cmds = create_bare_store.commands.lock().unwrap();
            let (_, _, cmd_arg) = cmds
                .iter()
                .find(|(op, _, _)| op == "conversation.create")
                .expect("conversation.create recorded");
            assert_eq!(cmd_arg.as_deref(), Some(expected_create.as_str()));
            assert_bounded_clean_cmd_id(&expected_create, "conversation.create");
        }

        // 2. enqueue_or_steer_http aligns steer_p["command_id"] and RPC arg, and bounds queue.
        let near_base = "b".repeat(crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES - 2);
        let busy_store = Arc::new(CmdRecordStore {
            busy_turn_create: true,
            commands: Mutex::new(Vec::new()),
        });
        let busy_port: Arc<dyn ApiStoragePort> = busy_store.clone();
        let _ = enqueue_or_steer_http(&busy_port, 7, "conv-1", "hi", Map::new(), true, &near_base)
            .await
            .unwrap();
        let _ = enqueue_or_steer_http(&busy_port, 7, "conv-1", "hi", Map::new(), false, &near_base)
            .await
            .unwrap();
        {
            let cmds = busy_store.commands.lock().unwrap();
            let (_, steer_payload, steer_arg) = cmds
                .iter()
                .find(|(op, _, _)| op == "turn.steer.commit")
                .expect("turn.steer.commit recorded");
            let steer_id = steer_arg.as_deref().expect("steer command_id");
            assert_bounded_clean_cmd_id(steer_id, "turn.steer.commit");
            assert_eq!(steer_payload["command_id"].as_str(), Some(steer_id));

            let (_, _, queue_arg) = cmds
                .iter()
                .find(|(op, _, _)| op == "queue.enqueue")
                .expect("queue.enqueue recorded");
            let queue_id = queue_arg.as_deref().expect("queue command_id");
            assert_bounded_clean_cmd_id(queue_id, "queue.enqueue");
            assert_ne!(steer_id, queue_id);
        }

        // 3. handle_intervene_conversation answer (detached turn_gate) keeps :proj JSON/RPC equal
        //    and bounds :wake when sup-int cmd_id is near 200 bytes.
        let int_store = Arc::new(CmdRecordStore {
            busy_turn_create: false,
            commands: Mutex::new(Vec::new()),
        });
        let int_routes = NativeRoutes::with_store(int_store.clone());
        let prefix_len = "sup-int:conv-1:answer:".len();
        let near_idem =
            "z".repeat(crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES - prefix_len - 1);
        let answer_body = serde_json::to_vec(&json!({
            "action": "answer",
            "message": "approved",
            "guidance_id": "g-1",
            "idempotency_key": near_idem,
        }))
        .unwrap();
        let resp = handle_intervene_conversation(
            &int_routes,
            "conv-1",
            &Method::POST,
            "/api/v4/conversations/conv-1/intervene",
            &headers,
            &answer_body,
            Some(&principal),
            "req-3",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let cmds = int_store.commands.lock().unwrap();
            let (_, proj_payload, proj_arg) = cmds
                .iter()
                .find(|(op, _, _)| op == "turn.projection.update")
                .expect("turn.projection.update recorded");
            let proj_id = proj_arg.as_deref().expect("proj command_id");
            assert_bounded_clean_cmd_id(proj_id, "turn.projection.update");
            assert_eq!(
                proj_payload["human_guidance_answer"]["commandId"].as_str(),
                Some(proj_id)
            );
            let (_, _, wake_arg) = cmds
                .iter()
                .find(|(op, _, _)| op == "turn.create_pair")
                .expect("wake turn.create_pair recorded");
            let wake_id = wake_arg.as_deref().expect("wake command_id");
            assert_bounded_clean_cmd_id(wake_id, "wake turn.create_pair");
            assert_ne!(proj_id, wake_id);
        }
    }

    #[tokio::test]
    async fn conversation_tail_legacy_messages_use_bounded_window_and_keep_tail() {
        use http_body_util::BodyExt;
        let store = Arc::new(LegacyTailStore {
            conv_gets: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let principal = AuthContext {
            key_id: "k-tail".into(),
            name: "tail-test".into(),
            scopes: ["conversations".to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        };
        let resp = handle_conversation_tail(
            &routes,
            "conv-legacy",
            &Method::GET,
            "/api/v4/conversations/conv-legacy/tail",
            None,
            &HeaderMap::new(),
            Some(&principal),
            "req-legacy-tail",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["total_turns"], json!(3));
        assert_eq!(body["data"]["turns"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"]["turns"][0]["turn_id"], json!("m-2"));
        let windows: Vec<u64> = store
            .conv_gets
            .lock()
            .unwrap()
            .iter()
            .filter_map(|p| p.get("message_window").and_then(Value::as_u64))
            .collect();
        assert_eq!(windows, vec![6, 3, 1]);
    }
}
