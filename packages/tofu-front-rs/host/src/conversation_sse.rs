//! Native Phase 1 Rust SSE owner for `/api/v4/conversation-events`
//! (multiplexed) and `/api/v4/conversations/{conversationId}/events` (single).
//!
//! Mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs`, `packages/tofu-conversation-sync/src`,
//! `packages/tofu-conversation-sync/src`, `packages/tofu-conversation-sync/src`, and
//! `packages/tofu-conversation-sync/src` against `contracts/conversation_sync_v3.yaml`
//! and `contracts/storage_v2.json`.
//!
//! Design invariants:
//! - Streaming only: every SSE frame is emitted directly onto the response body
//!   channel without whole-stream buffering (bounded catch-up window only when
//!   `windowBytes` is explicitly requested without `cursorSource=snapshot`).
//! - Explicit tenant/owner isolation: every `turn.sync.changes` / `event.list`
//!   query and every cursor fingerprint uses the validated principal's explicit
//!   `owner_user_id`; absent/non-positive owner fails closed with 401.
//! - Cooperative disconnect cancellation: dropping the HTTP response body
//!   immediately closes every subscription, aborts backoff waits, and cancels
//!   any in-flight `tofu_storage_client::Cancellation` socket handle.
//! - Zero hardware caps and zero new environment knobs.

use crate::auth::AuthContext;
use crate::{BoxBody, BoxError};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use http::{HeaderMap, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_storage_client::{Cancellation, StorageError, StorageV2Client};
use tokio::sync::{mpsc, Notify};

/// Contract constants from `contracts/conversation_sync_v3.yaml` and
/// `contracts/storage_v2.json`.
pub const HEARTBEAT_INTERVAL_MS: u64 = 15_000;
pub const WINDOW_BYTES_MIN: u64 = 65_536;
pub const WINDOW_BYTES_MAX: u64 = 16_777_216;
pub const MAX_STREAM_GENERATION: i64 = 2_147_483_647;
pub const CHANGES_PAGE_LIMIT: u64 = 500;
pub const MAX_CURSOR_CHARS: usize = 128;
const HEX_DIGITS: usize = 16;
const NO_DIGEST: &str = "-";
const OWNER_HISTORY_CAPACITY: usize = 4096;
const WATCH_FORMAT: &str = "storage.conversation-watch/v1";
const WATCH_FAILURE_BACKOFF_MS: u64 = 250;
const EVENT_FORMAT_VERSION: i64 = 1;
const ATTEMPT_EVIDENCE_REFERENCE_KEY: &str = "eventRef";

const BROWSER_PRIVATE_TOOL_ROUND_FIELDS: [&str; 3] = [
    "_responsesItems",
    "_anthropicContentBlocks",
    "thinkingSignature",
];
const BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS: [&str; 1] = ["signature"];
/// `TurnOrigin.initiator` enum from `contracts/conversation_sync_v3.yaml`.
const VALID_ORIGIN_INITIATORS: [&str; 9] = [
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];
/// `TurnOrigin` properties from `contracts/conversation_sync_v3.yaml`.
const VALID_ORIGIN_FIELDS: [&str; 10] = [
    "blockId",
    "initiator",
    "sourceConversationId",
    "peerHuman",
    "brain",
    "autopilotRunId",
    "boardTaskId",
    "scheduledTaskId",
    "channel",
    "forwardedFrom",
];

const HEADER_X_ACCEL_BUFFERING: HeaderName = HeaderName::from_static("x-accel-buffering");
const HEADER_X_TOFU_TASK_KIND: HeaderName = HeaderName::from_static("x-tofu-task-kind");
const HEADER_X_TOFU_CONTRACT: HeaderName = HeaderName::from_static("x-tofu-contract");
const HEADER_X_TOFU_STREAM_ADMISSION: HeaderName =
    HeaderName::from_static("x-tofu-stream-admission");
const HEADER_LAST_EVENT_ID: HeaderName = HeaderName::from_static("last-event-id");

static NEXT_SUB_ID: AtomicU64 = AtomicU64::new(1);

// ── Cursor codec (byte-identical to packages/tofu-conversation-sync/src) ──

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplayPosition {
    pub sequence: i64,
    pub epoch: String,
    pub digest: String,
}

impl ReplayPosition {
    pub fn start() -> Self {
        Self {
            sequence: 0,
            epoch: String::new(),
            digest: String::new(),
        }
    }
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Whether `value` is a 16-hex lineage epoch or digest as reported by storage.
pub fn is_lineage_value(value: &str) -> bool {
    is_hex(value, HEX_DIGITS)
}

/// Stable `sha256(f"{user_id}:{conversation_id}")[:16]` scope fingerprint.
pub fn scope_fingerprint(conversation_id: &str, user_id: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{user_id}:{conversation_id}").as_bytes());
    let encoded = hex::encode(hasher.finalize());
    encoded[..16].to_owned()
}

fn base36_encode(value: i64) -> Result<String, &'static str> {
    if value < 0 {
        return Err("cursor sequence cannot be negative");
    }
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut number = value as u64;
    if number == 0 {
        return Ok("0".to_owned());
    }
    let mut digits = Vec::new();
    while number > 0 {
        digits.push(ALPHABET[(number % 36) as usize]);
        number /= 36;
    }
    digits.reverse();
    Ok(String::from_utf8(digits).expect("base36 is ASCII"))
}

fn base36_decode(value: &str) -> Option<i64> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
    {
        return None;
    }
    let mut number: i64 = 0;
    for byte in value.bytes() {
        let digit = match byte {
            b'0'..=b'9' => i64::from(byte - b'0'),
            b'a'..=b'z' => i64::from(byte - b'a') + 10,
            _ => return None,
        };
        number = number.checked_mul(36)?.checked_add(digit)?;
    }
    Some(number)
}

pub fn encode_cursor(
    conversation_id: &str,
    user_id: i64,
    position: &ReplayPosition,
) -> Result<String, &'static str> {
    let scope = scope_fingerprint(conversation_id, user_id);
    encode_cursor_with_scope(&scope, position)
}

fn encode_cursor_with_scope(
    scope: &str,
    position: &ReplayPosition,
) -> Result<String, &'static str> {
    if !is_lineage_value(&position.epoch)
        || (!position.digest.is_empty() && !is_lineage_value(&position.digest))
    {
        return Err("a replay cursor needs its authority epoch and change digest");
    }
    let sequence = base36_encode(position.sequence)?;
    let digest = if position.digest.is_empty() {
        NO_DIGEST
    } else {
        &position.digest
    };
    Ok(format!("c2.{scope}.{}.{sequence}.{digest}", position.epoch,))
}

pub fn stream_start_cursor(conversation_id: &str, user_id: i64) -> String {
    format!("c1.{}.0", scope_fingerprint(conversation_id, user_id))
}

pub fn decode_cursor(
    conversation_id: &str,
    user_id: i64,
    cursor: Option<&str>,
) -> Result<ReplayPosition, &'static str> {
    let Some(cursor) = cursor.filter(|value| !value.is_empty()) else {
        return Ok(ReplayPosition::start());
    };
    if cursor.len() > MAX_CURSOR_CHARS {
        return Err("cursor_invalid");
    }
    let scope = scope_fingerprint(conversation_id, user_id);
    let parts: Vec<&str> = cursor.split('.').collect();
    if parts.len() == 5
        && parts[0] == "c2"
        && parts[1] == scope
        && is_hex(parts[2], HEX_DIGITS)
        && (is_hex(parts[4], HEX_DIGITS) || parts[4] == NO_DIGEST)
    {
        if let Some(sequence) = base36_decode(parts[3]) {
            return Ok(ReplayPosition {
                sequence,
                epoch: parts[2].to_owned(),
                digest: if parts[4] == NO_DIGEST {
                    String::new()
                } else {
                    parts[4].to_owned()
                },
            });
        }
    }
    if parts.len() == 3 && parts[0] == "c1" && parts[1] == scope {
        if let Some(sequence) = base36_decode(parts[2]) {
            return Ok(ReplayPosition {
                sequence,
                epoch: String::new(),
                digest: String::new(),
            });
        }
    }
    Err("cursor_invalid")
}

// ── Storage Port & Production Implementation ──────────────────────────

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangesRequest {
    pub conversation_id: String,
    pub user_id: i64,
    pub after: i64,
    pub limit: u64,
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyncStorageError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
}

impl SyncStorageError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
            retry_after_ms: None,
        }
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new("database_protocol_error", message, false)
    }

    /// Mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs`.
    pub fn is_degradable_read_failure(&self) -> bool {
        self.retryable
            || matches!(
                self.code.as_str(),
                "database_timeout" | "database_busy" | "database_unavailable"
            )
    }

    /// Mirrors `packages/tofu-core-rs/src`.
    pub fn http_status(&self) -> StatusCode {
        match self.code.as_str() {
            "database_not_found" => StatusCode::NOT_FOUND,
            "database_invalid_payload" => StatusCode::BAD_REQUEST,
            "database_unsupported" => StatusCode::UNPROCESSABLE_ENTITY,
            "storage_payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            "database_forbidden" => StatusCode::FORBIDDEN,
            "database_conflict"
            | "conversation_authority_conflict"
            | "turn_projection_stale"
            | "turn_in_progress"
            | "turn_parent_invalid"
            | "turn_lane_advanced"
            | "turn_superseded_by_human"
            | "turn_later_turns_unacknowledged"
            | "turn_later_turns_changed" => StatusCode::CONFLICT,
            "database_busy" | "database_unavailable" | "database_timeout" => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<StorageError> for SyncStorageError {
    fn from(error: StorageError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            retry_after_ms: error.retry_after_ms,
        }
    }
}

/// Port for durable conversation-sync reads and optional commit-watch wakes.
/// Production uses [`StorageConversationSyncStore`]; tests inject a mock store.
pub trait ConversationSyncStore: Send + Sync + 'static {
    fn changes(
        &self,
        request: &ChangesRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<Value>, SyncStorageError>;

    /// Pipelined batch fetch for initial multiplexed `turn.sync.changes` reads.
    /// Production overrides this with `StorageV2Client::query_many` so N streams
    /// connecting together execute one pipelined exchange instead of N serial
    /// round-trips while preserving per-conversation errors.
    fn changes_batch(
        &self,
        requests: &[ChangesRequest],
        cancellation: Option<&Cancellation>,
    ) -> Vec<Result<Option<Value>, SyncStorageError>> {
        requests
            .iter()
            .map(|request| self.changes(request, cancellation))
            .collect()
    }

    fn task_event(
        &self,
        _task_id: &str,
        _sequence: i64,
        _user_id: i64,
    ) -> Result<Option<Value>, SyncStorageError> {
        Ok(None)
    }

    /// Pipelined batch fetch for referenced task events in one changes page.
    /// Production overrides this with `StorageV2Client::query_many` so a page
    /// with N referenced `attempt.event` items executes one pipelined exchange
    /// instead of N sequential blocking round-trips.
    fn task_events_batch(
        &self,
        refs: &[(&str, i64)],
        user_id: i64,
    ) -> Result<Vec<Option<Value>>, SyncStorageError> {
        let mut out = Vec::with_capacity(refs.len());
        for &(task_id, sequence) in refs {
            out.push(self.task_event(task_id, sequence, user_id)?);
        }
        Ok(out)
    }

    fn conversation_watch(
        &self,
        _cursor: Value,
        _deadline_unix_ms: u64,
        _cancellation: Option<&Cancellation>,
    ) -> Option<Result<Value, SyncStorageError>> {
        None
    }

    /// Optional native async `changes` query (zero `spawn_blocking` on TofuDB).
    fn changes_async<'a>(
        &'a self,
        _request: &'a ChangesRequest,
        _cancellation: Option<Arc<Cancellation>>,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Option<Value>, SyncStorageError>>
                    + Send
                    + 'a,
            >,
        >,
    > {
        None
    }

    /// Optional native async pipelined batch fetch for `turn.sync.changes`.
    fn changes_batch_async<'a>(
        &'a self,
        _requests: &'a [ChangesRequest],
        _cancellation: Option<Arc<Cancellation>>,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Vec<Result<Option<Value>, SyncStorageError>>>
                    + Send
                    + 'a,
            >,
        >,
    > {
        None
    }

    /// Optional native async pipelined batch fetch for referenced task events.
    fn task_events_batch_async<'a>(
        &'a self,
        _refs: &'a [(String, i64)],
        _user_id: i64,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<Option<Value>>, SyncStorageError>>
                    + Send
                    + 'a,
            >,
        >,
    > {
        None
    }

    /// Optional native async long-poll commit watch (eliminates permanently
    /// parked OS thread in `ConversationSse::ensure_watch_started`).
    fn conversation_watch_async<'a>(
        &'a self,
        _cursor: Value,
        _deadline_unix_ms: u64,
        _cancellation: Option<Arc<Cancellation>>,
    ) -> Option<
        std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Value, SyncStorageError>> + Send + 'a>,
        >,
    > {
        None
    }
}

/// Production store backed by `tofu_storage_client::StorageV2Client`.
pub struct StorageConversationSyncStore {
    client: Arc<StorageV2Client>,
}

impl StorageConversationSyncStore {
    pub fn new(client: Arc<StorageV2Client>) -> Self {
        Self { client }
    }
}

fn changes_payload(request: &ChangesRequest) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(request.conversation_id.clone()),
    );
    payload.insert("user_id".to_owned(), Value::from(request.user_id));
    payload.insert("after".to_owned(), Value::from(request.after));
    payload.insert("limit".to_owned(), Value::from(request.limit));
    if let Some(max_bytes) = request.max_bytes {
        payload.insert("max_bytes".to_owned(), Value::from(max_bytes));
    }
    payload
}

fn decode_changes_result(
    result: Result<Value, StorageError>,
) -> Result<Option<Value>, SyncStorageError> {
    let result = result.map_err(SyncStorageError::from)?;
    if result.is_null() {
        return Ok(None);
    }
    if !result.is_object() {
        return Err(SyncStorageError::protocol(
            "Invalid conversation sync change result",
        ));
    }
    Ok(Some(result))
}

impl ConversationSyncStore for StorageConversationSyncStore {
    fn changes(
        &self,
        request: &ChangesRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<Value>, SyncStorageError> {
        let payload = changes_payload(request);
        let result = self
            .client
            .query("turn.sync.changes", Some(&payload), None, cancellation);
        decode_changes_result(result)
    }

    fn changes_batch(
        &self,
        requests: &[ChangesRequest],
        cancellation: Option<&Cancellation>,
    ) -> Vec<Result<Option<Value>, SyncStorageError>> {
        if requests.is_empty() {
            return Vec::new();
        }
        if requests.len() == 1 {
            return vec![self.changes(&requests[0], cancellation)];
        }
        let batch: Vec<(String, Option<Map<String, Value>>)> = requests
            .iter()
            .map(|request| {
                (
                    "turn.sync.changes".to_owned(),
                    Some(changes_payload(request)),
                )
            })
            .collect();
        self.client
            .query_many(&batch, None)
            .into_iter()
            .map(decode_changes_result)
            .collect()
    }

    fn task_event(
        &self,
        task_id: &str,
        sequence: i64,
        user_id: i64,
    ) -> Result<Option<Value>, SyncStorageError> {
        let mut payload = Map::new();
        payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
        payload.insert(
            "after_sequence".to_owned(),
            Value::from(sequence.saturating_sub(1)),
        );
        payload.insert("limit".to_owned(), Value::from(1u64));
        payload.insert("user_id".to_owned(), Value::from(user_id));
        let result = self
            .client
            .query("event.list", Some(&payload), None, None)
            .map_err(SyncStorageError::from)?;
        Ok(decode_task_event_result(&result, sequence))
    }

    fn task_events_batch(
        &self,
        refs: &[(&str, i64)],
        user_id: i64,
    ) -> Result<Vec<Option<Value>>, SyncStorageError> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        if refs.len() == 1 {
            let (task_id, sequence) = refs[0];
            return Ok(vec![self.task_event(task_id, sequence, user_id)?]);
        }
        let mut requests: Vec<(String, Option<Map<String, Value>>)> =
            Vec::with_capacity(refs.len());
        for &(task_id, sequence) in refs {
            let mut payload = Map::new();
            payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
            payload.insert(
                "after_sequence".to_owned(),
                Value::from(sequence.saturating_sub(1)),
            );
            payload.insert("limit".to_owned(), Value::from(1u64));
            payload.insert("user_id".to_owned(), Value::from(user_id));
            requests.push(("event.list".to_owned(), Some(payload)));
        }
        let responses = self.client.query_many(&requests, None);
        let mut out = Vec::with_capacity(refs.len());
        for (item, &(_, sequence)) in responses.into_iter().zip(refs.iter()) {
            let result = item.map_err(SyncStorageError::from)?;
            out.push(decode_task_event_result(&result, sequence));
        }
        Ok(out)
    }

