//! Storage-backed SIGKILL/reopen child adapter for `tofu-engine process-recovery`.
//!
//! Protocol (`packages/tofu-server/tests`):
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
use std::io::{self, BufRead, Read as _, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Map, Value};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

use super::cancel::CancelToken;
use super::checkpoint::{
    build_checkpoint, CheckpointInput, MAX_CHECKPOINT_VIEW_BYTES, RESTART_RESUME_COMMAND_PREFIX,
};
use super::ports::{
    DurableStore, EventSink, ProviderPort, ProviderRequest, StoreError, StreamItem, ToolPort,
};
use super::recovery::{
    interrupted_round, open_accepted_successor, retire_dead_source_attempt,
    settle_interrupted_effects, verify_and_adopt_checkpoint, AdoptRecoveryRequest,
    CheckpointPolicyExpectations, DeadProcessProof, OpenSuccessorRequest, RetireSourceRequest,
};
use super::redaction::ExactValueRedactor;
use super::serve::LiveProjection;
use super::session::{run, run_with_content, Ports, SessionConfig, SessionOutcome};
use super::storage_v2::{
    complete_worker_job, read_turn_record, CheckpointArchive, SteerRequeue, StorageIdentity,
    StorageV2DurableStore,
};
use super::types::{EffectClass, Message, ProviderOutcome, RaisedClass, Role, ToolCall, ToolRun};

const CASE_AUTO_TURN_RETRY_MAX: u32 = 1;
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
/// `tofu-core-rs` keeps `tofu-db` as a dev-dependency only; a unit test pins parity.
///
/// Hosted here (`pub mod process_recovery`) and re-exported `pub(super)` from
/// `serve::execute_job` because `serve.rs` keeps `mod execute_job` private.
pub(in crate::engine) const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

/// Preserve `candidate` iff it fits within [`MAX_RECEIPT_COMMAND_ID_BYTES`] UTF-8
/// bytes and contains no ASCII control bytes; otherwise hash the canonical JSON
/// array `[kind, owner_user_id, ...scope_parts]` with SHA-256 and emit
/// `{safe_kind}:{owner_user_id}:{digest}`.
///
/// If `kind` is empty, contains ASCII control bytes, or would push the formatted
/// fallback past [`MAX_RECEIPT_COMMAND_ID_BYTES`] even for `u64::MAX` (20 decimal
/// bytes), `"cmd"` is used as `safe_kind` while the original `kind` stays inside
/// the hashed canonical JSON array.
pub(in crate::engine) fn bounded_receipt_command_id(
    kind: &str,
    owner_user_id: u64,
    candidate: String,
    scope_parts: &[&str],
) -> String {
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        return candidate;
    }
    const SHA256_HEX_BYTES: usize = 64;
    const U64_MAX_DECIMAL_BYTES: usize = "18446744073709551615".len();
    const MAX_SAFE_KIND_BYTES: usize =
        MAX_RECEIPT_COMMAND_ID_BYTES - 1 - U64_MAX_DECIMAL_BYTES - 1 - SHA256_HEX_BYTES;

    let mut scope = Vec::with_capacity(scope_parts.len() + 2);
    scope.push(Value::String(kind.to_owned()));
    scope.push(Value::from(owner_user_id));
    scope.extend(
        scope_parts
            .iter()
            .map(|part| Value::String((*part).to_owned())),
    );
    let encoded = serde_json::to_vec(&Value::Array(scope))
        .unwrap_or_else(|_| format!("{kind}\0{owner_user_id}\0{candidate}").into_bytes());
    let digest = tofu_bytes_util::sha256_hex(&encoded);

    let safe_kind = if !kind.is_empty()
        && kind.len() <= MAX_SAFE_KIND_BYTES
        && !kind.bytes().any(|b| b.is_ascii_control())
    {
        kind
    } else {
        "cmd"
    };
    format!("{safe_kind}:{owner_user_id}:{digest}")
}
/// Matches `serve::bootstrap_turn::RESTART_DISPATCH_SUFFIX` so `restart-resume:` IDs
/// stay byte-identical across `process_recovery` and `bootstrap_turn`.
const RESTART_DISPATCH_SUFFIX: &str = ":dispatch";

fn retire_source_command_id(source_attempt_id: &str) -> String {
    let candidate = format!("retire-{source_attempt_id}");
    if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        let digest = tofu_bytes_util::sha256_hex(candidate.as_bytes());
        format!("retire:h:{digest}")
    }
}

