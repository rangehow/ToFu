//! Real Rust `channel_protocol_v1` out-of-process Stdio JSON-RPC 2.0 & Webhook
//! adapter host (`docs/CHANNEL_PROTOCOL.md`, `contracts/channel_protocol_v1.schema.json`).
//!
//! Enforces strict protocol envelopes (`deny_unknown_fields` on `Sender` and
//! `InboundEvent` so no adapter can smuggle an authority field), version
//! negotiation (`contracts::negotiate_version`), credential isolation (P8:
//! secrets travel only in child env vars, never inside `InitializeParams.account`),
//! bidirectional JSON-RPC 2.0 framing (`core -> adapter` requests AND
//! `adapter -> core` `events` requests / `health` notifications), fail-closed
//! `Unknown` receipts when a child crashes mid-send, and constant-time
//! HMAC-SHA256 webhook signature verification (`X-Tofu-Signature-256`).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_storage_v2::{MAX_ACCEPT_POLL_MILLISECONDS, MAX_FRAME_BODY_BYTES};

use crate::channels::contracts::{negotiate_version, protocol_error_code, supported_versions};
use crate::error::RpcError;

/// Core features announced during `initialize`.
pub const CORE_FEATURES: &[&str] = &["quotedMessages", "structuredCards"];

/// Bounded grace wait for the adapter's reply to the `shutdown` RPC during
/// teardown. Normal requests carry no timeout of their own per
/// `contracts/channel_protocol_v1.schema.json` (`x-methods.description`) and
/// `docs/CHANNEL_PROTOCOL.md`. Reuses
/// `tofu_contracts::generated_storage_v2::MAX_ACCEPT_POLL_MILLISECONDS`
/// (`packages/tofu-contracts/src/generated_storage_v2.rs:69`).
const SHUTDOWN_WAIT: Duration = Duration::from_millis(MAX_ACCEPT_POLL_MILLISECONDS);