    fn conversation_watch(
        &self,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> Option<Result<Value, SyncStorageError>> {
        Some(
            self.client
                .conversation_watch(cursor, deadline_unix_ms, cancellation)
                .map_err(SyncStorageError::from),
        )
    }

    fn changes_async<'a>(
        &'a self,
        request: &'a ChangesRequest,
        cancellation: Option<Arc<Cancellation>>,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Option<Value>, SyncStorageError>>
                    + Send
                    + 'a,
            >,
        >,
    > {
        if !self.client.has_async_mux() {
            return None;
        }
        let payload = changes_payload(request);
        Some(Box::pin(async move {
            let result = self
                .client
                .query_async(
                    "turn.sync.changes",
                    Some(&payload),
                    None,
                    cancellation.as_ref(),
                )
                .await;
            decode_changes_result(result)
        }))
    }

    fn changes_batch_async<'a>(
        &'a self,
        requests: &'a [ChangesRequest],
        cancellation: Option<Arc<Cancellation>>,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Vec<Result<Option<Value>, SyncStorageError>>>
                    + Send
                    + 'a,
            >,
        >,
    > {
        if !self.client.has_async_mux() {
            return None;
        }
        Some(Box::pin(async move {
            if requests.is_empty() {
                return Vec::new();
            }
            if requests.len() == 1 {
                let payload = changes_payload(&requests[0]);
                let result = self
                    .client
                    .query_async(
                        "turn.sync.changes",
                        Some(&payload),
                        None,
                        cancellation.as_ref(),
                    )
                    .await;
                return vec![decode_changes_result(result)];
            }
            let batch: Vec<(String, Option<Map<String, Value>>)> = requests
                .iter()
                .map(|request| {
                    (
                        "turn.sync.changes".to_owned(),
                        Some(changes_payload(request)),
                    )
                })
                .collect();
            self.client
                .query_many_async(&batch, None)
                .await
                .into_iter()
                .map(decode_changes_result)
                .collect()
        }))
    }

    fn task_events_batch_async<'a>(
        &'a self,
        refs: &'a [(String, i64)],
        user_id: i64,
    ) -> Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<Vec<Option<Value>>, SyncStorageError>>
                    + Send
                    + 'a,
            >,
        >,
    > {
        if !self.client.has_async_mux() {
            return None;
        }
        Some(Box::pin(async move {
            if refs.is_empty() {
                return Ok(Vec::new());
            }
            let mut requests: Vec<(String, Option<Map<String, Value>>)> =
                Vec::with_capacity(refs.len());
            for (task_id, sequence) in refs {
                let mut payload = Map::new();
                payload.insert("task_id".to_owned(), Value::String(task_id.clone()));
                payload.insert(
                    "after_sequence".to_owned(),
                    Value::from(sequence.saturating_sub(1)),
                );
                payload.insert("limit".to_owned(), Value::from(1u64));
                payload.insert("user_id".to_owned(), Value::from(user_id));
                requests.push(("event.list".to_owned(), Some(payload)));
            }
            let responses = self.client.query_many_async(&requests, None).await;
            let mut out = Vec::with_capacity(refs.len());
            for (item, &(_, sequence)) in responses.into_iter().zip(refs.iter()) {
                let result = item.map_err(SyncStorageError::from)?;
                out.push(decode_task_event_result(&result, sequence));
            }
            Ok(out)
        }))
    }

    fn conversation_watch_async<'a>(
        &'a self,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<Arc<Cancellation>>,
    ) -> Option<
        std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Value, SyncStorageError>> + Send + 'a>,
        >,
    > {
        if !self.client.has_async_mux() {
            return None;
        }
        Some(Box::pin(async move {
            self.client
                .conversation_watch_async(cursor, deadline_unix_ms, cancellation.as_ref())
                .await
                .map_err(SyncStorageError::from)
        }))
    }
}

fn event_is_readable(event: &Map<String, Value>) -> bool {
    match event.get("v") {
        None => true,
        Some(Value::Number(number)) => number
            .as_i64()
            .is_some_and(|version| version <= EVENT_FORMAT_VERSION),
        _ => true,
    }
}

// ── Wake Broker & Generation Supersession ─────────────────────────────

type ScopeKey = (i64, String);
type OwnerKey = (String, String, String);

pub struct ConversationWakeSubscription {
    id: u64,
    scope: ScopeKey,
    owner_key: Option<OwnerKey>,
    broker: Arc<ConversationWakeBroker>,
    notify: Notify,
    wake_pending: AtomicBool,
    closed: AtomicBool,
    close_reason: Mutex<String>,
    cancellation: Arc<Cancellation>,
}

impl ConversationWakeSubscription {
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn close_reason(&self) -> String {
        let reason = self
            .close_reason
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if reason.is_empty() {
            "closed".to_owned()
        } else {
            reason
        }
    }

    pub fn cancellation(&self) -> &Arc<Cancellation> {
        &self.cancellation
    }

    pub fn wake(&self) {
        if self.is_closed() {
            return;
        }
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            self.notify.notify_waiters();
        }
    }

    /// Wait until woken by a commit hint, closed, or `timeout` elapses.
    /// Returns `true` iff woken for a fresh durable change read.
    pub async fn wait(&self, timeout: Duration) -> bool {
        if self.is_closed() {
            return false;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_closed() {
            return false;
        }
        if self.wake_pending.swap(false, Ordering::AcqRel) {
            return !self.is_closed();
        }
        if timeout.is_zero() {
            return false;
        }
        tokio::select! {
            _ = notified => {
                self.wake_pending.store(false, Ordering::Release);
                !self.is_closed()
            }
            _ = tokio::time::sleep(timeout) => false,
        }
    }

    pub fn close(&self, reason: &str) -> bool {
        if self.closed.swap(true, Ordering::AcqRel) {
            return false;
        }
        {
            let mut slot = self
                .close_reason
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *slot = if reason.is_empty() {
                "closed".to_owned()
            } else {
                reason.to_owned()
            };
        }
        self.cancellation.cancel();
        self.broker
            .unsubscribe(self.id, &self.scope, self.owner_key.as_ref());
        self.notify.notify_waiters();
        true
    }
}

struct OwnerBrokerState {
    subscriptions: HashMap<String, HashMap<u64, Arc<ConversationWakeSubscription>>>,
    latest_sequence: HashMap<String, i64>,
    stream_owners: HashMap<OwnerKey, Arc<ConversationWakeSubscription>>,
    owner_generations: HashMap<OwnerKey, i64>,
    // Eviction order containing ONLY inactive OwnerKeys (those absent from
    // `stream_owners`), so trimming is an O(1) `pop_first` and never scans
    // across active streams.
    inactive_owner_order: BTreeSet<(u64, OwnerKey)>,
    inactive_owner_ticks: HashMap<OwnerKey, u64>,
    owner_clock: u64,
    owner_history_capacity: usize,
}

impl OwnerBrokerState {
    fn new(owner_history_capacity: usize) -> Self {
        Self {
            subscriptions: HashMap::new(),
            latest_sequence: HashMap::new(),
            stream_owners: HashMap::new(),
            owner_generations: HashMap::new(),
            inactive_owner_order: BTreeSet::new(),
            inactive_owner_ticks: HashMap::new(),
            owner_clock: 0,
            owner_history_capacity: owner_history_capacity.max(1),
        }
    }

    fn mark_owner_active(&mut self, key: &OwnerKey) {
        if let Some(old_tick) = self.inactive_owner_ticks.remove(key) {
            self.inactive_owner_order.remove(&(old_tick, key.clone()));
        }
    }

    fn mark_owner_inactive(&mut self, key: &OwnerKey) {
        if !self.owner_generations.contains_key(key) {
            return;
        }
        self.owner_clock += 1;
        let tick = self.owner_clock;
        if let Some(old_tick) = self.inactive_owner_ticks.insert(key.clone(), tick) {
            self.inactive_owner_order.remove(&(old_tick, key.clone()));
        }
        self.inactive_owner_order.insert((tick, key.clone()));
    }

    fn trim_owner_history(&mut self) {
        while self.owner_generations.len() > self.owner_history_capacity {
            let Some((_, key)) = self.inactive_owner_order.pop_first() else {
                return;
            };
            self.inactive_owner_ticks.remove(&key);
            self.owner_generations.remove(&key);
        }
    }
}

pub(crate) type ScopeListener = dyn Fn(Option<&[ScopeKey]>) + Send + Sync;

pub struct ConversationWakeBroker {
    owners: std::sync::RwLock<HashMap<i64, Arc<Mutex<OwnerBrokerState>>>>,
    scope_listeners: Mutex<Vec<Arc<ScopeListener>>>,
}

impl ConversationWakeBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            owners: std::sync::RwLock::new(HashMap::new()),
            scope_listeners: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn add_scope_listener(&self, listener: Arc<ScopeListener>) {
        self.scope_listeners
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(listener);
    }

    fn owner_shard(&self, user_id: i64) -> Option<Arc<Mutex<OwnerBrokerState>>> {
        self.owners
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&user_id)
            .cloned()
    }

    fn get_or_create_owner_shard(&self, user_id: i64) -> Arc<Mutex<OwnerBrokerState>> {
        if let Some(shard) = self.owner_shard(user_id) {
            return shard;
        }
        let mut owners = self
            .owners
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        Arc::clone(
            owners.entry(user_id).or_insert_with(|| {
                Arc::new(Mutex::new(OwnerBrokerState::new(OWNER_HISTORY_CAPACITY)))
            }),
        )
    }

    pub fn subscribe(
        self: &Arc<Self>,
        user_id: i64,
        conversation_id: &str,
        principal_key: &str,
        stream_client_id: &str,
        stream_generation: i64,
    ) -> Arc<ConversationWakeSubscription> {
        let id = NEXT_SUB_ID.fetch_add(1, Ordering::Relaxed);
        let scope = (user_id, conversation_id.to_owned());
        let owner_key = if stream_client_id.is_empty() {
            None
        } else {
            Some((
                principal_key.to_owned(),
                conversation_id.to_owned(),
                stream_client_id.to_owned(),
            ))
        };
        let subscription = Arc::new(ConversationWakeSubscription {
            id,
            scope: scope.clone(),
            owner_key: owner_key.clone(),
            broker: Arc::clone(self),
            notify: Notify::new(),
            wake_pending: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            close_reason: Mutex::new(String::new()),
            cancellation: Arc::new(Cancellation::new()),
        });

        let mut stale = false;
        let mut previous: Option<Arc<ConversationWakeSubscription>> = None;
        {
            let shard = self.get_or_create_owner_shard(user_id);
            let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            if let Some(key) = &owner_key {
                if let Some(&latest) = state.owner_generations.get(key) {
                    if stream_generation < latest {
                        stale = true;
                    }
                }
                if !stale {
                    state
                        .owner_generations
                        .insert(key.clone(), stream_generation);
                    state.mark_owner_active(key);
                    previous = state
                        .stream_owners
                        .insert(key.clone(), Arc::clone(&subscription));
                    state.trim_owner_history();
                }
            }
            if !stale {
                state
                    .subscriptions
                    .entry(conversation_id.to_owned())
                    .or_default()
                    .insert(id, Arc::clone(&subscription));
            }
        }
        if stale {
            subscription.close("stale_generation");
        } else if let Some(prev) = previous {
            prev.close("superseded");
        }
        subscription
    }

    fn unsubscribe(&self, id: u64, scope: &ScopeKey, owner_key: Option<&OwnerKey>) {
        let Some(shard) = self.owner_shard(scope.0) else {
            return;
        };
        let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(entries) = state.subscriptions.get_mut(&scope.1) {
            entries.remove(&id);
            if entries.is_empty() {
                state.subscriptions.remove(&scope.1);
                state.latest_sequence.remove(&scope.1);
            }
        }
        if let Some(key) = owner_key {
            if state
                .stream_owners
                .get(key)
                .is_some_and(|current| current.id == id)
            {
                state.stream_owners.remove(key);
                state.mark_owner_inactive(key);
            }
        }
        state.trim_owner_history();
    }

    /// Wake every active subscriber for `(user_id, conversation_id)`.
    pub fn wake(&self, user_id: i64, conversation_id: &str, sequence: Option<i64>) {
        let Some(shard) = self.owner_shard(user_id) else {
            return;
        };
        let subscribers: Vec<Arc<ConversationWakeSubscription>> = {
            let mut state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            if !state
                .subscriptions
                .get(conversation_id)
                .is_some_and(|entries| !entries.is_empty())
            {
                return;
            }
            if let Some(seq) = sequence {
                let prev = state
                    .latest_sequence
                    .get(conversation_id)
                    .copied()
                    .unwrap_or(-1);
                if seq <= prev {
                    return;
                }
                if let Some(slot) = state.latest_sequence.get_mut(conversation_id) {
                    *slot = seq;
                } else {
                    state
                        .latest_sequence
                        .insert(conversation_id.to_owned(), seq);
                }
            }
            state
                .subscriptions
                .get(conversation_id)
                .map(|entries| entries.values().cloned().collect())
                .unwrap_or_default()
        };
        for subscriber in subscribers {
            subscriber.wake();
        }
    }

    /// Invalidate specific scopes or (`None`) every active subscriber after an
    /// authority epoch change or commit-watch gap.
    pub fn invalidate(&self, scopes: Option<&[(i64, String)]>) {
        let subscribers: Vec<Arc<ConversationWakeSubscription>> = match scopes {
            None => {
                let shards: Vec<Arc<Mutex<OwnerBrokerState>>> = self
                    .owners
                    .read()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .values()
                    .cloned()
                    .collect();
                let mut out = Vec::new();
                for shard in shards {
                    let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
                    out.extend(
                        state
                            .subscriptions
                            .values()
                            .flat_map(|entries| entries.values().cloned()),
                    );
                }
                out
            }
            Some(scopes) => {
                let mut out = Vec::new();
                for (user_id, conversation_id) in scopes {
                    let Some(shard) = self.owner_shard(*user_id) else {
                        continue;
                    };
                    let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
                    if let Some(entries) = state.subscriptions.get(conversation_id) {
                        out.extend(entries.values().cloned());
                    }
                }
                out
            }
        };
        for subscriber in subscribers {
            subscriber.wake();
        }
    }

    /// Close every active subscriber with `reason`, returning how many this
    /// call closed. Server shutdown uses this so open streams end with their
    /// typed `stream.closed` frame instead of holding the front door's
    /// connection drain until its timeout.
    pub fn close_all(&self, reason: &str) -> usize {
        let shards: Vec<Arc<Mutex<OwnerBrokerState>>> = self
            .owners
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        let mut subscribers = Vec::new();
        for shard in shards {
            let state = shard.lock().unwrap_or_else(|poison| poison.into_inner());
            subscribers.extend(
                state
                    .subscriptions
                    .values()
                    .flat_map(|entries| entries.values().cloned()),
            );
        }
        let mut closed = 0;
        for subscriber in subscribers {
            if subscriber.close(reason) {
                closed += 1;
            }
        }
        closed
    }

    fn committed_scopes(&self, scopes: Option<&[ScopeKey]>) {
        self.invalidate(scopes);
        let listeners: Vec<Arc<ScopeListener>> = self
            .scope_listeners
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        for listener in listeners {
            listener(scopes);
        }
    }

    /// Active subscriber count for diagnostics and tests.
    pub fn active_count(&self) -> usize {
        let shards: Vec<Arc<Mutex<OwnerBrokerState>>> = self
            .owners
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        shards
            .into_iter()
            .map(|shard| {
                shard
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .subscriptions
                    .values()
                    .map(HashMap::len)
                    .sum::<usize>()
            })
            .sum()
    }
}

// ── Streaming Body + Disconnect Cancellation ──────────────────────────

struct SubscriptionCloseGuard {
    subscription: Option<Arc<ConversationWakeSubscription>>,
    reason: &'static str,
}

impl SubscriptionCloseGuard {
    fn new(subscription: Arc<ConversationWakeSubscription>, reason: &'static str) -> Self {
        Self {
            subscription: Some(subscription),
            reason,
        }
    }