fn restart_resume_command_id(source_attempt_id: &str) -> String {
    let candidate = format!("{RESTART_RESUME_COMMAND_PREFIX}{source_attempt_id}");
    if candidate.len() + RESTART_DISPATCH_SUFFIX.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        let digest = tofu_bytes_util::sha256_hex(candidate.as_bytes());
        format!("{RESTART_RESUME_COMMAND_PREFIX}h:{digest}")
    }
}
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
    pending_cut_bytes: Mutex<Option<usize>>,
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
            let pre_request = [std::sync::Arc::new(ctx.user_message.clone())];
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
                    "messages": req.messages.iter().map(|m| message_part(m)).collect::<Vec<_>>(),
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
        file.write_all(handoff.to_string().as_bytes())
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

// The session joins its delta writer before adopting the reply. Stop that
// writer on publication of the last committed byte, even if it coalesced or
// split the scripted chunks. A failed commit cannot signal fault_ready.
impl EventSink for ProcessScriptedProvider<'_> {
    fn publish(&self, event: &Value) {
        let (Some(ctx), Some(index)) = (&self.barrier, self.crash_after_index) else {
            return;
        };
        if event["type"] != "delta" {
            return;
        }
        let Some(text) = event["content"].as_str() else {
            return;
        };
        let mut pending = ctx
            .pending_cut_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(remaining) = pending.as_mut() {
            *remaining = remaining
                .checked_sub(text.len())
                .expect("unexpected cut delta");
            if *remaining == 0 {
                drop(pending);
                self.block_at_barrier(index, &[]);
            }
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
                    let cut = self.crash_after_index == Some(index);
                    // Tool announcements already drain prior deltas synchronously.
                    let cut_on_publish = cut && tool_calls.is_empty() && !text.is_empty();
                    if cut_on_publish {
                        let ctx = self
                            .barrier
                            .as_ref()
                            .expect("missing initial crash context");
                        *ctx.pending_cut_bytes
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(text.len());
                    }
                    for chunk in chunks(&text) {
                        if cancel.is_cancelled() {
                            return ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            };
                        }
                        on_item(StreamItem::Text(chunk));
                    }
                    for call in &tool_calls {
                        on_item(StreamItem::ToolCall(call.clone()));
                    }
                    if cut && !cut_on_publish {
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
        1,
        String::new(),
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
            pending_cut_bytes: Mutex::new(None),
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
            sink: &provider,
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
            command_id: retire_source_command_id(&source_attempt_id),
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
            command_id: restart_resume_command_id(&source_attempt_id),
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
        1,
        adopted.committed_content.clone(),
        adopted.committed_thinking.clone(),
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

    // Adoption proved each cut effect's outcome unknown; record it durably (and
    // put its non-retryable receipt in the resumed transcript) before the
    // successor's first model round could silently forget the question.
    let mut resumed_messages = adopted.messages.clone();
    settle_interrupted_effects(
        &store,
        &adopted.interrupted_effects,
        interrupted_round(&adopted.checkpoint_receipt),
        &mut resumed_messages,
    )
    .map_err(|err| format!("settle_interrupted_effects failed: {}", err.detail))?;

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
        resumed_messages,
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

fn read_process_recovery_request_line(mut input: impl BufRead) -> io::Result<String> {
    let limit = MAX_CHECKPOINT_VIEW_BYTES;
    let mut buf = Vec::new();
    (&mut input)
        .take((limit as u64).saturating_add(1))
        .read_until(b'\n', &mut buf)?;
    if buf.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("process recovery request exceeds {limit} bytes"),
        ));
    }
    String::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Entry point for `tofu-engine process-recovery --storage-config FILE --data-root ROOT`.
