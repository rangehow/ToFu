//! Storage-backed SIGKILL/reopen child adapter for `tofu-engine process-recovery`.
//!
//! Protocol (`tests/rust_parity_engine/process_faults.py`):
//! - Invoked as `tofu-engine process-recovery --storage-config FILE --data-root ROOT`.
//! - Reads one JSON line `{id, boundary: "engine_session", input, process: {phase}}`.
//! - `phase == "initial"`: runs against the parent-owned outliving TofuDB
//!   authority through `StorageV2Client` and `StorageV2DurableStore`, commits
//!   durable events and a completed checkpoint archive up to the
//!   `restartAfterRequest` cut, flushes `{kind: "fault_ready", requestId,
//!   storageAuthority, checkpoint}` read back from TofuDB, and blocks until
//!   killed by `SIGKILL`.
//! - `phase == "resume"`: connects to the same outliving TofuDB authority,
//!   proves the dead initial PID exited, retires the dead source Attempt,
//!   opens an accepted worker-fenced successor Attempt, fail-closed verifies
//!   and adopts the checkpoint view through `engine::recovery`, continues
//!   execution without re-entering settled tools or duplicating committed text,
//!   settles terminally, and emits `{id, parts, recovery}`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

use super::cancel::CancelToken;
use super::checkpoint::{build_checkpoint, CheckpointInput};
use super::ports::{
    DurableStore, EventSink, ProviderPort, ProviderRequest, StoreError, StreamItem, ToolPort,
};
use super::recovery::{
    open_accepted_successor, retire_dead_source_attempt, verify_and_adopt_checkpoint,
    AdoptRecoveryRequest, CheckpointPolicyExpectations, DeadProcessProof, OpenSuccessorRequest,
    RetireSourceRequest,
};
use super::redaction::ExactValueRedactor;
use super::session::{run, run_with_content, Ports, SessionConfig, SessionOutcome};
use super::storage_v2::{
    complete_worker_job, read_turn_record, CheckpointArchive, PreparedTurnEvent, SteerRequeue,
    StorageIdentity, StorageProjection, StorageV2DurableStore,
};
use super::types::{EffectClass, Message, ProviderOutcome, RaisedClass, Role, ToolCall, ToolRun};

const CASE_AUTO_TURN_RETRY_MAX: u32 = 1;
const EVENT_TYPES: [&str; 11] = [
    "round_start",
    "round_end",
    "model_fallback",
    "tool_start",
    "tool_complete",
    "tool_effect",
    "done",
    "error",
    "aborted",
    "retry_reset",
    "delta_reset",
];

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_700_000_000_000)
}