    fn disarm(&mut self) {
        self.subscription = None;
    }
}

impl Drop for SubscriptionCloseGuard {
    fn drop(&mut self) {
        if let Some(sub) = self.subscription.take() {
            sub.close(self.reason);
        }
    }
}

struct DisconnectGroup {
    cancelled: AtomicBool,
    notify: Notify,
    subscriptions: Mutex<Vec<Arc<ConversationWakeSubscription>>>,
}

impl DisconnectGroup {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
            subscriptions: Mutex::new(Vec::new()),
        })
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn register(&self, subscription: Arc<ConversationWakeSubscription>) {
        let mut list = self
            .subscriptions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.is_cancelled() {
            drop(list);
            subscription.close("client_disconnected");
            return;
        }
        list.push(subscription);
    }

    fn cancel_all(&self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        let subs: Vec<Arc<ConversationWakeSubscription>> = {
            let mut list = self
                .subscriptions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *list)
        };
        for sub in subs {
            sub.close("client_disconnected");
        }
        self.notify.notify_waiters();
    }

    async fn wait_cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    async fn sleep_or_cancelled(&self, duration: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return true;
        }
        tokio::select! {
            _ = notified => true,
            _ = tokio::time::sleep(duration) => self.is_cancelled(),
        }
    }
}

struct SseChannelBody {
    rx: mpsc::Receiver<Bytes>,
    disconnect: Arc<DisconnectGroup>,
}

impl Drop for SseChannelBody {
    fn drop(&mut self) {
        self.disconnect.cancel_all();
    }
}

impl hyper::body::Body for SseChannelBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(hyper::body::Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

// ── Configuration & Owner ─────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct ConversationSseConfig {
    pub heartbeat_interval: Duration,
    pub watch_backoff: Duration,
    pub server_boot_id: String,
}

impl Default for ConversationSseConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_millis(HEARTBEAT_INTERVAL_MS),
            watch_backoff: Duration::from_millis(WATCH_FAILURE_BACKOFF_MS),
            server_boot_id: crate::process_boot_id().to_owned(),
        }
    }
}

pub struct ConversationSse {
    store: Arc<dyn ConversationSyncStore>,
    broker: Arc<ConversationWakeBroker>,
    config: ConversationSseConfig,
    watch_started: AtomicBool,
    watch_connected: Arc<AtomicBool>,
    watch_stop: Arc<AtomicBool>,
    watch_cancellation: Arc<Cancellation>,
}

impl Drop for ConversationSse {
    fn drop(&mut self) {
        self.watch_stop.store(true, Ordering::Release);
        self.watch_cancellation.cancel();
    }
}

impl ConversationSse {
    pub fn new(store: Arc<dyn ConversationSyncStore>) -> Arc<Self> {
        Self::with_config(store, ConversationSseConfig::default())
    }