pub fn serve_process_recovery(
    storage_config: &Path,
    data_root: &Path,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<(), String> {
    let auth = load_storage_config(storage_config)?;
    let line = read_process_recovery_request_line(input)
        .map_err(|err| format!("failed reading stdin request: {err}"))?;
    if line.trim().is_empty() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};

    static PR_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
    const PR_SECRET: &[u8] = b"process-recovery-unit-secret-0123456789";

    struct RecoveryDb {
        root: PathBuf,
        lease: Option<std::io::PipeWriter>,
        worker: Option<JoinHandle<()>>,
        port: u16,
        owner_id: u64,
    }

    impl RecoveryDb {
        fn start(label: &str, owner_id: u64) -> Self {
            use tofu_db::daemon::{serve_supervised, DaemonConfig};
            use tofu_db::engine::Engine;

            let seq = PR_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "tofu-proc-rec-{label}-{}-{seq}",
                std::process::id()
            ));
            let db_dir = root.join("db");
            fs::create_dir_all(root.join("data")).unwrap();
            drop(Engine::initialize(&db_dir).unwrap());
            let config =
                DaemonConfig::new(&db_dir, owner_id, Some(1), &mut PR_SECRET.to_vec()).unwrap();
            let (reader, lease) = std::io::pipe().unwrap();
            let (ready, mut writer) = std::io::pipe().unwrap();
            let worker = thread::spawn(move || {
                serve_supervised(config, reader, &mut writer).unwrap();
            });
            let mut line = String::new();
            BufReader::new(ready).read_line(&mut line).unwrap();
            let readiness: Value = serde_json::from_str(&line).unwrap();
            Self {
                root,
                lease: Some(lease),
                worker: Some(worker),
                port: readiness["port"].as_u64().unwrap() as u16,
                owner_id,
            }
        }

        fn write_storage_config(&self) -> PathBuf {
            let cfg_path = self.root.join("storage.json");
            let token_hex: String = PR_SECRET.iter().map(|b| format!("{b:02x}")).collect();
            fs::write(
                &cfg_path,
                json!({
                    "host": "127.0.0.1",
                    "port": self.port,
                    "owner_user_id": self.owner_id,
                    "tenant_id": 1,
                    "token_hex": token_hex,
                    "authority_id": "test-recovery-db",
                })
                .to_string(),
            )
            .unwrap();
            cfg_path
        }

        fn client(&self) -> Arc<StorageV2Client> {
            let client = Arc::new(
                StorageV2Client::new(ClientConfig::new(
                    "127.0.0.1",
                    self.port,
                    PR_SECRET,
                    self.owner_id,
                    Some(1),
                ))
                .unwrap(),
            );
            client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
            client
        }
    }

    impl Drop for RecoveryDb {
        fn drop(&mut self) {
            self.lease.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn dead_child_pid() -> u32 {
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn exited child");
        let pid = child.id();
        let status = child.wait().expect("reap exited child");
        assert!(status.success());
        pid
    }

    #[test]
    fn config_hex_chunking_scripted_ports_and_protocol_validation_fail_closed() {
        assert_eq!(
            decode_hex_token("deadbeef").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
        assert_eq!(
            decode_hex_token("").unwrap_err(),
            "token_hex must be non-empty even-length hex"
        );
        assert_eq!(
            decode_hex_token("abc").unwrap_err(),
            "token_hex must be non-empty even-length hex"
        );
        assert_eq!(
            decode_hex_token("zz").unwrap_err(),
            "invalid hex digit in token_hex"
        );

        assert_eq!(chunks(""), Vec::<String>::new());
        assert_eq!(chunks("x"), vec!["x".to_owned()]);
        assert_eq!(
            chunks("你好世界"),
            vec!["你好".to_owned(), "世界".to_owned()]
        );
        assert_eq!(
            canonical(&json!({"b": 1, "a": {"d": 2, "c": 3}})),
            b"{\"a\":{\"c\":3,\"d\":2},\"b\":1}".to_vec()
        );

        // `load_storage_config` enforces loopback host, positive port/owner, and token.
        let dir = std::env::temp_dir().join(format!(
            "tofu-pr-cfg-{}-{}",
            std::process::id(),
            PR_TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("cfg.json");

        for (body, expected) in [
            ("{bad".to_owned(), "invalid storage config JSON"),
            (json!({"host": "10.0.0.1", "port": 1, "owner_user_id": 7, "token": "abc"}).to_string(), "must be loopback"),
            (json!({"host": "127.0.0.1", "port": 0, "owner_user_id": 7, "token": "abc"}).to_string(), "requires positive port"),
            (json!({"host": "127.0.0.1", "port": 9999, "owner_user_id": 0, "token": "abc"}).to_string(), "requires positive owner_user_id"),
            (json!({"host": "127.0.0.1", "port": 9999, "owner_user_id": 7}).to_string(), "requires token or token_hex"),
            (json!({"host": "127.0.0.1", "port": 9999, "owner_user_id": 7, "token": "too-short"}).to_string(), "32..256 bytes"),
        ] {
            fs::write(&cfg, body).unwrap();
            let err = load_storage_config(&cfg).err().expect("invalid config must fail");
            assert!(err.contains(expected), "expected {expected:?} in {err:?}");
        }

        // Valid loopback config with 32+-byte secret parses cleanly.
        fs::write(
            &cfg,
            json!({
                "host": "127.0.0.1",
                "port": 9999,
                "ownerId": 7,
                "token": "process-recovery-unit-secret-0123456789"
            })
            .to_string(),
        )
        .unwrap();
        let auth = load_storage_config(&cfg).unwrap();
        assert_eq!(auth.owner_user_id, 7);
        assert_eq!(auth.authority_id, "tofudb:127.0.0.1:9999");

        // `ScriptedTools` classifies read-only vs mutating and every outcome kind.
        let tools = ScriptedTools::from_input(&json!({
            "tools": [{"name": "read_doc", "readOnly": true}, {"name": "write_doc", "readOnly": false}],
            "toolOutcomes": {
                "c1": {"kind": "ok", "output": "done"},
                "c2": {"kind": "error", "output": "boom"},
                "c3": {"kind": "refused_before_entry", "output": "denied"},
                "c4": {"kind": "lost_after_entry", "output": "busy"}
            }
        }));
        assert_eq!(tools.effect_class("read_doc"), EffectClass::ReadOnly);
        assert_eq!(tools.effect_class("write_doc"), EffectClass::Mutating);
        let tok = CancelToken::new();
        assert_eq!(
            tools.run(
                &ToolCall {
                    id: "c1".into(),
                    name: "read_doc".into(),
                    arguments: "{}".into()
                },
                &tok
            ),
            ToolRun::Finished {
                output: "done".into(),
                is_error: false
            }
        );
        assert!(matches!(
            tools.run(&ToolCall { id: "c2".into(), name: "write_doc".into(), arguments: "{}".into() }, &tok),
            ToolRun::Raised { class: RaisedClass::Other, ref detail, .. } if detail == "boom"
        ));
        assert!(matches!(
            tools.run(&ToolCall { id: "c3".into(), name: "write_doc".into(), arguments: "{}".into() }, &tok),
            ToolRun::Raised { class: RaisedClass::AdmissionRefusal, ref detail, .. } if detail == "denied"
        ));
        assert!(matches!(
            tools.run(&ToolCall { id: "c4".into(), name: "write_doc".into(), arguments: "{}".into() }, &tok),
            ToolRun::Raised { class: RaisedClass::Storage { transient: true, .. }, ref detail, .. } if detail == "busy"
        ));

        // `ProcessScriptedProvider` handles 429 skip, 500 error, drop, unknown kind, and exhaustion.
        let provider = ProcessScriptedProvider {
            steps: vec![
                json!({"kind": "http_error", "status": 429}),
                json!({"kind": "text", "text": "hello world"}),
                json!({"kind": "http_error", "status": 500}),
                json!({"kind": "drop", "partial": "half"}),
                json!({"kind": "mystery"}),
            ],
            cursor: Mutex::new(0),
            log: Mutex::new(Vec::new()),
            crash_after_index: None,
            barrier: None,
        };
        let req = ProviderRequest::new("m".into(), vec![Message::text(Role::User, "hi")], 1, true);
        let mut streamed = Vec::new();
        let o1 = provider.stream(&req, &mut |item| streamed.push(item), &tok);
        assert!(matches!(o1, ProviderOutcome::Completed { ref text, .. } if text == "hello world"));
        assert_eq!(streamed.len(), 2);
        assert!(matches!(
            provider.stream(&req, &mut |_| {}, &tok),
            ProviderOutcome::HttpError { status: 500, .. }
        ));
        assert!(matches!(
            provider.stream(&req, &mut |_| {}, &tok),
            ProviderOutcome::Dropped { ref partial_text, .. } if partial_text == "half"
        ));
        assert!(matches!(
            provider.stream(&req, &mut |_| {}, &tok),
            ProviderOutcome::Internal { ref detail } if detail.contains("unknown step kind")
        ));
        assert!(matches!(
            provider.stream(&req, &mut |_| {}, &tok),
            ProviderOutcome::Internal { ref detail } if detail.contains("ScenarioDriftError")
        ));

        // `serve_process_recovery` protocol guards.
        let mut out = Vec::new();
        assert_eq!(
            serve_process_recovery(&cfg, &dir, Cursor::new(""), &mut out).unwrap_err(),
            "missing process recovery request on stdin"
        );
        out.clear();
        serve_process_recovery(
            &cfg,
            &dir,
            Cursor::new(json!({"id": "r1", "boundary": "other"}).to_string() + "\n"),
            &mut out,
        )
        .unwrap();
        let unsup: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(unsup["id"], "r1");
        assert!(unsup["unsupported"]
            .as_str()
            .unwrap()
            .contains("engine_session"));

        out.clear();
        let bad_phase = serve_process_recovery(
            &cfg,
            &dir,
            Cursor::new(
                json!({"id": "r2", "boundary": "engine_session", "process": {"phase": "bogus"}})
                    .to_string()
                    + "\n",
            ),
            &mut out,
        )
        .unwrap_err();
        assert!(bad_phase.contains("unknown process.phase"), "{bad_phase}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_refuses_alive_writer_recovers_dead_writer_and_rejects_stale_plan_replay() {
        let db = RecoveryDb::start("resume", 7);
        let cfg_path = db.write_storage_config();
        let data_root = db.root.join("data");
        let client = db.client();
        let now = now_unix_ms();

        // Seed a real conversation, Turn, bound Attempt, and completed checkpoint archive in TofuDB.
        let conv_id = "conv-proc-rec-1";
        let pair = client
            .command(
                "turn.create_pair",
                json!({
                    "conversation_id": conv_id,
                    "user_id": 7,
                    "command_id": "pair-pr-1",
                    "input_projection": {"content": "compute answer"},
                    "config": {"model": "test-model"},
                    "now": now,
                    "conversation_defaults": {
                        "allowCreate": true,
                        "title": "process recovery unit",
                        "createdAt": now,
                        "settings": {},
                    },
                })
                .as_object(),
                Some("pair-pr-1"),
                None,
            )
            .unwrap();
        let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
        let source_attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
        let source_task_id = format!("proc-rec-task-{source_attempt_id}");
        client
            .command(
                "turn.attempt.bind",
                json!({"attempt_id": source_attempt_id, "task_id": source_task_id, "user_id": 7})
                    .as_object(),
                Some("bind-pr-1"),
                None,
            )
            .unwrap();
        let head = read_turn_record(&client, 7, conv_id, &turn_id).unwrap();
        let base_rev = head["projectionRevision"].as_u64().unwrap();

        let archive_id = format!("ckpt-{source_attempt_id}");
        let projection = Arc::new(LiveProjection::new(
            base_rev,
            1,
            String::new(),
            String::new(),
            Vec::new(),
        ));
        let store = StorageV2DurableStore::new(
            Arc::clone(&client),
            StorageIdentity {
                owner_user_id: 7,
                conversation_id: conv_id.into(),
                task_id: source_task_id.clone(),
                turn_id: turn_id.clone(),
                attempt_id: source_attempt_id.clone(),
            },
            CheckpointArchive {
                archive_id: archive_id.clone(),
                created_at_ms: now,
            },
            projection,
            Arc::new(NoopRequeue),
        )
        .unwrap();

        let user_msg = std::sync::Arc::new(Message::text(Role::User, "compute answer"));
        let checkpoint = build_checkpoint(
            &CheckpointInput {
                turn_id: &turn_id,
                attempt_id: &source_attempt_id,
                messages: &[user_msg],
                includes_current_run: true,
                unverified_inbox_delivery: false,
                repeatable_cut_call_ids: &[],
                content: "",
                thinking: "",
            },
            None,
        )
        .unwrap();
        store.save_checkpoint(&checkpoint).unwrap();

        let request_line = json!({
            "id": "case-pr-1",
            "boundary": "engine_session",
            "process": {"phase": "resume"},
            "input": {
                "model": "test-model",
                "user": "compute answer",
                "requests": [
                    {"kind": "text", "text": "recovered final answer"}
                ]
            }
        })
        .to_string()
            + "\n";

        // 1. Alive writer PID MUST be refused fail-closed before retiring source attempt!
        fs::write(
            data_root.join("handoff.json"),
            json!({
                "conversationId": conv_id,
                "turnId": turn_id,
                "sourceAttemptId": source_attempt_id,
                "sourceTaskId": source_task_id,
                "sourcePid": std::process::id(),
                "archiveId": archive_id,
                "consumedSteps": 0,
                "requestsBeforeCrash": [],
                "cutAnnouncedCalls": [],
            })
            .to_string(),
        )
        .unwrap();
        let mut alive_out = Vec::new();
        let alive_err = serve_process_recovery(
            &cfg_path,
            &data_root,
            Cursor::new(request_line.as_bytes()),
            &mut alive_out,
        )
        .unwrap_err();
        assert!(
            alive_err.contains("retire_dead_source_attempt failed"),
            "alive writer must be refused: {alive_err}"
        );
        let alive_frame: Value = serde_json::from_slice(&alive_out).unwrap();
        assert_eq!(alive_frame["id"], "case-pr-1");
        assert!(alive_frame["error"]
            .as_str()
            .unwrap()
            .contains("retire_dead_source_attempt"));

        // 2. Exited (dead) writer PID succeeds, retires source attempt, adopts checkpoint,
        //    executes successor attempt to terminal completion, and projects canonical parts!
        let dead_pid = dead_child_pid();
        fs::write(
            data_root.join("handoff.json"),
            json!({
                "conversationId": conv_id,
                "turnId": turn_id,
                "sourceAttemptId": source_attempt_id,
                "sourceTaskId": source_task_id,
                "sourcePid": dead_pid,
                "archiveId": archive_id,
                "consumedSteps": 0,
                "requestsBeforeCrash": [],
                "cutAnnouncedCalls": [],
            })
            .to_string(),
        )
        .unwrap();
        let mut ok_out = Vec::new();
        serve_process_recovery(
            &cfg_path,
            &data_root,
            Cursor::new(request_line.as_bytes()),
            &mut ok_out,
        )
        .expect("dead writer recovery must succeed");
        let answer: Value = serde_json::from_slice(&ok_out).unwrap();
        assert_eq!(answer["id"], "case-pr-1");
        assert_eq!(answer["recovery"]["storageAuthority"], "test-recovery-db");
        assert_eq!(answer["recovery"]["checkpoint"]["archiveId"], archive_id);
        assert_eq!(answer["recovery"]["checkpoint"]["turnId"], turn_id);
        assert_eq!(
            answer["recovery"]["checkpoint"]["attemptId"],
            source_attempt_id
        );

        let parts = answer["parts"].as_array().unwrap();
        let outcome_b64 = parts.iter().find(|p| p["name"] == "outcome").unwrap()["b64"]
            .as_str()
            .unwrap();
        let outcome_bytes = base64::engine::general_purpose::STANDARD
            .decode(outcome_b64)
            .unwrap();
        let outcome_json: Value = serde_json::from_slice(&outcome_bytes).unwrap();
        assert_eq!(outcome_json["status"], "done");
        assert_eq!(outcome_json["content"], "recovered final answer");
        assert_eq!(outcome_json["finishReason"], "stop");

        // 3. Stale plan replay with missing archiveId fails closed after successor superseded turn.
        fs::write(
            data_root.join("handoff.json"),
            json!({
                "conversationId": conv_id,
                "turnId": turn_id,
                "sourceAttemptId": source_attempt_id,
                "sourceTaskId": source_task_id,
                "sourcePid": dead_pid,
                "archiveId": "ckpt-nonexistent",
                "consumedSteps": 0,
                "requestsBeforeCrash": [],
                "cutAnnouncedCalls": [],
            })
            .to_string(),
        )
        .unwrap();
        let mut replay_out = Vec::new();
        let replay_err = serve_process_recovery(
            &cfg_path,
            &data_root,
            Cursor::new(request_line.as_bytes()),
            &mut replay_out,
        )
        .unwrap_err();
        assert!(
            replay_err.contains("retire_dead_source_attempt failed")
                || replay_err.contains("open_accepted_successor failed")
                || replay_err.contains("verify_and_adopt_checkpoint failed"),
            "stale replay must fail closed: {replay_err}"
        );
    }

    #[test]
    fn recovery_command_ids_preserve_short_and_match_bootstrap_turn_fallbacks() {
        let limit = tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES;
        assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, limit);

        assert_eq!(retire_source_command_id("att-1"), "retire-att-1");
        assert_eq!(restart_resume_command_id("att-1"), "restart-resume:att-1");

        // `retire-` preserves exact 200-byte candidate and hashes at 201+.
        let retire_200 = "a".repeat(limit - "retire-".len());
        assert_eq!(
            retire_source_command_id(&retire_200),
            format!("retire-{retire_200}")
        );
        let retire_201 = "a".repeat(limit - "retire-".len() + 1);
        let retire_utf8 = "测".repeat(67);
        for attempt_id in [
            retire_201.as_str(),
            retire_utf8.as_str(),
            "att\r1",
            "att\n1",
            "att\x001",
            "att\x7f1",
        ] {
            let cmd = retire_source_command_id(attempt_id);
            let expected = format!(
                "retire:h:{}",
                tofu_bytes_util::sha256_hex(format!("retire-{attempt_id}").as_bytes())
            );
            assert_eq!(cmd, expected);
            assert!(cmd.len() <= limit);
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
            assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
        }

        // `restart-resume:` preserves 191 bytes (191 + ":dispatch".len() == 200) and
        // hashes across 192..=200 (and 201+) matching `bootstrap_turn::restart_initial_command_id`.
        let max_legacy_restart = limit - RESTART_DISPATCH_SUFFIX.len();
        let restart_191 = "b".repeat(max_legacy_restart - RESTART_RESUME_COMMAND_PREFIX.len());
        assert_eq!(
            restart_resume_command_id(&restart_191),
            format!("{RESTART_RESUME_COMMAND_PREFIX}{restart_191}")
        );
        for total_len in (max_legacy_restart + 1)..=(limit + 1) {
            let attempt_id = "b".repeat(total_len - RESTART_RESUME_COMMAND_PREFIX.len());
            let cmd = restart_resume_command_id(&attempt_id);
            let legacy = format!("{RESTART_RESUME_COMMAND_PREFIX}{attempt_id}");
            let expected = format!(
                "{RESTART_RESUME_COMMAND_PREFIX}h:{}",
                tofu_bytes_util::sha256_hex(legacy.as_bytes())
            );
            assert_eq!(cmd, expected, "total_len={total_len}");
            assert!(cmd.starts_with(RESTART_RESUME_COMMAND_PREFIX));
            assert!(cmd.len() + RESTART_DISPATCH_SUFFIX.len() <= limit);
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
            assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
        }
        for attempt_id in [
            "att\r1",
            "att\n1",
            "att\x001",
            "att\x7f1",
            retire_utf8.as_str(),
        ] {
            let cmd = restart_resume_command_id(attempt_id);
            let legacy = format!("{RESTART_RESUME_COMMAND_PREFIX}{attempt_id}");
            assert_eq!(
                cmd,
                format!(
                    "{RESTART_RESUME_COMMAND_PREFIX}h:{}",
                    tofu_bytes_util::sha256_hex(legacy.as_bytes())
                )
            );
            assert!(cmd.starts_with(RESTART_RESUME_COMMAND_PREFIX));
            assert!(cmd.len() + RESTART_DISPATCH_SUFFIX.len() <= limit);
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()));
            assert!(tofu_db::receipt::command_receipt_key(&cmd).is_ok());
        }
    }

    #[test]
    fn serve_process_recovery_rejects_oversized_line_without_reading_past_limit() {
        use std::io::Read;
        use std::sync::atomic::AtomicUsize;

        struct CountingRepeatBufRead {
            fill: u8,
            total: usize,
            pos: usize,
            chunk: [u8; 4096],
            consumed: Arc<AtomicUsize>,
        }

        impl CountingRepeatBufRead {
            fn new(fill: u8, total: usize, consumed: Arc<AtomicUsize>) -> Self {
                Self {
                    fill,
                    total,
                    pos: 0,
                    chunk: [fill; 4096],
                    consumed,
                }
            }
        }

        impl Read for CountingRepeatBufRead {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let rem = self.total.saturating_sub(self.pos);
                let n = rem.min(buf.len());
                buf[..n].fill(self.fill);
                self.pos += n;
                self.consumed.fetch_add(n, Ordering::SeqCst);
                Ok(n)
            }
        }

        impl BufRead for CountingRepeatBufRead {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                let rem = self.total.saturating_sub(self.pos);
                let n = rem.min(self.chunk.len());
                Ok(&self.chunk[..n])
            }

            fn consume(&mut self, amt: usize) {
                let rem = self.total.saturating_sub(self.pos);
                let n = amt.min(rem);
                self.pos += n;
                self.consumed.fetch_add(n, Ordering::SeqCst);
            }
        }

        let limit = super::super::checkpoint::MAX_CHECKPOINT_VIEW_BYTES;
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("storage.json");
        let token_hex: String = PR_SECRET.iter().map(|b| format!("{b:02x}")).collect();
        fs::write(
            &cfg_path,
            json!({
                "host": "127.0.0.1",
                "port": 1,
                "owner_user_id": 1,
                "tenant_id": 1,
                "token_hex": token_hex,
                "authority_id": "test-bounded-stdin",
            })
            .to_string(),
        )
        .unwrap();

        // Oversized ASCII line via `serve_process_recovery` stops at `limit + 1`.
        let consumed = Arc::new(AtomicUsize::new(0));
        let reader = CountingRepeatBufRead::new(b'a', limit + 64 * 1024, Arc::clone(&consumed));
        let mut out = Vec::new();
        let err = serve_process_recovery(&cfg_path, tmp.path(), reader, &mut out)
            .expect_err("oversized stdin line must fail");
        assert!(err.contains("exceeds"), "unexpected error: {err}");
        assert_eq!(
            consumed.load(Ordering::SeqCst),
            limit + 1,
            "must not consume past limit + 1"
        );
        assert!(out.is_empty());

        // Oversized invalid UTF-8 is rejected with `InvalidData` length error BEFORE UTF-8 decode.
        let consumed_bad = Arc::new(AtomicUsize::new(0));
        let bad_reader =
            CountingRepeatBufRead::new(0xff, limit + 64 * 1024, Arc::clone(&consumed_bad));
        let io_err = read_process_recovery_request_line(bad_reader)
            .expect_err("oversized invalid UTF-8 must fail");
        assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
        assert!(
            io_err.to_string().contains("exceeds"),
            "expected length rejection before UTF-8 decode, got: {io_err}"
        );
        assert_eq!(consumed_bad.load(Ordering::SeqCst), limit + 1);

        // Short invalid UTF-8 fails with `InvalidData`.
        let short_bad = read_process_recovery_request_line(Cursor::new(b"\xff\xfe\n"))
            .expect_err("invalid UTF-8 line must fail");
        assert_eq!(short_bad.kind(), io::ErrorKind::InvalidData);

        // Exact `limit`-byte valid JSON line is accepted.
        let prefix = br#"{"id":"ok-exact","boundary":"other"}"#;
        let mut exact = Vec::with_capacity(limit);
        exact.extend_from_slice(prefix);
        exact.resize(limit - 1, b' ');
        exact.push(b'\n');
        assert_eq!(exact.len(), limit);
        let mut exact_out = Vec::new();
        serve_process_recovery(&cfg_path, tmp.path(), Cursor::new(exact), &mut exact_out)
            .expect("exact limit-byte JSON line must succeed");
        let reply: Value = serde_json::from_slice(&exact_out).unwrap();
        assert_eq!(reply["id"], json!("ok-exact"));
        assert!(reply["unsupported"].is_string());
    }

    #[test]
    fn bounded_receipt_command_id_preserves_clean_and_hashes_overflow_or_control() {
        assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, 200);
        assert_eq!(u64::MAX.to_string().len(), 20);
        let is_hex_64 =
            |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));

        // Short clean candidate and exact 200-byte ASCII/UTF-8 candidates stay verbatim.
        assert_eq!(
            bounded_receipt_command_id("k", 7, "k:conv-1:1".to_owned(), &["conv-1", "1"]),
            "k:conv-1:1"
        );
        let exact_ascii = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(
            bounded_receipt_command_id("k", 7, exact_ascii.clone(), &["s"]),
            exact_ascii
        );
        let exact_utf8 = format!("aa{}", "中".repeat(66));
        assert_eq!(exact_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(
            bounded_receipt_command_id("k", 7, exact_utf8.clone(), &["s"]),
            exact_utf8
        );

        // 201-byte ASCII hashes canonical JSON `[kind, owner_user_id, ...scope_parts]`.
        let over_ascii = "a".repeat(MAX_RECEIPT_COMMAND_ID_BYTES + 1);
        let expected_digest = tofu_bytes_util::sha256_hex(
            &serde_json::to_vec(&json!(["queue-clear", 7_u64, "conv-1", "q-1"])).unwrap(),
        );
        assert_eq!(
            bounded_receipt_command_id("queue-clear", 7, over_ascii.clone(), &["conv-1", "q-1"]),
            format!("queue-clear:7:{expected_digest}")
        );

        // 201-byte UTF-8 and ASCII control bytes hash cleanly.
        let over_utf8 = "中".repeat(67);
        assert_eq!(over_utf8.len(), MAX_RECEIPT_COMMAND_ID_BYTES + 1);
        for candidate in [
            over_utf8.as_str(),
            "ok\r\nbad",
            "ok\r1",
            "ok\n1",
            "ok\x001",
            "ok\x1f1",
            "ok\x7f1",
        ] {
            let out = bounded_receipt_command_id("kind", 7, candidate.to_owned(), &[candidate]);
            assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{candidate:?}");
            assert!(!out.bytes().any(|b| b.is_ascii_control()), "{candidate:?}");
            assert!(is_hex_64(out.strip_prefix("kind:7:").unwrap()));
        }

        // Distinct owners and JSON-array boundaries yield distinct digests.
        assert_ne!(
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b"])
                .strip_prefix("k:7:")
                .unwrap(),
            bounded_receipt_command_id("k", 8, over_ascii.clone(), &["a", "b"])
                .strip_prefix("k:8:")
                .unwrap(),
        );
        assert_ne!(
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a:b", "c"]),
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b:c"]),
        );
        assert_ne!(
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a,b", "c"]),
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b,c"]),
        );
        assert_ne!(
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a\x001b", "c"]),
            bounded_receipt_command_id("k", 7, over_ascii.clone(), &["a", "b\x001c"]),
        );

        // `safe_kind` boundary against `u64::MAX` (114 kept -> exact 200; 115 / UTF-8 / control / empty -> "cmd").
        let max_kind = "k".repeat(114);
        let at_limit = bounded_receipt_command_id(&max_kind, u64::MAX, over_ascii.clone(), &["s"]);
        assert_eq!(at_limit.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_limit.starts_with(&format!("{max_kind}:{}:", u64::MAX)));

        let long_a = "a".repeat(115);
        let long_b = "b".repeat(250);
        let fb_a = bounded_receipt_command_id(&long_a, u64::MAX, over_ascii.clone(), &["s"]);
        let fb_b = bounded_receipt_command_id(&long_b, u64::MAX, over_ascii.clone(), &["s"]);
        let fb_utf8 =
            bounded_receipt_command_id(&"中".repeat(39), u64::MAX, over_ascii.clone(), &["s"]);
        let fb_ctrl_a =
            bounded_receipt_command_id("bad\nkind", u64::MAX, over_ascii.clone(), &["s"]);
        let fb_ctrl_b =
            bounded_receipt_command_id("bad\x001kind", u64::MAX, over_ascii.clone(), &["s"]);
        let fb_empty = bounded_receipt_command_id("", u64::MAX, over_ascii, &["s"]);
        let cmd_prefix = format!("cmd:{}:", u64::MAX);
        for out in [&fb_a, &fb_b, &fb_utf8, &fb_ctrl_a, &fb_ctrl_b, &fb_empty] {
            assert!(out.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{out}");
            assert!(!out.bytes().any(|b| b.is_ascii_control()), "{out:?}");
            assert!(is_hex_64(out.strip_prefix(&cmd_prefix).unwrap()), "{out}");
        }
        assert_ne!(fb_a, fb_b);
        assert_ne!(fb_ctrl_a, fb_ctrl_b);
    }
}