fn text_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn canonical(value: &Value) -> Vec<u8> {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let ordered: BTreeMap<&String, Value> =
                    map.iter().map(|(k, v)| (k, sorted(v))).collect();
                let mut out = Map::new();
                for (key, item) in ordered {
                    out.insert(key.clone(), item);
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_vec(&sorted(value)).expect("JSON values encode")
}

fn chunks(text: &str) -> Vec<String> {
    let count = text.chars().count();
    let midpoint = count / 2;
    if text.is_empty() {
        return Vec::new();
    }
    if midpoint == 0 {
        return vec![text.to_owned()];
    }
    let split = text
        .char_indices()
        .nth(midpoint)
        .map_or(text.len(), |(index, _)| index);
    vec![text[..split].to_owned(), text[split..].to_owned()]
}

fn message_part(message: &Message) -> Value {
    json!({
        "role": message.role.as_str(),
        "content": message.content,
        "toolCallId": message.tool_call_id,
        "toolCalls": message.tool_calls.iter().map(|call| json!({
            "id": call.id, "name": call.name, "arguments": call.arguments,
        })).collect::<Vec<_>>(),
    })
}

fn decode_hex_token(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) || hex.is_empty() {
        return Err("token_hex must be non-empty even-length hex".into());
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for pair in pairs {
        let s = std::str::from_utf8(pair).map_err(|_| "invalid UTF-8 in token_hex")?;
        let byte = u8::from_str_radix(s, 16).map_err(|_| "invalid hex digit in token_hex")?;
        out.push(byte);
    }
    Ok(out)
}

struct AuthorityConfig {
    client: Arc<StorageV2Client>,
    owner_user_id: u64,
    authority_id: String,
}

fn load_storage_config(path: &Path) -> Result<AuthorityConfig, String> {
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("failed reading storage config {}: {err}", path.display()))?;
    let cfg: Value =
        serde_json::from_str(&raw).map_err(|err| format!("invalid storage config JSON: {err}"))?;
    let host = cfg
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("127.0.0.1");
    if host != "127.0.0.1" && host != "::1" && host != "localhost" {
        return Err(format!(
            "storage config host must be loopback, got {host:?}"
        ));
    }
    let port = cfg
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| "storage config requires positive port".to_owned())?;
    let owner_user_id = cfg
        .get("owner_user_id")
        .or_else(|| cfg.get("ownerId"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or_else(|| "storage config requires positive owner_user_id/ownerId".to_owned())?;
    let tenant_id = cfg
        .get("tenant_id")
        .or_else(|| cfg.get("tenantId"))
        .and_then(Value::as_u64);
    let token = if let Some(hex) = cfg.get("token_hex").and_then(Value::as_str) {
        decode_hex_token(hex)?
    } else if let Some(raw_token) = cfg.get("token").and_then(Value::as_str) {
        raw_token.as_bytes().to_vec()
    } else {
        return Err("storage config requires token or token_hex".into());
    };
    let authority_id = cfg
        .get("authority_id")
        .or_else(|| cfg.get("serviceId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("tofudb:{host}:{port}"));
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            host,
            port,
            &token,
            owner_user_id,
            tenant_id,
        ))
        .map_err(|err| format!("StorageV2Client init failed: {}", err.message))?,
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    Ok(AuthorityConfig {
        client,
        owner_user_id,
        authority_id,
    })
}

/// Maintains the Turn projection (`content`, `thinking`, `toolRounds`) in lockstep
/// with committed engine events, using strict CAS revisions and ascending task-log
/// sequences.
struct LiveProjection {
    next_sequence: AtomicU64,
    next_revision: AtomicU64,
    state: Mutex<ProjectionAccumulator>,
}

struct ProjectionAccumulator {
    content: String,
    thinking: String,
    tool_rounds: Vec<Value>,
    projection_initialized: bool,
}

impl LiveProjection {
    fn new(base_revision: u64, initial_content: String, initial_tool_rounds: Vec<Value>) -> Self {
        Self {
            next_sequence: AtomicU64::new(1),
            next_revision: AtomicU64::new(base_revision),
            state: Mutex::new(ProjectionAccumulator {
                content: initial_content,
                thinking: String::new(),
                tool_rounds: initial_tool_rounds,
                projection_initialized: false,
            }),
        }
    }

    fn current_content(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .content
            .clone()
    }
}

impl StorageProjection for LiveProjection {
    fn prepare(
        &self,
        _identity: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let event_type_str = event.get("type").and_then(Value::as_str);
        if terminal.is_none() && event_type_str == Some("delta") && guard.projection_initialized {
            let content_chunk = event.get("content").and_then(Value::as_str).unwrap_or("");
            let thinking_chunk = event.get("thinking").and_then(Value::as_str).unwrap_or("");
            let delta_bytes = content_chunk.len().saturating_add(thinking_chunk.len());
            if delta_bytes
                <= tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES
            {
                if !content_chunk.is_empty() {
                    guard.content.push_str(content_chunk);
                }
                if !thinking_chunk.is_empty() {
                    guard.thinking.push_str(thinking_chunk);
                }
                let mut ops = Vec::with_capacity(2);
                if !content_chunk.is_empty() {
                    ops.push(
                        json!({"op": "append_text", "path": ["content"], "value": content_chunk}),
                    );
                }
                if !thinking_chunk.is_empty() {
                    ops.push(
                        json!({"op": "append_text", "path": ["thinking"], "value": thinking_chunk}),
                    );
                }
                let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
                let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
                return Ok(PreparedTurnEvent {
                    projection: Map::new(),
                    patch_operations: Some(ops),
                    base_revision,
                    status: "running".to_owned(),
                    settlement: Map::new(),
                    error: Value::Null,
                    event_type: "projection_updated".to_owned(),
                    event_payload: json!({"updateKind": event["type"]})
                        .as_object()
                        .unwrap()
                        .clone(),
                    sequence: seq,
                    now_ms: now_unix_ms(),
                });
            }
        }
        match event_type_str {
            Some("delta") => {
                if let Some(chunk) = event.get("content").and_then(Value::as_str) {
                    guard.content.push_str(chunk);
                }
                if let Some(chunk) = event.get("thinking").and_then(Value::as_str) {
                    guard.thinking.push_str(chunk);
                }
            }
            Some("delta_reset" | "retry_reset") => {
                guard.content.clear();
                guard.thinking.clear();
            }
            Some("tool_effect") => {
                let state = event["executionEffect"]["state"].as_str().unwrap_or("");
                if matches!(state, "returned" | "not_started" | "unknown") {
                    guard.tool_rounds.push(json!({
                        "toolCallId": event["toolCallId"],
                        "toolName": event["toolName"],
                        "executionEffect": event["executionEffect"],
                        "toolContent": event["toolContent"],
                        "status": if event["isError"] == true { "error" } else { "done" },
                    }));
                }
            }
            _ => {}
        }
        let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
        let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
        let projection = json!({
            "content": guard.content,
            "thinking": guard.thinking,
            "toolRounds": guard.tool_rounds,
        })
        .as_object()
        .unwrap()
        .clone();
        let (status, event_type, settlement) = if let Some(summary) = terminal {
            let status = match summary.get("status").and_then(Value::as_str) {
                Some("aborted") => "interrupted",
                Some("error") => "failed",
                _ => "completed",
            };
            (
                status.to_owned(),
                "terminal_settlement".to_owned(),
                json!({
                    "outcome": status,
                    "finishReason": summary.get("finishReason").cloned().unwrap_or(Value::Null),
                })
                .as_object()
                .unwrap()
                .clone(),
            )
        } else {
            (
                "running".to_owned(),
                "projection_updated".to_owned(),
                Map::new(),
            )
        };
        guard.projection_initialized = true;
        Ok(PreparedTurnEvent {
            projection,
            patch_operations: None,
            base_revision,
            status,
            settlement,
            error: Value::Null,
            event_type,
            event_payload: json!({"updateKind": event["type"]})
                .as_object()
                .unwrap()
                .clone(),
            sequence: seq,
            now_ms: now_unix_ms(),
        })
    }
}

struct NoopRequeue;
impl SteerRequeue for NoopRequeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue(&self, _: &StorageIdentity, _: &Value, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

struct NullSink;
impl EventSink for NullSink {
    fn publish(&self, _event: &Value) {}
}

struct ScriptedTools {
    read_only: BTreeMap<String, bool>,
    outcomes: Map<String, Value>,
}

impl ScriptedTools {
    fn from_input(input: &Value) -> Self {
        Self {
            read_only: input
                .get("tools")
                .and_then(Value::as_array)
                .map(|tools| {
                    tools
                        .iter()
                        .map(|tool| {
                            (
                                text_field(tool, "name"),
                                tool.get("readOnly")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            outcomes: input
                .get("toolOutcomes")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        }
    }
}

impl ToolPort for ScriptedTools {
    fn effect_class(&self, name: &str) -> EffectClass {
        if self.read_only.get(name).copied().unwrap_or(false) {
            EffectClass::ReadOnly
        } else {
            EffectClass::Mutating
        }
    }

    fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        let outcome = self.outcomes.get(&call.id).cloned().unwrap_or(Value::Null);
        let output = text_field(&outcome, "output");
        match outcome.get("kind").and_then(Value::as_str).unwrap_or("ok") {
            "error" => ToolRun::Raised {
                type_name: "RuntimeError".into(),
                detail: output,
                class: RaisedClass::Other,
            },
            "refused_before_entry" => ToolRun::Raised {
                type_name: "CommandAdmissionRefusal".into(),
                detail: output,
                class: RaisedClass::AdmissionRefusal,
            },
            "lost_after_entry" => ToolRun::Raised {
                type_name: "StorageError".into(),
                detail: output,
                class: RaisedClass::Storage {
                    code: "database_busy".into(),
                    transient: true,
                },
            },
            _ => ToolRun::Finished {
                output,
                is_error: false,
            },
        }
    }
}

struct BarrierContext<'a> {
    request_id: &'a Value,
    authority_id: &'a str,
    data_root: &'a Path,
    store: &'a StorageV2DurableStore,
    projection: &'a LiveProjection,
    user_message: Message,
}

struct ProcessScriptedProvider<'a> {
    steps: Vec<Value>,
    cursor: Mutex<usize>,
    log: Mutex<Vec<ProviderRequest>>,
    crash_after_index: Option<usize>,
    barrier: Option<BarrierContext<'a>>,
}

impl<'a> ProcessScriptedProvider<'a> {
    fn next_step(&self, request: &ProviderRequest) -> (usize, Option<Value>) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        let mut cursor = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        let index = *cursor;
        *cursor += 1;
        (index, self.steps.get(index).cloned())
    }

    fn block_at_barrier(&self, cut_index: usize, cut_calls: &[ToolCall]) -> ! {
        let ctx = self
            .barrier
            .as_ref()
            .expect("initial phase provides barrier context");
        let archive_id = ctx.store.checkpoint_archive_id().to_owned();
        // Ensure a protocol-valid checkpoint exists in TofuDB before emitting the
        // crash barrier (when crashing on request 1 before any tool round closes,
        // save the pre-request checkpoint at toolRoundCount=0).
        let existing = ctx.store.read_checkpoint(&archive_id);
        let archive_ready = existing
            .as_ref()
            .ok()
            .and_then(|v| v.get("archive"))
            .and_then(|a| a.get("resultStatus"))
            .and_then(Value::as_str)
            == Some("completed");
        if !archive_ready {
            let content = ctx.projection.current_content();
            let pre_request = [ctx.user_message.clone()];
            let checkpoint = build_checkpoint(
                &CheckpointInput {
                    turn_id: &ctx.store.identity().turn_id,
                    attempt_id: &ctx.store.identity().attempt_id,
                    messages: &pre_request,
                    includes_current_run: true,
                    unverified_inbox_delivery: false,
                    repeatable_cut_call_ids: &[],
                    content: &content,
                    thinking: "",
                },
                None,
            )
            .expect("pre-request boundary builds valid checkpoint");
            ctx.store
                .save_checkpoint(&checkpoint)
                .expect("save pre-request checkpoint to TofuDB");
        }
        // Independently read back the committed checkpoint from TofuDB.
        let readback = ctx
            .store
            .read_checkpoint(&archive_id)
            .expect("read back checkpoint archive from TofuDB");
        let receipt = readback
            .get("archive")
            .and_then(|a| a.get("receipt"))
            .cloned()
            .expect("checkpoint archive has receipt");
        let checkpoint_receipt = json!({
            "archiveId": archive_id,
            "turnId": ctx.store.identity().turn_id,
            "attemptId": ctx.store.identity().attempt_id,
            "resumeWitness": receipt["resumeWitness"],
        });

        let logged_requests: Vec<Value> = self
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|req| {
                json!({
                    "model": req.model,
                    "round": req.round,
                    "messages": req.messages.iter().map(message_part).collect::<Vec<_>>(),
                })
            })
            .collect();
        let cut_announced: Vec<Value> = cut_calls
            .iter()
            .map(|c| json!({"id": c.id, "name": c.name, "arguments": c.arguments}))
            .collect();
        let handoff = json!({
            "conversationId": ctx.store.identity().conversation_id,
            "turnId": ctx.store.identity().turn_id,
            "sourceAttemptId": ctx.store.identity().attempt_id,
            "sourceTaskId": ctx.store.identity().task_id,
            "sourcePid": std::process::id(),
            "archiveId": archive_id,
            "consumedSteps": cut_index + 1,
            "requestsBeforeCrash": logged_requests,
            "cutAnnouncedCalls": cut_announced,
        });
        let handoff_path = ctx.data_root.join("handoff.json");
        let mut file = File::create(&handoff_path).expect("create handoff locator");
        file.write_all(serde_json::to_string(&handoff).unwrap().as_bytes())
            .expect("write handoff locator");
        file.sync_all().expect("sync handoff locator");

        let barrier_frame = json!({
            "kind": "fault_ready",
            "requestId": ctx.request_id,
            "storageAuthority": ctx.authority_id,
            "checkpoint": checkpoint_receipt,
        });
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        writeln!(handle, "{barrier_frame}").expect("write fault_ready");
        handle.flush().expect("flush fault_ready");
        // Block alive until the driver sends SIGKILL.
        loop {
            std::thread::park();
        }
    }
}

impl ProviderPort for ProcessScriptedProvider<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        loop {
            let (index, step) = self.next_step(request);
            let Some(step) = step else {
                return ProviderOutcome::Internal {
                    detail: "ScenarioDriftError: the replay script is exhausted".into(),
                };
            };
            let kind = text_field(&step, "kind");
            match kind.as_str() {
                "text" | "tool" => {
                    let text = text_field(&step, "text");
                    for chunk in chunks(&text) {
                        if cancel.is_cancelled() {
                            return ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            };
                        }
                        on_item(StreamItem::Text(chunk));
                    }
                    let tool_calls: Vec<ToolCall> = step
                        .get("calls")
                        .and_then(Value::as_array)
                        .map(|calls| {
                            calls
                                .iter()
                                .map(|call| ToolCall {
                                    id: text_field(call, "id"),
                                    name: text_field(call, "name"),
                                    arguments: text_field(call, "arguments"),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for call in &tool_calls {
                        on_item(StreamItem::ToolCall(call.clone()));
                    }
                    if self.crash_after_index == Some(index) {
                        self.block_at_barrier(index, &tool_calls);
                    }
                    let finish_reason = if tool_calls.is_empty() {
                        "stop"
                    } else {
                        "tool_calls"
                    };
                    return ProviderOutcome::Completed {
                        text,
                        tool_calls,
                        finish_reason: finish_reason.into(),
                        usage: json!({}),

                        reasoning_blocks: Vec::new(),
                    };
                }
                "http_error" => {
                    let status = step.get("status").and_then(Value::as_u64).unwrap_or(500) as u16;
                    if status == 429 || step.get("midStream").and_then(Value::as_bool) == Some(true)
                    {
                        continue;
                    }
                    return ProviderOutcome::HttpError {
                        status,
                        detail: format!("HTTP {status} provider error"),
                        partial_text: String::new(),
                    };
                }
                "drop" => {
                    let partial = text_field(&step, "partial");
                    for chunk in chunks(&partial) {
                        on_item(StreamItem::Text(chunk));
                    }
                    return ProviderOutcome::Dropped {
                        partial_text: partial,
                        detail: "premature_close".into(),
                    };
                }
                other => {
                    return ProviderOutcome::Internal {
                        detail: format!("unknown step kind {other:?}"),
                    };
                }
            }
        }
    }
}

fn normalise_text(pairs: &[(String, String)], text: &str) -> String {
    pairs
        .iter()
        .fold(text.to_owned(), |acc, (from, to)| acc.replace(from, to))
}

fn project_parts(
    handoff: &Value,
    adopted: &super::recovery::AdoptedRecoveryView,
    successor_outcome: &SessionOutcome,
    successor_log: &[ProviderRequest],
) -> Vec<(String, Vec<u8>)> {
    let mut op_pairs: Vec<(String, String)> = Vec::new();
    for tool in &adopted.settled_tools {
        if let Some(op) = &tool.operation_id {
            op_pairs.push((op.clone(), format!("op-{}", tool.call_id)));
        }
    }
    for record in &successor_outcome.tools {
        if let Some(effect) = &record.effect {
            op_pairs.push((
                effect.operation_id.clone(),
                format!("op-{}", record.call.id),
            ));
        }
    }
    let norm = |s: &str| normalise_text(&op_pairs, s);

    let status = if successor_outcome.error_kind.is_some() {
        "error"
    } else {
        "done"
    };
    let outcome_part = json!({
        "status": status,
        "content": norm(&successor_outcome.content),
        "finishReason": successor_outcome.finish_reason,
        "errorKind": successor_outcome.error_kind,
    });

    let mut requests_part: Vec<Value> = handoff
        .get("requestsBeforeCrash")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|req| {
            let model = text_field(&req, "model");
            let msgs: Vec<Value> = req
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
                .map(|m| {
                    let mut obj = m.clone();
                    if let Some(c) = obj.get("content").and_then(Value::as_str) {
                        obj["content"] = Value::from(norm(c));
                    }
                    obj
                })
                .collect();
            json!({"model": format!("{model}-wire"), "messages": msgs})
        })
        .collect();
    for req in successor_log {
        let msgs: Vec<Value> = req
            .messages
            .iter()
            .filter(|m| m.role != Role::System)
            .map(|m| {
                let mut part = message_part(m);
                part["content"] = Value::from(norm(&m.content));
                part
            })
            .collect();
        requests_part.push(json!({"model": format!("{}-wire", req.model), "messages": msgs}));
    }

    let mut tools_part: Vec<Value> = adopted
        .settled_tools
        .iter()
        .map(|t| {
            json!({
                "id": t.call_id,
                "name": t.tool_name,
                "effect": t.effect_state,
                "isError": t.is_error,
                "result": norm(&t.result),
            })
        })
        .collect();
    for call in handoff
        .get("cutAnnouncedCalls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let id = text_field(call, "id");
        if adopted.settled_tools.iter().any(|t| t.call_id == id) {
            continue;
        }
        tools_part.push(json!({
            "id": id,
            "name": text_field(call, "name"),
            "effect": "not_started",
            "isError": true,
            "result": "",
        }));
    }
    for record in &successor_outcome.tools {
        tools_part.push(json!({
            "id": record.call.id,
            "name": record.call.name,
            "effect": record.effect.as_ref().map(|e| e.state.as_str()),
            "isError": record.is_error,
            "result": norm(&record.result),
        }));
    }

    let fallbacks_part: Vec<Value> = successor_outcome
        .fallbacks
        .iter()
        .map(|f| json!({"from": f.from, "to": f.to, "kind": f.kind}))
        .collect();

    // Source durable events (excluding retirement's synthetic `aborted` and settled
    // `tool_effect` rows, plus one `round_end` closing the cut round) + successor events.
    let mut events_part: Vec<Value> = Vec::new();
    for row in &adopted.source_events {
        let event = row.get("event").unwrap_or(row);
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            continue;
        };
        if kind == "aborted" {
            continue;
        }
        if kind == "tool_effect" && event["executionEffect"]["state"].as_str() != Some("entered") {
            continue;
        }
        if EVENT_TYPES.contains(&kind) {
            events_part.push(Value::from(kind));
        }
    }
    events_part.push(Value::from("round_end"));
    for event in &successor_outcome.events {
        if let Some(kind) = event.get("type").and_then(Value::as_str) {
            if EVENT_TYPES.contains(&kind) {
                events_part.push(Value::from(kind));
            }
        }
    }

    vec![
        ("outcome".into(), canonical(&outcome_part)),
        ("requests".into(), canonical(&Value::Array(requests_part))),
        ("tools".into(), canonical(&Value::Array(tools_part))),
        ("fallbacks".into(), canonical(&Value::Array(fallbacks_part))),
        ("events".into(), canonical(&Value::Array(events_part))),
    ]
}

fn run_initial(
    auth: &AuthorityConfig,
    data_root: &Path,
    request_id: &Value,
    input: &Value,
) -> Result<(), String> {
    let restart_after = input
        .get("restartAfterRequest")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .ok_or_else(|| "initial phase requires restartAfterRequest > 0".to_owned())?
        as usize;
    let model = text_field(input, "model");
    let fallback = input
        .get("fallbackModel")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let user_prompt = text_field(input, "user");
    let steps = input
        .get("requests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if steps.is_empty() {
        return Err("requests is empty".into());
    }

    let now = now_unix_ms();
    let nonce = format!("{}-{now}", std::process::id());
    let case_slug = request_id
        .as_str()
        .unwrap_or("case")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let conversation_id = format!("proc-rec-{case_slug}-{nonce}");
    let pair_cmd = format!("pair-{nonce}");
    let pair = auth
        .client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conversation_id,
                "user_id": auth.owner_user_id,
                "command_id": pair_cmd,
                "input_projection": {"content": user_prompt},
                "config": {"model": model},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": format!("process recovery {case_slug}"),
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some(&pair_cmd),
            None,
        )
        .map_err(|err| format!("turn.create_pair failed: {}", err.message))?;
    let turn_id = pair["attempt"]["turnId"]
        .as_str()
        .ok_or_else(|| "turn.create_pair missing turnId".to_owned())?
        .to_owned();
    let attempt_id = pair["attempt"]["attemptId"]
        .as_str()
        .ok_or_else(|| "turn.create_pair missing attemptId".to_owned())?
        .to_owned();
    let task_id = format!("proc-rec-task-{attempt_id}");
    auth.client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": attempt_id,
                "task_id": task_id,
                "user_id": auth.owner_user_id,
            })
            .as_object(),
            Some(&format!("bind-{attempt_id}")),
            None,
        )
        .map_err(|err| format!("turn.attempt.bind failed: {}", err.message))?;

    let head = read_turn_record(&auth.client, auth.owner_user_id, &conversation_id, &turn_id)
        .map_err(|err| format!("turn.get failed: {}", err.message))?;
    let base_revision = head["projectionRevision"]
        .as_u64()
        .ok_or_else(|| "turn missing projectionRevision".to_owned())?;

    let identity = StorageIdentity {
        owner_user_id: auth.owner_user_id,
        conversation_id,
        task_id: task_id.clone(),
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
    };
    let archive_id = format!("ckpt-{attempt_id}");
    let projection = Arc::new(LiveProjection::new(
        base_revision,
        String::new(),
        Vec::new(),
    ));
    let store = StorageV2DurableStore::new(
        Arc::clone(&auth.client),
        identity,
        CheckpointArchive {
            archive_id,
            created_at_ms: now,
        },
        projection.clone(),
        Arc::new(NoopRequeue),
    )
    .map_err(|err| format!("StorageV2DurableStore init failed: {}", err.message))?;

    let user_message = Message::text(Role::User, user_prompt);
    let provider = ProcessScriptedProvider {
        steps,
        cursor: Mutex::new(0),
        log: Mutex::new(Vec::new()),
        crash_after_index: Some(restart_after - 1),
        barrier: Some(BarrierContext {
            request_id,
            authority_id: &auth.authority_id,
            data_root,
            store: &store,
            projection: &projection,
            user_message: user_message.clone(),
        }),
    };
    let tools = ScriptedTools::from_input(input);
    let redactor = ExactValueRedactor::new([]);
    let pause = |_seconds: f64| {};
    let config = SessionConfig {
        task_id,
        attempt_id,
        turn_id,
        owner_user_id: auth.owner_user_id,
        primary_model: model,
        fallback_model: fallback,
        resumed_accepted_model: None,
        auto_turn_retry_max: CASE_AUTO_TURN_RETRY_MAX,
    };
    let _ = run(
        &config,
        vec![user_message],
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &NullSink,
            redactor: &redactor,
            pause: &pause,
        },
        &CancelToken::new(),
    );
    Err("initial child returned without reaching crash barrier".into())
}

