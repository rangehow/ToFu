//! Canonical channel inbound delivery, pairing, non-blocking steer/queue Turn
//! admission, outbox enqueue, and pending GitHub event draining (C1–C5, C12, C13).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};

use tofu_channels_router::channels::{
    delivery, model, outbox, platforms, policy, quotes, registry, runtime,
};
use tofu_conversation_sync::command_policy::ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY;
use tofu_conversation_sync::execution_identity::{
    capture_execution_identity, public_execution_fields, CapabilityIssuance, IdentityContract,
};
use tofu_turn_lifecycle::project_domain::{mailbox_binding_key, prepare_submit_message};
use tofu_turn_lifecycle::project_mailbox_write::{self, limit as mailbox_limit, MailboxStore};

use crate::routes::{
    now_millis, random_hex, resolve_realpath_lexical, sha256_hex, ApiStoragePort, NativeRoutes,
    RouteStorageError, RouteStore,
};

use super::{store_get_with, store_put_with, CHANNELS_NAMESPACE};

pub const PAIRED_TEXT: &str =
    "配对完成：以后你在这个私聊里发的消息会交给 Tofu 总负责人处理，其他人的消息只作为参考信息。";

const RECEIPT_STARTED: &str = "收到，总负责人正在处理。";
const RECEIPT_STEERED: &str = "收到，已补充给正在处理中的总负责人。";
const RECEIPT_QUEUED: &str = "收到，已排队，总负责人完成当前任务后会继续处理。";
const SETTLEMENT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const CONVERSATION_TASK_KIND: &str = "conversation_turn";

fn identity_contract() -> &'static IdentityContract {
    static CONTRACT: OnceLock<IdentityContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let source =
            include_str!("../../../../../../contracts/conversation_execution_identity_v1.json");
        IdentityContract::from_value(
            &serde_json::from_str(source).expect("execution identity JSON"),
        )
        .expect("execution identity contract")
    })
}

/// Platform-normalized inbound message ready for canonical C1/C2/C12 ingest.
#[derive(Clone, Debug)]
pub struct InboundMessage {
    pub channel: String,
    pub kind: String,
    pub peer: String,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_kind: String,
    pub message_id: String,
    pub text: String,
    pub title: String,
    pub sent_at_ms: i64,
    pub reply: Value,
    pub mentioned_ids: Vec<String>,
    pub mentions_all: bool,
    pub quote_message_id: String,
    pub quoted: Value,
    pub media: Vec<Value>,
}