    pub fn with_config(
        store: Arc<dyn ConversationSyncStore>,
        config: ConversationSseConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            broker: ConversationWakeBroker::new(),
            config,
            watch_started: AtomicBool::new(false),
            watch_connected: Arc::new(AtomicBool::new(false)),
            watch_stop: Arc::new(AtomicBool::new(false)),
            watch_cancellation: Arc::new(Cancellation::new()),
        })
    }

    pub fn with_storage_client(client: Arc<StorageV2Client>) -> Arc<Self> {
        Self::new(Arc::new(StorageConversationSyncStore::new(client)))
    }

    pub fn broker(&self) -> &Arc<ConversationWakeBroker> {
        &self.broker
    }

    pub fn server_boot_id(&self) -> &str {
        &self.config.server_boot_id
    }

    /// True once the storage commit-watch loop has completed at least one live
    /// watch exchange and has not disconnected or errored since.
    pub(crate) fn is_watch_connected(&self) -> bool {
        self.watch_connected.load(Ordering::Acquire)
    }

    pub(crate) fn ensure_watch_started(&self) {
        if self.watch_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let store = Arc::clone(&self.store);
        let broker = Arc::clone(&self.broker);
        let connected = Arc::clone(&self.watch_connected);
        let stop = Arc::clone(&self.watch_stop);
        let cancellation = Arc::clone(&self.watch_cancellation);
        let interval = self.config.heartbeat_interval;
        let backoff = self.config.watch_backoff;
        crate::spawn_task(async move {
            let mut cursor = Value::Null;
            while !stop.load(Ordering::Acquire) {
                let deadline_unix_ms = now_unix_ms().saturating_add(
                    u64::try_from(interval.as_millis().max(1)).unwrap_or(HEARTBEAT_INTERVAL_MS),
                );
                let req_cursor = cursor.clone();
                let outcome = if let Some(fut) = store.conversation_watch_async(
                    req_cursor.clone(),
                    deadline_unix_ms,
                    Some(Arc::clone(&cancellation)),
                ) {
                    Ok(Some(fut.await))
                } else {
                    let store_clone = Arc::clone(&store);
                    let cancel_clone = Arc::clone(&cancellation);
                    crate::spawn_blocking(move || {
                        store_clone.conversation_watch(
                            req_cursor,
                            deadline_unix_ms,
                            Some(cancel_clone.as_ref()),
                        )
                    })
                    .await
                };
                match outcome {
                    Ok(None) => {
                        // Store does not expose a commit-watch loop (e.g. test mock).
                        connected.store(false, Ordering::Release);
                        return;
                    }
                    Ok(Some(Ok(response))) => {
                        if stop.load(Ordering::Acquire) {
                            connected.store(false, Ordering::Release);
                            return;
                        }
                        if let Some((next_cursor, scopes)) =
                            parse_watch_response(&cursor, &response)
                        {
                            connected.store(true, Ordering::Release);
                            if let Some(invalidation) = scopes {
                                broker.committed_scopes(invalidation.as_deref());
                            }
                            cursor = next_cursor;
                        } else {
                            connected.store(false, Ordering::Release);
                            cursor = Value::Null;
                            broker.committed_scopes(None);
                            tokio::time::sleep(backoff).await;
                        }
                    }
                    Ok(Some(Err(_))) | Err(_) => {
                        connected.store(false, Ordering::Release);
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        cursor = Value::Null;
                        broker.committed_scopes(None);
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        });
    }

    /// Handle `GET /api/v4/conversation-events`.
    pub async fn handle_multiplexed(
        self: &Arc<Self>,
        query: Option<&str>,
        principal: Option<&AuthContext>,
        request_id: &str,
    ) -> Response<BoxBody> {
        let Some((user_id, principal_key)) = resolve_owner_and_principal(principal) else {
            return native_error_response(
                StatusCode::UNAUTHORIZED,
                "Authentication required",
                None,
                request_id,
            );
        };
        let parsed = match parse_multiplexed_request(query) {
            Ok(parsed) => parsed,
            Err(fault) => {
                return native_error_response(
                    StatusCode::BAD_REQUEST,
                    &fault.message,
                    fault.field,
                    request_id,
                );
            }
        };

        self.ensure_watch_started();
        let (tx, rx) = mpsc::channel::<Bytes>(8);
        let disconnect = DisconnectGroup::new();

        let sse = Arc::clone(self);
        let disconnect_task = Arc::clone(&disconnect);
        crate::spawn_task(async move {
            sse.run_multiplexed_batch(
                parsed.streams,
                user_id,
                principal_key,
                parsed.stream_client_id,
                parsed.options,
                tx,
                disconnect_task,
            )
            .await;
        });

        sse_stream_response(
            rx,
            disconnect,
            "tofu.conversation-sync.multiplexed-events/v1",
        )
    }

    /// Handle `GET /api/v4/conversations/{conversationId}/events`.
    pub async fn handle_single(
        self: &Arc<Self>,
        conversation_id: &str,
        headers: &HeaderMap,
        query: Option<&str>,
        principal: Option<&AuthContext>,
        request_id: &str,
    ) -> Response<BoxBody> {
        let Some((user_id, principal_key)) = resolve_owner_and_principal(principal) else {
            return native_error_response(
                StatusCode::UNAUTHORIZED,
                "Authentication required",
                None,
                request_id,
            );
        };
        let parsed = match parse_single_request(conversation_id, headers, query) {
            Ok(parsed) => parsed,
            Err(fault) => {
                return native_error_response(
                    StatusCode::BAD_REQUEST,
                    &fault.message,
                    fault.field,
                    request_id,
                );
            }
        };
        let after = match decode_cursor(
            &parsed.conversation_id,
            user_id,
            parsed.supplied_cursor.as_deref(),
        ) {
            Ok(position) => position,
            Err(_) => {
                return native_error_response(
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation sync cursor",
                    None,
                    request_id,
                );
            }
        };

        self.ensure_watch_started();
        let subscription = self.broker.subscribe(
            user_id,
            &parsed.conversation_id,
            &principal_key,
            &parsed.stream_client_id,
            parsed.stream_generation,
        );
        let mut setup_guard =
            SubscriptionCloseGuard::new(Arc::clone(&subscription), "setup_cancelled");
        if subscription.is_closed() {
            return stream_stop_response(&subscription.close_reason());
        }

        // Ownership/read probe + initial page load in one storage read so stream
        // setup never pays two serial `turn.sync.changes` round trips.
        let initial_page = match self
            .read_changes_page(
                &parsed.conversation_id,
                user_id,
                &after,
                CHANGES_PAGE_LIMIT,
                Some(parsed.page_bytes),
                parsed.options,
                Some(Arc::clone(subscription.cancellation())),
            )
            .await
        {
            Ok(None) => {
                subscription.close("setup_failed");
                return native_error_response(
                    StatusCode::NOT_FOUND,
                    "Conversation not found",
                    None,
                    request_id,
                );
            }
            Ok(Some(page)) => page,
            Err(error) => {
                subscription.close("setup_failed");
                return storage_error_response(&error, request_id);
            }
        };
        if subscription.is_closed() {
            return stream_stop_response(&subscription.close_reason());
        }

        let (tx, rx) = mpsc::channel::<Bytes>(4);
        let disconnect = DisconnectGroup::new();
        disconnect.register(Arc::clone(&subscription));
        setup_guard.disarm();

        let sse = Arc::clone(self);
        let disconnect_task = Arc::clone(&disconnect);
        let delivered_cursor = parsed
            .supplied_cursor
            .unwrap_or_else(|| stream_start_cursor(&parsed.conversation_id, user_id));
        crate::spawn_task(async move {
            let _close_guard =
                SubscriptionCloseGuard::new(Arc::clone(&subscription), "generator_closed");
            let _ = sse
                .run_change_frames(
                    &parsed.conversation_id,
                    user_id,
                    Arc::clone(&subscription),
                    after,
                    delivered_cursor,
                    Some(initial_page),
                    parsed.catch_up_budget,
                    parsed.page_bytes,
                    parsed.options,
                    FrameMode::Single,
                    &tx,
                    &disconnect_task,
                )
                .await;
            subscription.close("generator_closed");
        });

        sse_stream_response(rx, disconnect, "tofu.conversation-sync.events/v1")
    }

    async fn run_multiplexed_batch(
        self: Arc<Self>,
        streams: Vec<StreamSubscriptionSpec>,
        user_id: i64,
        principal_key: String,
        stream_client_id: String,
        options: PayloadOptions,
        tx: mpsc::Sender<Bytes>,
        disconnect: Arc<DisconnectGroup>,
    ) {
        struct ReadyMultiplexedStream {
            index: usize,
            stream: StreamSubscriptionSpec,
            after: ReplayPosition,
            page_bytes: u64,
            subscription: Arc<ConversationWakeSubscription>,
            close_guard: SubscriptionCloseGuard,
        }

        let mut immediate_closed: Vec<(FrameMode, Value)> = Vec::new();
        let mut ready: Vec<ReadyMultiplexedStream> = Vec::with_capacity(streams.len());

        for (index, stream) in streams.into_iter().enumerate() {
            let frame_mode = FrameMode::Multiplexed(index);
            let page_bytes = stream.window_bytes.unwrap_or(WINDOW_BYTES_MAX);
            let after =
                match decode_cursor(&stream.conversation_id, user_id, stream.after.as_deref()) {
                    Ok(position) => position,
                    Err(_) => {
                        immediate_closed.push((
                            frame_mode,
                            stream_closed_event(&stream.conversation_id, 400, "invalid_cursor"),
                        ));
                        continue;
                    }
                };

            let subscription = self.broker.subscribe(
                user_id,
                &stream.conversation_id,
                &principal_key,
                &stream_client_id,
                stream.stream_generation,
            );
            let close_guard =
                SubscriptionCloseGuard::new(Arc::clone(&subscription), "generator_closed");
            disconnect.register(Arc::clone(&subscription));

            if subscription.is_closed() {
                if !disconnect.is_cancelled() {
                    immediate_closed.push((
                        frame_mode,
                        stream_closed_event(
                            &stream.conversation_id,
                            204,
                            &subscription.close_reason(),
                        ),
                    ));
                }
                continue;
            }

            ready.push(ReadyMultiplexedStream {
                index,
                stream,
                after,
                page_bytes,
                subscription,
                close_guard,
            });
        }

        if !immediate_closed.is_empty() {
            let tx_closed = tx.clone();
            let disconnect_closed = Arc::clone(&disconnect);
            crate::spawn_task(async move {
                for (frame_mode, closed) in immediate_closed {
                    if disconnect_closed.is_cancelled() {
                        break;
                    }
                    if tx_closed
                        .send(format_sse_frame(frame_mode, &closed, None))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }

        if ready.is_empty() || disconnect.is_cancelled() {
            return;
        }

        let requests: Vec<ChangesRequest> = ready
            .iter()
            .map(|item| ChangesRequest {
                conversation_id: item.stream.conversation_id.clone(),
                user_id,
                after: item.after.sequence,
                limit: CHANGES_PAGE_LIMIT,
                max_bytes: Some(item.page_bytes),
            })
            .collect();
        let meta: Vec<(String, ReplayPosition)> = ready
            .iter()
            .map(|item| (item.stream.conversation_id.clone(), item.after.clone()))
            .collect();

        let initial_results = {
            let batch_fut = self.read_changes_pages_batch(&requests, &meta, user_id, options);
            tokio::pin!(batch_fut);
            tokio::select! {
                biased;
                _ = disconnect.wait_cancelled() => return,
                results = &mut batch_fut => results,
            }
        };

        if disconnect.is_cancelled() {
            return;
        }

        let mut results_iter = initial_results.into_iter();
        for item in ready {
            let initial_result = results_iter.next().unwrap_or_else(|| {
                Err(SyncStorageError::protocol(
                    "Missing batched conversation sync change result",
                ))
            });
            let sse = Arc::clone(&self);
            let tx = tx.clone();
            let disconnect = Arc::clone(&disconnect);
            crate::spawn_task(async move {
                sse.run_multiplexed_stream_with_initial(
                    item.index,
                    item.stream,
                    user_id,
                    item.after,
                    item.page_bytes,
                    item.subscription,
                    item.close_guard,
                    initial_result,
                    options,
                    tx,
                    disconnect,
                )
                .await;
            });
        }
    }

    async fn read_changes_pages_batch(
        &self,
        requests: &[ChangesRequest],
        meta: &[(String, ReplayPosition)],
        user_id: i64,
        options: PayloadOptions,
    ) -> Vec<Result<Option<ChangesPage>, SyncStorageError>> {
        if requests.is_empty() {
            return Vec::new();
        }
        if let Some(fut) = self.store.changes_batch_async(requests, None) {
            let raw_results = fut.await;
            let mut pages = Vec::with_capacity(requests.len());
            for (raw_result, (conv_id, after)) in raw_results.into_iter().zip(meta.iter()) {
                match raw_result {
                    Ok(None) => pages.push(Ok(None)),
                    Err(error) => pages.push(Err(error)),
                    Ok(Some(stored)) => {
                        let built = build_changes_page_async(
                            conv_id,
                            user_id,
                            after,
                            &stored,
                            options,
                            self.store.as_ref(),
                        )
                        .await
                        .map(Some);
                        pages.push(built);
                    }
                }
            }
            return pages;
        }

        let store = Arc::clone(&self.store);
        let requests_owned = requests.to_vec();
        let meta_owned = meta.to_vec();
        match crate::spawn_blocking(move || {
            let raw_results = store.changes_batch(&requests_owned, None);
            let mut pages = Vec::with_capacity(requests_owned.len());
            for (raw_result, (conv_id, after)) in raw_results.into_iter().zip(meta_owned.iter()) {
                match raw_result {
                    Ok(None) => pages.push(Ok(None)),
                    Err(error) => pages.push(Err(error)),
                    Ok(Some(stored)) => {
                        let built = build_changes_page(
                            conv_id,
                            user_id,
                            after,
                            &stored,
                            options,
                            store.as_ref(),
                        )
                        .map(Some);
                        pages.push(built);
                    }
                }
            }
            pages
        })
        .await
        {
            Ok(pages) => pages,
            Err(_) => (0..requests.len())
                .map(|_| {
                    Err(SyncStorageError::new(
                        "database_unavailable",
                        "storage read task failed",
                        true,
                    ))
                })
                .collect(),
        }
    }

    async fn run_multiplexed_stream_with_initial(
        self: Arc<Self>,
        index: usize,
        stream: StreamSubscriptionSpec,
        user_id: i64,
        after: ReplayPosition,
        page_bytes: u64,
        subscription: Arc<ConversationWakeSubscription>,
        _close_guard: SubscriptionCloseGuard,
        initial_result: Result<Option<ChangesPage>, SyncStorageError>,
        options: PayloadOptions,
        tx: mpsc::Sender<Bytes>,
        disconnect: Arc<DisconnectGroup>,
    ) {
        let frame_mode = FrameMode::Multiplexed(index);
        let conversation_id = stream.conversation_id;
        let catch_up_budget = if stream.cursor_source_snapshot {
            None
        } else {
            stream.window_bytes
        };

        if subscription.is_closed() {
            if !disconnect.is_cancelled() {
                let closed =
                    stream_closed_event(&conversation_id, 204, &subscription.close_reason());
                let _ = tx.send(format_sse_frame(frame_mode, &closed, None)).await;
            }
            return;
        }

        let initial_page = match initial_result {
            Ok(None) => {
                subscription.close("not_found");
                if !disconnect.is_cancelled() {
                    let closed = stream_closed_event(&conversation_id, 404, "not_found");
                    let _ = tx.send(format_sse_frame(frame_mode, &closed, None)).await;
                }
                return;
            }
            Ok(Some(page)) => page,
            Err(error) => {
                subscription.close("storage_error");
                if !disconnect.is_cancelled() {
                    let closed = stream_closed_event(
                        &conversation_id,
                        error.http_status().as_u16(),
                        &error.code,
                    );
                    let _ = tx.send(format_sse_frame(frame_mode, &closed, None)).await;
                }
                return;
            }
        };

        let delivered_cursor = stream
            .after
            .unwrap_or_else(|| stream_start_cursor(&conversation_id, user_id));

        let outcome = self
            .run_change_frames(
                &conversation_id,
                user_id,
                Arc::clone(&subscription),
                after,
                delivered_cursor,
                Some(initial_page),
                catch_up_budget,
                page_bytes,
                options,
                frame_mode,
                &tx,
                &disconnect,
            )
            .await;

        if !disconnect.is_cancelled() {
            let closed = match outcome {
                Ok(()) => {
                    let reason = if subscription.is_closed() {
                        subscription.close_reason()
                    } else {
                        "ended".to_owned()
                    };
                    stream_closed_event(&conversation_id, 204, &reason)
                }
                Err(error) => {
                    stream_closed_event(&conversation_id, error.http_status().as_u16(), &error.code)
                }
            };
            let _ = tx.send(format_sse_frame(frame_mode, &closed, None)).await;
        }
        subscription.close("generator_closed");
    }

    async fn run_change_frames(
        &self,
        conversation_id: &str,
        user_id: i64,
        subscription: Arc<ConversationWakeSubscription>,
        after: ReplayPosition,
        delivered_cursor: String,
        mut initial_page: Option<ChangesPage>,
        catch_up_budget: Option<u64>,
        page_bytes: u64,
        options: PayloadOptions,
        frame_mode: FrameMode,
        tx: &mpsc::Sender<Bytes>,
        disconnect: &DisconnectGroup,
    ) -> Result<(), SyncStorageError> {
        let mut position = after;
        let mut sequence = position.sequence;
        let mut delivered = delivered_cursor;
        let heartbeat_interval = self.config.heartbeat_interval;
        // Confirm an idle subscription immediately, matching packages/tofu-front-rs/host/src/routes/conversations.rs.
        let mut heartbeat_at = Instant::now();
        let mut storage_failures: u32 = 0;

        let mut catch_up: Option<Vec<Bytes>> = catch_up_budget.map(|_| Vec::new());
        let mut catch_up_bytes: u64 = 0;
        let mut catch_up_head: Option<i64> = None;
        let mut catch_up_head_cursor = String::new();
        let mut held_cursor = String::new();
        let mut needs_read = true;

        while !subscription.is_closed() && !disconnect.is_cancelled() {
            let page = if let Some(prefetched) = initial_page.take() {
                storage_failures = 0;
                Some(prefetched)
            } else if needs_read {
                let read_result = {
                    let read_fut = self.read_changes_page(
                        conversation_id,
                        user_id,
                        &position,
                        CHANGES_PAGE_LIMIT,
                        Some(page_bytes),
                        options,
                        Some(Arc::clone(subscription.cancellation())),
                    );
                    tokio::pin!(read_fut);
                    loop {
                        let wait_for = heartbeat_at.saturating_duration_since(Instant::now());
                        tokio::select! {
                            biased;
                            res = &mut read_fut => break res,
                            _ = tokio::time::sleep(wait_for) => {
                                if subscription.is_closed() || disconnect.is_cancelled() {
                                    return Ok(());
                                }
                                // A storage read still in flight across a heartbeat
                                // deadline emits honest degraded liveness so the
                                // client stays attached instead of hitting
                                // `heartbeat-timeout` and tearing down the stream.
                                let heartbeat = self.heartbeat_event(conversation_id, &delivered, true);
                                let frame = format_sse_frame(frame_mode, &heartbeat, Some(&delivered));
                                if subscription.is_closed() || tx.send(frame).await.is_err() {
                                    return Ok(());
                                }
                                heartbeat_at = Instant::now() + heartbeat_interval;
                            }
                        }
                    }
                };
                match read_result {
                    Ok(Some(page)) => {
                        storage_failures = 0;
                        Some(page)
                    }
                    Ok(None) => {
                        return Err(SyncStorageError::new(
                            "database_not_found",
                            "Conversation not found",
                            false,
                        ));
                    }
                    Err(error) => {
                        if !error.is_degradable_read_failure() {
                            return Err(error);
                        }
                        if subscription.is_closed() || disconnect.is_cancelled() {
                            return Ok(());
                        }
                        storage_failures = storage_failures.saturating_add(1);
                        let heartbeat = self.heartbeat_event(conversation_id, &delivered, true);
                        let frame = format_sse_frame(frame_mode, &heartbeat, Some(&delivered));
                        if subscription.is_closed() || tx.send(frame).await.is_err() {
                            return Ok(());
                        }
                        heartbeat_at = Instant::now() + heartbeat_interval;
                        let backoff_ms =
                            (250u64.saturating_mul(u64::from(storage_failures))).min(2_000);
                        if disconnect
                            .sleep_or_cancelled(Duration::from_millis(backoff_ms))
                            .await
                        {
                            return Ok(());
                        }
                        continue;
                    }
                }
            } else {
                None
            };

            if subscription.is_closed() || disconnect.is_cancelled() {
                return Ok(());
            }

            if let Some(page) = page {
                if let Some(reset) = page.reset {
                    let cursor = reset
                        .get("cursor")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let frame = format_sse_frame(frame_mode, &reset, Some(&cursor));
                    if !subscription.is_closed() {
                        let _ = tx.send(frame).await;
                    }
                    return Ok(());
                }

                position = page.position;
                if catch_up_head.is_none() {
                    catch_up_head = Some(page.head);
                    catch_up_head_cursor = page.head_cursor.clone();
                }

                let had_events = !page.events.is_empty();
                for (event, cursor) in page.events.into_iter().zip(page.cursors) {
                    if subscription.is_closed() || disconnect.is_cancelled() {
                        return Ok(());
                    }
                    sequence = event.get("syncSeq").and_then(Value::as_i64).unwrap_or(0);
                    let frame = format_sse_frame(frame_mode, &event, Some(&cursor));
                    if let Some(held) = catch_up.as_mut() {
                        let budget = catch_up_budget.unwrap_or(u64::MAX);
                        catch_up_bytes = catch_up_bytes.saturating_add(frame.len() as u64);
                        if catch_up_bytes > budget {
                            let reset = reset_required_event(
                                conversation_id,
                                &catch_up_head_cursor,
                                "replay_exceeds_window",
                            );
                            let reset_frame =
                                format_sse_frame(frame_mode, &reset, Some(&catch_up_head_cursor));
                            if !subscription.is_closed() {
                                let _ = tx.send(reset_frame).await;
                            }
                            return Ok(());
                        }
                        held.push(frame);
                        held_cursor = cursor;
                    } else {
                        if subscription.is_closed() || tx.send(frame).await.is_err() {
                            return Ok(());
                        }
                        delivered = cursor;
                        heartbeat_at = Instant::now() + heartbeat_interval;
                    }
                }

                if catch_up.is_some() && (sequence >= catch_up_head.unwrap_or(0) || !page.has_more)
                {
                    if let Some(held) = catch_up.take() {
                        let flushed = !held.is_empty();
                        for frame in held {
                            if subscription.is_closed() || tx.send(frame).await.is_err() {
                                return Ok(());
                            }
                        }
                        if flushed {
                            delivered = held_cursor.clone();
                            heartbeat_at = Instant::now() + heartbeat_interval;
                        }
                    }
                }

                if had_events {
                    if page.has_more {
                        if catch_up.is_some() && Instant::now() >= heartbeat_at {
                            let heartbeat =
                                self.heartbeat_event(conversation_id, &delivered, false);
                            let frame = format_sse_frame(frame_mode, &heartbeat, Some(&delivered));
                            if subscription.is_closed() || tx.send(frame).await.is_err() {
                                return Ok(());
                            }
                            heartbeat_at = Instant::now() + heartbeat_interval;
                        }
                        needs_read = true;
                        continue;
                    }
                } else if Instant::now() >= heartbeat_at {
                    let heartbeat = self.heartbeat_event(conversation_id, &delivered, false);
                    let frame = format_sse_frame(frame_mode, &heartbeat, Some(&delivered));
                    if subscription.is_closed() || tx.send(frame).await.is_err() {
                        return Ok(());
                    }
                    heartbeat_at = Instant::now() + heartbeat_interval;
                }
            } else if Instant::now() >= heartbeat_at {
                let heartbeat = self.heartbeat_event(conversation_id, &delivered, false);
                let frame = format_sse_frame(frame_mode, &heartbeat, Some(&delivered));
                if subscription.is_closed() || tx.send(frame).await.is_err() {
                    return Ok(());
                }
                heartbeat_at = Instant::now() + heartbeat_interval;
            }

            let wait_for = heartbeat_at.saturating_duration_since(Instant::now());
            needs_read = subscription.wait(wait_for).await;
        }
        Ok(())
    }

    async fn read_changes_page(
        &self,
        conversation_id: &str,
        user_id: i64,
        after: &ReplayPosition,
        limit: u64,
        max_bytes: Option<u64>,
        options: PayloadOptions,
        cancellation: Option<Arc<Cancellation>>,
    ) -> Result<Option<ChangesPage>, SyncStorageError> {
        let request = ChangesRequest {
            conversation_id: conversation_id.to_owned(),
            user_id,
            after: after.sequence,
            limit,
            max_bytes,
        };
        if let Some(fut) = self.store.changes_async(&request, cancellation.clone()) {
            let Some(stored) = fut.await? else {
                return Ok(None);
            };
            return build_changes_page_async(
                conversation_id,
                user_id,
                after,
                &stored,
                options,
                self.store.as_ref(),
            )
            .await
            .map(Some);
        }
        let store = Arc::clone(&self.store);
        let after_clone = after.clone();
        let conv_id = conversation_id.to_owned();
        crate::spawn_blocking(move || {
            let stored = store.changes(&request, cancellation.as_deref())?;
            let Some(stored) = stored else {
                return Ok(None);
            };
            build_changes_page(
                &conv_id,
                user_id,
                &after_clone,
                &stored,
                options,
                store.as_ref(),
            )
            .map(Some)
        })
        .await
        .map_err(|_| {
            SyncStorageError::new("database_unavailable", "storage read task failed", true)
        })?
    }

    fn heartbeat_event(&self, conversation_id: &str, cursor: &str, degraded: bool) -> Value {
        json!({
            "contract": "tofu.conversation-sync.event/v1",
            "type": "sync.heartbeat",
            "conversationId": conversation_id,
            "cursor": cursor,
            "serverBootId": self.config.server_boot_id,
            "degraded": degraded,
            "pushWithheld": false,
        })
    }
}

// ── Storage Page Decoding, Lineage Verification & Projection Filtering ─

struct ChangesPage {
    head: i64,
    events: Vec<Value>,
    cursors: Vec<String>,
    position: ReplayPosition,
    head_cursor: String,
    reset: Option<Value>,
    has_more: bool,
}

fn stored_lineage(stored: &Map<String, Value>) -> Result<(String, String), SyncStorageError> {
    let epoch = stored
        .get("authorityEpoch")
        .and_then(Value::as_str)
        .filter(|value| is_lineage_value(value))
        .ok_or_else(|| {
            SyncStorageError::protocol("turn.sync.changes result carries no replay lineage")
        })?
        .to_owned();
    let head_digest = match stored.get("headDigest") {
        Some(Value::Null) => String::new(),
        Some(Value::String(value)) if is_lineage_value(value) => value.clone(),
        _ => {
            return Err(SyncStorageError::protocol(
                "turn.sync.changes result carries no replay lineage",
            ));
        }
    };
    Ok((epoch, head_digest))
}

fn lineage_reset_reason(
    after: &ReplayPosition,
    stored: &Map<String, Value>,
    epoch: &str,
) -> Result<Option<String>, SyncStorageError> {
    if after.sequence > 0 && after.epoch.is_empty() {
        return Ok(Some("protocol_mismatch".to_owned()));
    }
    if stored.get("resetRequired").and_then(Value::as_bool) == Some(true) {
        let reason = stored
            .get("resetReason")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("cursor_invalid");
        return Ok(Some(reason.to_owned()));
    }
    if after.sequence == 0 {
        return Ok(None);
    }
    match stored.get("anchorDigest") {
        Some(Value::Null) => {
            if after.epoch == epoch {
                Ok(None)
            } else {
                Ok(Some("cursor_expired".to_owned()))
            }
        }
        Some(Value::String(anchor)) if is_lineage_value(anchor) => {
            if anchor == &after.digest {
                Ok(None)
            } else {
                Ok(Some("cursor_invalid".to_owned()))
            }
        }
        _ => Err(SyncStorageError::protocol(
            "turn.sync.changes result does not name the cursor's change",
        )),
    }
}

struct PreparedChangesPage {
    head: i64,
    epoch: String,
    head_cursor: String,
    positions: Vec<ReplayPosition>,
    events: Vec<Value>,
    cursors: Vec<String>,
    reset: Option<ChangesPage>,
}

fn prepare_changes_page(
    conversation_id: &str,
    user_id: i64,
    after: &ReplayPosition,
    stored: &Map<String, Value>,
    options: PayloadOptions,
) -> Result<PreparedChangesPage, SyncStorageError> {
    let head = stored.get("head").and_then(Value::as_i64).unwrap_or(0);
    let (epoch, head_digest) = stored_lineage(stored)?;
    let head_position = ReplayPosition {
        sequence: head,
        epoch: epoch.clone(),
        digest: head_digest,
    };
    let scope = scope_fingerprint(conversation_id, user_id);
    let head_cursor =
        encode_cursor_with_scope(&scope, &head_position).map_err(SyncStorageError::protocol)?;

    if let Some(reason) = lineage_reset_reason(after, stored, &epoch)? {
        return Ok(PreparedChangesPage {
            head,
            epoch,
            head_cursor: head_cursor.clone(),
            positions: Vec::new(),
            events: Vec::new(),
            cursors: Vec::new(),
            reset: Some(ChangesPage {
                head,
                events: Vec::new(),
                cursors: Vec::new(),
                position: after.clone(),
                head_cursor: head_cursor.clone(),
                reset: Some(reset_required_event(conversation_id, &head_cursor, &reason)),
                has_more: false,
            }),
        });
    }

    let raw_events = stored
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let digests = stored
        .get("changeDigests")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            SyncStorageError::protocol(
                "turn.sync.changes result does not name each change's lineage",
            )
        })?;
    if digests.len() != raw_events.len() {
        return Err(SyncStorageError::protocol(
            "turn.sync.changes result does not name each change's lineage",
        ));
    }

    let mut positions = Vec::with_capacity(raw_events.len());
    let mut events = Vec::with_capacity(raw_events.len());
    let mut cursors = Vec::with_capacity(raw_events.len());
    for (mut event, digest_value) in raw_events.into_iter().zip(digests.iter()) {
        let digest = digest_value
            .as_str()
            .filter(|value| is_lineage_value(value))
            .ok_or_else(|| {
                SyncStorageError::protocol(
                    "turn.sync.changes result does not name each change's lineage",
                )
            })?;
        let seq = event.get("syncSeq").and_then(Value::as_i64).unwrap_or(0);
        let pos = ReplayPosition {
            sequence: seq,
            epoch: epoch.clone(),
            digest: digest.to_owned(),
        };
        let cursor = encode_cursor_with_scope(&scope, &pos).map_err(SyncStorageError::protocol)?;

        if options.diagnostic_none {
            strip_diagnostic_body(&mut event);
        }
        positions.push(pos);
        cursors.push(cursor);
        events.push(event);
    }

    Ok(PreparedChangesPage {
        head,
        epoch,
        head_cursor,
        positions,
        events,
        cursors,
        reset: None,
    })
}

fn finalize_changes_page(
    after: &ReplayPosition,
    stored: &Map<String, Value>,
    options: PayloadOptions,
    mut prepared: PreparedChangesPage,
) -> ChangesPage {
    for event in &mut prepared.events {
        fold_change_projection_initiator(event);
        if options.provider_replay_none {
            strip_provider_replay(event);
        }
    }
    let position = if let Some(last) = prepared.positions.last() {
        last.clone()
    } else {
        let anchor = stored
            .get("anchorDigest")
            .and_then(Value::as_str)
            .filter(|value| is_lineage_value(value))
            .map(str::to_owned)
            .unwrap_or_else(|| after.digest.clone());
        ReplayPosition {
            sequence: after.sequence,
            epoch: prepared.epoch,
            digest: anchor,
        }
    };
    let has_more = stored
        .get("hasMore")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    ChangesPage {
        head: prepared.head,
        events: prepared.events,
        cursors: prepared.cursors,
        position,
        head_cursor: prepared.head_cursor,
        reset: None,
        has_more,
    }
}

fn build_changes_page(
    conversation_id: &str,
    user_id: i64,
    after: &ReplayPosition,
    stored_value: &Value,
    options: PayloadOptions,
    store: &dyn ConversationSyncStore,
) -> Result<ChangesPage, SyncStorageError> {
    let stored = stored_value
        .as_object()
        .ok_or_else(|| SyncStorageError::protocol("Invalid conversation sync change result"))?;
    let mut prepared = prepare_changes_page(conversation_id, user_id, after, stored, options)?;
    if let Some(reset_page) = prepared.reset {
        return Ok(reset_page);
    }
    if !options.diagnostic_none {
        resolve_referenced_evidence_batch(&mut prepared.events, user_id, store)?;
    }
    Ok(finalize_changes_page(after, stored, options, prepared))
}

async fn build_changes_page_async(
    conversation_id: &str,
    user_id: i64,
    after: &ReplayPosition,
    stored_value: &Value,
    options: PayloadOptions,
    store: &dyn ConversationSyncStore,
) -> Result<ChangesPage, SyncStorageError> {
    let stored = stored_value
        .as_object()
        .ok_or_else(|| SyncStorageError::protocol("Invalid conversation sync change result"))?;
    let mut prepared = prepare_changes_page(conversation_id, user_id, after, stored, options)?;
    if let Some(reset_page) = prepared.reset {
        return Ok(reset_page);
    }
    if !options.diagnostic_none {
        let mut targets: Vec<(usize, String, i64)> = Vec::new();
        for (idx, change) in prepared.events.iter_mut().enumerate() {
            if let Some((task_id, sequence)) = extract_evidence_reference(change) {
                targets.push((idx, task_id, sequence));
            }
        }
        if !targets.is_empty() {
            let owned_refs: Vec<(String, i64)> = targets
                .iter()
                .map(|(_, task_id, seq)| (task_id.clone(), *seq))
                .collect();
            let frames = if let Some(fut) = store.task_events_batch_async(&owned_refs, user_id) {
                fut.await?
            } else {
                let ref_pairs: Vec<(&str, i64)> = owned_refs
                    .iter()
                    .map(|(task_id, seq)| (task_id.as_str(), *seq))
                    .collect();
                store.task_events_batch(&ref_pairs, user_id)?
            };
            for ((idx, _, _), frame) in targets.into_iter().zip(frames) {
                if let Some(body) = attempt_event_body_mut(&mut prepared.events[idx]) {
                    body.remove(ATTEMPT_EVIDENCE_REFERENCE_KEY);
                    if let Some(frame) = frame {
                        body.insert("event".to_owned(), frame);
                    }
                }
            }
        }
    }
    Ok(finalize_changes_page(after, stored, options, prepared))
}

fn attempt_event_body_mut(change: &mut Value) -> Option<&mut Map<String, Value>> {
    let obj = change.as_object_mut()?;
    if obj.get("type").and_then(Value::as_str) != Some("attempt.event") {
        return None;
    }
    obj.get_mut("payload")?
        .as_object_mut()?
        .get_mut("event")?
        .as_object_mut()?
        .get_mut("payload")?
        .as_object_mut()
}

fn strip_diagnostic_body(change: &mut Value) {
    if let Some(body) = attempt_event_body_mut(change) {
        body.remove("event");
        body.remove(ATTEMPT_EVIDENCE_REFERENCE_KEY);
    }
}

fn decode_task_event_result(result: &Value, sequence: i64) -> Option<Value> {
    let rows = result.as_array()?;
    let row = rows.first()?.as_object()?;
    if row.get("sequence").and_then(Value::as_i64) != Some(sequence) {
        return None;
    }
    let event = row.get("event")?.as_object()?;
    if !event_is_readable(event) {
        return None;
    }
    let mut stripped = event.clone();
    stripped.remove("v");
    stripped.remove("ignorable");
    Some(Value::Object(stripped))
}

fn extract_evidence_reference(change: &mut Value) -> Option<(String, i64)> {
    let body = attempt_event_body_mut(change)?;
    let ref_obj = body.get(ATTEMPT_EVIDENCE_REFERENCE_KEY)?.as_object()?;
    let task_id = ref_obj
        .get("taskId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)?;
    let sequence = ref_obj
        .get("sequence")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)?;
    Some((task_id, sequence))
}

fn resolve_referenced_evidence_batch(
    events: &mut [Value],
    user_id: i64,
    store: &dyn ConversationSyncStore,
) -> Result<(), SyncStorageError> {
    let mut targets: Vec<(usize, String, i64)> = Vec::new();
    for (idx, change) in events.iter_mut().enumerate() {
        if let Some((task_id, sequence)) = extract_evidence_reference(change) {
            targets.push((idx, task_id, sequence));
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let ref_pairs: Vec<(&str, i64)> = targets
        .iter()
        .map(|(_, task_id, seq)| (task_id.as_str(), *seq))
        .collect();
    let frames = store.task_events_batch(&ref_pairs, user_id)?;
    for ((idx, _, _), frame) in targets.into_iter().zip(frames) {
        if let Some(body) = attempt_event_body_mut(&mut events[idx]) {
            body.remove(ATTEMPT_EVIDENCE_REFERENCE_KEY);
            if let Some(frame) = frame {
                body.insert("event".to_owned(), frame);
            }
        }
    }
    Ok(())
}

fn strip_keys_from_object(value: &mut Value, keys: &[&str]) {
    if let Some(map) = value.as_object_mut() {
        for key in keys {
            map.remove(*key);
        }
    }
}

fn strip_keys_from_array(value: &mut Value, keys: &[&str]) {
    if let Some(items) = value.as_array_mut() {
        for item in items {
            strip_keys_from_object(item, keys);
        }
    }
}

fn strip_projection_provider_replay(projection: &mut Value) {
    let Some(map) = projection.as_object_mut() else {
        return;
    };
    if let Some(rounds) = map.get_mut("toolRounds") {
        strip_keys_from_array(rounds, &BROWSER_PRIVATE_TOOL_ROUND_FIELDS);
    }
    if let Some(segments) = map.get_mut("segments") {
        strip_keys_from_array(segments, &BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS);
    }
}

fn strip_patch_provider_replay(patch: &mut Value) {
    let Some(map) = patch.as_object_mut() else {
        return;
    };
    let Some(ops) = map.get_mut("operations").and_then(Value::as_array_mut) else {
        return;
    };
    ops.retain_mut(|operation| {
        let Some(op_obj) = operation.as_object_mut() else {
            return true;
        };
        let path_info = op_obj.get("path").and_then(Value::as_array).map(|path| {
            let first = path.first().and_then(Value::as_str).map(str::to_owned);
            let second_is_pos = path.get(1).is_some_and(|v| v.is_i64() || v.is_u64());
            let third = path.get(2).and_then(Value::as_str).map(str::to_owned);
            (path.len(), first, second_is_pos, third)
        });
        let Some((len, first, second_is_pos, third)) = path_info else {
            return true;
        };
        let private_keys: Option<&[&str]> = match first.as_deref() {
            Some("toolRounds") => Some(&BROWSER_PRIVATE_TOOL_ROUND_FIELDS),
            Some("segments") => Some(&BROWSER_PRIVATE_THINKING_SEGMENT_FIELDS),
            _ => None,
        };
        if let Some(keys) = private_keys {
            if len >= 3
                && second_is_pos
                && third.as_deref().is_some_and(|field| keys.contains(&field))
            {
                return false;
            }
        }
        let op_name = op_obj
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let Some(val) = op_obj.get_mut("value") {
            if len == 0 && op_name == "set" {
                strip_projection_provider_replay(val);
            } else if let Some(keys) = private_keys {
                if len == 1 && matches!(op_name.as_str(), "set" | "append") {
                    strip_keys_from_array(val, keys);
                } else if len == 2 && op_name == "set" && second_is_pos {
                    strip_keys_from_object(val, keys);
                }
            }
        }
        true
    });
}

fn strip_payload_provider_replay(payload: &mut Map<String, Value>) {
    if let Some(projection) = payload.get_mut("projection") {
        strip_projection_provider_replay(projection);
    }
    if let Some(patch) = payload.get_mut("projectionPatch") {
        strip_patch_provider_replay(patch);
    }
    if let Some(turns) = payload.get_mut("turns").and_then(Value::as_array_mut) {
        for turn in turns {
            if let Some(projection) = turn.as_object_mut().and_then(|t| t.get_mut("projection")) {
                strip_projection_provider_replay(projection);
            }
        }
    }
    if let Some(patches) = payload.get_mut("turnPatches").and_then(Value::as_array_mut) {
        for item in patches {
            if let Some(patch) = item
                .as_object_mut()
                .and_then(|obj| obj.get_mut("projectionPatch"))
            {
                strip_patch_provider_replay(patch);
            }
        }
    }
}

/// Defensively sanitize `projection.origin` against `TurnOrigin` contract
/// properties and fold any legacy top-level `projection.initiator` into
/// `projection.origin` so neither historical stored rows nor live sync
/// events can leak undeclared fields (e.g. `origin.sourceTurnId` or top-level
/// `initiator`) across the `ConversationSyncSnapshot` / `ConversationSyncEvent`
/// wire contract.
pub(crate) fn fold_legacy_projection_initiator(projection: &mut Map<String, Value>) {
    let raw_initiator = projection.remove("initiator");
    let declared = raw_initiator
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| VALID_ORIGIN_INITIATORS.contains(value));
    if let Some(origin) = projection.get_mut("origin").and_then(Value::as_object_mut) {
        origin.retain(|key, _| VALID_ORIGIN_FIELDS.contains(&key.as_str()));
        if origin
            .get("blockId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            origin.insert("blockId".to_owned(), Value::String("origin".to_owned()));
        }
        let has_valid_initiator = origin
            .get("initiator")
            .and_then(Value::as_str)
            .is_some_and(|value| VALID_ORIGIN_INITIATORS.contains(&value));
        if !has_valid_initiator {
            if let Some(initiator) = declared {
                origin.insert("initiator".to_owned(), Value::String(initiator.to_owned()));
            }
        }
        return;
    }
    if projection.get("origin").is_some() {
        projection.remove("origin");
    }
    if raw_initiator.is_none() {
        return;
    }
    let effective = declared.or_else(|| {
        projection
            .get("_initiator")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| VALID_ORIGIN_INITIATORS.contains(value))
    });
    let Some(initiator) = effective else {
        return;
    };
    let mut origin = Map::from_iter([
        ("blockId".to_owned(), Value::String("origin".to_owned())),
        ("initiator".to_owned(), Value::String(initiator.to_owned())),
    ]);
    if let Some(source) = projection
        .get("_fromConv")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        origin.insert(
            "sourceConversationId".to_owned(),
            Value::String(source.to_owned()),
        );
    }
    if let Some(Value::Bool(peer_human)) = projection.get("_peerHuman") {
        origin.insert("peerHuman".to_owned(), Value::Bool(*peer_human));
    }
    for (target, legacy) in [
        ("autopilotRunId", "_autopilotRunId"),
        ("boardTaskId", "_boardTaskId"),
        ("scheduledTaskId", "_proactiveTaskId"),
    ] {
        if let Some(value) = projection
            .get(legacy)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            origin.insert(target.to_owned(), Value::String(value.to_owned()));
        }
    }
    if !origin.contains_key("boardTaskId") {
        if let Some(value) = projection
            .get("boardTaskId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            origin.insert("boardTaskId".to_owned(), Value::String(value.to_owned()));
        }
    }
    projection.insert("origin".to_owned(), Value::Object(origin));
}

fn fold_projection_value_initiator(projection: &mut Value) {
    if let Some(map) = projection.as_object_mut() {
        fold_legacy_projection_initiator(map);
        tofu_contracts::turn_steer::enforce_turn_projection_wire_contract(map);
    }
}

fn fold_patch_projection_initiator(patch: &mut Value) {
    let Some(map) = patch.as_object_mut() else {
        return;
    };
    let Some(ops) = map.get_mut("operations").and_then(Value::as_array_mut) else {
        return;
    };
    let mut has_origin_op = ops.iter().any(|operation| {
        let Some(op_obj) = operation.as_object() else {
            return false;
        };
        let Some(path) = op_obj.get("path").and_then(Value::as_array) else {
            return false;
        };
        (path.is_empty() && op_obj.get("op").and_then(Value::as_str) == Some("set"))
            || (path.first().and_then(Value::as_str) == Some("origin"))
    });
    ops.retain_mut(|operation| {
        let Some(op_obj) = operation.as_object_mut() else {
            return true;
        };
        let op_name = op_obj
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let path_info = op_obj.get("path").and_then(Value::as_array).map(|path| {
            let first = path.first().and_then(Value::as_str).map(str::to_owned);
            let second = path.get(1).and_then(Value::as_str).map(str::to_owned);
            (path.len(), first, second)
        });
        let Some((len, first, second)) = path_info else {
            return true;
        };
        if len == 0 && op_name == "set" {
            if let Some(val) = op_obj.get_mut("value") {
                fold_projection_value_initiator(val);
            }
            return true;
        }
        if len == 1 && first.as_deref() == Some("origin") && op_name == "set" {
            if let Some(origin) = op_obj.get_mut("value").and_then(Value::as_object_mut) {
                origin.retain(|key, _| VALID_ORIGIN_FIELDS.contains(&key.as_str()));
                if origin
                    .get("blockId")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    origin.insert("blockId".to_owned(), Value::String("origin".to_owned()));
                }
            }
            return true;
        }
        if len >= 2 && first.as_deref() == Some("origin") {
            if let Some(field) = second.as_deref() {
                if !VALID_ORIGIN_FIELDS.contains(&field) {
                    return false;
                }
            }
        }
        if len == 1 && first.as_deref() == Some("initiator") {
            if op_name == "set" && !has_origin_op {
                if let Some(initiator) = op_obj
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| VALID_ORIGIN_INITIATORS.contains(value))
                    .map(str::to_owned)
                {
                    op_obj.insert("path".to_owned(), json!(["origin"]));
                    op_obj.insert(
                        "value".to_owned(),
                        json!({"blockId": "origin", "initiator": initiator}),
                    );
                    has_origin_op = true;
                    return true;
                }
            }
            return false;
        }
        true
    });
    tofu_contracts::turn_steer::normalize_patch_wire_hygiene(patch);
}