fn run_resume(
    auth: &AuthorityConfig,
    data_root: &Path,
    request_id: &Value,
    input: &Value,
) -> Result<Value, String> {
    let handoff_path = data_root.join("handoff.json");
    let raw_handoff = fs::read_to_string(&handoff_path)
        .map_err(|err| format!("failed reading handoff locator: {err}"))?;
    let handoff: Value = serde_json::from_str(&raw_handoff)
        .map_err(|err| format!("invalid handoff locator JSON: {err}"))?;

    let conversation_id = text_field(&handoff, "conversationId");
    let turn_id = text_field(&handoff, "turnId");
    let source_attempt_id = text_field(&handoff, "sourceAttemptId");
    let source_pid = handoff
        .get("sourcePid")
        .and_then(Value::as_u64)
        .and_then(|p| u32::try_from(p).ok())
        .ok_or_else(|| "handoff missing sourcePid".to_owned())?;
    let archive_id = text_field(&handoff, "archiveId");
    let consumed_steps = handoff
        .get("consumedSteps")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let now = now_unix_ms();
    let model = text_field(input, "model");
    let fallback = input
        .get("fallbackModel")
        .and_then(Value::as_str)
        .map(str::to_owned);

    // 1. Prove dead initial process exited and retire the source Attempt.
    let retired = retire_dead_source_attempt(
        &auth.client,
        &RetireSourceRequest {
            owner_user_id: auth.owner_user_id,
            conversation_id: conversation_id.clone(),
            turn_id: turn_id.clone(),
            source_attempt_id: source_attempt_id.clone(),
            proof: DeadProcessProof::ExitedPid(source_pid),
            cause: "server_restart".into(),
            now_ms: now,
            command_id: format!("retire-{source_attempt_id}"),
        },
    )
    .map_err(|err| format!("retire_dead_source_attempt failed: {err}"))?;

    // 2. Open storage-issued accepted successor Attempt with live worker fence.
    let worker_id = format!("rust-resume-worker-{}", std::process::id());
    let successor = open_accepted_successor(
        &auth.client,
        &OpenSuccessorRequest {
            owner_user_id: auth.owner_user_id,
            source: retired,
            operation: "continue".into(),
            config: json!({"model": model}),
            worker_id,
            now_ms: now,
            lease_ms: 60_000,
            command_id: format!("restart-resume:{source_attempt_id}"),
            worker_process: None,
        },
    )
    .map_err(|err| format!("open_accepted_successor failed: {err}"))?;

    // 3. Fail-closed verify lineage, publication fence, and checkpoint archive.
    let adopted = verify_and_adopt_checkpoint(
        &auth.client,
        &AdoptRecoveryRequest {
            owner_user_id: auth.owner_user_id,
            conversation_id: conversation_id.clone(),
            turn_id: turn_id.clone(),
            successor_attempt_id: successor.attempt_id.clone(),
            successor_task_id: successor.task_id.clone(),
            claim: successor.claim.clone(),
            archive_id,
            expectations: CheckpointPolicyExpectations {
                forbid_uncertain_effects: true,
                ..Default::default()
            },
            now_ms: now,
        },
    )
    .map_err(|err| format!("verify_and_adopt_checkpoint failed: {err}"))?;

    // 4. Continue execution on the worker-fenced successor Attempt.
    let successor_identity = StorageIdentity {
        owner_user_id: auth.owner_user_id,
        conversation_id,
        task_id: successor.task_id.clone(),
        turn_id: turn_id.clone(),
        attempt_id: successor.attempt_id.clone(),
    };
    let initial_rounds: Vec<Value> = adopted
        .settled_tools
        .iter()
        .map(|t| {
            json!({
                "toolCallId": t.call_id,
                "toolName": t.tool_name,
                "toolContent": t.result,
                "status": if t.is_error { "error" } else { "done" },
            })
        })
        .collect();
    let projection = Arc::new(LiveProjection::new(
        adopted.projection_revision,
        adopted.committed_content.clone(),
        initial_rounds,
    ));
    let store = StorageV2DurableStore::new(
        Arc::clone(&auth.client),
        successor_identity,
        CheckpointArchive {
            archive_id: format!("ckpt-{}", successor.attempt_id),
            created_at_ms: now,
        },
        projection,
        Arc::new(NoopRequeue),
    )
    .map_err(|err| {
        format!(
            "successor StorageV2DurableStore init failed: {}",
            err.message
        )
    })?
    .with_publication_fence(adopted.claim.to_json(), None);

    let steps = input
        .get("requests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let provider = ProcessScriptedProvider {
        steps,
        cursor: Mutex::new(consumed_steps),
        log: Mutex::new(Vec::new()),
        crash_after_index: None,
        barrier: None,
    };
    let tools = ScriptedTools::from_input(input);
    let redactor = ExactValueRedactor::new([]);
    let pause = |_seconds: f64| {};
    let resume_config = SessionConfig {
        task_id: successor.task_id.clone(),
        attempt_id: successor.attempt_id.clone(),
        turn_id,
        owner_user_id: auth.owner_user_id,
        primary_model: model.clone(),
        fallback_model: fallback,
        resumed_accepted_model: Some(model),
        auto_turn_retry_max: CASE_AUTO_TURN_RETRY_MAX,
    };
    let outcome = run_with_content(
        &resume_config,
        adopted.messages.clone(),
        adopted.committed_content.clone(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &NullSink,
            redactor: &redactor,
            pause: &pause,
        },
        &CancelToken::new(),
    );

    let terminal_status = if outcome.error_kind.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    complete_worker_job(
        &auth.client,
        &successor.task_id,
        &adopted.claim,
        terminal_status,
        &successor.task_id,
        json!({}),
        now_unix_ms(),
        &format!("complete-{}", successor.attempt_id),
    )
    .map_err(|err| format!("worker_job.complete failed: {}", err.message))?;

    let successor_log = provider.log.lock().unwrap_or_else(|e| e.into_inner());
    let parts = project_parts(&handoff, &adopted, &outcome, &successor_log);
    let encoded_parts: Vec<Value> = parts
        .into_iter()
        .map(|(name, bytes)| {
            json!({
                "name": name,
                "b64": base64::engine::general_purpose::STANDARD.encode(bytes),
            })
        })
        .collect();

    Ok(json!({
        "id": request_id,
        "parts": encoded_parts,
        "recovery": {
            "storageAuthority": auth.authority_id,
            "checkpoint": {
                "archiveId": adopted.archive_id,
                "turnId": adopted.lineage.turn_id,
                "attemptId": adopted.lineage.source_attempt_id,
                "resumeWitness": adopted.checkpoint_receipt["resumeWitness"],
            }
        }
    }))
}