impl InboundMessage {
    /// Build from `platforms::wechat_normalize_inbound` output.
    pub fn from_wechat_normalized(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let sender = obj.get("sender").and_then(Value::as_str).unwrap_or("");
        let peer = obj.get("peer").and_then(Value::as_str).unwrap_or("");
        let message_id = obj.get("message_id").and_then(Value::as_str).unwrap_or("");
        if sender.is_empty() || peer.is_empty() || message_id.is_empty() {
            return None;
        }
        let sent_at_ms = obj
            .get("sent_at_s")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000))
            .unwrap_or_else(now_millis);
        Some(Self {
            channel: "wechat".to_owned(),
            kind: obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("uid")
                .to_owned(),
            peer: peer.to_owned(),
            sender_id: sender.to_owned(),
            sender_name: obj
                .get("sender_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(sender)
                .to_owned(),
            sender_kind: "user".to_owned(),
            message_id: message_id.to_owned(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            title: "微信".to_owned(),
            sent_at_ms,
            reply: obj.get("reply").cloned().unwrap_or_else(|| json!({})),
            mentioned_ids: Vec::new(),
            mentions_all: false,
            quote_message_id: obj
                .get("quote_message_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            quoted: obj.get("quoted").cloned().unwrap_or(Value::Null),
            media: obj
                .get("media")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        })
    }

    /// Build from `platforms::wecom_normalize` output.
    pub fn from_wecom_normalized(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let sender = obj.get("sender").and_then(Value::as_str).unwrap_or("");
        let peer = obj.get("peer").and_then(Value::as_str).unwrap_or("");
        let message_id = obj.get("message_id").and_then(Value::as_str).unwrap_or("");
        if sender.is_empty() || peer.is_empty() || message_id.is_empty() {
            return None;
        }
        Some(Self {
            channel: "wecom".to_owned(),
            kind: obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("uid")
                .to_owned(),
            peer: peer.to_owned(),
            sender_id: sender.to_owned(),
            sender_name: obj
                .get("sender_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(sender)
                .to_owned(),
            sender_kind: "user".to_owned(),
            message_id: message_id.to_owned(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            title: obj
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(peer)
                .to_owned(),
            sent_at_ms: now_millis(),
            reply: json!({}),
            mentioned_ids: Vec::new(),
            mentions_all: false,
            quote_message_id: String::new(),
            quoted: obj.get("quoted").cloned().unwrap_or(Value::Null),
            media: Vec::new(),
        })
    }

    /// Build from `platforms::qq_normalize` output.
    pub fn from_qq_normalized(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let sender = obj.get("sender").and_then(Value::as_str).unwrap_or("");
        let peer = obj.get("peer").and_then(Value::as_str).unwrap_or("");
        let message_id = obj.get("message_id").and_then(Value::as_str).unwrap_or("");
        if sender.is_empty() || peer.is_empty() || message_id.is_empty() {
            return None;
        }
        let sent_at_ms = obj
            .get("sent_at_s")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000))
            .unwrap_or_else(now_millis);
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("sender_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(peer)
            .to_owned();
        Some(Self {
            channel: "qq".to_owned(),
            kind: obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("uid")
                .to_owned(),
            peer: peer.to_owned(),
            sender_id: sender.to_owned(),
            sender_name: obj
                .get("sender_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(sender)
                .to_owned(),
            sender_kind: "user".to_owned(),
            message_id: message_id.to_owned(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            title,
            sent_at_ms,
            reply: obj.get("reply").cloned().unwrap_or_else(|| json!({})),
            mentioned_ids: Vec::new(),
            mentions_all: false,
            quote_message_id: obj
                .get("quote_message_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            quoted: obj.get("quoted").cloned().unwrap_or(Value::Null),
            media: Vec::new(),
        })
    }

    /// Build from any canonical bot normalizer output (`feishu`, `telegram`, `webhook`, etc.).
    pub fn from_bot_normalized(channel: &str, val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let sender = obj.get("sender").and_then(Value::as_str).unwrap_or("");
        let peer = obj.get("peer").and_then(Value::as_str).unwrap_or("");
        let message_id = obj.get("message_id").and_then(Value::as_str).unwrap_or("");
        if sender.is_empty() || peer.is_empty() || message_id.is_empty() {
            return None;
        }
        let sent_at_ms = obj
            .get("sent_at_ms")
            .and_then(Value::as_i64)
            .or_else(|| {
                obj.get("sent_at_s")
                    .and_then(Value::as_i64)
                    .map(|s| s.saturating_mul(1000))
            })
            .unwrap_or_else(now_millis);
        let sender_name = obj
            .get("sender_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(sender)
            .to_owned();
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(if !sender_name.is_empty() {
                &sender_name
            } else {
                peer
            })
            .to_owned();
        let mentioned_ids = obj
            .get("mentioned_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            channel: channel.to_owned(),
            kind: obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("uid")
                .to_owned(),
            peer: peer.to_owned(),
            sender_id: sender.to_owned(),
            sender_name,
            sender_kind: obj
                .get("sender_kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("user")
                .to_owned(),
            message_id: message_id.to_owned(),
            text: obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            title,
            sent_at_ms,
            reply: obj.get("reply").cloned().unwrap_or_else(|| json!({})),
            mentioned_ids,
            mentions_all: obj
                .get("mentions_all")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            quote_message_id: obj
                .get("quote_message_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            quoted: obj.get("quoted").cloned().unwrap_or(Value::Null),
            media: obj
                .get("media")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmitOutcome {
    Started { turn_id: String, attempt_id: String },
    Steered { turn_id: String },
    Queued { queue_id: String },
}

impl AdmitOutcome {
    pub fn dispatch_label(&self) -> &'static str {
        match self {
            Self::Started { .. } => "started",
            Self::Steered { .. } => "steered",
            Self::Queued { .. } => "queued",
        }
    }
}

#[derive(Clone, Debug)]
pub struct AdmitTurnRequest {
    pub command_id: String,
    pub text: String,
    pub reply_quotes: Vec<String>,
    pub origin: Value,
    pub is_human: bool,
}

#[derive(Clone, Debug)]
pub enum AdmitError {
    ConversationMissing,
    Failed(String),
}

/// Summary of one ingested batch.
#[derive(Clone, Debug, Default)]
pub struct IngestReport {
    pub paired: usize,
    pub recorded: usize,
    pub routed: usize,
    pub duplicates: usize,
    pub ignored: usize,
}

/// Truthful outcome returned by a platform outbound sender to the outbox drainer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// Platform accepted the message.
    Sent {
        external_id: String,
        /// Optional updated `botReply` metadata (e.g. QQ passive reply counter).
        updated_reply: Option<Value>,
    },
    /// Definitely NOT sent; keep item `queued` with optional `notBeforeMs`.
    Deferred {
        code: String,
        retry_after_ms: Option<i64>,
        detail: String,
    },
    /// Credential/session expired (`-14`, HTTP 401/403). Supervisor transitions
    /// account to `needs_login` and keeps item `queued`.
    AuthFailed { detail: String },
    /// Definite provider refusal (`context_expired`, `invalid_input`, `forbidden`,
    /// `unsupported_target`). Never retried automatically.
    Failed { code: String, detail: String },
    /// Ambiguous outcome after transmission may have occurred.
    Unknown { detail: String },
}

/// Configuration tuple a running session is bound to; any change causes the
/// supervisor to restart the session cleanly (C12).
pub fn account_binding(account: &Map<String, Value>) -> Value {
    let val = Value::Object(account.clone());
    platforms::bots_session_binding(&val)
}

/// Read a secret from the owner's credential vault by exact entry name.
pub async fn read_vault_secret(routes: &NativeRoutes, name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return None;
    }
    let config_dir = routes.config_dir();
    let key = name.to_owned();
    crate::spawn_blocking(move || crate::routes::fernet::vault_get_entry(&config_dir, &key))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .filter(|value| !value.is_empty())
}

/// Best-effort status update for a running channel session.
///
/// If `expected_binding` is provided, the write is skipped when the account has
/// been disabled or switched to another binding so a stopping session never
/// overwrites a newer owner decision (C12/C14).
pub(in crate::routes) async fn set_account_status_if_matches(
    store: &RouteStore,
    account_key: &str,
    expected_binding: Option<&Value>,
    state: &str,
    detail: &str,
    mark_connected: bool,
) {
    for _ in 0..4 {
        let (Some(current), version) = (match store_get_with(store, account_key).await {
            Ok(pair) => pair,
            Err(_) => return,
        }) else {
            return;
        };
        if let Some(binding) = expected_binding {
            if current.get("enabled").and_then(Value::as_bool) != Some(true)
                || &account_binding(&current) != binding
            {
                return;
            }
        }
        let moment = now_millis();
        let connected_at = mark_connected.then_some(moment);
        let (changed, updated) =
            runtime::set_status_apply(&Value::Object(current), state, detail, connected_at, moment);
        if !changed {
            return;
        }
        let Some(next_map) = updated.as_object().cloned() else {
            return;
        };
        match store_put_with(store, account_key, next_map, version).await {
            Ok(_) => return,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

/// Persist updated `botReply` metadata on a thread record (e.g., after a QQ
/// passive reply increments `used`).
pub(in crate::routes) async fn update_thread_bot_reply(
    store: &RouteStore,
    owner: i64,
    thread_key: &str,
    reply: Value,
) {
    let key = format!("u{owner}/thread/{thread_key}");
    for _ in 0..4 {
        let Ok((Some(mut rec), ver)) = store_get_with(store, &key).await else {
            return;
        };
        if rec.get("botReply") == Some(&reply) {
            return;
        }
        rec.insert("botReply".to_owned(), reply.clone());
        match store_put_with(store, &key, rec, ver).await {
            Ok(_) => return,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

/// Enqueue a canonical outbox item into `channels.v1` (`u{owner}/outbox/{id}` +
/// `u{owner}/outbox-active/{thread}/{seq:020}-{id}`) with CAS deduplication on
/// `(owner, thread, idempotency_key)` and wake the outbox drainer.
pub async fn enqueue_outbox_item(
    routes: &NativeRoutes,
    owner: i64,
    thread_key: &str,
    text: &str,
    idempotency_key: &str,
    origin: Value,
    authority: &str,
) -> Result<String, String> {
    let outbox_wake = routes.channel_outbox_wake();
    enqueue_outbox_item_with_store(
        &routes.store,
        &outbox_wake,
        owner,
        thread_key,
        text,
        idempotency_key,
        origin,
        authority,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn enqueue_outbox_item_with_store(
    store: &RouteStore,
    outbox_wake: &tokio::sync::Notify,
    owner: i64,
    thread_key: &str,
    text: &str,
    idempotency_key: &str,
    origin: Value,
    authority: &str,
) -> Result<String, String> {
    let tk = model::ThreadKey::parse(thread_key).map_err(|e| e.message)?;
    let canonical = tk.as_str_repr();
    let item_id = runtime::outbox_item_id(owner, &canonical, idempotency_key);
    let outbox_key = format!("u{owner}/outbox/{item_id}");

    // Fast-path idempotency check.
    if let Ok((Some(_), _)) = store_get_with(store, &outbox_key).await {
        return Ok(item_id);
    }

    let account = store_get_with(store, &format!("u{owner}/account/{}", tk.channel))
        .await
        .ok()
        .and_then(|(acc, _)| acc)
        .map(Value::Object);
    let is_cmd = policy::is_command_chat(&canonical, account.as_ref());

    // Allocate the exact per-thread monotonic queue sequence via CAS.
    let thread_storage_key = format!("u{owner}/thread/{canonical}");
    let queue_seq = allocate_thread_outbox_seq(store, &thread_storage_key, &tk).await?;

    let now = now_millis();
    let decided_by = if is_cmd {
        "command_chat"
    } else {
        "owner_request"
    };
    let origin_kind = origin.get("kind").and_then(Value::as_str).unwrap_or("");
    let updates_router_im_watermark = !matches!(origin_kind, "router_receipt" | "router_progress");
    let built = outbox::build_enqueue_record(outbox::EnqueueRecordParams {
        item_id: &item_id,
        thread: &canonical,
        text,
        idempotency_key,
        state: "queued",
        decided_by,
        command: is_cmd,
        origin,
        created_at_ms: now,
        queue_seq: queue_seq as i64,
        reply_to: None,
        reply_external: Value::Null,
        authority,
        attachments: Vec::new(),
        account: account.as_ref(),
        required_binding: None,
    })
    .map_err(|e| e.message)?;

    let mut record = built;
    // Mark deliveryTextReady=true so the outbox drainer sends immediately
    // without blocking on an optional translation pass (C5).
    record.insert("deliveryTextReady".to_owned(), json!(true));

    match store_put_with(store, &outbox_key, record, 0).await {
        Ok(_) => {}
        Err(err) if err.code == "database_conflict" => {
            // Concurrent writer already committed this idempotency key.
            return Ok(item_id);
        }
        Err(err) => return Err(format!("outbox write failed: {}", err.message)),
    }

    let active_key = format!("u{owner}/outbox-active/{canonical}/{queue_seq:020}-{item_id}");
    let mut index_val = Map::new();
    index_val.insert("itemId".to_owned(), json!(item_id));
    match store_put_with(store, &active_key, index_val, 0).await {
        Ok(_) => {}
        Err(err) if err.code == "database_conflict" => {}
        Err(err) => return Err(format!("outbox active index write failed: {}", err.message)),
    }

    if is_cmd && updates_router_im_watermark {
        super::owner_progress::record_owner_im_sent(store, owner, now).await;
    }
    outbox_wake.notify_one();
    Ok(item_id)
}

async fn allocate_thread_outbox_seq(
    store: &RouteStore,
    thread_storage_key: &str,
    tk: &model::ThreadKey,
) -> Result<u64, String> {
    for _ in 0..8 {
        let (current, version) = store_get_with(store, thread_storage_key)
            .await
            .map_err(|e| e.message)?;
        let mut record = current.unwrap_or_else(|| default_thread_record(tk));
        let next_seq = record
            .get("outboxSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .saturating_add(1);
        record.insert("outboxSeq".to_owned(), json!(next_seq));
        match store_put_with(store, thread_storage_key, record, version).await {
            Ok(_) => return Ok(next_seq),
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Err(err.message),
        }
    }
    Err("outbox sequence CAS retries exhausted".to_owned())
}

fn default_thread_record(tk: &model::ThreadKey) -> Map<String, Value> {
    runtime::default_thread_record(&tk.as_str_repr(), &tk.kind)
        .as_object()
        .cloned()
        .unwrap_or_default()
}

/// Update thread metadata, `lastEventAtMs`, and per-peer reply context
/// (`botReply` / `botReplyBinding` + vault mirror for WeChat command chat).
pub async fn remember_thread_reply(
    routes: &NativeRoutes,
    owner: i64,
    tk: &model::ThreadKey,
    title: &str,
    reply: &Value,
    sent_at_ms: i64,
    account: &Map<String, Value>,
    peer: &str,
) {
    let thread_str = tk.as_str_repr();
    let key = format!("u{owner}/thread/{thread_str}");
    let has_reply = reply.as_object().is_some_and(|m| !m.is_empty());
    let account_val = Value::Object(account.clone());
    let is_wechat = tk.channel == "wechat";
    let binding = if is_wechat && has_reply {
        Some(outbox::attachment_binding(Some(&account_val)))
    } else {
        None
    };

    for _ in 0..4 {
        let (current, version) = match store_get_with(&routes.store, &key).await {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let mut record = current.unwrap_or_else(|| default_thread_record(tk));
        record.insert("key".to_owned(), json!(thread_str));
        record.insert("kind".to_owned(), json!(tk.kind));
        if record
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .is_none()
            && !title.is_empty()
        {
            record.insert("title".to_owned(), json!(title));
        }
        if has_reply {
            record.insert("botReply".to_owned(), reply.clone());
            if let Some(ref b) = binding {
                record.insert("botReplyBinding".to_owned(), b.clone());
            }
        }
        let prev_ts = record
            .get("lastEventAtMs")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        record.insert("lastEventAtMs".to_owned(), json!(prev_ts.max(sent_at_ms)));
        match store_put_with(&routes.store, &key, record, version).await {
            Ok(_) => break,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }

    // Mirror WeChat command-chat context_token into reserved vault entry so
    // asynchronous sends and out-of-band alerts can always resolve it.
    if is_wechat && tk.kind == "uid" {
        let command_chat = account
            .get("commandChat")
            .and_then(Value::as_str)
            .unwrap_or("");
        if command_chat == thread_str {
            if let Some(ctx) = reply
                .get("contextToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mirrored = json!({"contextToken": ctx, "to": peer}).to_string();
                let config_dir = routes.config_dir();
                let name = format!("channel.u{owner}.wechat.reply");
                let note = format!("微信 command-chat reply context (Tofu owner {owner})");
                let _ = crate::spawn_blocking(move || {
                    let existing = crate::routes::fernet::vault_get_entry(&config_dir, &name)
                        .ok()
                        .flatten();
                    if existing.as_deref() != Some(mirrored.as_str()) {
                        let _ = crate::routes::fernet::vault_set_entry(
                            &config_dir,
                            &name,
                            &mirrored,
                            Some(&note),
                        );
                    }
                })
                .await;
            }
        }
    }
}

/// Handle a pending pairing code for any pairing-capable bot account (C12).
/// Returns `Ok(true)` if the message matched and bound the owner (consumed).
async fn try_consume_pairing(
    routes: &NativeRoutes,
    owner: i64,
    msg: &InboundMessage,
    tk: &model::ThreadKey,
) -> Result<bool, String> {
    let supports_pairing = registry::lookup(&msg.channel).is_some_and(|spec| {
        spec.bot_channel && !spec.retired && spec.auth_mode != registry::ChannelAuthMode::QrLogin
    });
    if !supports_pairing
        || msg.kind != "uid"
        || msg.sender_id != msg.peer
        || msg.text.trim().is_empty()
    {
        return Ok(false);
    }
    let account_key = format!("u{owner}/account/{}", msg.channel);
    let thread_str = tk.as_str_repr();
    let mut paired = false;
    for _ in 0..4 {
        let (Some(mut account), version) = store_get_with(&routes.store, &account_key)
            .await
            .map_err(|e| e.message)?
        else {
            return Ok(false);
        };
        let code = account
            .get("pairing")
            .and_then(Value::as_object)
            .and_then(|p| p.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if code.is_empty() {
            return Ok(false);
        }
        if !platforms::bots_code_matches(&msg.text, &code) {
            return Ok(false);
        }
        account.insert(
            "identity".to_owned(),
            json!({"uid": msg.sender_id, "name": msg.sender_name}),
        );
        account.insert("commandChat".to_owned(), json!(thread_str));
        account.insert("pairing".to_owned(), Value::Null);
        match store_put_with(&routes.store, &account_key, account, version).await {
            Ok(_) => {
                paired = true;
                break;
            }
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Err(err.message),
        }
    }
    if !paired {
        return Ok(false);
    }

    // Ensure thread title is populated and enqueue pairing confirmation.
    let thread_key = format!("u{owner}/thread/{thread_str}");
    let title = if msg.sender_name.is_empty() {
        msg.sender_id.clone()
    } else {
        msg.sender_name.clone()
    };
    for _ in 0..4 {
        let Ok((current, version)) = store_get_with(&routes.store, &thread_key).await else {
            break;
        };
        let mut rec = current.unwrap_or_else(|| default_thread_record(tk));
        if rec
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .is_none()
        {
            rec.insert("title".to_owned(), json!(title));
            match store_put_with(&routes.store, &thread_key, rec, version).await {
                Ok(_) => break,
                Err(err) if err.code == "database_conflict" => continue,
                Err(_) => break,
            }
        } else {
            break;
        }
    }
    let _ = enqueue_outbox_item(
        routes,
        owner,
        &thread_str,
        PAIRED_TEXT,
        &format!("pairing:{}", msg.message_id),
        json!({"kind": "tool", "conversationId": "", "turnId": ""}),
        "owner",
    )
    .await;
    Ok(true)
}

async fn resolve_provider_external_id(
    store: &RouteStore,
    owner: i64,
    channel: &str,
    message_id: &str,
    sent_at_s: i64,
) -> Result<String, String> {
    let minted = model::bot_external_id(sent_at_s, message_id);
    let pmid_key = format!(
        "u{owner}/pmid/{channel}/{}",
        sha256_hex(message_id.as_bytes())
    );
    let mut rec = Map::new();
    rec.insert("externalId".to_owned(), json!(minted));
    match store_put_with(store, &pmid_key, rec, 0).await {
        Ok(_) => Ok(minted),
        Err(err) if err.code == "database_conflict" => {
            if let Ok((Some(existing), _)) = store_get_with(store, &pmid_key).await {
                if let Some(id) = existing
                    .get("externalId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(id.to_owned());
                }
            }
            Ok(minted)
        }
        Err(_) => Ok(minted),
    }
}

fn sanitize_media_for_storage(media: &[Value]) -> Vec<Value> {
    media
        .iter()
        .map(|item| {
            let mut obj = item.as_object().cloned().unwrap_or_default();
            // Never persist transient provider URLs or decrypt tokens (C9/P2).
            obj.remove("source");
            obj.remove("token");
            Value::Object(obj)
        })
        .collect()
}

fn format_quote_for_reply_quotes(quoted: &Value) -> Option<String> {
    let qobj = quoted.as_object()?;
    let mut parts = Vec::new();
    let text = qobj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !text.is_empty() {
        parts.push(text.to_owned());
    }
    if let Some(atts) = qobj.get("attachments").and_then(Value::as_array) {
        for att in atts {
            let kind = att.get("kind").and_then(Value::as_str).unwrap_or("file");
            let name = att
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("attachment");
            parts.push(format!("[{kind}: {name}]"));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let body = parts.join("\n");
    let quote_record = json!({
        "state": "resolved",
        "author": "unknown",
        "sender_id": qobj.get("sender_id").cloned().unwrap_or(json!("")),
        "sender_name": qobj.get("sender_name").cloned().unwrap_or(json!("")),
        "sender_kind": qobj.get("sender_kind").cloned().unwrap_or(json!("")),
        "sent_at_ms": qobj.get("sent_at_ms").cloned().unwrap_or(Value::Null),
        "text": body,
        "attachments": qobj.get("attachments").cloned().unwrap_or_else(|| json!([])),
        "source": "platform_copy",
    });
    quotes::render_quote_text(&quote_record, 8000, None)
        .ok()
        .or_else(|| {
            Some(format!(
                "↪ 引用消息：\n{}",
                body.lines()
                    .map(|line| format!("> {line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ))
        })
}

/// Ingest a batch of normalized bot-platform messages through the canonical
/// C1/C2/C3/C4/C12 pipeline. Never blocks waiting for a Turn to settle.
pub async fn ingest_bot_batch(
    routes: &NativeRoutes,
    owner: i64,
    channel: &str,
    messages: &[InboundMessage],
    stop_flag: Option<Arc<AtomicBool>>,
) -> Result<IngestReport, String> {
    let mut report = IngestReport::default();
    if messages.is_empty() {
        return Ok(report);
    }

    let account_key = format!("u{owner}/account/{channel}");
    let mut pending_claims: Vec<ClaimedEvent> = Vec::new();
    let mut threads_cache: HashMap<String, Map<String, Value>> = HashMap::new();

    for msg in messages {
        let Ok(encoded) = model::bot_encode(&msg.peer) else {
            continue;
        };
        let thread_str = format!("{}:{}:{}", msg.channel, msg.kind, encoded);
        let Ok(tk) = model::ThreadKey::parse(&thread_str) else {
            continue;
        };

        let account = store_get_with(&routes.store, &account_key)
            .await
            .map_err(|e| e.message)?
            .0
            .unwrap_or_default();

        // 1. Always update thread metadata & reply context first (even before pairing).
        remember_thread_reply(
            routes,
            owner,
            &tk,
            &msg.title,
            &msg.reply,
            msg.sent_at_ms,
            &account,
            &msg.peer,
        )
        .await;

        // 2. Pairing check for unbound WeCom / QQ accounts (C12).
        if try_consume_pairing(routes, owner, msg, &tk).await? {
            report.paired += 1;
            continue;
        }

        // Re-read account & thread after any pairing/metadata update.
        let account = store_get_with(&routes.store, &account_key)
            .await
            .map_err(|e| e.message)?
            .0
            .unwrap_or_default();
        let account_val = Value::Object(account);
        let thread_rec = store_get_with(&routes.store, &format!("u{owner}/thread/{thread_str}"))
            .await
            .map_err(|e| e.message)?
            .0
            .unwrap_or_else(|| default_thread_record(&tk));
        let thread_val = Value::Object(thread_rec.clone());

        // 3. Deterministic C2 classification.
        let mode = policy::effective_mode(&tk, Some(&thread_val), Some(&account_val));
        if mode == "ignore" {
            report.ignored += 1;
            continue;
        }
        let owner_uid = policy::owner_uid(Some(&account_val));
        let disposition = policy::classify_event(
            &tk.channel,
            tk.is_private(),
            &msg.sender_id,
            &msg.sender_kind,
            &msg.mentioned_ids,
            msg.mentions_all,
            "",
            &mode,
            &owner_uid,
            false,
        )
        .map_err(|e| e.message)?;
        if disposition == "drop" {
            report.ignored += 1;
            continue;
        }

        // 4. Deterministic external ID + CAS event record (C1).
        let sent_at_s = msg.sent_at_ms.div_euclid(1000);
        let external_id =
            resolve_provider_external_id(&routes.store, owner, channel, &msg.message_id, sent_at_s)
                .await?;
        let order_key = model::order_key(&external_id).map_err(|e| e.message)?;
        let event_key = format!("u{owner}/event/{thread_str}/{order_key}");
        let event_id = format!("{thread_str}/{external_id}");
        let stored_media = sanitize_media_for_storage(&msg.media);
        let now = now_millis();

        let mut event_rec = Map::new();
        event_rec.insert("eventId".to_owned(), json!(event_id));
        event_rec.insert("thread".to_owned(), json!(thread_str));
        event_rec.insert("externalId".to_owned(), json!(external_id));
        event_rec.insert("providerMessageId".to_owned(), json!(msg.message_id));
        event_rec.insert("senderId".to_owned(), json!(msg.sender_id));
        event_rec.insert("senderName".to_owned(), json!(msg.sender_name));
        event_rec.insert("senderKind".to_owned(), json!(msg.sender_kind));
        event_rec.insert("text".to_owned(), json!(msg.text));
        event_rec.insert("sentAtMs".to_owned(), json!(msg.sent_at_ms));
        event_rec.insert("recordedAtMs".to_owned(), json!(now));
        event_rec.insert("disposition".to_owned(), json!(disposition));
        event_rec.insert("state".to_owned(), json!("pending"));
        event_rec.insert("deliveries".to_owned(), json!([]));
        event_rec.insert("mentionedIds".to_owned(), json!(msg.mentioned_ids));
        event_rec.insert("mentionsAll".to_owned(), json!(msg.mentions_all));
        event_rec.insert("replyToMessageId".to_owned(), json!(msg.quote_message_id));
        event_rec.insert("replyToExternalId".to_owned(), Value::Null);
        event_rec.insert("replyToSenderId".to_owned(), json!(""));
        event_rec.insert("media".to_owned(), Value::Array(stored_media.clone()));

        let (final_event, version) =
            match store_put_with(&routes.store, &event_key, event_rec.clone(), 0).await {
                Ok(ver) => {
                    report.recorded += 1;
                    (event_rec, ver)
                }
                Err(err) if err.code == "database_conflict" => {
                    let (existing_opt, ver) = store_get_with(&routes.store, &event_key)
                        .await
                        .map_err(|e| e.message)?;
                    let Some(existing) = existing_opt else {
                        continue;
                    };
                    if existing.get("state").and_then(Value::as_str) == Some("routed") {
                        report.duplicates += 1;
                        continue;
                    }
                    (existing, ver)
                }
                Err(err) => return Err(err.message),
            };

        let mut thread_proj = thread_rec;
        thread_proj.insert("_effectiveMode".to_owned(), json!(mode));
        thread_proj.insert(
            "_effectiveReplyPolicy".to_owned(),
            json!(policy::effective_reply_policy(Some(&thread_val))),
        );
        threads_cache.insert(thread_str.clone(), thread_proj);

        pending_claims.push(ClaimedEvent {
            event_key,
            version,
            event_id,
            thread: thread_str,
            external_id,
            disposition,
            record: final_event,
            quoted: msg.quoted.clone(),
        });
    }

    if pending_claims.is_empty() {
        return Ok(report);
    }

    let account = store_get_with(&routes.store, &account_key)
        .await
        .map_err(|e| e.message)?
        .0
        .unwrap_or_default();
    let routed_count = route_claimed_events(
        routes,
        owner,
        channel,
        &Value::Object(account),
        &mut pending_claims,
        &mut threads_cache,
        stop_flag,
    )
    .await?;
    report.routed += routed_count;
    Ok(report)
}

struct ClaimedEvent {
    event_key: String,
    version: i64,
    event_id: String,
    thread: String,
    external_id: String,
    disposition: String,
    record: Map<String, Value>,
    quoted: Value,
}

async fn route_claimed_events(
    routes: &NativeRoutes,
    owner: i64,
    channel: &str,
    account: &Value,
    claims: &mut [ClaimedEvent],
    threads: &mut HashMap<String, Map<String, Value>>,
    stop_flag: Option<Arc<AtomicBool>>,
) -> Result<usize, String> {
    let Some(router_id) = crate::routes::router::global_router_conversation_id(routes, owner).await
    else {
        return Ok(0);
    };

    // Prune dead subscriber conversations per C3 before planning units.
    for (thread_key, thread_rec) in threads.iter_mut() {
        let raw_subs: Vec<String> = thread_rec
            .get("subscribers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if raw_subs.is_empty() {
            continue;
        }
        let mut live_subs = Vec::with_capacity(raw_subs.len());
        let mut removed_any = false;
        for sub_id in &raw_subs {
            if conversation_is_active(routes, owner, sub_id).await {
                live_subs.push(json!(sub_id));
            } else {
                removed_any = true;
            }
        }
        if removed_any {
            thread_rec.insert("subscribers".to_owned(), Value::Array(live_subs.clone()));
            let _ = persist_thread_subscribers(&routes.store, owner, thread_key, &live_subs).await;
        }
    }

    let mut threads_proj = Map::new();
    for (k, v) in threads.iter() {
        threads_proj.insert(k.clone(), Value::Object(v.clone()));
    }
    let threads_val = Value::Object(threads_proj.clone());

    let routable: Vec<Value> = claims
        .iter()
        .map(|c| {
            json!({
                "event_id": c.event_id,
                "thread": c.thread,
                "disposition": c.disposition,
            })
        })
        .collect();
    let mut delivered_map = Map::new();
    for c in claims.iter() {
        let receipts = c
            .record
            .get("deliveries")
            .cloned()
            .unwrap_or_else(|| json!([]));
        delivered_map.insert(c.event_id.clone(), receipts);
    }

    let units = runtime::plan_routing_units(
        &routable,
        &threads_val,
        &Value::Object(delivered_map),
        &router_id,
    );

    let owner_uid = policy::owner_uid(Some(account));
    let mut all_units_ok = true;

    for unit in units {
        let target_conv = unit["conversation_id"].as_str().unwrap_or("").to_owned();
        if target_conv.is_empty() {
            continue;
        }
        let indices: Vec<usize> = unit["indices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_u64().map(|n| n as usize))
            .filter(|&idx| idx < claims.len())
            .collect();
        if indices.is_empty() {
            continue;
        }

        // Non-waking observation to Global Router's project mailbox (C3).
        if let Some(obs) = unit.get("observe").and_then(Value::as_object) {
            let obs_thread = obs.get("thread").and_then(Value::as_str).unwrap_or("");
            let subscribers: Vec<String> = obs
                .get("subscribers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            for &idx in &indices {
                let claim = &mut claims[idx];
                // Only record observation once all subscribers have durable turn receipts.
                let subs_accepted = subscribers.iter().all(|sub| {
                    claim
                        .record
                        .get("deliveries")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|r| {
                                r["conversationId"] == sub.as_str()
                                    && r["kind"] == "turn"
                                    && matches!(
                                        r["dispatch"].as_str(),
                                        Some("started" | "steered" | "queued")
                                    )
                            })
                        })
                });
                if !subs_accepted {
                    continue;
                }
                if let Ok(mail_id) = append_router_observation(
                    routes,
                    owner,
                    &router_id,
                    obs_thread,
                    std::slice::from_ref(&claim.event_id),
                    &subscribers,
                )
                .await
                {
                    let receipt = json!({
                        "conversationId": router_id,
                        "kind": "observation",
                        "disposition": claim.disposition,
                        "mailboxMessageId": mail_id,
                    });
                    append_delivery_receipt(&routes.store, claim, receipt).await;
                }
            }
            continue;
        }

        // Human command-chat input (C4/C12/C13).
        if unit["human"] == true {
            for &idx in &indices {
                let claim = &mut claims[idx];
                let event_val = Value::Object(claim.record.clone());
                let mut cmd_text = delivery::command_content(&event_val);
                let mut reply_quotes = Vec::new();
                if let Some(quote_block) = format_quote_for_reply_quotes(&claim.quoted) {
                    reply_quotes.push(quote_block);
                }
                if cmd_text.trim().is_empty() {
                    if !reply_quotes.is_empty() {
                        cmd_text = "（引用消息）".to_owned();
                    } else {
                        // Nothing actionable in message; mark routed so cursor advances.
                        continue;
                    }
                }
                let thread_title = threads
                    .get(&claim.thread)
                    .and_then(|t| t.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let command_id = format!(
                    "channel-owner-{}",
                    &sha256_hex(format!("{owner}\n{target_conv}\n{}", claim.event_id).as_bytes())
                        [..32]
                );
                let mut origin = json!({
                    "initiator": "human",
                    "channel": {
                        "channel": channel,
                        "thread": claim.thread,
                        "eventIds": [claim.event_id],
                        "title": thread_title,
                    }
                });
                if let Some(qid) = claim
                    .record
                    .get("answersQuestionId")
                    .or_else(|| claim.record.get("guidanceId"))
                    .or_else(|| claim.quoted.get("answersQuestionId"))
                    .or_else(|| claim.quoted.get("guidanceId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.chars().count() <= 256)
                {
                    if let Some(obj) = origin.as_object_mut() {
                        obj.insert(
                            "answersQuestionId".to_owned(),
                            Value::String(qid.to_owned()),
                        );
                    }
                }
                match admit_channel_turn(
                    routes,
                    owner,
                    &target_conv,
                    AdmitTurnRequest {
                        command_id,
                        text: cmd_text,
                        reply_quotes,
                        origin,
                        is_human: true,
                    },
                )
                .await
                {
                    Ok(outcome) => {
                        let receipt = json!({
                            "conversationId": target_conv,
                            "kind": "human",
                            "disposition": claim.disposition,
                            "dispatch": outcome.dispatch_label(),
                        });
                        append_delivery_receipt(&routes.store, claim, receipt).await;

                        // Enqueue non-blocking receipt into command-chat outbox.
                        let (receipt_text, suffix) = match &outcome {
                            AdmitOutcome::Started { .. } => (RECEIPT_STARTED, "started"),
                            AdmitOutcome::Steered { .. } => (RECEIPT_STEERED, "steered"),
                            AdmitOutcome::Queued { .. } => (RECEIPT_QUEUED, "queued"),
                        };
                        let _ = enqueue_outbox_item(
                            routes,
                            owner,
                            &claim.thread,
                            receipt_text,
                            &format!("receipt:{}:{suffix}", claim.event_id),
                            json!({
                                "kind": "router_receipt",
                                "conversationId": target_conv,
                                "turnId": match &outcome {
                                    AdmitOutcome::Started { turn_id, .. }
                                    | AdmitOutcome::Steered { turn_id } => turn_id.as_str(),
                                    AdmitOutcome::Queued { .. } => "",
                                }
                            }),
                            "owner",
                        )
                        .await;

                        // Non-blocking settlement fallback watcher for started/steered human command turns.
                        match outcome {
                            AdmitOutcome::Started { turn_id, .. }
                            | AdmitOutcome::Steered { turn_id } => {
                                spawn_command_turn_settlement_watcher(
                                    RouteStore(Arc::clone(&routes.store.0)),
                                    routes.wake_broker.clone(),
                                    routes.channel_outbox_wake(),
                                    owner,
                                    target_conv.clone(),
                                    turn_id,
                                    claim.thread.clone(),
                                    stop_flag.clone(),
                                );
                            }
                            AdmitOutcome::Queued { .. } => {}
                        }
                    }
                    Err(err) => {
                        let _ = err;
                        all_units_ok = false;
                    }
                }
            }
            continue;
        }

        // Nonhuman event batch -> subscriber or Global Router review.
        let batch_entries: Vec<Value> = indices
            .iter()
            .map(|&idx| {
                let claim = &claims[idx];
                json!({
                    "disposition": claim.disposition,
                    "event": event_record_to_wire(&claim.record),
                })
            })
            .collect();
        let event_ids: Vec<String> = indices
            .iter()
            .map(|&idx| claims[idx].event_id.clone())
            .collect();
        let primary_thread = claims[indices[0]].thread.clone();
        let thread_title = threads
            .get(&primary_thread)
            .and_then(|t| t.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        let review_account = (target_conv == router_id).then_some(account);
        let built = delivery::build_delivery(
            &batch_entries,
            &threads_val,
            &owner_uid,
            &target_conv,
            review_account,
            &HashMap::new(),
            &HashMap::new(),
            8000,
        )
        .map_err(|e| e.message)?;
        let rendered_text = built
            .projection
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if rendered_text.trim().is_empty() {
            continue;
        }
        let command_id = if !built.command_id.is_empty() {
            built.command_id
        } else {
            format!(
                "channel-event-{}",
                &sha256_hex(format!("{owner}\n{target_conv}\n{}", event_ids.join(",")).as_bytes())
                    [..32]
            )
        };
        let origin = built.projection.get("origin").cloned().unwrap_or_else(|| {
            json!({
                "initiator": "channel",
                "channel": {
                    "channel": channel,
                    "thread": primary_thread,
                    "eventIds": event_ids,
                    "title": thread_title,
                }
            })
        });
        match admit_channel_turn(
            routes,
            owner,
            &target_conv,
            AdmitTurnRequest {
                command_id,
                text: rendered_text,
                reply_quotes: Vec::new(),
                origin,
                is_human: false,
            },
        )
        .await
        {
            Ok(outcome) => {
                for &idx in &indices {
                    let claim = &mut claims[idx];
                    let receipt = json!({
                        "conversationId": target_conv,
                        "kind": "turn",
                        "disposition": claim.disposition,
                        "dispatch": outcome.dispatch_label(),
                    });
                    append_delivery_receipt(&routes.store, claim, receipt).await;
                }
            }
            Err(AdmitError::ConversationMissing) if target_conv != router_id => {
                // C3: unsubscribe missing conversation so candidates return to router.
                let affected_threads: HashSet<String> = indices
                    .iter()
                    .map(|&idx| claims[idx].thread.clone())
                    .collect();
                for th in affected_threads {
                    let _ = unsubscribe_conversation(&routes.store, owner, &th, &target_conv).await;
                }
                all_units_ok = false;
            }
            Err(_) => {
                all_units_ok = false;
            }
        }
    }

    // Re-check any newly unblocked observations (subscriber receipts landed in
    // this same pass before the observation unit or in the next loop).
    for claim in claims.iter_mut() {
        let Some(thread_rec) = threads.get(&claim.thread) else {
            continue;
        };
        let subs: Vec<String> = thread_rec
            .get("subscribers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| *s != router_id.as_str())
            .map(str::to_owned)
            .collect();
        if claim.disposition != "command" && !subs.is_empty() {
            let has_obs = claim
                .record
                .get("deliveries")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|r| r["conversationId"] == router_id && r["kind"] == "observation")
                });
            let all_subs_done = subs.iter().all(|sub| {
                claim
                    .record
                    .get("deliveries")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|r| {
                            r["conversationId"] == sub.as_str()
                                && r["kind"] == "turn"
                                && matches!(
                                    r["dispatch"].as_str(),
                                    Some("started" | "steered" | "queued")
                                )
                        })
                    })
            });
            if !has_obs && all_subs_done {
                if let Ok(mail_id) = append_router_observation(
                    routes,
                    owner,
                    &router_id,
                    &claim.thread,
                    std::slice::from_ref(&claim.event_id),
                    &subs,
                )
                .await
                {
                    let receipt = json!({
                        "conversationId": router_id,
                        "kind": "observation",
                        "disposition": claim.disposition,
                        "mailboxMessageId": mail_id,
                    });
                    append_delivery_receipt(&routes.store, claim, receipt).await;
                }
            }
        }
    }

    // Mark satisfied events `routed` and advance thread watermarks (C1).
    let mut routed = 0usize;
    if all_units_ok {
        for claim in claims.iter_mut() {
            if mark_event_routed(&routes.store, claim).await {
                routed += 1;
                advance_thread_watermark(&routes.store, owner, &claim.thread, &claim.external_id)
                    .await;
            }
        }
    }
    Ok(routed)
}

/// Drain durable `u{owner}/event/github:*` (`state == "pending"`) records
/// written by `GitHubInbox` into Global Router / subscribers + non-waking
/// observations, marking satisfied events `routed`.
pub async fn drain_pending_github_events(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<usize, String> {
    let account_key = format!("u{owner}/account/github");
    let Some(account) = store_get_with(&routes.store, &account_key)
        .await
        .map_err(|e| e.message)?
        .0
    else {
        return Ok(0);
    };
    if account.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Ok(0);
    }
    let account_val = Value::Object(account);
    let owner_uid = policy::owner_uid(Some(&account_val));
    if owner_uid.is_empty() {
        return Ok(0);
    }

    let prefix = format!("u{owner}/event/github:");
    let rows = super::store_scan_with(&routes.store, &prefix)
        .await
        .map_err(|e| e.message)?;
    if rows.is_empty() {
        return Ok(0);
    }

    let mut threads: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut claims: Vec<ClaimedEvent> = Vec::new();

    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(version) = row.get("version").and_then(Value::as_i64) else {
            continue;
        };
        let Some(val) = row.get("value").and_then(Value::as_object) else {
            continue;
        };
        if val.get("state").and_then(Value::as_str) != Some("pending") {
            continue;
        }
        let Some(event_id) = val.get("eventId").and_then(Value::as_str) else {
            continue;
        };
        let Ok((tk, external_id)) = model::parse_event_id(event_id) else {
            continue;
        };
        if tk.channel != "github" {
            continue;
        }
        let thread_str = tk.as_str_repr();
        if val.get("thread").and_then(Value::as_str) != Some(thread_str.as_str())
            || val.get("externalId").and_then(Value::as_str) != Some(external_id.as_str())
        {
            continue;
        }

        if !threads.contains_key(&thread_str) {
            let thread_rec =
                store_get_with(&routes.store, &format!("u{owner}/thread/{thread_str}"))
                    .await
                    .map_err(|e| e.message)?
                    .0
                    .unwrap_or_else(|| default_thread_record(&tk));
            let thread_val = Value::Object(thread_rec.clone());
            let mode = policy::effective_mode(&tk, Some(&thread_val), Some(&account_val));
            let mut proj = thread_rec;
            proj.insert("_effectiveMode".to_owned(), json!(mode));
            proj.insert(
                "_effectiveReplyPolicy".to_owned(),
                json!(policy::effective_reply_policy(Some(&thread_val))),
            );
            threads.insert(thread_str.clone(), proj);
        }
        let mode = threads[&thread_str]
            .get("_effectiveMode")
            .and_then(Value::as_str)
            .unwrap_or("mentions")
            .to_owned();
        if !matches!(mode.as_str(), "watch" | "mentions") {
            continue;
        }
        let orig_disp = val.get("disposition").and_then(Value::as_str).unwrap_or("");
        if !matches!(orig_disp, "candidate" | "context") {
            continue;
        }
        let mentions: Vec<String> = val
            .get("mentionedIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let current_disp = match policy::classify_event(
            "github",
            false,
            val.get("senderId").and_then(Value::as_str).unwrap_or(""),
            val.get("senderKind")
                .and_then(Value::as_str)
                .unwrap_or("user"),
            &mentions,
            val.get("mentionsAll")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            val.get("replyToSenderId")
                .and_then(Value::as_str)
                .unwrap_or(""),
            &mode,
            &owner_uid,
            false,
        ) {
            Ok(d) => d,
            Err(_) => continue,
        };
        if !matches!(current_disp.as_str(), "candidate" | "context") {
            continue;
        }
        let disposition = if orig_disp == "context" {
            "context".to_owned()
        } else {
            current_disp
        };
        claims.push(ClaimedEvent {
            event_key: key.to_owned(),
            version,
            event_id: event_id.to_owned(),
            thread: thread_str,
            external_id,
            disposition,
            record: val.clone(),
            quoted: Value::Null,
        });
    }

    if claims.is_empty() {
        return Ok(0);
    }

    claims.sort_by(|a, b| {
        let ta = a
            .record
            .get("sentAtMs")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tb = b
            .record
            .get("sentAtMs")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        ta.cmp(&tb).then_with(|| a.event_id.cmp(&b.event_id))
    });

    route_claimed_events(
        routes,
        owner,
        "github",
        &account_val,
        &mut claims,
        &mut threads,
        None,
    )
    .await
}

fn event_record_to_wire(rec: &Map<String, Value>) -> Value {
    json!({
        "event_id": rec.get("eventId").cloned().unwrap_or(json!("")),
        "thread": rec.get("thread").cloned().unwrap_or(json!("")),
        "sender_id": rec.get("senderId").cloned().unwrap_or(json!("")),
        "sender_name": rec.get("senderName").cloned().unwrap_or(json!("")),
        "sender_kind": rec.get("senderKind").cloned().unwrap_or(json!("user")),
        "text": rec.get("text").cloned().unwrap_or(json!("")),
        "sent_at_ms": rec.get("sentAtMs").cloned().unwrap_or(json!(0)),
        "mentioned_ids": rec.get("mentionedIds").cloned().unwrap_or_else(|| json!([])),
        "mentions_all": rec.get("mentionsAll").cloned().unwrap_or(json!(false)),
        "reply_to_external_id": rec.get("replyToExternalId").cloned().unwrap_or(Value::Null),
        "reply_to_sender_id": rec.get("replyToSenderId").cloned().unwrap_or(json!("")),
        "url": rec.get("url").cloned().unwrap_or(json!("")),
        "media": rec.get("media").cloned().unwrap_or_else(|| json!([])),
    })
}

async fn append_delivery_receipt(store: &RouteStore, claim: &mut ClaimedEvent, receipt: Value) {
    for _ in 0..4 {
        let mut next = claim.record.clone();
        let mut deliveries = next
            .get("deliveries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let already = deliveries.iter().any(|existing| {
            existing["conversationId"] == receipt["conversationId"]
                && existing["kind"] == receipt["kind"]
        });
        if already {
            return;
        }
        deliveries.push(receipt.clone());
        next.insert("deliveries".to_owned(), Value::Array(deliveries));
        match store_put_with(store, &claim.event_key, next.clone(), claim.version).await {
            Ok(ver) => {
                claim.record = next;
                claim.version = ver;
                return;
            }
            Err(err) if err.code == "database_conflict" => {
                if let Ok((Some(fresh), ver)) = store_get_with(store, &claim.event_key).await {
                    claim.record = fresh;
                    claim.version = ver;
                    continue;
                }
                return;
            }
            Err(_) => return,
        }
    }
}

async fn mark_event_routed(store: &RouteStore, claim: &mut ClaimedEvent) -> bool {
    for _ in 0..4 {
        if claim.record.get("state").and_then(Value::as_str) == Some("routed") {
            return true;
        }
        let mut next = claim.record.clone();
        next.insert("state".to_owned(), json!("routed"));
        next.insert("routedAtMs".to_owned(), json!(now_millis()));
        match store_put_with(store, &claim.event_key, next.clone(), claim.version).await {
            Ok(ver) => {
                claim.record = next;
                claim.version = ver;
                return true;
            }
            Err(err) if err.code == "database_conflict" => {
                if let Ok((Some(fresh), ver)) = store_get_with(store, &claim.event_key).await {
                    claim.record = fresh;
                    claim.version = ver;
                    continue;
                }
                return false;
            }
            Err(_) => return false,
        }
    }
    false
}

async fn advance_thread_watermark(
    store: &RouteStore,
    owner: i64,
    thread_str: &str,
    external_id: &str,
) {
    let key = format!("u{owner}/thread/{thread_str}");
    for _ in 0..4 {
        let Ok((Some(mut rec), ver)) = store_get_with(store, &key).await else {
            return;
        };
        let current = rec.get("watermark").and_then(Value::as_str);
        if model::external_id_after(external_id, current).unwrap_or(false) {
            rec.insert("watermark".to_owned(), json!(external_id));
            match store_put_with(store, &key, rec, ver).await {
                Ok(_) => return,
                Err(err) if err.code == "database_conflict" => continue,
                Err(_) => return,
            }
        } else {
            return;
        }
    }
}

async fn conversation_is_active(routes: &NativeRoutes, owner: i64, conv_id: &str) -> bool {
    if conv_id.is_empty() {
        return false;
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), json!(conv_id));
    payload.insert("user_id".to_owned(), json!(owner));
    payload.insert("derive_messages".to_owned(), json!(false));
    let Ok(doc) = routes.query("conversation.get", payload).await else {
        return false;
    };
    let Some(settings) = doc
        .get("settings")
        .or_else(|| doc.pointer("/metadata/settings"))
        .and_then(Value::as_object)
    else {
        return doc.is_object() && !doc.as_object().is_some_and(Map::is_empty);
    };
    let archived = settings
        .get("archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let read_only = settings
        .get("readOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !archived && !read_only
}

async fn persist_thread_subscribers(
    store: &RouteStore,
    owner: i64,
    thread_str: &str,
    subscribers: &[Value],
) -> Result<(), String> {
    let key = format!("u{owner}/thread/{thread_str}");
    for _ in 0..4 {
        let (Some(mut rec), ver) = store_get_with(store, &key).await.map_err(|e| e.message)? else {
            return Ok(());
        };
        rec.insert("subscribers".to_owned(), Value::Array(subscribers.to_vec()));
        match store_put_with(store, &key, rec, ver).await {
            Ok(_) => return Ok(()),
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Err(err.message),
        }
    }
    Ok(())
}

async fn unsubscribe_conversation(
    store: &RouteStore,
    owner: i64,
    thread_str: &str,
    conv_id: &str,
) -> Result<(), String> {
    let key = format!("u{owner}/thread/{thread_str}");
    for _ in 0..4 {
        let (Some(mut rec), ver) = store_get_with(store, &key).await.map_err(|e| e.message)? else {
            return Ok(());
        };
        let next: Vec<Value> = rec
            .get("subscribers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|v| v.as_str() != Some(conv_id))
            .cloned()
            .collect();
        rec.insert("subscribers".to_owned(), Value::Array(next));
        match store_put_with(store, &key, rec, ver).await {
            Ok(_) => return Ok(()),
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) => return Err(err.message),
        }
    }
    Ok(())
}

fn extract_channel_answers_question_id(origin: &Value) -> Option<String> {
    for candidate in [
        origin.get("answersQuestionId"),
        origin.get("guidanceId"),
        origin.pointer("/channel/answersQuestionId"),
        origin.pointer("/channel/guidanceId"),
    ] {
        if let Some(s) = candidate
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256)
        {
            return Some(s.to_owned());
        }
    }
    None
}

/// Non-blocking, steer/queue-capable Turn admission for channel events and
/// command-chat messages.
///
/// 1. Tries `turn.create_pair(dispatch_worker: true, dispatch_mode: "conversation_executor")`.
/// 2. If the target conversation lane is busy, tries `turn.steer.commit` against
///    the active running Attempt.
/// 3. If steering is unavailable or its execution window closed, enqueues into
///    `queue.enqueue` so the message is NEVER rejected with 409!
pub async fn admit_channel_turn(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
    req: AdmitTurnRequest,
) -> Result<AdmitOutcome, AdmitError> {
    let answers_question_id = if req.is_human {
        extract_channel_answers_question_id(&req.origin)
    } else {
        None
    };
    let mut conv_query = Map::new();
    conv_query.insert("conv_id".to_owned(), json!(conversation_id));
    conv_query.insert("user_id".to_owned(), json!(owner));
    conv_query.insert("derive_messages".to_owned(), json!(false));
    let conv_doc = match routes.query("conversation.get", conv_query).await {
        Ok(Value::Object(map)) if !map.is_empty() => map,
        Ok(_) => return Err(AdmitError::ConversationMissing),
        Err(err) if err.code == "database_not_found" => {
            return Err(AdmitError::ConversationMissing)
        }
        Err(err) => return Err(AdmitError::Failed(err.message)),
    };

    let metadata = conv_doc.get("metadata").and_then(Value::as_object);
    let stored_settings = conv_doc
        .get("settings")
        .or_else(|| metadata.and_then(|m| m.get("settings")))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_revision = metadata
        .and_then(|m| m.get("rev"))
        .or_else(|| conv_doc.get("rev"))
        .and_then(Value::as_u64);

    let now_ms = now_millis();
    let config_dir = routes.config_dir();
    let router_home =
        resolve_realpath_lexical(&routes.data_dir().join("router").join(owner.to_string()))
            .to_string_lossy()
            .into_owned();
    let identity_tenant = if let Some(bound_owner) = routes.store.bound_sqlite_owner() {
        if u64::try_from(owner).ok() != Some(bound_owner) {
            return Err(AdmitError::Failed(
                "Conversation tenant differs from the storage scope".to_owned(),
            ));
        }
        None
    } else {
        routes.store.bound_tenant_id().map(|id| id.to_string())
    };
    // Match `turn_submit::ordinary_config` (which keeps `principal.tenant_id`):
    // personal single-user modes (`AuthMode::Open | AuthMode::Private`) carry no
    // authenticated API tenant, so `_workingFactsScope.tenant` stays `null` even
    // when TofuDB stamps its storage partition into `_turnPrincipalTenantId`
    // (see `packages/tofu-core-rs/src/engine/serve/execute_job.rs:21-26`).
    // TODO(enterprise): pass the explicit authenticated channel-owner tenant into
    // `admit_channel_turn` once multi-user channels bind per-tenant principals.
    let working_facts_tenant = if matches!(
        routes.auth_mode_state().mode,
        crate::auth_mode::AuthMode::Open | crate::auth_mode::AuthMode::Private
    ) {
        None
    } else {
        identity_tenant.clone()
    };
    let is_human = req.is_human;
    let conv_id_owned = conversation_id.to_owned();

    let mut config = crate::spawn_blocking(move || {
        let mut cfg = stored_settings.clone();
        let has_model = cfg
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| !m.trim().is_empty());
        if !has_model {
            let default_model = tofu_core_utils::server_config::default_conversation_model(
                &tofu_core_utils::server_config::read_saved(&config_dir),
            );
            if !default_model.trim().is_empty() {
                cfg.insert("model".to_owned(), json!(default_model));
            }
        }
        cfg.entry("chatMode".to_owned())
            .or_insert_with(|| json!("chat"));
        if let Some(proj) = cfg.get("projectPath").cloned() {
            cfg.entry("workspace".to_owned()).or_insert(proj);
        }
        if cfg
            .get("projectPath")
            .and_then(Value::as_str)
            .is_some_and(|p| p.trim_end_matches(['/', '\\']) == router_home)
        {
            cfg.entry("sessionRole".to_owned())
                .or_insert_with(|| json!("global_router_l0"));
        }
        cfg.insert(
            ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.to_owned(),
            json!(now_ms),
        );
        if is_human {
            cfg.insert(
                "_loadOwnedConversationReferences".to_owned(),
                Value::Bool(true),
            );
            let scopes = vec![
                "chat".to_owned(),
                "conversations".to_owned(),
                "tasks".to_owned(),
            ];
            let subject_id = format!("channel.owner.{owner}");
            match capture_execution_identity(
                identity_contract(),
                &cfg,
                owner,
                "user",
                &subject_id,
                identity_tenant.as_deref(),
                &scopes,
                CapabilityIssuance::None,
            ) {
                Ok(captured) => cfg = captured,
                Err(_) => {
                    cfg = public_execution_fields(&cfg, &identity_contract().reserved_fields);
                }
            }
        } else {
            cfg = public_execution_fields(&cfg, &identity_contract().reserved_fields);
        }
        // Stamp after `capture_execution_identity` / `public_execution_fields`,
        // which strip `reservedConfigFields`.
        cfg.insert(
            tofu_contracts::working_facts_records::ATTEMPT_SCOPE.to_owned(),
            tofu_contracts::working_facts_records::capture_attempt_scope(
                owner as u64,
                working_facts_tenant.as_deref(),
                &conv_id_owned,
            ),
        );
        cfg
    })
    .await
    .map_err(|e| AdmitError::Failed(e.to_string()))?;

    // Stamp Coordinator report scope & relay destination when targeting a bound
    // project coordinator (including Global Router) so admitted turns match the
    // exact execution authority of interactive browser submissions.
    if let Some(project) = config
        .get("projectPath")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
    {
        if let Ok(Some(scope)) = crate::routes::projects::coordinator_turn_scope(
            routes,
            owner,
            &project,
            conversation_id,
        )
        .await
        {
            if let Some(destination) =
                crate::routes::router::coordinator_report_destination(routes, owner, &scope).await
            {
                config.insert(
                    tofu_contracts::router_report_notice::ATTEMPT_DESTINATION.to_owned(),
                    json!(destination),
                );
            }
            // Stamp after `capture_execution_identity`, and only on attended
            // human turns with a captured execution identity (storage rejects
            // `_coordinatorReportScope` on `virtual_user` turns or without
            // `dispatch_principal`).
            if req.is_human && config.contains_key("_conversationExecutionIdentity") {
                config.insert(
                    tofu_contracts::coordinator_report::ATTEMPT_SCOPE.to_owned(),
                    scope,
                );
            }
        }
    }

    if !req.is_human {
        config.insert("channelReview".to_owned(), json!(true));
    }

    let mut input_projection = Map::new();
    input_projection.insert("role".to_owned(), json!("user"));
    input_projection.insert("content".to_owned(), json!(req.text));
    input_projection.insert("timestamp".to_owned(), json!(now_ms));
    input_projection.insert("_msgId".to_owned(), json!(req.command_id));
    input_projection.insert("origin".to_owned(), req.origin.clone());
    if !req.reply_quotes.is_empty() {
        input_projection.insert("replyQuotes".to_owned(), json!(req.reply_quotes));
    }

    let mut pair_payload = Map::new();
    pair_payload.insert("conversation_id".to_owned(), json!(conversation_id));
    pair_payload.insert("user_id".to_owned(), json!(owner));
    pair_payload.insert("command_id".to_owned(), json!(req.command_id));
    pair_payload.insert("lane_id".to_owned(), json!("main"));
    pair_payload.insert(
        "input_actor".to_owned(),
        json!(if req.is_human {
            "human"
        } else {
            "virtual_user"
        }),
    );
    pair_payload.insert("input_kind".to_owned(), json!("input"));
    pair_payload.insert("output_actor".to_owned(), json!("assistant"));
    pair_payload.insert(
        "kind".to_owned(),
        json!(if req.is_human {
            "reply"
        } else {
            "channel_reply"
        }),
    );
    pair_payload.insert(
        "input_projection".to_owned(),
        Value::Object(input_projection.clone()),
    );
    pair_payload.insert("dispatch_worker".to_owned(), json!(true));
    pair_payload.insert("dispatch_mode".to_owned(), json!("conversation_executor"));
    pair_payload.insert("require_new_conversation".to_owned(), json!(false));
    pair_payload.insert("require_lane_idle".to_owned(), json!(true));
    pair_payload.insert("reject_if_human_queued".to_owned(), json!(req.is_human));
    if let Some(rev) = expected_revision {
        pair_payload.insert("expected_conversation_revision".to_owned(), json!(rev));
    }
    if req.is_human {
        if let Some(principal) = config
            .get("_conversationExecutionIdentity")
            .and_then(|v| v.get("principal"))
        {
            pair_payload.insert("dispatch_principal".to_owned(), principal.clone());
        }
    }
    pair_payload.insert("config".to_owned(), Value::Object(config.clone()));

    let pair_payload_retry = pair_payload.clone();
    let receipt_id = format!(
        "channel-submit:{}",
        sha256_hex(format!("{conversation_id}\n{}", req.command_id).as_bytes())
    );

    match routes
        .command("turn.create_pair", pair_payload, Some(receipt_id.clone()))
        .await
    {
        Ok(result) => {
            let turn_id = result
                .pointer("/turn/turnId")
                .or_else(|| result.pointer("/attempt/turnId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let attempt_id = result
                .pointer("/attempt/attemptId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            routes.notify_conv_changed(owner, conversation_id, None, false);
            if let Some(ref qid) = answers_question_id {
                let answered_turn = if !turn_id.is_empty() {
                    Some(turn_id.as_str())
                } else {
                    Some(req.command_id.as_str())
                };
                let _ =
                    crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        answered_turn,
                    )
                    .await;
            }
            if let Some(port) = routes.dispatch_effects() {
                let _ = crate::spawn_blocking(move || port.wake_resident(owner)).await;
            }
            return Ok(AdmitOutcome::Started {
                turn_id,
                attempt_id,
            });
        }
        Err(err) if err.code == "database_not_found" => {
            return Err(AdmitError::ConversationMissing);
        }
        Err(err)
            if matches!(
                err.code.as_str(),
                "turn_in_progress"
                    | "turn_lane_advanced"
                    | "turn_superseded_by_human"
                    | "turn_parent_invalid"
                    | "conversation_busy"
                    | "database_conflict"
            ) =>
        {
            // Target conversation is currently busy; fall through to steer -> retry start -> queue.
        }
        Err(err) => return Err(AdmitError::Failed(err.message)),
    }

    // Step 2: Try steering the currently running attempt (`turn.steer.commit`)
    // and push the live steer hint to the resident engine so long waits (`poll`)
    // wake immediately.
    let mut steer_window_closed = false;
    if let Some((attempt_id, task_id)) =
        find_active_steerable_attempt(routes, owner, conversation_id).await
    {
        let steer_text = if req.reply_quotes.is_empty() {
            req.text.clone()
        } else {
            let quoted_block = req
                .reply_quotes
                .iter()
                .map(|q| {
                    q.lines()
                        .map(|line| format!("> {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("{quoted_block}\n\n{}", req.text)
        };
        let mut steer_payload = Map::new();
        steer_payload.insert("conversation_id".to_owned(), json!(conversation_id));
        steer_payload.insert("user_id".to_owned(), json!(owner));
        steer_payload.insert("attempt_id".to_owned(), json!(attempt_id));
        steer_payload.insert("command_id".to_owned(), json!(req.command_id));
        steer_payload.insert("text".to_owned(), json!(steer_text));
        let author_val = if req.is_human {
            // C4/C5/C7: only human-initiated input records committed `author`.
            // Stamp canonical `actor: "human"` alongside `kind: "human"` so
            // outbox settlement and steer requeue recognize human channel steers.
            let val = json!({
                "actor": "human",
                "kind": "human",
                "origin": req.origin,
            });
            steer_payload.insert("author".to_owned(), val.clone());
            Some(val)
        } else {
            None
        };
        let steer_cmd = format!(
            "channel-steer:{}",
            sha256_hex(format!("{conversation_id}\n{}", req.command_id).as_bytes())
        );
        match routes
            .command("turn.steer.commit", steer_payload, Some(steer_cmd))
            .await
        {
            Ok(res) => {
                if let Some(port) = routes.dispatch_effects() {
                    let task_id_owned = task_id;
                    let command_owned = req.command_id.clone();
                    let text_owned = steer_text;
                    let author_owned = author_val;
                    let _ = crate::spawn_blocking(move || {
                        port.notify_steer(
                            owner,
                            &task_id_owned,
                            &command_owned,
                            &text_owned,
                            author_owned.as_ref(),
                        )
                    })
                    .await;
                }
                let turn_id = res
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                routes.notify_conv_changed(owner, conversation_id, None, false);
                if let Some(ref qid) = answers_question_id {
                    let answered_turn = if !turn_id.is_empty() {
                        Some(turn_id.as_str())
                    } else {
                        Some(req.command_id.as_str())
                    };
                    let _ = crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        answered_turn,
                    )
                    .await;
                }
                return Ok(AdmitOutcome::Steered { turn_id });
            }
            Err(err) if err.code == "database_conflict" => {
                // Steer window closed (possibly because the active attempt just settled).
                steer_window_closed = true;
            }
            Err(_) => {
                steer_window_closed = true;
            }
        }
    }

    // Step 2b: If steering failed because the active attempt settled between
    // Step 1 and Step 2, retry `turn.create_pair` once so the message starts
    // immediately instead of falsely falling back to the queue on an idle lane.
    if steer_window_closed {
        if let Ok(result) = routes
            .command("turn.create_pair", pair_payload_retry, Some(receipt_id))
            .await
        {
            let turn_id = result
                .pointer("/turn/turnId")
                .or_else(|| result.pointer("/attempt/turnId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let attempt_id = result
                .pointer("/attempt/attemptId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            routes.notify_conv_changed(owner, conversation_id, None, false);
            if let Some(ref qid) = answers_question_id {
                let answered_turn = if !turn_id.is_empty() {
                    Some(turn_id.as_str())
                } else {
                    Some(req.command_id.as_str())
                };
                let _ =
                    crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        answered_turn,
                    )
                    .await;
            }
            if let Some(port) = routes.dispatch_effects() {
                let _ = crate::spawn_blocking(move || port.wake_resident(owner)).await;
            }
            return Ok(AdmitOutcome::Started {
                turn_id,
                attempt_id,
            });
        }
    }

    // Step 3: Durable queue fallback (`queue.enqueue`).
    let mut queue_msg = Map::new();
    queue_msg.insert("text".to_owned(), json!(req.text));
    queue_msg.insert("_msgId".to_owned(), json!(req.command_id));
    queue_msg.insert("origin".to_owned(), req.origin);
    queue_msg.insert("_steerFallback".to_owned(), json!(true));
    if !req.reply_quotes.is_empty() {
        queue_msg.insert("replyQuotes".to_owned(), json!(req.reply_quotes));
    }
    let mut queue_payload = Map::new();
    queue_payload.insert("conv_id".to_owned(), json!(conversation_id));
    queue_payload.insert("user_id".to_owned(), json!(owner));
    queue_payload.insert("queue_id".to_owned(), json!(req.command_id));
    queue_payload.insert(
        "kind".to_owned(),
        json!(if req.is_human { "real" } else { "peer_msg" }),
    );
    queue_payload.insert(
        "priority".to_owned(),
        json!(if req.is_human {
            tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
        } else {
            tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE
        }),
    );
    queue_payload.insert("message".to_owned(), Value::Object(queue_msg));
    queue_payload.insert("config".to_owned(), Value::Object(config));
    let queue_cmd = format!(
        "channel-queue:{}",
        sha256_hex(format!("{conversation_id}\n{}", req.command_id).as_bytes())
    );
    match routes
        .command("queue.enqueue", queue_payload, Some(queue_cmd))
        .await
    {
        Ok(res) => {
            let queue_id = res
                .get("queueId")
                .and_then(Value::as_str)
                .unwrap_or(&req.command_id)
                .to_owned();
            routes.notify_conv_changed(owner, conversation_id, None, false);
            if let Some(ref qid) = answers_question_id {
                let _ =
                    crate::routes::router::proactive_questions::mark_proactive_question_answered(
                        routes,
                        owner,
                        conversation_id,
                        qid,
                        Some(req.command_id.as_str()),
                    )
                    .await;
            }
            if let Some(port) = routes.dispatch_effects() {
                let _ = crate::spawn_blocking(move || port.wake_resident(owner)).await;
            }
            Ok(AdmitOutcome::Queued { queue_id })
        }
        Err(err) if err.code == "database_not_found" => Err(AdmitError::ConversationMissing),
        Err(err) => Err(AdmitError::Failed(err.message)),
    }
}

async fn find_active_steerable_attempt(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
) -> Option<(String, String)> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), json!(owner));
    payload.insert(
        "task_kinds".to_owned(),
        json!([CONVERSATION_TASK_KIND, "conversation-plan"]),
    );
    if let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await {
        for row in rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let matches_conv = obj
                .get("conversationId")
                .or_else(|| obj.get("convId"))
                .or_else(|| row.pointer("/payload/conversationId"))
                .and_then(Value::as_str)
                == Some(conversation_id);
            if !matches_conv {
                continue;
            }
            let Some(task_id) = obj
                .get("taskId")
                .or_else(|| obj.get("task_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            let attempt_id = obj
                .get("attemptId")
                .or_else(|| obj.get("attempt_id"))
                .or_else(|| row.pointer("/payload/attemptId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    task_id
                        .strip_prefix("conversation-attempt:")
                        .or_else(|| task_id.strip_prefix("conversation-plan:"))
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });
            if let Some(attempt_id) = attempt_id {
                return Some((attempt_id, task_id));
            }
        }
    }
    None
}

fn extract_turn_reply_text(turn: &Value) -> String {
    match turn.pointer("/projection/content") {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    block.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Non-blocking background watcher for a started command-chat human Turn.
///
/// Never blocks the inbound poll/WebSocket loop! Uses the exact C5 canonical
/// idempotency key (`turn_id`) so if `tofu-engine` settles and enqueues the
/// `router_reply` first, CAS deduplicates cleanly without duplicate sends.
#[allow(clippy::too_many_arguments)]
fn spawn_command_turn_settlement_watcher(
    store: RouteStore,
    wake_broker: Option<Arc<crate::routes::ConversationWakeBroker>>,
    outbox_wake: Arc<tokio::sync::Notify>,
    owner: i64,
    conversation_id: String,
    turn_id: String,
    thread_key: String,
    stop_flag: Option<Arc<AtomicBool>>,
) {
    if turn_id.is_empty() {
        return;
    }
    crate::spawn_task(async move {
        let wake_sub = wake_broker
            .as_ref()
            .map(|broker| broker.subscribe(owner, &conversation_id, "", "", 0));
        loop {
            if stop_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                return;
            }
            let mut payload = Map::new();
            payload.insert("conversation_id".to_owned(), json!(conversation_id));
            payload.insert("turn_id".to_owned(), json!(turn_id));
            payload.insert("user_id".to_owned(), json!(owner));
            let value = match store.query("turn.get", payload).await {
                Ok(v) => v,
                Err(_) => {
                    if let Some(sub) = &wake_sub {
                        sub.wait(SETTLEMENT_POLL_INTERVAL).await;
                    } else {
                        tokio::time::sleep(SETTLEMENT_POLL_INTERVAL).await;
                    }
                    continue;
                }
            };
            if value.is_null() {
                return;
            }
            let turn = value.get("turn").unwrap_or(&value);
            if turn.is_null() {
                return;
            }
            let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "completed" | "failed" | "interrupted" | "truncated") {
                if turn
                    .pointer("/settlement/silent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    return;
                }
                let raw_content = extract_turn_reply_text(turn);
                let stripped =
                    tofu_channels_router::channels::reporting::strip_control_markers(&raw_content);
                let gated = tofu_channels_router::channels::reporting::gate_owner_copy(&stripped);
                let is_success = matches!(status, "completed" | "truncated");
                if !is_success {
                    // `tofu-engine` owns terminal error delivery under canonical
                    // keys `{turn_id}:terminal:failed` / `{turn_id}:terminal:cancelled`.
                    // Yield briefly so the engine's localized, specific error wins;
                    // emit a fallback ONLY under the exact same canonical key if
                    // neither terminal alert exists, preventing double failure spam.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let terminal_status = if status == "interrupted" {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    let canonical_key = format!("{turn_id}:terminal:{terminal_status}");
                    if let Ok(tk) = model::ThreadKey::parse(&thread_key) {
                        let canonical_thread = tk.as_str_repr();
                        for candidate in [
                            canonical_key.as_str(),
                            &format!("{turn_id}:terminal:failed"),
                            &format!("{turn_id}:terminal:cancelled"),
                        ] {
                            let existing_id =
                                runtime::outbox_item_id(owner, &canonical_thread, candidate);
                            if let Ok((Some(_), _)) =
                                store_get_with(&store, &format!("u{owner}/outbox/{existing_id}"))
                                    .await
                            {
                                return;
                            }
                        }
                    }
                    let fallback_msg = if !gated.trim().is_empty() {
                        gated
                    } else {
                        "⚠️ 总负责人处理失败，请重新发送或到 Tofu 查看详情。".to_owned()
                    };
                    let _ = enqueue_outbox_item_with_store(
                        &store,
                        &outbox_wake,
                        owner,
                        &thread_key,
                        &fallback_msg,
                        &canonical_key,
                        json!({
                            "kind": "router_status",
                            "conversationId": conversation_id,
                            "turnId": turn_id,
                            "terminalStatus": terminal_status,
                        }),
                        "owner",
                    )
                    .await;
                    return;
                }
                let answer = if gated.trim().is_empty() {
                    if raw_content.trim().eq_ignore_ascii_case("[SILENT]") {
                        return;
                    }
                    "（总负责人没有返回文本，请到 Tofu 查看详情。）".to_owned()
                } else {
                    gated
                };
                let _ = enqueue_outbox_item_with_store(
                    &store,
                    &outbox_wake,
                    owner,
                    &thread_key,
                    &answer,
                    &turn_id,
                    json!({
                        "kind": "router_reply",
                        "conversationId": conversation_id,
                        "turnId": turn_id,
                    }),
                    "owner",
                )
                .await;
                return;
            }
            if let Some(sub) = &wake_sub {
                sub.wait(SETTLEMENT_POLL_INTERVAL).await;
            } else {
                tokio::time::sleep(SETTLEMENT_POLL_INTERVAL).await;
            }
        }
    });
}

// ── Non-waking C3 project mailbox observations ──────────────────────────────

struct RouteMailboxStore {
    port: Arc<dyn ApiStoragePort>,
}

impl MailboxStore for RouteMailboxStore {
    type Error = RouteStorageError;

    fn get(&self, namespace: &str, key: &str) -> Result<Value, RouteStorageError> {
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), json!(namespace));
        payload.insert("key".to_owned(), json!(key));
        self.port.query("record.get", &payload)
    }

    fn put(
        &self,
        namespace: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        command: Option<&str>,
    ) -> Result<Option<Value>, RouteStorageError> {
        let mut payload = Map::new();
        payload.insert("namespace".to_owned(), json!(namespace));
        payload.insert("key".to_owned(), json!(key));
        payload.insert("value".to_owned(), value.clone());
        if let Some(ver) = expected {
            payload.insert("expected_version".to_owned(), json!(ver));
        }
        let owned_cmd;
        let cmd_ref = match command {
            Some(c) => Some(c),
            None => {
                owned_cmd = random_hex(12).ok().map(|s| format!("channel-obs:{s}"));
                owned_cmd.as_deref()
            }
        };
        match self.port.command("record.put", &payload, cmd_ref) {
            Ok(receipt) if receipt["version"].is_u64() => Ok(Some(receipt)),
            Ok(_) => Err(RouteStorageError::new(
                "database_integrity",
                "Mailbox observation write missing version",
                false,
                None,
                None,
            )),
            Err(err) if err.code == "database_conflict" => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn retryable(error: &RouteStorageError) -> bool {
        error.retryable
    }

    fn error(&self, code: &str, detail: &str) -> RouteStorageError {
        RouteStorageError::new(code, detail, false, None, None)
    }
}

async fn append_router_observation(
    routes: &NativeRoutes,
    owner: i64,
    router_conv_id: &str,
    thread: &str,
    event_ids: &[String],
    subscribers: &[String],
) -> Result<String, String> {
    let router_home =
        resolve_realpath_lexical(&routes.data_dir().join("router").join(owner.to_string()))
            .to_string_lossy()
            .into_owned();
    let args = delivery::observe_router_payload(thread, event_ids, subscribers);
    let recipient = mailbox_binding_key(owner, &router_home, router_conv_id);
    let binding = json!({
        "owner": owner,
        "project": router_home,
        "recipient": router_conv_id,
    });
    let now = now_millis();
    let prepared = prepare_submit_message(
        &recipient,
        router_conv_id,
        &args,
        "",
        "",
        now,
        mailbox_limit("messageChars"),
        mailbox_limit("messageBytes"),
    )
    .map_err(|_| "invalid observation mailbox message".to_owned())?;

    let port = Arc::clone(&routes.store.0);
    let stored = crate::spawn_blocking(move || {
        let store = RouteMailboxStore { port };
        project_mailbox_write::append(&store, &recipient, &binding, &prepared)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.message)?;

    stored["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "mailbox observation missing id".to_owned())
}

/// Remove an outbox active index entry (`u{owner}/outbox-active/...`).
pub(in crate::routes) async fn remove_outbox_active_index(
    store: &RouteStore,
    key: &str,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let suffix = random_hex(12).unwrap_or_else(|_| "0000".to_owned());
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), json!(CHANNELS_NAMESPACE));
    payload.insert("key".to_owned(), json!(key));
    payload.insert("expected_version".to_owned(), json!(expected_version));
    match store
        .command(
            "record.delete",
            payload,
            Some(format!("outbox-del:{suffix}")),
        )
        .await
    {
        Ok(_) => Ok(()),
        Err(err) if err.code == "database_conflict" || err.code == "database_not_found" => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tofu_contracts::working_facts_records::{capture_attempt_scope, ATTEMPT_SCOPE};

    struct ChannelTurnStore {
        bound_tenant: Option<u64>,
        settings: Value,
        commands: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl ApiStoragePort for ChannelTurnStore {
        fn bound_tenant_id(&self) -> Option<u64> {
            self.bound_tenant
        }

        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.get" => Ok(json!({
                    "metadata": { "rev": 3, "settings": self.settings }
                })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            Ok(json!({
                "turn": { "turnId": "t-1" },
                "attempt": { "attemptId": "a-1" }
            }))
        }
    }

    #[tokio::test]
    async fn admit_channel_turn_strips_forged_working_facts_scope_and_stamps_after_capture() {
        let forged = capture_attempt_scope(999, Some("spoofed"), "other-conv");
        let mut raw = Map::new();
        raw.insert("model".into(), json!("mock-model"));
        raw.insert(ATTEMPT_SCOPE.into(), forged.clone());
        let captured = capture_execution_identity(
            identity_contract(),
            &raw,
            7,
            "user",
            "channel.owner.7",
            Some("1"),
            &["chat".to_owned()],
            CapabilityIssuance::None,
        )
        .expect("capture_execution_identity");
        assert!(
            !captured.contains_key(ATTEMPT_SCOPE),
            "capture_execution_identity must strip client-supplied {ATTEMPT_SCOPE}"
        );

        let tmp = tempfile::tempdir().unwrap();
        for (mode, bound_tenant, expected_tenant, is_human) in [
            (crate::auth_mode::AuthMode::Open, Some(1_u64), None, true),
            (crate::auth_mode::AuthMode::Open, None, None, true),
            (crate::auth_mode::AuthMode::Open, Some(1_u64), None, false),
            (
                crate::auth_mode::AuthMode::MultiUser,
                Some(1_u64),
                Some("1"),
                true,
            ),
            (
                crate::auth_mode::AuthMode::MultiUser,
                Some(1_u64),
                Some("1"),
                false,
            ),
        ] {
            let store = Arc::new(ChannelTurnStore {
                bound_tenant,
                settings: json!({
                    "model": "mock-model",
                    ATTEMPT_SCOPE: forged,
                }),
                commands: Mutex::default(),
            });
            let routes = NativeRoutes::with_store(store.clone())
                .with_data_dir(tmp.path())
                .with_auth_mode_provider(Arc::new(move || crate::auth_mode::AuthModeState {
                    mode,
                    since: 0.0,
                    set_by: "test".into(),
                    source: "test",
                }));
            let outcome = admit_channel_turn(
                &routes,
                7,
                "conv-chan-1",
                AdmitTurnRequest {
                    command_id: format!("cmd-{is_human}"),
                    text: "hello".into(),
                    reply_quotes: Vec::new(),
                    origin: json!({ "channel": "telegram" }),
                    is_human,
                },
            )
            .await
            .expect("admit_channel_turn");
            assert!(matches!(outcome, AdmitOutcome::Started { .. }));

            let commands = store.commands.lock().unwrap();
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].0, "turn.create_pair");
            let config = commands[0].1["config"].as_object().expect("config object");
            assert_eq!(
                config.get(ATTEMPT_SCOPE),
                Some(&capture_attempt_scope(7, expected_tenant, "conv-chan-1")),
                "bound_tenant={bound_tenant:?} is_human={is_human}"
            );
        }
    }

    #[tokio::test]
    async fn admit_channel_turn_strips_forged_coordinator_scope_and_aligns_personal_tenant() {
        use crate::auth_mode::{AuthMode, AuthModeState};
        use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_SCOPE;

        let forged = json!({
            "owner": 999,
            "projectPath": "/tmp/spoofed",
            "coordinatorId": "coordinator-spoofed",
            "bindingRevision": 99,
        });
        let mut raw = Map::new();
        raw.insert("model".into(), json!("mock-model"));
        raw.insert(COORDINATOR_SCOPE.into(), forged.clone());
        let captured = capture_execution_identity(
            identity_contract(),
            &raw,
            7,
            "user",
            "channel.owner.7",
            Some("1"),
            &["chat".to_owned()],
            CapabilityIssuance::None,
        )
        .expect("capture_execution_identity");
        assert!(
            !captured.contains_key(COORDINATOR_SCOPE),
            "capture_execution_identity must strip client-supplied {COORDINATOR_SCOPE}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let project_dir = tmp.path().join("project-coord");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let binding_key = format!("7:{}", sha256_hex(project_path.as_bytes()));
        let expected_scope = json!({
            "owner": 7,
            "projectPath": project_path,
            "coordinatorId": "conv-coord",
            "bindingRevision": 3,
        });

        struct ScopedChannelStore {
            bound_sqlite_owner: Option<u64>,
            bound_tenant: Option<u64>,
            settings: Value,
            binding_key: Option<String>,
            project_path: String,
            commands: Mutex<Vec<(String, Map<String, Value>)>>,
        }

        impl ApiStoragePort for ScopedChannelStore {
            fn bound_sqlite_owner(&self) -> Option<u64> {
                self.bound_sqlite_owner
            }

            fn bound_tenant_id(&self) -> Option<u64> {
                self.bound_tenant
            }

            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "conversation.get" => Ok(json!({
                        "metadata": { "rev": 2, "settings": self.settings }
                    })),
                    "record.get"
                        if self.binding_key.as_deref().is_some()
                            && payload.get("namespace").and_then(Value::as_str)
                                == Some("project.coordination.binding.v1")
                            && payload.get("key").and_then(Value::as_str)
                                == self.binding_key.as_deref() =>
                    {
                        Ok(json!({
                            "version": 3,
                            "value": {
                                "user_id": 7,
                                "projectPath": self.project_path,
                                "conversationId": "conv-coord",
                                "availability": "available",
                            }
                        }))
                    }
                    _ => Ok(Value::Null),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.commands
                    .lock()
                    .unwrap()
                    .push((operation.to_owned(), payload.clone()));
                Ok(json!({
                    "turn": { "turnId": "t-1" },
                    "attempt": { "attemptId": "a-1" }
                }))
            }
        }

        let mode_provider = |mode: AuthMode| {
            Arc::new(move || AuthModeState {
                mode,
                since: 0.0,
                set_by: "test".into(),
                source: "test",
            })
        };

        // 1. Unbound conversation: forged `_coordinatorReportScope` is stripped for both human and non-human.
        for is_human in [true, false] {
            let store = Arc::new(ScopedChannelStore {
                bound_sqlite_owner: None,
                bound_tenant: Some(1),
                settings: json!({
                    "model": "mock-model",
                    COORDINATOR_SCOPE: forged,
                }),
                binding_key: None,
                project_path: project_path.clone(),
                commands: Mutex::default(),
            });
            let routes = NativeRoutes::with_store(store.clone())
                .with_data_dir(&data_dir)
                .with_auth_mode_provider(mode_provider(AuthMode::Open));
            admit_channel_turn(
                &routes,
                7,
                "conv-plain",
                AdmitTurnRequest {
                    command_id: format!("cmd-plain-{is_human}"),
                    text: "hi".into(),
                    reply_quotes: Vec::new(),
                    origin: json!({ "channel": "telegram" }),
                    is_human,
                },
            )
            .await
            .expect("admit_channel_turn");
            let cmds = store.commands.lock().unwrap();
            let cfg = cmds[0].1["config"].as_object().expect("config");
            assert!(
                !cfg.contains_key(COORDINATOR_SCOPE),
                "unbound channel turn must strip forged {COORDINATOR_SCOPE} (is_human={is_human})"
            );
        }

        // 2. Bound coordinator: forged scope is replaced with authoritative scope on attended
        //    human turns, and never stamped on non-human `virtual_user` turns.
        for is_human in [true, false] {
            let store = Arc::new(ScopedChannelStore {
                bound_sqlite_owner: None,
                bound_tenant: Some(1),
                settings: json!({
                    "model": "mock-model",
                    "projectPath": project_path,
                    COORDINATOR_SCOPE: forged,
                }),
                binding_key: Some(binding_key.clone()),
                project_path: project_path.clone(),
                commands: Mutex::default(),
            });
            let routes = NativeRoutes::with_store(store.clone())
                .with_data_dir(&data_dir)
                .with_auth_mode_provider(mode_provider(AuthMode::Open));
            admit_channel_turn(
                &routes,
                7,
                "conv-coord",
                AdmitTurnRequest {
                    command_id: format!("cmd-coord-{is_human}"),
                    text: "status".into(),
                    reply_quotes: Vec::new(),
                    origin: json!({ "channel": "telegram" }),
                    is_human,
                },
            )
            .await
            .expect("admit_channel_turn");
            let cmds = store.commands.lock().unwrap();
            let cfg = cmds[0].1["config"].as_object().expect("config");
            if is_human {
                assert_eq!(cfg.get(COORDINATOR_SCOPE), Some(&expected_scope));
            } else {
                assert!(
                    !cfg.contains_key(COORDINATOR_SCOPE),
                    "non-human bound coordinator channel turn must not carry {COORDINATOR_SCOPE}"
                );
            }
        }

        // 3. Personal-mode tenant consistency vs multi-user & SQLite.
        for (
            mode,
            sqlite_owner,
            bound_tenant,
            is_human,
            want_scope_tenant,
            want_principal_tenant,
        ) in [
            (AuthMode::Open, None, Some(1_u64), true, None, Some("1")),
            (AuthMode::Open, None, Some(1_u64), false, None, None),
            (AuthMode::Private, None, Some(1_u64), true, None, Some("1")),
            (
                AuthMode::MultiUser,
                None,
                Some(1_u64),
                true,
                Some("1"),
                Some("1"),
            ),
            (
                AuthMode::MultiUser,
                None,
                Some(1_u64),
                false,
                Some("1"),
                None,
            ),
            (AuthMode::Open, Some(7_u64), None, true, None, Some("")),
            (
                AuthMode::MultiUser,
                Some(7_u64),
                Some(99_u64),
                true,
                None,
                Some(""),
            ),
        ] {
            let store = Arc::new(ScopedChannelStore {
                bound_sqlite_owner: sqlite_owner,
                bound_tenant,
                settings: json!({ "model": "mock-model" }),
                binding_key: None,
                project_path: project_path.clone(),
                commands: Mutex::default(),
            });
            let routes = NativeRoutes::with_store(store.clone())
                .with_data_dir(&data_dir)
                .with_auth_mode_provider(mode_provider(mode));
            admit_channel_turn(
                &routes,
                7,
                "conv-tenant",
                AdmitTurnRequest {
                    command_id: format!("cmd-{}-{is_human}", mode.as_str()),
                    text: "hello".into(),
                    reply_quotes: Vec::new(),
                    origin: json!({ "channel": "telegram" }),
                    is_human,
                },
            )
            .await
            .expect("admit_channel_turn");
            let cmds = store.commands.lock().unwrap();
            let cfg = cmds[0].1["config"].as_object().expect("config");
            assert_eq!(
                cfg.get(ATTEMPT_SCOPE),
                Some(&capture_attempt_scope(7, want_scope_tenant, "conv-tenant")),
                "mode={mode:?} sqlite_owner={sqlite_owner:?} bound_tenant={bound_tenant:?} is_human={is_human}"
            );
            assert_eq!(
                cfg.get("_turnPrincipalTenantId").and_then(Value::as_str),
                want_principal_tenant,
                "mode={mode:?} sqlite_owner={sqlite_owner:?} bound_tenant={bound_tenant:?} is_human={is_human}"
            );
        }
    }

    #[tokio::test]
    async fn admit_channel_turn_human_reply_auto_closes_proactive_question_while_nonhuman_does_not()
    {
        struct ChannelQuestionStore {
            records: std::sync::Mutex<HashMap<(String, String), (Value, i64)>>,
        }
        impl ApiStoragePort for ChannelQuestionStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "conversation.get" => Ok(json!({
                        "metadata": { "rev": 1, "settings": { "model": "mock-model" } }
                    })),
                    "record.get" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        Ok(self
                            .records
                            .lock()
                            .unwrap()
                            .get(&(ns.to_owned(), key.to_owned()))
                            .map(|(v, ver)| json!({ "key": key, "value": v, "version": ver }))
                            .unwrap_or(Value::Null))
                    }
                    _ => Ok(Value::Null),
                }
            }
            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "turn.create_pair" => Ok(json!({
                        "turn": { "turnId": "turn-chan-42" },
                        "attempt": { "attemptId": "att-chan-42" }
                    })),
                    "record.put" => {
                        let ns = payload
                            .get("namespace")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                        let val = payload.get("value").cloned().unwrap_or(Value::Null);
                        let mut guard = self.records.lock().unwrap();
                        let next_ver = guard
                            .get(&(ns.to_owned(), key.to_owned()))
                            .map(|(_, v)| v + 1)
                            .unwrap_or(1);
                        guard.insert((ns.to_owned(), key.to_owned()), (val, next_ver));
                        Ok(json!({ "version": next_ver }))
                    }
                    _ => Ok(json!({ "ok": true })),
                }
            }
        }

        let store = Arc::new(ChannelQuestionStore {
            records: std::sync::Mutex::new(HashMap::from([(
                (
                    crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                    "7:coord-ch:hg_ch_1".to_owned(),
                ),
                (
                    json!({
                        "owner": 7,
                        "coordinatorId": "coord-ch",
                        "guidanceId": "hg_ch_1",
                        "blocking": false,
                        "status": "open",
                        "question": "Proceed from Feishu?"
                    }),
                    1i64,
                ),
            )])),
        });
        let data_dir = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

        // Non-human channel turn carrying guidanceId MUST NOT auto-close owner question.
        admit_channel_turn(
            &routes,
            7,
            "coord-ch",
            AdmitTurnRequest {
                command_id: "cmd-nonhuman".into(),
                text: "automated observation".into(),
                reply_quotes: Vec::new(),
                origin: json!({ "guidanceId": "hg_ch_1" }),
                is_human: false,
            },
        )
        .await
        .expect("nonhuman admit ok");
        assert_eq!(
            store
                .records
                .lock()
                .unwrap()
                .get(&(
                    crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                    "7:coord-ch:hg_ch_1".to_owned()
                ))
                .unwrap()
                .0["status"],
            json!("open")
        );

        // Authenticated human owner reply closes the matching question atomically.
        admit_channel_turn(
            &routes,
            7,
            "coord-ch",
            AdmitTurnRequest {
                command_id: "cmd-human-ans".into(),
                text: "Go ahead".into(),
                reply_quotes: Vec::new(),
                origin: json!({ "initiator": "human", "answersQuestionId": "hg_ch_1" }),
                is_human: true,
            },
        )
        .await
        .expect("human admit ok");
        let closed = store
            .records
            .lock()
            .unwrap()
            .get(&(
                crate::routes::router::QUESTIONS_NAMESPACE.to_owned(),
                "7:coord-ch:hg_ch_1".to_owned(),
            ))
            .unwrap()
            .0
            .clone();
        assert_eq!(closed["status"], json!("answered"));
        assert!(closed["answeredAt"].as_i64().unwrap_or(0) > 0);
        assert_eq!(closed["answeredByTurnId"], json!("turn-chan-42"));
    }
}