fn fold_payload_projection_initiator(payload: &mut Map<String, Value>) {
    if let Some(projection) = payload.get_mut("projection") {
        fold_projection_value_initiator(projection);
    }
    if let Some(patch) = payload.get_mut("projectionPatch") {
        fold_patch_projection_initiator(patch);
    }
    if let Some(turn) = payload.get_mut("turn").and_then(Value::as_object_mut) {
        if let Some(projection) = turn.get_mut("projection") {
            fold_projection_value_initiator(projection);
        }
    }
    if let Some(turns) = payload.get_mut("turns").and_then(Value::as_array_mut) {
        for turn in turns {
            if let Some(projection) = turn.as_object_mut().and_then(|t| t.get_mut("projection")) {
                fold_projection_value_initiator(projection);
            }
        }
    }
    if let Some(patches) = payload.get_mut("turnPatches").and_then(Value::as_array_mut) {
        for item in patches {
            if let Some(patch) = item
                .as_object_mut()
                .and_then(|obj| obj.get_mut("projectionPatch"))
            {
                fold_patch_projection_initiator(patch);
            }
        }
    }
}

fn fold_change_projection_initiator(change: &mut Value) {
    let is_attempt = change
        .as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        == Some("attempt.event");
    if is_attempt {
        if let Some(body) = attempt_event_body_mut(change) {
            fold_payload_projection_initiator(body);
        }
    } else if let Some(payload) = change
        .as_object_mut()
        .and_then(|obj| obj.get_mut("payload"))
        .and_then(Value::as_object_mut)
    {
        fold_payload_projection_initiator(payload);
    }
}