// ── Strict wire types matching contracts/channel_protocol_v1.schema.json ───

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InitializeParams {
    pub protocol_versions: Vec<i64>,
    pub channel: String,
    pub account: Map<String, Value>,
    pub core_features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdapterMeta {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InitializeResult {
    pub protocol_version: i64,
    pub adapter: AdapterMeta,
    pub capabilities: CapabilityDescriptor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboundCapabilities {
    pub mode: String,
    pub sender_kinds: Vec<String>,
    pub mentions: bool,
    pub quotes: bool,
    pub edits: bool,
    pub recalls: bool,
    pub attachments: Vec<String>,
    pub echoes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryCapabilities {
    pub read: bool,
    pub threads: bool,
    pub by_message_id: bool,
    #[serde(default)]
    pub message: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReplyWindow {
    pub window_s: i64,
    pub replies: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboundCapabilities {
    pub lookup: bool,
    pub idempotent_resend: String,
    pub requires_inbound_first: bool,
    pub reply_windows: Option<HashMap<String, ReplyWindow>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RateLimitSpec {
    pub scope: String,
    pub limit: i64,
    pub window_ms: i64,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttachmentLimitSpec {
    pub suffixes: Option<Vec<String>>,
    pub size_below_bytes: Option<i64>,
    #[serde(default)]
    pub confirmation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboundIdentitySpec {
    pub notifies_owner: bool,
    pub formats: Vec<String>,
    pub max_text_bytes: Option<usize>,
    pub quote_reply: bool,
    pub markers: bool,
    pub attachments: HashMap<String, AttachmentLimitSpec>,
    pub rate_limits: Vec<RateLimitSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityDescriptor {
    pub channel: String,
    pub thread_kinds: Vec<String>,
    pub command_chat: bool,
    pub inbound: InboundCapabilities,
    pub history: HistoryCapabilities,
    pub outbound: OutboundCapabilities,
    pub identities: HashMap<String, OutboundIdentitySpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StartParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountIdentity {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub login: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Health {
    pub state: String,
    pub code: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub resume_at_ms: Option<i64>,
    pub at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThreadRef {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MessageRef {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

/// Strict raw platform sender — deliberately has NO authority/isOwner field (P1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Sender {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EchoFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_connection: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_sent: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboundTarget {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<String>,
}

/// Strict inbound envelope (`deny_unknown_fields` guarantees no authority smuggling).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InboundEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub event_id: String,
    pub thread: ThreadRef,
    pub message: MessageRef,
    pub sender: Sender,
    pub parts: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<InboundTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<EchoFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventBatch {
    pub events: Vec<InboundEvent>,
    #[serde(default)]
    pub checkpoint: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventAckItem {
    pub event_id: String,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventBatchAck {
    pub results: Vec<EventAckItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutboundPart {
    Text {
        format: String,
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    Card {
        card: Value,
        fallback_text: String,
    },
    #[serde(rename_all = "camelCase")]
    Attachment {
        kind: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        path: String,
        size_bytes: u64,
        sha256: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboundReplyTo {
    pub message_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutboundIntent {
    pub intent_id: String,
    pub idempotency_key: String,
    pub thread: ThreadRef,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<OutboundReplyTo>,
    pub part: OutboundPart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Sent,
    Accepted,
    Deferred,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Receipt {
    pub intent_id: String,
    pub status: ReceiptStatus,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupQuery {
    pub intent_id: String,
    pub idempotency_key: String,
    pub thread: ThreadRef,
    pub identity: String,
    pub attempted_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupResult {
    pub found: bool,
    #[serde(default)]
    pub platform_message_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryQuery {
    pub thread: ThreadRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_seq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryPage {
    pub events: Vec<InboundEvent>,
}

// ── Callbacks supplied by the channel core / supervisor ─────────────────────

pub trait ProtocolCallbacks: Send + Sync + 'static {
    fn on_events(&self, batch: EventBatch) -> Result<EventBatchAck, RpcError>;
    fn on_health(&self, health: Health);
}

/// Configuration for spawning one out-of-process `channel_protocol_v1` stdio adapter.
#[derive(Debug, Clone)]
pub struct StdioAdapterConfig {
    pub program: String,
    pub args: Vec<String>,
    pub channel: String,
    /// Non-secret account configuration sent in `InitializeParams.account`.
    pub account_config: Map<String, Value>,
    /// Secret environment variables passed ONLY to the child process (P8).
    pub secret_env: HashMap<String, String>,
}

type PendingMap = Arc<Mutex<HashMap<i64, mpsc::Sender<Result<Value, RpcError>>>>>;

enum CallbackWork {
    Health(Health),
    Events {
        req_id: Option<Value>,
        params: Value,
    },
}

/// Bidirectional JSON-RPC 2.0 host for one out-of-process `channel_protocol_v1` adapter.
pub struct StdioAdapterHost {
    channel: String,
    protocol_version: i64,
    adapter: AdapterMeta,
    capabilities: CapabilityDescriptor,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: PendingMap,
    next_id: AtomicI64,
    child: Mutex<Option<Child>>,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
    reader_thread_id: ThreadId,
    callback_thread: Mutex<Option<JoinHandle<()>>>,
    callback_thread_id: Option<ThreadId>,
}

impl StdioAdapterHost {
    /// Spawn the external adapter process, start the bidirectional JSON-RPC
    /// dispatcher thread, and complete `initialize` with version negotiation.
    pub fn spawn(
        config: StdioAdapterConfig,
        callbacks: Arc<dyn ProtocolCallbacks>,
    ) -> Result<Self, RpcError> {
        let mut cmd = Command::new(&config.program);
        cmd.args(&config.args)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Forward only minimal non-secret OS runtime variables so parent server
        // credentials never leak into out-of-process adapter child environments.
        for key in ["PATH", "HOME", "LANG", "LC_ALL", "TZ", "TMPDIR", "TERM"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        for (k, v) in &config.secret_env {
            cmd.env(k, v);
        }
        let mut child_guard = ChildCleanupGuard::new(cmd.spawn().map_err(|err| {
            RpcError::protocol(
                -32004,
                format!(
                    "Failed to spawn channel_protocol_v1 adapter '{}': {err}",
                    config.program
                ),
                None,
            )
        })?);
        let child_stdin = child_guard
            .take_stdin()
            .ok_or_else(|| RpcError::protocol(-32004, "Adapter stdin unavailable", None))?;
        let child_stdout = child_guard
            .take_stdout()
            .ok_or_else(|| RpcError::protocol(-32004, "Adapter stdout unavailable", None))?;

        let stdin = Arc::new(Mutex::new(Some(child_stdin)));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let (cb_tx, cb_rx) = mpsc::channel::<CallbackWork>();
        let cb_stdin = Arc::clone(&stdin);
        let cb_callbacks = Arc::clone(&callbacks);
        let callback_thread = thread::Builder::new()
            .name(format!("tofu-chan-proto-cb-{}", config.channel))
            .spawn(move || {
                run_callback_worker(cb_rx, cb_stdin, cb_callbacks);
            })
            .map_err(|err| {
                RpcError::protocol(
                    -32603,
                    format!("Failed to start protocol callback thread: {err}"),
                    None,
                )
            })?;
        let callback_thread_id = Some(callback_thread.thread().id());

        let reader_stdin = Arc::clone(&stdin);
        let reader_pending = Arc::clone(&pending);
        let reader_thread = thread::Builder::new()
            .name(format!("tofu-chan-proto-{}", config.channel))
            .spawn(move || {
                run_stdout_reader_with_tx(child_stdout, reader_stdin, reader_pending, cb_tx);
            })
            .map_err(|err| {
                RpcError::protocol(
                    -32603,
                    format!("Failed to start protocol reader thread: {err}"),
                    None,
                )
            })?;
        let reader_thread_id = reader_thread.thread().id();

        let mut host = Self {
            channel: config.channel.clone(),
            protocol_version: 0,
            adapter: AdapterMeta {
                name: String::new(),
                version: String::new(),
            },
            capabilities: CapabilityDescriptor {
                channel: config.channel.clone(),
                thread_kinds: Vec::new(),
                command_chat: false,
                inbound: InboundCapabilities {
                    mode: String::new(),
                    sender_kinds: Vec::new(),
                    mentions: false,
                    quotes: false,
                    edits: false,
                    recalls: false,
                    attachments: Vec::new(),
                    echoes: false,
                },
                history: HistoryCapabilities {
                    read: false,
                    threads: false,
                    by_message_id: false,
                    message: None,
                },
                outbound: OutboundCapabilities {
                    lookup: false,
                    idempotent_resend: "none".to_owned(),
                    requires_inbound_first: false,
                    reply_windows: None,
                },
                identities: HashMap::new(),
            },
            stdin,
            pending,
            next_id: AtomicI64::new(1),
            child: Mutex::new(child_guard.into_inner()),
            reader_thread: Mutex::new(Some(reader_thread)),
            reader_thread_id,
            callback_thread: Mutex::new(Some(callback_thread)),
            callback_thread_id,
        };

        let offered = supported_versions();
        let init_params = InitializeParams {
            protocol_versions: offered.clone(),
            channel: config.channel,
            account: config.account_config,
            core_features: CORE_FEATURES.iter().map(|s| (*s).to_owned()).collect(),
        };
        let init_value = serde_json::to_value(init_params).map_err(|err| {
            RpcError::protocol(
                -32603,
                format!("Failed encoding InitializeParams: {err}"),
                None,
            )
        })?;
        let raw_init = host.call_raw("initialize", init_value)?;
        let init: InitializeResult = serde_json::from_value(raw_init).map_err(|err| {
            RpcError::protocol(
                -32602,
                format!("Invalid initialize result from adapter: {err}"),
                None,
            )
        })?;
        // Verify version agreement strictly via contract authority.
        let negotiated = negotiate_version(&[init.protocol_version], &offered)?;
        if init.capabilities.channel != host.channel {
            return Err(RpcError::protocol(
                -32602,
                format!(
                    "Adapter capability channel '{}' does not match expected '{}'",
                    init.capabilities.channel, host.channel
                ),
                None,
            ));
        }
        if init.capabilities.identities.is_empty() {
            return Err(RpcError::protocol(
                -32602,
                "Adapter declared zero outbound identities",
                None,
            ));
        }
        host.protocol_version = negotiated;
        host.adapter = init.adapter;
        host.capabilities = init.capabilities;
        Ok(host)
    }

    pub fn protocol_version(&self) -> i64 {
        self.protocol_version
    }

    pub fn adapter_meta(&self) -> &AdapterMeta {
        &self.adapter
    }

    pub fn capabilities(&self) -> &CapabilityDescriptor {
        &self.capabilities
    }

    pub fn start(&self, checkpoint: Option<Value>) -> Result<(), RpcError> {
        let params = StartParams { checkpoint };
        let params_value = serde_json::to_value(params).map_err(|err| {
            RpcError::protocol(-32603, format!("Failed encoding StartParams: {err}"), None)
        })?;
        let _ = self.call_raw("start", params_value)?;
        Ok(())
    }

    pub fn identity(&self) -> Result<AccountIdentity, RpcError> {
        let val = self.call_raw("identity", json!({}))?;
        serde_json::from_value(val).map_err(|err| {
            RpcError::protocol(-32602, format!("Invalid AccountIdentity: {err}"), None)
        })
    }

    /// Execute one `OutboundIntent`. If the transport drops mid-send, returns a
    /// truthful `ReceiptStatus::Unknown` receipt rather than failing silently or retrying.
    pub fn send(&self, intent: &OutboundIntent) -> Receipt {
        let params = match serde_json::to_value(intent) {
            Ok(v) => v,
            Err(err) => {
                return Receipt {
                    intent_id: intent.intent_id.clone(),
                    status: ReceiptStatus::Failed,
                    identity: intent.identity.clone(),
                    code: Some("invalid_input".to_owned()),
                    detail: Some(format!("Failed encoding OutboundIntent: {err}")),
                    platform_message_id: None,
                    client_id: None,
                    retry_after_ms: None,
                };
            }
        };
        match self.call_raw("send", params) {
            Ok(val) => match serde_json::from_value::<Receipt>(val) {
                Ok(r) => r,
                Err(err) => Receipt {
                    intent_id: intent.intent_id.clone(),
                    status: ReceiptStatus::Unknown,
                    identity: intent.identity.clone(),
                    code: Some("adapter_failed".to_owned()),
                    detail: Some(format!("Malformed Receipt from adapter: {err}")),
                    platform_message_id: None,
                    client_id: None,
                    retry_after_ms: None,
                },
            },
            Err(err) => Receipt {
                intent_id: intent.intent_id.clone(),
                status: ReceiptStatus::Unknown,
                identity: intent.identity.clone(),
                code: Some("adapter_failed".to_owned()),
                detail: Some(err.message),
                platform_message_id: None,
                client_id: None,
                retry_after_ms: None,
            },
        }
    }

    pub fn lookup(&self, query: &LookupQuery) -> Result<LookupResult, RpcError> {
        if !self.capabilities.outbound.lookup {
            return Err(RpcError::protocol(
                -32003,
                "Adapter does not declare outbound.lookup capability",
                None,
            ));
        }
        let query_value = serde_json::to_value(query).map_err(|err| {
            RpcError::protocol(-32603, format!("Failed encoding LookupQuery: {err}"), None)
        })?;
        let val = self.call_raw("lookup", query_value)?;
        serde_json::from_value(val)
            .map_err(|err| RpcError::protocol(-32602, format!("Invalid LookupResult: {err}"), None))
    }

    pub fn history(&self, query: &HistoryQuery) -> Result<HistoryPage, RpcError> {
        if !self.capabilities.history.read {
            return Err(RpcError::protocol(
                -32003,
                "Adapter does not declare history.read capability",
                None,
            ));
        }
        let query_value = serde_json::to_value(query).map_err(|err| {
            RpcError::protocol(-32603, format!("Failed encoding HistoryQuery: {err}"), None)
        })?;
        let val = self.call_raw("history", query_value)?;
        serde_json::from_value(val)
            .map_err(|err| RpcError::protocol(-32602, format!("Invalid HistoryPage: {err}"), None))
    }

    pub fn shutdown(&self) {
        let cur = thread::current().id();
        let on_internal = cur == self.reader_thread_id || self.callback_thread_id == Some(cur);
        if let Ok((id, rx)) = self.send_request("shutdown", json!({})) {
            // Skip waiting when called from the reader or callback thread to avoid blocking teardown.
            if on_internal || rx.recv_timeout(SHUTDOWN_WAIT).is_err() {
                self.pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id);
            }
        }
        self.teardown();
    }

    fn teardown(&self) {
        // Recover from poisoned mutexes so teardown never leaks the child or
        // leaves pending callers stranded. Release each guard before blocking
        // on child reaping or joining internal threads.
        let stdin = self.stdin.lock().unwrap_or_else(|p| p.into_inner()).take();
        drop(stdin);
        let child = self.child.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut child) = child {
            terminate_and_reap(&mut child);
        }
        fail_pending(
            &self.pending,
            &RpcError::protocol(-32004, "Adapter host shut down before answering", None),
        );
        let cur = thread::current().id();
        let handle = self
            .reader_thread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(handle) = handle {
            if handle.thread().id() != cur {
                let _ = handle.join();
            }
        }
        let cb_handle = self
            .callback_thread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(handle) = cb_handle {
            if handle.thread().id() != cur {
                let _ = handle.join();
            }
        }
    }

    fn send_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(i64, mpsc::Receiver<Result<Value, RpcError>>), RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut map = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            map.insert(id, tx);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = write_json_line(&self.stdin, &frame) {
            let mut map = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            map.remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    fn call_raw(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        if thread::current().id() == self.reader_thread_id {
            return Err(RpcError::protocol(
                -32603,
                format!("Re-entrant adapter RPC '{method}' from stdout reader thread is forbidden"),
                None,
            ));
        }
        // Normal requests carry no timeout per contracts/channel_protocol_v1.schema.json.
        let (_, rx) = self.send_request(method, params)?;
        rx.recv().map_err(|_| {
            RpcError::protocol(
                -32004,
                format!("Adapter exited before answering '{method}'"),
                None,
            )
        })?
    }
}

impl Drop for StdioAdapterHost {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// RAII guard for a freshly spawned adapter child before ownership moves into
/// `StdioAdapterHost`, preventing leaked or zombie processes on setup error.
struct ChildCleanupGuard {
    child: Option<Child>,
}

impl ChildCleanupGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut().and_then(|child| child.stdin.take())
    }

    fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut().and_then(|child| child.stdout.take())
    }

    fn into_inner(mut self) -> Option<Child> {
        self.child.take()
    }
}

impl Drop for ChildCleanupGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            terminate_and_reap(&mut child);
        }
    }
}

fn terminate_and_reap(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn fail_pending(pending: &PendingMap, err: &RpcError) {
    let mut map = pending.lock().unwrap_or_else(|p| p.into_inner());
    for (_, tx) in map.drain() {
        let _ = tx.send(Err(err.clone()));
    }
}

/// Read one newline-delimited UTF-8 frame bounded by `max_bytes` payload bytes
/// (accepting an exact `max_bytes` line terminated by `\n`, stripping trailing
/// `\n` and optional preceding `\r`). Rejects lines exceeding `max_bytes`
/// without reading past `max_bytes + 1` bytes.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, RpcError> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let read = reader
        .by_ref()
        .take(limit)
        .read_until(b'\n', &mut buf)
        .map_err(|err| {
            RpcError::protocol(-32004, format!("Adapter stdout read failed: {err}"), None)
        })?;
    if read == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    if buf.len() > max_bytes {
        return Err(RpcError::protocol(
            -32004,
            format!("Adapter stdout line exceeded maximum frame size of {max_bytes} bytes"),
            None,
        ));
    }
    String::from_utf8(buf).map(Some).map_err(|err| {
        RpcError::protocol(
            -32004,
            format!("Adapter stdout line contained invalid UTF-8: {err}"),
            None,
        )
    })
}

/// Validate and decode a JSON-RPC 2.0 response payload for a pending request.
///
/// Per `docs/CHANNEL_PROTOCOL.md` ("Wire binding") and
/// `contracts/channel_protocol_v1.schema.json` (`$defs.JsonRpcResponse`),
/// `error` must be an object with an integer `code` and optional `data` of
/// JSON type `object` (omitted is allowed; `null` and other non-object values
/// are rejected). Malformed error responses fail only their own request with
/// `internalError` (`-32603`) so the binding keeps answering.
fn decode_rpc_response(msg: &Value) -> Result<Value, RpcError> {
    let Some(raw_error) = msg.get("error") else {
        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
    };
    let internal_error = protocol_error_code("internalError");
    let Some(err) = raw_error.as_object() else {
        return Err(RpcError::protocol(
            internal_error,
            "Malformed adapter error response: error must be an object",
            None,
        ));
    };
    let Some(code) = err.get("code").and_then(Value::as_i64) else {
        return Err(RpcError::protocol(
            internal_error,
            "Malformed adapter error response: error.code must be an integer",
            None,
        ));
    };
    let data = match err.get("data") {
        None => None,
        Some(val) if val.is_object() => Some(val.clone()),
        Some(_) => {
            return Err(RpcError::protocol(
                internal_error,
                "Malformed adapter error response: error.data must be an object",
                None,
            ));
        }
    };
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("adapter error");
    Err(RpcError::protocol(code, message, data))
}

fn write_json_line(stdin: &Arc<Mutex<Option<ChildStdin>>>, frame: &Value) -> Result<(), RpcError> {
    let mut encoded = serde_json::to_string(frame)
        .map_err(|err| RpcError::protocol(-32603, format!("JSON encode error: {err}"), None))?;
    encoded.push('\n');
    let mut guard = stdin.lock().unwrap_or_else(|p| p.into_inner());
    let Some(pipe) = guard.as_mut() else {
        return Err(RpcError::protocol(
            -32004,
            "Adapter stdin already closed",
            None,
        ));
    };
    pipe.write_all(encoded.as_bytes())
        .and_then(|_| pipe.flush())
        .map_err(|err| RpcError::protocol(-32004, format!("Adapter write failed: {err}"), None))
}

struct ReaderShutdownGuard<'a> {
    stdin: &'a Arc<Mutex<Option<ChildStdin>>>,
    pending: &'a PendingMap,
    exit_error: RpcError,
}

impl Drop for ReaderShutdownGuard<'_> {
    fn drop(&mut self) {
        // Close stdin before draining pending callers so concurrent writers
        // cannot enqueue new requests after the reader stops.
        let pipe = self.stdin.lock().unwrap_or_else(|p| p.into_inner()).take();
        drop(pipe);
        fail_pending(self.pending, &self.exit_error);
    }
}

fn run_callback_worker(
    cb_rx: mpsc::Receiver<CallbackWork>,
    cb_stdin: Arc<Mutex<Option<ChildStdin>>>,
    cb_callbacks: Arc<dyn ProtocolCallbacks>,
) {
    for work in cb_rx {
        match work {
            CallbackWork::Health(health) => cb_callbacks.on_health(health),
            CallbackWork::Events { req_id, params } => {
                let response = match serde_json::from_value::<EventBatch>(params) {
                    Ok(batch) => match cb_callbacks.on_events(batch) {
                        Ok(ack) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": ack,
                        }),
                        Err(err) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32004,
                                "message": err.message,
                            }
                        }),
                    },
                    Err(err) => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32602,
                            "message": format!("Invalid EventBatch: {err}"),
                        }
                    }),
                };
                if req_id.is_some() {
                    let _ = write_json_line(&cb_stdin, &response);
                }
            }
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn run_stdout_reader<R: Read>(
    stdout: R,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: PendingMap,
    callbacks: Arc<dyn ProtocolCallbacks>,
) {
    let (cb_tx, cb_rx) = mpsc::channel::<CallbackWork>();
    let cb_stdin = Arc::clone(&stdin);
    let cb_worker = thread::Builder::new()
        .name("tofu-chan-proto-cb".into())
        .spawn(move || run_callback_worker(cb_rx, cb_stdin, callbacks))
        .ok();
    run_stdout_reader_with_tx(stdout, stdin, pending, cb_tx);
    if let Some(handle) = cb_worker {
        let _ = handle.join();
    }
}

fn run_stdout_reader_with_tx<R: Read>(
    stdout: R,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: PendingMap,
    cb_tx: mpsc::Sender<CallbackWork>,
) {
    let mut exit_guard = ReaderShutdownGuard {
        stdin: &stdin,
        pending: &pending,
        exit_error: RpcError::protocol(
            -32004,
            "Adapter stdout reader exited before answering",
            None,
        ),
    };
    let mut reader = BufReader::new(stdout);
    loop {
        // Reuse `tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES`
        // (`packages/tofu-contracts/src/generated_storage_v2.rs:4`).
        let line = match read_bounded_line(&mut reader, MAX_FRAME_BODY_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => {
                exit_guard.exit_error =
                    RpcError::protocol(-32004, "Adapter stdout closed before answering", None);
                break;
            }
            Err(err) => {
                // Exit immediately so the unread tail is never parsed as a JSON-RPC line.
                exit_guard.exit_error = err;
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => msg,
            Err(err) => {
                exit_guard.exit_error = RpcError::protocol(
                    -32700,
                    format!("Malformed JSON-RPC frame from adapter stdout: {err}"),
                    None,
                );
                break;
            }
        };
        // Case 1: Adapter -> Core request or notification (has "method")
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let req_id = msg.get("id").cloned();
            match method {
                "health" => {
                    if let Ok(health) = serde_json::from_value::<Health>(params) {
                        let _ = cb_tx.send(CallbackWork::Health(health));
                    }
                }
                "events" => {
                    let _ = cb_tx.send(CallbackWork::Events { req_id, params });
                }
                other => {
                    if let Some(id) = req_id {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32601,
                                "message": format!("Unknown core method: {other}"),
                            }
                        });
                        let _ = write_json_line(&stdin, &resp);
                    }
                }
            }
            continue;
        }
        // Case 2: Response to a pending core -> adapter request (has "id")
        if let Some(id) = msg.get("id").and_then(Value::as_i64) {
            let waiter = pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            if let Some(tx) = waiter {
                let _ = tx.send(decode_rpc_response(&msg));
            }
        }
    }
    drop(cb_tx);
}

// ── Constant-time HMAC-SHA256 for signed Webhook protocol adapters ──────────

/// Compute RFC 2104 HMAC-SHA256 formatted as `sha256=<lowercase hex>`.
pub fn sign_webhook_payload(secret: &str, body: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), body);
    format!("sha256={}", hex::encode(mac))
}

/// Constant-time verification of a `X-Tofu-Signature-256: sha256=<hex>` header.
/// Fails closed if the secret or header value is empty.
pub fn verify_webhook_signature(secret: &str, body: &[u8], header_value: &str) -> bool {
    let trimmed_sig = header_value.trim();
    if secret.is_empty() || trimmed_sig.is_empty() {
        return false;
    }
    let expected = sign_webhook_payload(secret, body);
    constant_time_eq(expected.as_bytes(), trimmed_sig.as_bytes())
}

/// Compute Feishu / Lark Open Platform callback `X-Lark-Signature`:
/// `sha256_hex(timestamp || nonce || encrypt_key || raw_body)`.
pub fn sign_feishu_callback(
    timestamp: &str,
    nonce: &str,
    encrypt_key: &str,
    raw_body: &[u8],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(timestamp.as_bytes());
    hasher.update(nonce.as_bytes());
    hasher.update(encrypt_key.as_bytes());
    hasher.update(raw_body);
    hex::encode(hasher.finalize())
}

/// Constant-time verification of Feishu `X-Lark-Signature`.
/// Fails closed when any input is empty.
pub fn verify_feishu_signature(
    encrypt_key: &str,
    timestamp: &str,
    nonce: &str,
    raw_body: &[u8],
    provided_signature: &str,
) -> bool {
    let ts = timestamp.trim();
    let nc = nonce.trim();
    let sig = provided_signature.trim();
    if encrypt_key.is_empty() || ts.is_empty() || nc.is_empty() || sig.is_empty() {
        return false;
    }
    let expected = sign_feishu_callback(ts, nc, encrypt_key, raw_body);
    constant_time_eq(expected.as_bytes(), sig.to_ascii_lowercase().as_bytes())
}

/// Constant-time verification of a Feishu callback verification token.
/// Fails closed when either token is empty.
pub fn verify_feishu_verification_token(expected_token: &str, provided_token: &str) -> bool {
    let provided = provided_token.trim();
    if expected_token.is_empty() || provided.is_empty() {
        return false;
    }
    constant_time_eq(expected_token.as_bytes(), provided.as_bytes())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut padded_key = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        padded_key[..32].copy_from_slice(&hashed);
    } else {
        padded_key[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= padded_key[i];
        opad[i] ^= padded_key[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

use tofu_bytes_util::constant_time_eq;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_envelope_rejects_smuggled_authority_fields() {
        let smuggled_sender = json!({
            "id": "u1",
            "name": "Mallory",
            "kind": "user",
            "isOwner": true
        });
        assert!(
            serde_json::from_value::<Sender>(smuggled_sender).is_err(),
            "Sender must reject unknown authority fields (P1)"
        );

        let smuggled_event = json!({
            "type": "message",
            "eventId": "ev-1",
            "thread": {"kind": "uid", "id": "u1"},
            "message": {"id": "m1"},
            "sender": {"id": "u1", "kind": "user"},
            "parts": [{"type": "text", "text": "hi"}],
            "source": "live",
            "authority": "owner"
        });
        assert!(
            serde_json::from_value::<InboundEvent>(smuggled_event).is_err(),
            "InboundEvent must reject unknown authority fields (P1)"
        );
    }

    #[test]
    fn webhook_hmac_sha256_signs_and_verifies_in_constant_time() {
        let secret = "whsec_test_12345";
        let body = br#"{"event":"ping","id":"1"}"#;
        let sig = sign_webhook_payload(secret, body);
        assert!(sig.starts_with("sha256="));
        assert!(verify_webhook_signature(secret, body, &sig));
        assert!(!verify_webhook_signature("wrong-secret", body, &sig));
        assert!(!verify_webhook_signature(
            secret,
            br#"{"event":"tampered"}"#,
            &sig
        ));
        assert!(!verify_webhook_signature("", body, &sig));
        assert!(!verify_webhook_signature(secret, body, ""));
    }

    #[test]
    fn feishu_signature_and_token_verify_in_constant_time_and_fail_closed() {
        let key = "feishu_encrypt_key_abc";
        let ts = "1730000000";
        let nonce = "nonce-42";
        let body = br#"{"type":"url_verification","challenge":"c-1"}"#;
        let sig = sign_feishu_callback(ts, nonce, key, body);
        assert_eq!(sig.len(), 64);
        assert!(verify_feishu_signature(key, ts, nonce, body, &sig));
        assert!(verify_feishu_signature(
            key,
            ts,
            nonce,
            body,
            &sig.to_ascii_uppercase()
        ));
        assert!(!verify_feishu_signature("wrong-key", ts, nonce, body, &sig));
        assert!(!verify_feishu_signature(key, "", nonce, body, &sig));
        assert!(!verify_feishu_signature(key, ts, "", body, &sig));
        assert!(!verify_feishu_signature("", ts, nonce, body, &sig));
        assert!(!verify_feishu_signature(key, ts, nonce, b"{}", &sig));

        assert!(verify_feishu_verification_token(
            "vtok-secret",
            "vtok-secret"
        ));
        assert!(!verify_feishu_verification_token(
            "vtok-secret",
            "vtok-wrong"
        ));
        assert!(!verify_feishu_verification_token("", ""));
        assert!(!verify_feishu_verification_token("vtok-secret", ""));
    }

    struct TestNoopCallbacks;

    impl ProtocolCallbacks for TestNoopCallbacks {
        fn on_events(&self, _batch: EventBatch) -> Result<EventBatchAck, RpcError> {
            Ok(EventBatchAck {
                results: Vec::new(),
            })
        }

        fn on_health(&self, _health: Health) {}
    }

    fn poison_mutex<T>(mutex: &Mutex<T>) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock().expect("lock before poisoning");
            panic!("intentional poison for teardown test");
        }));
        assert!(mutex.is_poisoned());
    }

    fn spawn_replying_non_exiting_host() -> (StdioAdapterHost, u32) {
        let script = r#"
const rl = require('readline').createInterface({ input: process.stdin });
setInterval(() => {}, 10000);
rl.on('line', (line) => {
  if (!line.trim()) return;
  const msg = JSON.parse(line);
  if (msg.method === 'initialize') {
    process.stdout.write(JSON.stringify({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        protocolVersion: 1,
        adapter: { name: 'poison-mock', version: String(process.pid) },
        capabilities: {
          channel: msg.params.channel,
          threadKinds: ['uid'],
          commandChat: true,
          inbound: { mode: 'push', senderKinds: ['user'], mentions: false, quotes: false, edits: false, recalls: false, attachments: [], echoes: false },
          history: { read: false, threads: false, byMessageId: false },
          outbound: { lookup: false, idempotentResend: 'none', requiresInboundFirst: false, replyWindows: null },
          identities: {
            bot: { notifiesOwner: true, formats: ['plain'], maxTextBytes: 4096, quoteReply: false, markers: false, attachments: {}, rateLimits: [] }
          }
        }
      }
    }) + '\n');
  } else if (msg.method === 'shutdown') {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: {} }) + '\n');
    // Stay alive after answering shutdown so teardown must kill and reap us.
  }
});
"#;
        let host = StdioAdapterHost::spawn(
            StdioAdapterConfig {
                channel: "feishu".to_owned(),
                program: "node".to_owned(),
                args: vec!["-e".to_owned(), script.to_owned()],
                account_config: Map::new(),
                secret_env: HashMap::new(),
            },
            Arc::new(TestNoopCallbacks),
        )
        .expect("spawn poison-test adapter");
        let pid: u32 = host.adapter_meta().version.parse().expect("child pid");
        (host, pid)
    }

    #[test]
    fn shutdown_recovers_from_poisoned_mutexes_fails_pending_and_reaps_child() {
        let (host, pid) = spawn_replying_non_exiting_host();
        let (waiter_tx, waiter_rx) = mpsc::channel();
        host.pending.lock().unwrap().insert(999, waiter_tx);

        poison_mutex(&host.stdin);
        poison_mutex(&host.child);
        poison_mutex(&host.pending);
        poison_mutex(&host.reader_thread);

        host.shutdown();

        let child_remaining = host.child.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut leaked) = child_remaining {
            let _ = leaked.kill();
            let _ = leaked.wait();
            panic!("shutdown() skipped child teardown when child mutex was poisoned");
        }
        assert!(
            host.stdin
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none(),
            "shutdown() must close stdin even when mutex is poisoned"
        );
        assert!(
            host.reader_thread
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none(),
            "shutdown() must join reader_thread even when mutex is poisoned"
        );
        let waiter_err = waiter_rx
            .try_recv()
            .expect("pending waiter must be woken on shutdown")
            .expect_err("pending waiter must receive an error on shutdown");
        assert_eq!(waiter_err.code(), Some("-32004"));
        #[cfg(target_os = "linux")]
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "child {pid} must be reaped after poisoned shutdown()"
        );
    }

    #[test]
    fn drop_recovers_from_poisoned_mutexes_fails_pending_and_reaps_child() {
        let (host, pid) = spawn_replying_non_exiting_host();
        let (waiter_tx, waiter_rx) = mpsc::channel();
        host.pending.lock().unwrap().insert(1000, waiter_tx);

        poison_mutex(&host.stdin);
        poison_mutex(&host.child);
        poison_mutex(&host.pending);
        poison_mutex(&host.reader_thread);

        drop(host);

        #[cfg(target_os = "linux")]
        let still_exists = std::path::Path::new(&format!("/proc/{pid}")).exists();
        #[cfg(not(target_os = "linux"))]
        let still_exists = false;
        if still_exists {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            panic!("Drop skipped child teardown when child mutex was poisoned (pid {pid})");
        }
        let waiter_err = waiter_rx
            .try_recv()
            .expect("pending waiter must be woken on Drop")
            .expect_err("pending waiter must receive an error on Drop");
        assert_eq!(waiter_err.code(), Some("-32004"));
    }

    #[test]
    fn bounded_line_reader_enforces_frame_limit_and_strips_line_endings() {
        use std::io::Cursor;

        let mut empty = Cursor::new(b"".as_slice());
        assert_eq!(read_bounded_line(&mut empty, 5).unwrap(), None);

        let mut lf_and_crlf = Cursor::new(b"abc\ndef\r\nghi\r\r\n\n\r\n".as_slice());
        assert_eq!(
            read_bounded_line(&mut lf_and_crlf, 5).unwrap().as_deref(),
            Some("abc")
        );
        assert_eq!(
            read_bounded_line(&mut lf_and_crlf, 5).unwrap().as_deref(),
            Some("def")
        );
        assert_eq!(
            read_bounded_line(&mut lf_and_crlf, 5).unwrap().as_deref(),
            Some("ghi\r")
        );
        assert_eq!(
            read_bounded_line(&mut lf_and_crlf, 5).unwrap().as_deref(),
            Some("")
        );
        assert_eq!(
            read_bounded_line(&mut lf_and_crlf, 5).unwrap().as_deref(),
            Some("")
        );
        assert_eq!(read_bounded_line(&mut lf_and_crlf, 5).unwrap(), None);

        // Exact max + '\n' is accepted and leaves the following line aligned.
        let mut exact_lf = Cursor::new(b"12345\nnext\n".as_slice());
        assert_eq!(
            read_bounded_line(&mut exact_lf, 5).unwrap().as_deref(),
            Some("12345")
        );
        assert_eq!(
            read_bounded_line(&mut exact_lf, 5).unwrap().as_deref(),
            Some("next")
        );

        // Exact max at EOF without '\n' is accepted.
        let mut exact_eof = Cursor::new(b"12345".as_slice());
        assert_eq!(
            read_bounded_line(&mut exact_eof, 5).unwrap().as_deref(),
            Some("12345")
        );

        // max - 1 + "\r\n" fits within max + 1 bytes and strips "\r\n".
        let mut crlf_fit = Cursor::new(b"1234\r\n".as_slice());
        assert_eq!(
            read_bounded_line(&mut crlf_fit, 5).unwrap().as_deref(),
            Some("1234")
        );

        // max + 1 bytes before '\n' (including max + "\r\n") is rejected without reading further.
        let mut exact_crlf_over = Cursor::new(b"12345\r\n".as_slice());
        assert!(read_bounded_line(&mut exact_crlf_over, 5)
            .unwrap_err()
            .message
            .contains("exceeded"));
        assert_eq!(exact_crlf_over.position(), 6);

        let mut over_with_lf = Cursor::new(b"123456789\n".as_slice());
        assert!(read_bounded_line(&mut over_with_lf, 5)
            .unwrap_err()
            .message
            .contains("exceeded"));
        assert_eq!(over_with_lf.position(), 6);

        let mut over_no_lf = Cursor::new(b"123456".as_slice());
        assert!(read_bounded_line(&mut over_no_lf, 5)
            .unwrap_err()
            .message
            .contains("exceeded"));
        assert_eq!(over_no_lf.position(), 6);

        // Zero-byte limit accepts only empty lines.
        let mut zero_empty = Cursor::new(b"\n".as_slice());
        assert_eq!(
            read_bounded_line(&mut zero_empty, 0).unwrap().as_deref(),
            Some("")
        );
        let mut zero_nonempty = Cursor::new(b"a".as_slice());
        assert!(read_bounded_line(&mut zero_nonempty, 0).is_err());

        // Invalid UTF-8 fails cleanly without panicking.
        let mut bad_utf8 = Cursor::new(b"\xff\xfe\n".as_slice());
        let utf8_err = read_bounded_line(&mut bad_utf8, 5).unwrap_err();
        assert_eq!(utf8_err.code(), Some("-32004"));
        assert!(utf8_err.message.contains("UTF-8"));

        // Contract MAX_FRAME_BODY_BYTES boundary checks.
        let mut exact_max_lf = vec![b'a'; MAX_FRAME_BODY_BYTES];
        exact_max_lf.push(b'\n');
        let mut cursor_exact = Cursor::new(exact_max_lf);
        let read_exact = read_bounded_line(&mut cursor_exact, MAX_FRAME_BODY_BYTES)
            .expect("exact MAX_FRAME_BODY_BYTES + \\n must succeed")
            .expect("line present");
        assert_eq!(read_exact.len(), MAX_FRAME_BODY_BYTES);
        assert_eq!(
            read_bounded_line(&mut cursor_exact, MAX_FRAME_BODY_BYTES).unwrap(),
            None
        );

        let over_max_no_lf = vec![b'b'; MAX_FRAME_BODY_BYTES + 1];
        let mut cursor_over_no_lf = Cursor::new(over_max_no_lf);
        assert!(
            read_bounded_line(&mut cursor_over_no_lf, MAX_FRAME_BODY_BYTES)
                .unwrap_err()
                .message
                .contains("exceeded")
        );

        let mut over_max_lf = vec![b'c'; MAX_FRAME_BODY_BYTES + 1];
        over_max_lf.extend_from_slice(b"\ntrailing\n");
        let mut cursor_over_lf = Cursor::new(over_max_lf);
        assert!(read_bounded_line(&mut cursor_over_lf, MAX_FRAME_BODY_BYTES)
            .unwrap_err()
            .message
            .contains("exceeded"));
        assert_eq!(cursor_over_lf.position(), (MAX_FRAME_BODY_BYTES + 1) as u64);
    }

    #[test]
    fn run_stdout_reader_exits_on_oversized_and_invalid_utf8_without_parsing_tail() {
        use std::io::Cursor;

        // Oversized line whose tail starts with a valid JSON-RPC response right after MAX_FRAME_BODY_BYTES + 1.
        let mut payload = vec![b'x'; MAX_FRAME_BODY_BYTES + 1];
        payload.extend_from_slice(br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#);
        payload.push(b'\n');
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        pending.lock().unwrap().insert(1, tx);
        let stdin = Arc::new(Mutex::new(None));
        run_stdout_reader(
            Cursor::new(payload),
            stdin,
            Arc::clone(&pending),
            Arc::new(TestNoopCallbacks),
        );
        let err = rx.try_recv().unwrap().unwrap_err();
        assert_eq!(err.code(), Some("-32004"));
        assert!(err.message.contains("exceeded"), "got {err:?}");
        assert!(pending.lock().unwrap().is_empty());

        // Invalid UTF-8 exits the reader loop and fails pending requests without parsing later lines.
        let mut bad = b"\xff\xfe\n".to_vec();
        bad.extend_from_slice(br#"{"jsonrpc":"2.0","id":2,"result":{"ok":true}}"#);
        bad.push(b'\n');
        let (tx2, rx2) = mpsc::channel();
        pending.lock().unwrap().insert(2, tx2);
        run_stdout_reader(
            Cursor::new(bad),
            Arc::new(Mutex::new(None)),
            Arc::clone(&pending),
            Arc::new(TestNoopCallbacks),
        );
        let err2 = rx2.try_recv().unwrap().unwrap_err();
        assert_eq!(err2.code(), Some("-32004"));
        assert!(err2.message.contains("UTF-8"), "got {err2:?}");
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn child_cleanup_guard_kills_and_reaps_on_drop_and_disarms_cleanly() {
        let child = Command::new("node")
            .args(["-e", "setInterval(() => {}, 10000)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child for drop guard test");
        let pid = child.id();
        #[cfg(target_os = "linux")]
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        {
            let _guard = ChildCleanupGuard::new(child);
        }
        #[cfg(target_os = "linux")]
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "ChildCleanupGuard drop must kill and reap pid {pid}"
        );
        let _ = pid;

        let child2 = Command::new("node")
            .args(["-e", "setInterval(() => {}, 10000)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child for disarm test");
        let guard = ChildCleanupGuard::new(child2);
        let mut owned = guard.into_inner().expect("disarmed guard returns child");
        assert!(
            matches!(owned.try_wait(), Ok(None)),
            "disarming ChildCleanupGuard must leave child running"
        );
        terminate_and_reap(&mut owned);
        assert!(matches!(owned.try_wait(), Ok(Some(_))));
    }
}