/// Entry point for `tofu-engine process-recovery --storage-config FILE --data-root ROOT`.
pub fn serve_process_recovery(
    storage_config: &Path,
    data_root: &Path,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<(), String> {
    let auth = load_storage_config(storage_config)?;
    let mut line = String::new();
    let n = input
        .read_line(&mut line)
        .map_err(|err| format!("failed reading stdin request: {err}"))?;
    if n == 0 || line.trim().is_empty() {
        return Err("missing process recovery request on stdin".into());
    }
    let request: Value =
        serde_json::from_str(&line).map_err(|err| format!("invalid request JSON: {err}"))?;
    let request_id = request.get("id").cloned().unwrap_or(Value::Null);
    if request.get("boundary").and_then(Value::as_str) != Some("engine_session") {
        let answer = json!({
            "id": request_id,
            "unsupported": "process-recovery supports only engine_session boundary",
        });
        writeln!(output, "{answer}").map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let phase = request
        .get("process")
        .and_then(|p| p.get("phase"))
        .and_then(Value::as_str)
        .ok_or_else(|| "request missing process.phase".to_owned())?;
    let case_input = request.get("input").unwrap_or(&Value::Null);
    match phase {
        "initial" => run_initial(&auth, data_root, &request_id, case_input),
        "resume" => match run_resume(&auth, data_root, &request_id, case_input) {
            Ok(answer) => {
                writeln!(output, "{answer}").map_err(|e| e.to_string())?;
                output.flush().map_err(|e| e.to_string())?;
                Ok(())
            }
            Err(error) => {
                let answer = json!({"id": request_id, "error": error});
                let _ = writeln!(output, "{answer}");
                let _ = output.flush();
                Err(error)
            }
        },
        other => Err(format!("unknown process.phase {other:?}")),
    }
}