fn strip_provider_replay(change: &mut Value) {
    let is_attempt = change
        .as_object()
        .and_then(|obj| obj.get("type"))
        .and_then(Value::as_str)
        == Some("attempt.event");
    if is_attempt {
        if let Some(body) = attempt_event_body_mut(change) {
            strip_payload_provider_replay(body);
        }
    } else if let Some(payload) = change
        .as_object_mut()
        .and_then(|obj| obj.get_mut("payload"))
        .and_then(Value::as_object_mut)
    {
        strip_payload_provider_replay(payload);
    }
}

// ── Watch Response Validation ─────────────────────────────────────────

type WatchInvalidation = Option<Option<Vec<(i64, String)>>>;

fn parse_watch_response(
    previous_cursor: &Value,
    response: &Value,
) -> Option<(Value, WatchInvalidation)> {
    let obj = response.as_object()?;
    if obj.len() != 3 {
        return None;
    }
    if obj.get("format").and_then(Value::as_str) != Some(WATCH_FORMAT) {
        return None;
    }
    let cursor = obj.get("cursor")?;
    let cursor_obj = cursor.as_object()?;
    if cursor_obj.len() != 2 {
        return None;
    }
    let next_epoch = cursor_obj.get("epoch").and_then(Value::as_str)?;
    let _change = cursor_obj.get("change").and_then(Value::as_u64)?;

    let conversations = match obj.get("conversations")? {
        Value::Null => None,
        Value::Array(items) => {
            let mut scopes = Vec::with_capacity(items.len());
            for item in items {
                let scope_obj = item.as_object()?;
                if scope_obj.len() != 2 {
                    return None;
                }
                let uid = scope_obj.get("userId").and_then(Value::as_i64)?;
                if uid <= 0 {
                    return None;
                }
                let cid = scope_obj.get("conversationId").and_then(Value::as_str)?;
                if cid.is_empty() {
                    return None;
                }
                scopes.push((uid, cid.to_owned()));
            }
            Some(scopes)
        }
        _ => return None,
    };

    let prev_epoch = previous_cursor
        .as_object()
        .and_then(|prev| prev.get("epoch"))
        .and_then(Value::as_str);
    let invalidation = if previous_cursor.is_null() || prev_epoch != Some(next_epoch) {
        Some(None)
    } else if previous_cursor != cursor {
        Some(conversations)
    } else {
        None
    };

    Some((cursor.clone(), invalidation))
}

// ── Query Parsing & Validation ────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PayloadOptions {
    diagnostic_none: bool,
    provider_replay_none: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StreamSubscriptionSpec {
    conversation_id: String,
    stream_generation: i64,
    after: Option<String>,
    window_bytes: Option<u64>,
    cursor_source_snapshot: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MultiplexedRequest {
    stream_client_id: String,
    streams: Vec<StreamSubscriptionSpec>,
    options: PayloadOptions,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SingleRequest {
    conversation_id: String,
    stream_client_id: String,
    stream_generation: i64,
    supplied_cursor: Option<String>,
    catch_up_budget: Option<u64>,
    page_bytes: u64,
    options: PayloadOptions,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClientFault {
    message: String,
    field: Option<&'static str>,
}

impl ClientFault {
    fn new(message: impl Into<String>, field: Option<&'static str>) -> Self {
        Self {
            message: message.into(),
            field,
        }
    }
}

fn is_valid_stream_client_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-'))
}

fn query_map(query: Option<&str>) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let Some(query) = query else {
        return map;
    };
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        map.entry(key.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    map
}

fn parse_payload_options(
    params: &BTreeMap<String, Vec<String>>,
) -> Result<PayloadOptions, ClientFault> {
    let diagnostic_none = match params.get("diagnosticPayload") {
        None => false,
        Some(values) if values.len() == 1 && values[0] == "full" => false,
        Some(values) if values.len() == 1 && values[0] == "none" => true,
        _ => {
            return Err(ClientFault::new(
                "Invalid conversation diagnostic payload",
                Some("diagnosticPayload"),
            ));
        }
    };
    let provider_replay_none = match params.get("providerReplayPayload") {
        None => false,
        Some(values) if values.len() == 1 && values[0] == "full" => false,
        Some(values) if values.len() == 1 && values[0] == "none" => true,
        _ => {
            return Err(ClientFault::new(
                "Invalid conversation provider replay payload",
                Some("providerReplayPayload"),
            ));
        }
    };
    Ok(PayloadOptions {
        diagnostic_none,
        provider_replay_none,
    })
}

/// Mirror `packages/tofu-front-rs/host/src/routes/mod.rs` for double-encoded
/// IDE port-proxy query strings (`%5B...` -> `[...`).
fn decode_proxy_json_value(raw: &str) -> String {
    let mut current = raw.to_owned();
    while current.starts_with('%') {
        let decoded = unquote_percent_strict_utf8(&current);
        if decoded == current {
            break;
        }
        current = decoded;
    }
    current
}

fn unquote_percent_strict_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn exact_json_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

fn parse_multiplexed_request(query: Option<&str>) -> Result<MultiplexedRequest, ClientFault> {
    let params = query_map(query);
    let stream_client_id = params
        .get("streamClientId")
        .and_then(|values| values.first())
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    if !is_valid_stream_client_id(&stream_client_id) {
        return Err(ClientFault::new(
            "Invalid conversation stream client id",
            Some("streamClientId"),
        ));
    }
    let raw_streams = match params.get("streams") {
        Some(values) if values.len() == 1 => &values[0],
        _ => {
            return Err(ClientFault::new(
                "streams must be supplied exactly once",
                Some("streams"),
            ));
        }
    };
    let json_text = decode_proxy_json_value(raw_streams);
    let parsed_json: Value = serde_json::from_str(&json_text).map_err(|_| {
        ClientFault::new("Invalid conversation stream subscriptions", Some("streams"))
    })?;
    let items = parsed_json.as_array().ok_or_else(|| {
        ClientFault::new("Invalid conversation stream subscriptions", Some("streams"))
    })?;
    if items.is_empty() {
        return Err(ClientFault::new(
            "At least one conversation stream is required",
            Some("streams"),
        ));
    }

    let mut seen_ids = BTreeSet::new();
    let mut streams = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object().ok_or_else(|| {
            ClientFault::new("Invalid conversation stream subscriptions", Some("streams"))
        })?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "conversationId" | "streamGeneration" | "after" | "windowBytes" | "cursorSource"
            ) {
                return Err(ClientFault::new(
                    "Invalid conversation stream subscriptions",
                    Some("streams"),
                ));
            }
        }
        let conversation_id = obj
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.chars().count() <= 256)
            .ok_or_else(|| {
                ClientFault::new("Invalid conversation stream subscriptions", Some("streams"))
            })?
            .to_owned();
        if !seen_ids.insert(conversation_id.clone()) {
            return Err(ClientFault::new(
                "Each conversation may be streamed once per response",
                Some("streams"),
            ));
        }
        let stream_generation = obj
            .get("streamGeneration")
            .and_then(exact_json_i64)
            .filter(|value| (1..=MAX_STREAM_GENERATION).contains(value))
            .ok_or_else(|| {
                ClientFault::new("Invalid conversation stream subscriptions", Some("streams"))
            })?;
        let after = match obj.get("after") {
            None => None,
            Some(Value::String(value)) => Some(value.clone()),
            _ => {
                return Err(ClientFault::new(
                    "Invalid conversation stream subscriptions",
                    Some("streams"),
                ));
            }
        };
        let window_bytes = match obj.get("windowBytes") {
            None => None,
            Some(value) => {
                let bytes = exact_json_i64(value)
                    .and_then(|v| u64::try_from(v).ok())
                    .filter(|v| (WINDOW_BYTES_MIN..=WINDOW_BYTES_MAX).contains(v))
                    .ok_or_else(|| {
                        ClientFault::new(
                            "Invalid conversation stream subscriptions",
                            Some("streams"),
                        )
                    })?;
                Some(bytes)
            }
        };
        let cursor_source_snapshot = match obj.get("cursorSource") {
            None => false,
            Some(Value::String(value)) if value == "snapshot" => true,
            _ => {
                return Err(ClientFault::new(
                    "Invalid conversation stream subscriptions",
                    Some("streams"),
                ));
            }
        };
        streams.push(StreamSubscriptionSpec {
            conversation_id,
            stream_generation,
            after,
            window_bytes,
            cursor_source_snapshot,
        });
    }

    let options = parse_payload_options(&params)?;
    Ok(MultiplexedRequest {
        stream_client_id,
        streams,
        options,
    })
}

fn parse_single_request(
    conversation_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<SingleRequest, ClientFault> {
    if conversation_id.is_empty() || conversation_id.chars().count() > 256 {
        return Err(ClientFault::new(
            "Invalid conversation identity",
            Some("conversationId"),
        ));
    }
    let params = query_map(query);
    let stream_client_id = params
        .get("streamClientId")
        .and_then(|values| values.first())
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    let raw_generation = params
        .get("streamGeneration")
        .and_then(|values| values.first())
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();

    let (stream_client_id, stream_generation) =
        if stream_client_id.is_empty() && raw_generation.is_empty() {
            (String::new(), 0)
        } else if stream_client_id.is_empty() || raw_generation.is_empty() {
            return Err(ClientFault::new(
                "streamClientId and streamGeneration must be supplied together",
                Some(if stream_client_id.is_empty() {
                    "streamClientId"
                } else {
                    "streamGeneration"
                }),
            ));
        } else {
            if !is_valid_stream_client_id(&stream_client_id) {
                return Err(ClientFault::new(
                    "Invalid conversation stream client id",
                    Some("streamClientId"),
                ));
            }
            let generation: i64 = raw_generation.parse().map_err(|_| {
                ClientFault::new(
                    "Invalid conversation stream generation",
                    Some("streamGeneration"),
                )
            })?;
            if !(1..=MAX_STREAM_GENERATION).contains(&generation) {
                return Err(ClientFault::new(
                    "Invalid conversation stream generation",
                    Some("streamGeneration"),
                ));
            }
            (stream_client_id, generation)
        };

    let options = parse_payload_options(&params)?;
    let window_bytes = match params.get("windowBytes") {
        None => None,
        Some(values) if values.len() == 1 => {
            let text = &values[0];
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(ClientFault::new(
                    "Invalid conversation windowBytes",
                    Some("windowBytes"),
                ));
            }
            let parsed: u64 = text.parse().map_err(|_| {
                ClientFault::new("Invalid conversation windowBytes", Some("windowBytes"))
            })?;
            if !(WINDOW_BYTES_MIN..=WINDOW_BYTES_MAX).contains(&parsed) {
                return Err(ClientFault::new(
                    "Invalid conversation windowBytes",
                    Some("windowBytes"),
                ));
            }
            Some(parsed)
        }
        _ => {
            return Err(ClientFault::new(
                "Invalid conversation windowBytes",
                Some("windowBytes"),
            ));
        }
    };

    let cursor_source_snapshot = match params.get("cursorSource") {
        None => false,
        Some(values) if values.len() == 1 && values[0] == "snapshot" => true,
        _ => {
            return Err(ClientFault::new(
                "Invalid conversation cursor source",
                Some("cursorSource"),
            ));
        }
    };

    // Last-Event-ID takes precedence over ?after= (matches packages/tofu-front-rs/host/src/routes/conversations.rs).
    let last_event_id = headers
        .get(&HEADER_LAST_EVENT_ID)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let query_after = params
        .get("after")
        .and_then(|values| values.first())
        .filter(|value| !value.is_empty())
        .cloned();
    let supplied_cursor = last_event_id.clone().or(query_after);
    let catch_up_budget = if cursor_source_snapshot && last_event_id.is_none() {
        None
    } else {
        window_bytes
    };
    let page_bytes = window_bytes.unwrap_or(WINDOW_BYTES_MAX);

    Ok(SingleRequest {
        conversation_id: conversation_id.to_owned(),
        stream_client_id,
        stream_generation,
        supplied_cursor,
        catch_up_budget,
        page_bytes,
        options,
    })
}

// ── Route Matching & Formatting Helpers ───────────────────────────────

/// Extract `{conversationId}` from `/api/v4/conversations/{conversationId}/events`.
pub fn match_single_events_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    let raw_id = rest.strip_suffix("/events")?;
    if raw_id.is_empty() || raw_id.contains('/') {
        return None;
    }
    let decoded = unquote_percent_strict_utf8(raw_id);
    if decoded.is_empty() || decoded.contains('/') || decoded.contains('\0') {
        return None;
    }
    Some(decoded)
}

#[derive(Clone, Copy, Debug)]
enum FrameMode {
    Single,
    Multiplexed(usize),
}

fn format_sse_frame(mode: FrameMode, event: &Value, cursor: Option<&str>) -> Bytes {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    // Serialize the event straight into the frame buffer: the previous
    // implementation built the JSON String, copied it into a second String,
    // then copied that into Bytes — two full payload copies per SSE frame.
    let mut out: Vec<u8> = Vec::with_capacity(96);
    if let Some(cursor) = cursor.filter(|value| !value.is_empty()) {
        out.extend_from_slice(b"id: ");
        out.extend_from_slice(cursor.as_bytes());
        out.push(b'\n');
    }
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event_type.as_bytes());
    out.push(b'\n');
    if let FrameMode::Multiplexed(index) = mode {
        out.extend_from_slice(b"data: ");
        let mut digits = [0u8; 20];
        let mut pos = digits.len();
        let mut rest = index;
        loop {
            pos -= 1;
            digits[pos] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        out.extend_from_slice(&digits[pos..]);
        out.push(b'\n');
    }
    out.extend_from_slice(b"data: ");
    let json_start = out.len();
    if serde_json::to_writer(&mut out, event).is_err() {
        out.truncate(json_start);
        out.extend_from_slice(b"{}");
    }
    out.extend_from_slice(b"\n\n");
    Bytes::from(out)
}

fn reset_required_event(conversation_id: &str, cursor: &str, reason: &str) -> Value {
    json!({
        "contract": "tofu.conversation-sync.event/v1",
        "type": "sync.reset_required",
        "conversationId": conversation_id,
        "cursor": cursor,
        "reason": reason,
    })
}

fn stream_closed_event(conversation_id: &str, status: u16, code: &str) -> Value {
    let trimmed = if code.is_empty() { "closed" } else { code };
    let bounded: String = trimmed.chars().take(128).collect();
    json!({
        "contract": "tofu.conversation-sync.stream-closed/v1",
        "type": "stream.closed",
        "conversationId": conversation_id,
        "status": status,
        "code": bounded,
    })
}

