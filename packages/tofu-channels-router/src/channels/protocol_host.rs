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
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::channels::contracts::{negotiate_version, supported_versions};
use crate::error::RpcError;

/// Core features announced during `initialize`.
pub const CORE_FEATURES: &[&str] = &["quotedMessages", "structuredCards"];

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
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in &config.secret_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|err| {
            RpcError::protocol(
                -32004,
                format!(
                    "Failed to spawn channel_protocol_v1 adapter '{}': {err}",
                    config.program
                ),
                None,
            )
        })?;
        let child_stdin = child
            .stdin
            .take()
            .ok_or_else(|| RpcError::protocol(-32004, "Adapter stdin unavailable", None))?;
        let child_stdout = child
            .stdout
            .take()
            .ok_or_else(|| RpcError::protocol(-32004, "Adapter stdout unavailable", None))?;

        let stdin = Arc::new(Mutex::new(Some(child_stdin)));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let reader_stdin = Arc::clone(&stdin);
        let reader_pending = Arc::clone(&pending);
        let reader_thread = thread::Builder::new()
            .name(format!("tofu-chan-proto-{}", config.channel))
            .spawn(move || {
                run_stdout_reader(child_stdout, reader_stdin, reader_pending, callbacks);
            })
            .map_err(|err| {
                RpcError::protocol(
                    -32603,
                    format!("Failed to start protocol reader thread: {err}"),
                    None,
                )
            })?;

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
            child: Mutex::new(Some(child)),
            reader_thread: Mutex::new(Some(reader_thread)),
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
        let _ = self.call_raw("shutdown", json!({}));
        // Close stdin to signal clean EOF to child.
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Ok(mut guard) = self.reader_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }

    fn call_raw(&self, method: &str, params: Value) -> Result<Value, RpcError> {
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
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Ok(mut guard) = self.reader_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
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

fn run_stdout_reader(
    stdout: std::process::ChildStdout,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: PendingMap,
    callbacks: Arc<dyn ProtocolCallbacks>,
) {
    let reader = BufReader::new(stdout);
    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        // Case 1: Adapter -> Core request or notification (has "method")
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let req_id = msg.get("id").cloned();
            match method {
                "health" => {
                    if let Ok(health) = serde_json::from_value::<Health>(params) {
                        callbacks.on_health(health);
                    }
                }
                "events" => {
                    let response = match serde_json::from_value::<EventBatch>(params) {
                        Ok(batch) => match callbacks.on_events(batch) {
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
                        let _ = write_json_line(&stdin, &response);
                    }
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
                if let Some(err) = msg.get("error").and_then(Value::as_object) {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32004);
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("adapter error");
                    let data = err.get("data").cloned();
                    let _ = tx.send(Err(RpcError::protocol(code, message, data)));
                } else {
                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
        }
    }

    // Adapter pipe closed: fail all remaining in-flight requests immediately so
    // any in-flight `send` settles as `ReceiptStatus::Unknown`.
    let mut map = pending.lock().unwrap_or_else(|p| p.into_inner());
    for (_, tx) in map.drain() {
        let _ = tx.send(Err(RpcError::protocol(
            -32004,
            "Adapter stdout closed before answering",
            None,
        )));
    }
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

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
}