fn resolve_owner_and_principal(principal: Option<&AuthContext>) -> Option<(i64, String)> {
    let context = principal?;
    let owner = context.owner_user_id.filter(|id| *id > 0)?;
    Some((owner, format!("owner:{owner}")))
}

fn sse_stream_response(
    rx: mpsc::Receiver<Bytes>,
    disconnect: Arc<DisconnectGroup>,
    contract: &'static str,
) -> Response<BoxBody> {
    let body = SseChannelBody { rx, disconnect }.boxed();
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    response
        .headers_mut()
        .insert(HEADER_X_ACCEL_BUFFERING, HeaderValue::from_static("no"));
    response.headers_mut().insert(
        HEADER_X_TOFU_TASK_KIND,
        HeaderValue::from_static("conversation-sync"),
    );
    response
        .headers_mut()
        .insert(HEADER_X_TOFU_CONTRACT, HeaderValue::from_static(contract));
    response
}

fn stream_stop_response(reason: &str) -> Response<BoxBody> {
    let mut response = Response::new(full_body(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(reason) {
        response
            .headers_mut()
            .insert(HEADER_X_TOFU_STREAM_ADMISSION, value);
    }
    response
}

fn native_error_response(
    status: StatusCode,
    message: &str,
    field: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(false));
    body.insert("error".to_owned(), Value::String(message.to_owned()));
    if let Some(field) = field {
        body.insert("field".to_owned(), Value::String(field.to_owned()));
    }
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(full_body(Bytes::from(bytes)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn storage_error_response(error: &SyncStorageError, request_id: &str) -> Response<BoxBody> {
    let status = error.http_status();
    let retry_after = error
        .retry_after_ms
        .map(|ms| (ms / 1000).max(1))
        .unwrap_or(1);
    let mut body = Map::new();
    body.insert("ok".to_owned(), Value::Bool(false));
    body.insert("error".to_owned(), Value::String(error.code.clone()));
    body.insert("message".to_owned(), Value::String(error.message.clone()));
    if status == StatusCode::SERVICE_UNAVAILABLE {
        body.insert("retryAfter".to_owned(), Value::from(retry_after));
    }
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(full_body(Bytes::from(bytes)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if status == StatusCode::SERVICE_UNAVAILABLE {
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response.headers_mut().insert(RETRY_AFTER, value);
        }
    }
    response
}

fn full_body(bytes: Bytes) -> BoxBody {
    Full::new(bytes)
        .map_err(|never| -> BoxError { match never {} })
        .boxed()
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCH: &str = "0123456789abcdef";
    const DIGEST: &str = "fedcba9876543210";

    #[test]
    fn broker_close_all_ends_every_subscriber_once() {
        let broker = ConversationWakeBroker::new();
        let first = broker.subscribe(7, "conv-1", "page-a", "", 1);
        let second = broker.subscribe(7, "conv-2", "page-a", "", 1);
        assert_eq!(broker.active_count(), 2);

        assert_eq!(broker.close_all("server_shutdown"), 2);
        assert!(first.is_closed());
        assert!(second.is_closed());
        assert_eq!(first.close_reason(), "server_shutdown");
        assert_eq!(second.close_reason(), "server_shutdown");
        assert_eq!(broker.active_count(), 0);

        // Closing again is a no-op: the first reason stands.
        assert_eq!(broker.close_all("server_shutdown"), 0);
    }

    #[test]
    fn broker_supports_multiple_scope_listeners_and_inactive_only_eviction() {
        use std::sync::atomic::AtomicUsize;

        let broker = ConversationWakeBroker::new();
        let hits_a = Arc::new(AtomicUsize::new(0));
        let hits_b = Arc::new(AtomicUsize::new(0));
        let a_clone = Arc::clone(&hits_a);
        let b_clone = Arc::clone(&hits_b);
        broker.add_scope_listener(Arc::new(move |_| {
            a_clone.fetch_add(1, Ordering::Relaxed);
        }));
        broker.add_scope_listener(Arc::new(move |_| {
            b_clone.fetch_add(1, Ordering::Relaxed);
        }));
        broker.committed_scopes(Some(&[(7, "conv-1".to_owned())]));
        assert_eq!(hits_a.load(Ordering::Relaxed), 1);
        assert_eq!(hits_b.load(Ordering::Relaxed), 1);

        // Active owner is never tracked in `inactive_owner_order`; disconnecting
        // moves it there so trimming stays O(1) without scanning active owners.
        let active = broker.subscribe(7, "conv-1", "p", "client-a", 1);
        {
            let shard = broker.owner_shard(7).unwrap();
            let state = shard.lock().unwrap();
            assert!(state.inactive_owner_order.is_empty());
        }
        active.close("done");
        {
            let shard = broker.owner_shard(7).unwrap();
            let state = shard.lock().unwrap();
            assert_eq!(state.inactive_owner_order.len(), 1);
        }
        // Re-subscribing with newer generation removes it from inactive order.
        let active2 = broker.subscribe(7, "conv-1", "p", "client-a", 2);
        assert!(!active2.is_closed());
        {
            let shard = broker.owner_shard(7).unwrap();
            let state = shard.lock().unwrap();
            assert!(state.inactive_owner_order.is_empty());
        }
        // Stale generation is still rejected after active/inactive transitions.
        let stale = broker.subscribe(7, "conv-1", "p", "client-a", 1);
        assert!(stale.is_closed());
        assert_eq!(stale.close_reason(), "stale_generation");
        active2.close("done");
    }

    #[test]
    fn sse_frame_bytes_match_reference_layout() {
        let event = json!({"type": "turn.completed", "value": 1});
        assert_eq!(
            format_sse_frame(FrameMode::Single, &event, Some("cur_1")).as_ref(),
            b"id: cur_1\nevent: turn.completed\ndata: {\"type\":\"turn.completed\",\"value\":1}\n\n"
        );
        assert_eq!(
            format_sse_frame(FrameMode::Multiplexed(12), &event, None).as_ref(),
            b"event: turn.completed\ndata: 12\ndata: {\"type\":\"turn.completed\",\"value\":1}\n\n"
        );
        assert_eq!(
            format_sse_frame(FrameMode::Single, &json!({"x": 1}), Some("")).as_ref(),
            b"event: message\ndata: {\"x\":1}\n\n"
        );
    }

    #[test]
    fn cursor_codec_matches_python_and_enforces_owner_scope() {
        let pos = ReplayPosition {
            sequence: 42,
            epoch: EPOCH.to_owned(),
            digest: DIGEST.to_owned(),
        };
        let encoded = encode_cursor("conv-1", 7, &pos).unwrap();
        assert!(encoded.starts_with("c2."));
        assert_eq!(decode_cursor("conv-1", 7, Some(&encoded)), Ok(pos));
        // Wrong user or wrong conversation fails closed.
        assert_eq!(
            decode_cursor("conv-1", 8, Some(&encoded)),
            Err("cursor_invalid")
        );
        assert_eq!(
            decode_cursor("conv-2", 7, Some(&encoded)),
            Err("cursor_invalid")
        );
        // Empty/omitted cursor is stream start.
        assert_eq!(
            decode_cursor("conv-1", 7, None),
            Ok(ReplayPosition::start())
        );
        assert_eq!(
            decode_cursor("conv-1", 7, Some("")),
            Ok(ReplayPosition::start())
        );
        // Legacy c1 cursor decodes with empty epoch (triggering protocol_mismatch if seq > 0).
        let start = stream_start_cursor("conv-1", 7);
        assert_eq!(
            decode_cursor("conv-1", 7, Some(&start)),
            Ok(ReplayPosition::start())
        );
    }

    #[test]
    fn proxy_double_encoded_streams_query_decodes_cleanly() {
        let raw = r#"[{"conversationId":"alpha","streamGeneration":1}]"#;
        let once = url::form_urlencoded::byte_serialize(raw.as_bytes()).collect::<String>();
        let twice = url::form_urlencoded::byte_serialize(once.as_bytes()).collect::<String>();
        let query = format!("streamClientId=page-a&streams={twice}&diagnosticPayload=none");
        let parsed = parse_multiplexed_request(Some(&query)).unwrap();
        assert_eq!(parsed.stream_client_id, "page-a");
        assert!(parsed.options.diagnostic_none);
        assert_eq!(parsed.streams.len(), 1);
        assert_eq!(parsed.streams[0].conversation_id, "alpha");
        assert_eq!(parsed.streams[0].stream_generation, 1);
    }

    #[tokio::test]
    async fn malformed_multiplexed_queries_fail_with_400_fault() {
        let oversized_client = format!("streamClientId={}&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D", "a".repeat(65));
        let oversized_conv_raw = format!(
            r#"[{{"conversationId":"{}","streamGeneration":1}}]"#,
            "c".repeat(257)
        );
        let oversized_conv_query = format!(
            "streamClientId=page-a&streams={}",
            url::form_urlencoded::byte_serialize(oversized_conv_raw.as_bytes()).collect::<String>()
        );
        let max_gen_plus_one = format!(
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A{}%7D%5D",
            MAX_STREAM_GENERATION + 1
        );
        let max_window_plus_one = format!(
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22windowBytes%22%3A{}%7D%5D",
            WINDOW_BYTES_MAX + 1
        );

        let cases: Vec<(&str, &str, Option<&str>)> = vec![
            (
                "",
                "Invalid conversation stream client id",
                Some("streamClientId"),
            ),
            (
                "streamClientId=&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D",
                "Invalid conversation stream client id",
                Some("streamClientId"),
            ),
            (
                "streamClientId=-bad&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D",
                "Invalid conversation stream client id",
                Some("streamClientId"),
            ),
            (
                oversized_client.as_str(),
                "Invalid conversation stream client id",
                Some("streamClientId"),
            ),
            (
                "streamClientId=page-a",
                "streams must be supplied exactly once",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D&streams=%5B%7B%22conversationId%22%3A%22b%22%2C%22streamGeneration%22%3A1%7D%5D",
                "streams must be supplied exactly once",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=not-json",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%25zz",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%7B%7D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%5D",
                "At least one conversation stream is required",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22%22%2C%22streamGeneration%22%3A1%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                oversized_conv_query.as_str(),
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A0%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                max_gen_plus_one.as_str(),
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22windowBytes%22%3A1024%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                max_window_plus_one.as_str(),
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22unknown%22%3Atrue%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22after%22%3A123%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22cursorSource%22%3A%22live%22%7D%5D",
                "Invalid conversation stream subscriptions",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%2C%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A2%7D%5D",
                "Each conversation may be streamed once per response",
                Some("streams"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D&diagnosticPayload=partial",
                "Invalid conversation diagnostic payload",
                Some("diagnosticPayload"),
            ),
            (
                "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D&providerReplayPayload=partial",
                "Invalid conversation provider replay payload",
                Some("providerReplayPayload"),
            ),
        ];

        let sse = ConversationSse::new(Arc::new(EmptySyncStore));
        let principal = AuthContext {
            key_id: "key-sse".to_owned(),
            name: "SSE Test".to_owned(),
            scopes: BTreeSet::from(["chat".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "acct-sse".to_owned(),
            tenant_id: None,
        };

        for (query, expected_message, expected_field) in cases {
            let fault = parse_multiplexed_request(Some(query))
                .expect_err(&format!("expected ClientFault for query: {query}"));
            assert_eq!(
                fault,
                ClientFault::new(expected_message, expected_field),
                "unexpected ClientFault for query: {query}"
            );

            let response = sse
                .handle_multiplexed(Some(query), Some(&principal), "req-mux-400")
                .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 Bad Request for query: {query}"
            );
            assert_eq!(
                response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/json; charset=utf-8")
            );
            assert_eq!(
                response
                    .headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).expect("json error body");
            let mut expected_body = json!({
                "ok": false,
                "error": expected_message,
                "request_id": "req-mux-400",
            });
            if let Some(field) = expected_field {
                expected_body["field"] = json!(field);
            }
            assert_eq!(
                body, expected_body,
                "unexpected 400 body for query: {query}"
            );
        }

        // Single-stream bad cursor returns HTTP 400 with exact error detail.
        let single_bad_cursor = sse
            .handle_single(
                "conv-1",
                &HeaderMap::new(),
                Some("after=not-a-valid-cursor"),
                Some(&principal),
                "req-single-cursor-400",
            )
            .await;
        assert_eq!(single_bad_cursor.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            single_bad_cursor
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let single_bytes = single_bad_cursor
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&single_bytes).unwrap(),
            json!({
                "ok": false,
                "error": "Invalid conversation sync cursor",
                "request_id": "req-single-cursor-400",
            })
        );

        // Multiplexed stream with malformed cursor emits a 400 invalid_cursor stream.closed frame.
        let mux_bad_cursor_raw =
            r#"[{"conversationId":"conv-1","streamGeneration":1,"after":"not-a-valid-cursor"}]"#;
        let mux_bad_cursor_query = format!(
            "streamClientId=page-a&streams={}",
            url::form_urlencoded::byte_serialize(mux_bad_cursor_raw.as_bytes()).collect::<String>()
        );
        let mux_resp = sse
            .handle_multiplexed(Some(&mux_bad_cursor_query), Some(&principal), "req-mux-cur")
            .await;
        assert_eq!(mux_resp.status(), StatusCode::OK);
        let mux_bytes = mux_resp.into_body().collect().await.unwrap().to_bytes();
        let mux_text = std::str::from_utf8(&mux_bytes).expect("utf-8 sse frames");
        assert!(
            mux_text.contains("event: stream.closed\n"),
            "expected stream.closed event: {mux_text}"
        );
        let data_lines: Vec<&str> = mux_text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .collect();
        assert_eq!(
            data_lines.len(),
            2,
            "expected index + JSON lines: {mux_text}"
        );
        assert_eq!(data_lines[0], "0");
        let closed_payload: Value = serde_json::from_str(data_lines[1]).expect("json frame data");
        assert_eq!(
            closed_payload,
            json!({
                "contract": "tofu.conversation-sync.stream-closed/v1",
                "type": "stream.closed",
                "conversationId": "conv-1",
                "status": 400,
                "code": "invalid_cursor",
            })
        );
    }

    #[test]
    fn single_events_path_matcher_extracts_conversation_id_only() {
        assert_eq!(
            match_single_events_path("/api/v4/conversations/abc-123/events"),
            Some("abc-123".to_owned())
        );
        assert_eq!(
            match_single_events_path("/api/v4/conversations/a%20b/events"),
            Some("a b".to_owned())
        );
        assert_eq!(
            match_single_events_path("/api/v4/conversations//events"),
            None
        );
        assert_eq!(
            match_single_events_path("/api/v4/conversations/a/b/events"),
            None
        );
        assert_eq!(
            match_single_events_path("/api/v4/conversations/abc/sync"),
            None
        );
    }

    #[test]
    fn provider_replay_stripping_removes_only_declared_private_keys() {
        let mut change = json!({
            "type": "attempt.event",
            "payload": {
                "event": {
                    "payload": {
                        "projection": {
                            "toolRounds": [
                                {"id": "r1", "_responsesItems": [1], "_anthropicContentBlocks": [2], "thinkingSignature": "sig"}
                            ],
                            "segments": [
                                {"type": "thinking", "text": "hi", "signature": "secret"}
                            ]
                        },
                        "projectionPatch": {
                            "operations": [
                                {"op": "set", "path": ["toolRounds", 0, "_responsesItems"], "value": [1]},
                                {"op": "set", "path": ["segments", 0, "signature"], "value": "x"},
                                {"op": "set", "path": ["segments", 0], "value": {"type": "thinking", "text": "ok", "signature": "drop"}},
                                {"op": "set", "path": ["text"], "value": "keep"}
                            ]
                        }
                    }
                }
            }
        });
        strip_provider_replay(&mut change);
        let body = &change["payload"]["event"]["payload"];
        assert_eq!(body["projection"]["toolRounds"][0], json!({"id": "r1"}));
        assert_eq!(
            body["projection"]["segments"][0],
            json!({"type": "thinking", "text": "hi"})
        );
        let ops = body["projectionPatch"]["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0]["value"], json!({"type": "thinking", "text": "ok"}));
        assert_eq!(ops[1]["value"], json!("keep"));
    }

    struct EmptySyncStore;
    impl ConversationSyncStore for EmptySyncStore {
        fn changes(
            &self,
            _request: &ChangesRequest,
            _cancellation: Option<&Cancellation>,
        ) -> Result<Option<Value>, SyncStorageError> {
            Ok(None)
        }
    }

    #[test]
    fn build_changes_page_folds_legacy_initiator_in_turn_upsert_and_attempt_events() {
        let stored = json!({
            "head": 2,
            "authorityEpoch": EPOCH,
            "headDigest": DIGEST,
            "anchorDigest": Value::Null,
            "hasMore": false,
            "changeDigests": [DIGEST, DIGEST],
            "events": [
                {
                    "type": "turn.upsert",
                    "syncSeq": 1,
                    "payload": {
                        "turns": [{
                            "turnId": "t-1",
                            "projection": {
                                "content": "operator notice",
                                "initiator": "operator"
                            }
                        }]
                    }
                },
                {
                    "type": "attempt.event",
                    "syncSeq": 2,
                    "payload": {
                        "event": {
                            "payload": {
                                "projection": {
                                    "content": "proactive update",
                                    "initiator": "proactive",
                                    "_proactiveTaskId": "sched-1"
                                },
                                "projectionPatch": {
                                    "version": 1,
                                    "baseRevision": 1,
                                    "targetRevision": 2,
                                    "operations": [
                                        {"op": "set", "path": ["initiator"], "value": "operator"},
                                        {"op": "set", "path": ["content"], "value": "updated"}
                                    ]
                                }
                            }
                        }
                    }
                }
            ]
        });
        let page = build_changes_page(
            "conv-1",
            7,
            &ReplayPosition::start(),
            &stored,
            PayloadOptions::default(),
            &EmptySyncStore,
        )
        .expect("builds page");
        let upsert_proj = &page.events[0]["payload"]["turns"][0]["projection"];
        assert!(
            upsert_proj.get("initiator").is_none(),
            "turn.upsert must not emit top-level initiator: {upsert_proj}"
        );
        assert_eq!(
            upsert_proj["origin"],
            json!({"blockId": "origin", "initiator": "operator"})
        );

        let attempt_body = &page.events[1]["payload"]["event"]["payload"];
        assert!(
            attempt_body["projection"].get("initiator").is_none(),
            "attempt.event projection must not emit top-level initiator: {}",
            attempt_body["projection"]
        );
        assert_eq!(
            attempt_body["projection"]["origin"],
            json!({
                "blockId": "origin",
                "initiator": "proactive",
                "scheduledTaskId": "sched-1"
            })
        );
        let ops = attempt_body["projectionPatch"]["operations"]
            .as_array()
            .unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0]["path"], json!(["origin"]));
        assert_eq!(
            ops[0]["value"],
            json!({"blockId": "origin", "initiator": "operator"})
        );
        assert_eq!(ops[1]["path"], json!(["content"]));
    }

    #[test]
    fn build_changes_page_enforces_wire_hygiene_across_upserts_and_patches() {
        let long_attempted = "x".repeat(320);
        let stored = json!({
            "head": 2,
            "authorityEpoch": EPOCH,
            "headDigest": DIGEST,
            "anchorDigest": Value::Null,
            "hasMore": false,
            "changeDigests": [DIGEST, DIGEST],
            "events": [
                {
                    "type": "turn.upsert",
                    "syncSeq": 1,
                    "payload": {
                        "turns": [{
                            "turnId": "t-legacy",
                            "projection": {
                                "text": "steer fallback",
                                "author": {"actor": "virtual_user"},
                                "_steerFallback": true,
                                "origin": {"blockId": "origin", "initiator": "coordinator_wake"},
                                "_userSteerInjects": [{
                                    "blockId": "user-steer:cmd-1",
                                    "commandId": "cmd-1",
                                    "count": 1,
                                    "previews": [{"text": "redirect"}],
                                    "author": {"actor": "human", "origin": {"initiator": "coordinator_wake"}}
                                }],
                                "toolRounds": [{
                                    "id": "r1",
                                    "_rejected": {
                                        "toolName": "edit_file",
                                        "reason": "no match",
                                        "attempted": long_attempted
                                    }
                                }]
                            }
                        }]
                    }
                },
                {
                    "type": "attempt.event",
                    "syncSeq": 2,
                    "payload": {
                        "event": {
                            "payload": {
                                "projectionPatch": {
                                    "version": 1,
                                    "baseRevision": 1,
                                    "targetRevision": 2,
                                    "operations": [
                                        {"op": "set", "path": ["text"], "value": "legacy"},
                                        {"op": "set", "path": ["author"], "value": {"actor": "human"}},
                                        {"op": "set", "path": ["_steerFallback"], "value": true},
                                        {"op": "set", "path": ["origin", "initiator"], "value": "coordinator_wake"},
                                        {"op": "set", "path": ["toolRounds", 0, "_rejected", "attempted"], "value": "z".repeat(400)},
                                        {"op": "set", "path": ["_userSteerInjects", 0], "value": {
                                            "blockId": "user-steer:cmd-2",
                                            "commandId": "cmd-2",
                                            "count": 1,
                                            "previews": [{"text": "patch steer"}],
                                            "author": {"actor": "human"}
                                        }}
                                    ]
                                }
                            }
                        }
                    }
                }
            ]
        });
        let page = build_changes_page(
            "conv-1",
            7,
            &ReplayPosition::start(),
            &stored,
            PayloadOptions::default(),
            &EmptySyncStore,
        )
        .expect("builds page");
        let upsert_proj = &page.events[0]["payload"]["turns"][0]["projection"];
        assert_eq!(upsert_proj["content"], json!("steer fallback"));
        assert!(upsert_proj.get("text").is_none());
        assert!(upsert_proj.get("author").is_none());
        assert!(upsert_proj.get("_steerFallback").is_none());
        assert_eq!(upsert_proj["origin"]["initiator"], json!("proactive"));
        assert_eq!(
            upsert_proj["_userSteerInjects"][0]["author"]["text"],
            json!("redirect")
        );
        assert_eq!(
            upsert_proj["_userSteerInjects"][0]["author"]["origin"]["initiator"],
            json!("proactive")
        );
        assert_eq!(
            upsert_proj["toolRounds"][0]["_rejected"]["attempted"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            tofu_contracts::turn_steer::TOOL_REJECTION_ATTEMPTED_MAX_CHARS
        );

        let ops = page.events[1]["payload"]["event"]["payload"]["projectionPatch"]["operations"]
            .as_array()
            .unwrap();
        assert_eq!(
            ops.len(),
            3,
            "undeclared text/author/_steerFallback ops must be dropped: {ops:?}"
        );
        assert_eq!(ops[0]["path"], json!(["origin", "initiator"]));
        assert_eq!(ops[0]["value"], json!("proactive"));
        assert_eq!(
            ops[1]["path"],
            json!(["toolRounds", 0, "_rejected", "attempted"])
        );
        assert_eq!(
            ops[1]["value"].as_str().unwrap().chars().count(),
            tofu_contracts::turn_steer::TOOL_REJECTION_ATTEMPTED_MAX_CHARS
        );
        assert_eq!(ops[2]["value"]["author"]["text"], json!("patch steer"));
    }

    #[test]
    fn build_changes_page_strips_undeclared_origin_source_turn_id_without_top_level_initiator() {
        let stored = json!({
            "head": 2,
            "authorityEpoch": EPOCH,
            "headDigest": DIGEST,
            "anchorDigest": Value::Null,
            "hasMore": false,
            "changeDigests": [DIGEST, DIGEST],
            "events": [
                {
                    "type": "turn.upsert",
                    "syncSeq": 1,
                    "payload": {
                        "turns": [{
                            "turnId": "t-corrupt-origin",
                            "projection": {
                                "content": "router relay wake",
                                "origin": {
                                    "initiator": "peer",
                                    "sourceTurnId": "relay-task-123",
                                    "sourceConversationId": "conv-src"
                                }
                            }
                        }]
                    }
                },
                {
                    "type": "attempt.event",
                    "syncSeq": 2,
                    "payload": {
                        "event": {
                            "payload": {
                                "projectionPatch": {
                                    "version": 1,
                                    "baseRevision": 1,
                                    "targetRevision": 2,
                                    "operations": [
                                        {
                                            "op": "set",
                                            "path": ["origin"],
                                            "value": {
                                                "initiator": "peer",
                                                "sourceTurnId": "relay-task-456"
                                            }
                                        },
                                        {
                                            "op": "set",
                                            "path": ["origin", "sourceTurnId"],
                                            "value": "relay-task-789"
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }
            ]
        });
        let page = build_changes_page(
            "conv-1",
            7,
            &ReplayPosition::start(),
            &stored,
            PayloadOptions::default(),
            &EmptySyncStore,
        )
        .expect("builds page");
        let upsert_origin = &page.events[0]["payload"]["turns"][0]["projection"]["origin"];
        assert_eq!(
            upsert_origin,
            &json!({
                "blockId": "origin",
                "initiator": "peer",
                "sourceConversationId": "conv-src"
            })
        );
        let ops = page.events[1]["payload"]["event"]["payload"]["projectionPatch"]["operations"]
            .as_array()
            .unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["path"], json!(["origin"]));
        assert_eq!(
            ops[0]["value"],
            json!({"blockId": "origin", "initiator": "peer"})
        );
    }

    #[tokio::test]
    async fn handle_multiplexed_batches_initial_changes_into_one_query_many_across_15_conversations(
    ) {
        use std::collections::{BTreeMap, BTreeSet};
        use std::sync::atomic::AtomicUsize;

        struct CountingMuxSyncStore {
            use_async_batch: bool,
            single_calls: AtomicUsize,
            batch_calls: AtomicUsize,
            batch_sizes: Mutex<Vec<usize>>,
        }

        impl CountingMuxSyncStore {
            fn eval_one(&self, req: &ChangesRequest) -> Result<Option<Value>, SyncStorageError> {
                assert_eq!(req.user_id, 7);
                if req.conversation_id == "conv-missing" {
                    return Ok(None);
                }
                if req.conversation_id == "conv-forbidden" {
                    return Err(SyncStorageError::new(
                        "database_forbidden",
                        "owner mismatch",
                        false,
                    ));
                }
                Ok(Some(json!({
                    "head": 1,
                    "authorityEpoch": EPOCH,
                    "headDigest": DIGEST,
                    "anchorDigest": Value::Null,
                    "hasMore": false,
                    "changeDigests": [DIGEST],
                    "events": [{
                        "type": "turn.upsert",
                        "syncSeq": 1,
                        "conversationId": req.conversation_id,
                        "payload": {
                            "turns": [{
                                "turnId": format!("t-{}", req.conversation_id),
                                "projection": {"content": format!("hello-{}", req.conversation_id)}
                            }]
                        }
                    }]
                })))
            }
        }

        impl ConversationSyncStore for CountingMuxSyncStore {
            fn changes(
                &self,
                request: &ChangesRequest,
                _cancellation: Option<&Cancellation>,
            ) -> Result<Option<Value>, SyncStorageError> {
                self.single_calls.fetch_add(1, Ordering::SeqCst);
                self.eval_one(request)
            }

            fn changes_batch(
                &self,
                requests: &[ChangesRequest],
                _cancellation: Option<&Cancellation>,
            ) -> Vec<Result<Option<Value>, SyncStorageError>> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                self.batch_sizes.lock().unwrap().push(requests.len());
                requests.iter().map(|req| self.eval_one(req)).collect()
            }

            fn changes_async<'a>(
                &'a self,
                request: &'a ChangesRequest,
                _cancellation: Option<Arc<Cancellation>>,
            ) -> Option<
                std::pin::Pin<
                    Box<
                        dyn std::future::Future<Output = Result<Option<Value>, SyncStorageError>>
                            + Send
                            + 'a,
                    >,
                >,
            > {
                if !self.use_async_batch {
                    return None;
                }
                Some(Box::pin(async move {
                    self.single_calls.fetch_add(1, Ordering::SeqCst);
                    self.eval_one(request)
                }))
            }

            fn changes_batch_async<'a>(
                &'a self,
                requests: &'a [ChangesRequest],
                _cancellation: Option<Arc<Cancellation>>,
            ) -> Option<
                std::pin::Pin<
                    Box<
                        dyn std::future::Future<
                                Output = Vec<Result<Option<Value>, SyncStorageError>>,
                            > + Send
                            + 'a,
                    >,
                >,
            > {
                if !self.use_async_batch {
                    return None;
                }
                Some(Box::pin(async move {
                    self.batch_calls.fetch_add(1, Ordering::SeqCst);
                    self.batch_sizes.lock().unwrap().push(requests.len());
                    requests.iter().map(|req| self.eval_one(req)).collect()
                }))
            }
        }

        let principal = AuthContext {
            key_id: "k-mux".to_owned(),
            name: "mux-test".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "7".to_owned(),
            tenant_id: Some("default".to_owned()),
        };

        let mut streams_spec = Vec::new();
        for i in 0..13 {
            streams_spec.push(json!({
                "conversationId": format!("conv-{i:02}"),
                "streamGeneration": 1,
            }));
        }
        streams_spec.push(json!({
            "conversationId": "conv-missing",
            "streamGeneration": 1,
        }));
        streams_spec.push(json!({
            "conversationId": "conv-forbidden",
            "streamGeneration": 1,
        }));
        assert_eq!(streams_spec.len(), 15);
        let raw_streams = serde_json::to_string(&streams_spec).unwrap();
        let query = format!(
            "streamClientId=client-mux&streams={}",
            url::form_urlencoded::byte_serialize(raw_streams.as_bytes()).collect::<String>()
        );

        for use_async_batch in [true, false] {
            let store = Arc::new(CountingMuxSyncStore {
                use_async_batch,
                single_calls: AtomicUsize::new(0),
                batch_calls: AtomicUsize::new(0),
                batch_sizes: Mutex::new(Vec::new()),
            });
            let sse = ConversationSse::with_config(
                store.clone(),
                ConversationSseConfig {
                    heartbeat_interval: Duration::from_secs(60),
                    watch_backoff: Duration::from_millis(50),
                    server_boot_id: "boot-test".to_owned(),
                },
            );

            let resp = sse
                .handle_multiplexed(Some(&query), Some(&principal), "req-mux-15")
                .await;
            assert_eq!(resp.status(), StatusCode::OK);
            let mut body = resp.into_body();

            let mut seen_upserts: BTreeMap<usize, Value> = BTreeMap::new();
            let mut seen_closed: BTreeMap<usize, Value> = BTreeMap::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while seen_upserts.len() + seen_closed.len() < 15 {
                let frame = tokio::time::timeout_at(deadline, body.frame())
                    .await
                    .expect("timed out waiting for multiplexed SSE frames")
                    .expect("stream ended early")
                    .expect("frame ok");
                let bytes = frame.into_data().expect("data frame");
                let text = std::str::from_utf8(&bytes).unwrap();
                let event_type = text
                    .lines()
                    .find_map(|line| line.strip_prefix("event: "))
                    .unwrap_or("");
                let data_lines: Vec<&str> = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .collect();
                if data_lines.len() < 2 {
                    continue;
                }
                let index: usize = data_lines[0].parse().unwrap();
                let payload: Value = serde_json::from_str(data_lines[1]).unwrap();
                match event_type {
                    "turn.upsert" => {
                        seen_upserts.insert(index, payload);
                    }
                    "stream.closed" => {
                        seen_closed.insert(index, payload);
                    }
                    _ => {}
                }
            }
            drop(body);

            assert_eq!(
                store.batch_calls.load(Ordering::SeqCst),
                1,
                "use_async_batch={use_async_batch}: expected exactly 1 initial batch read"
            );
            assert_eq!(*store.batch_sizes.lock().unwrap(), vec![15]);
            assert_eq!(
                store.single_calls.load(Ordering::SeqCst),
                0,
                "use_async_batch={use_async_batch}: expected 0 uncoalesced single changes RPCs"
            );
            assert_eq!(seen_upserts.len(), 13);
            for i in 0..13 {
                let ev = &seen_upserts[&i];
                assert_eq!(
                    ev["payload"]["turns"][0]["projection"]["content"],
                    json!(format!("hello-conv-{i:02}"))
                );
            }
            assert_eq!(seen_closed[&13]["status"], json!(404));
            assert_eq!(seen_closed[&13]["code"], json!("not_found"));
            assert_eq!(seen_closed[&14]["status"], json!(403));
            assert_eq!(seen_closed[&14]["code"], json!("database_forbidden"));
        }
    }
}
