//! Live Turn projection, wake sink, artifact offloader, approval gate, durable store, and heartbeat guard.

use super::*;

/// The live Turn projection owner used by the resident engine. Exposed so a
/// composed host can bind the same projection to `StorageV2DurableStore`
/// instead of growing a second projection implementation.
pub struct LiveProjection {
    pub(super) planner: bool,
    next_sequence: AtomicU64,
    next_revision: AtomicU64,
    pub(super) state: Mutex<ProjectionAccumulator>,
}

pub(super) struct ProjectionAccumulator {
    content: String,
    thinking: String,
    tool_rounds: Vec<Value>,
    file_changes: BTreeMap<String, Value>,
    file_task: Option<String>,
    file_undo_operation: Option<String>,
    file_undo_exclusive: bool,
    rolled_back: Vec<Value>,
    usage: TurnUsageTotals,
    projection_initialized: bool,
}

impl LiveProjection {
    pub fn new(
        base_revision: u64,
        next_sequence: u64,
        initial_content: String,
        initial_thinking: String,
        initial_tool_rounds: Vec<Value>,
    ) -> Self {
        let file_undo_exclusive = initial_tool_rounds.is_empty();
        Self {
            planner: false,
            next_sequence: AtomicU64::new(next_sequence.max(1)),
            next_revision: AtomicU64::new(base_revision),
            state: Mutex::new(ProjectionAccumulator {
                content: initial_content,
                thinking: initial_thinking,
                tool_rounds: initial_tool_rounds,
                file_changes: BTreeMap::new(),
                file_task: None,
                file_undo_operation: None,
                file_undo_exclusive,
                rolled_back: Vec::new(),
                usage: TurnUsageTotals::default(),
                projection_initialized: false,
            }),
        }
    }
}

impl LiveProjection {
    pub(super) fn with_planner(mut self, planner: bool) -> Self {
        self.planner = planner;
        self
    }

    pub(super) fn with_recovery_history(
        self,
        usage: TurnUsageTotals,
        rolled_back: Vec<Value>,
    ) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.usage = usage;
            state.rolled_back = rolled_back;
        }
        self
    }
}

impl StorageProjection for LiveProjection {
    fn prepare(
        &self,
        identity: &StorageIdentity,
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
                    ops.push(json!({
                        "op": "append_text",
                        "path": ["content"],
                        "value": content_chunk,
                    }));
                }
                if !thinking_chunk.is_empty() {
                    ops.push(json!({
                        "op": "append_text",
                        "path": ["thinking"],
                        "value": thinking_chunk,
                    }));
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
            Some("stdin_request") => {
                let round = json!({
                    "roundNum": event["roundNum"],
                    "toolCallId": event["toolCallId"],
                    "toolName": "run_command",
                    "status": "awaiting_stdin",
                    "stdinId": event["stdinId"],
                    "stdinPrompt": event["prompt"],
                });
                if let Some(previous) = guard.tool_rounds.iter_mut().rev().find(|previous| {
                    previous["toolCallId"] == event["toolCallId"]
                        && previous["roundNum"] == event["roundNum"]
                        && previous["stdinId"].is_string()
                }) {
                    *previous = round;
                } else {
                    guard.tool_rounds.push(round);
                }
            }
            Some("stdin_resolved") => {
                if let Some(waiting) = guard.tool_rounds.iter_mut().find(|round| {
                    round["stdinId"] == event["stdinId"] && round["status"] == "awaiting_stdin"
                }) {
                    waiting["status"] = json!("running");
                }
            }
            Some("human_guidance_request")
                if event["guidanceId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("hg_")) =>
            {
                guard.tool_rounds.push(json!({
                    "roundNum": event["roundNum"],
                    "toolCallId": event["toolCallId"],
                    "toolName": "ask_human",
                    "status": "awaiting_human",
                    "guidanceId": event["guidanceId"],
                    "guidanceType": event["responseType"],
                    "guidanceQuestion": event["question"],
                    "guidanceOptions": event["options"],
                }));
            }
            Some("tool_effect") => {
                let effect = &event["executionEffect"];
                let state = effect["state"].as_str().unwrap_or("");
                let reference = &effect["reconciliation"];
                let file_tool = event["toolName"]
                    .as_str()
                    .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement);
                let journaled = file_tool && reference["kind"] == "project_file_write";
                if effect["recovery"] != "read_only" {
                    let operation = effect["operationId"].as_str().filter(|id| !id.is_empty());
                    if !file_tool
                        || operation.is_none()
                        || guard
                            .file_undo_operation
                            .as_deref()
                            .is_some_and(|known| Some(known) != operation)
                    {
                        guard.file_undo_exclusive = false;
                    } else if let Some(operation) = operation {
                        guard
                            .file_undo_operation
                            .get_or_insert_with(|| operation.to_owned());
                    }
                }
                if journaled && state == "entered" {
                    guard.tool_rounds.push(json!({
                        "roundNum":event["roundNum"],"toolCallId":event["toolCallId"],"toolName":event["toolName"],
                        "taskId":reference["taskId"],"attemptId":identity.attempt_id,
                        "executionEffect":effect,"status":"running",
                    }));
                }
                if journaled && state == "returned" && event["isError"] == false {
                    if let (Some(path), Some(task)) =
                        (reference["path"].as_str(), reference["taskId"].as_str())
                    {
                        if guard
                            .file_task
                            .as_deref()
                            .is_none_or(|current| current == task)
                        {
                            guard.file_task.get_or_insert_with(|| task.to_owned());
                            let creation = event["toolContent"].as_str().and_then(|result| {
                                tofu_project::modifications_cmd_core::settled_creation_status(
                                    reference, result,
                                )
                            });
                            if creation.is_some() {
                                guard.file_undo_exclusive = false;
                            }
                            if creation != Some(false) {
                                guard.file_changes.insert(path.to_owned(), json!({
                                    "changeId":reference["changeId"],"path":path,
                                    "rootPath":reference["basePath"],
                                    "action":if creation == Some(true) { "created" } else { "written" },
                                }));
                            }
                        }
                    }
                }
                if matches!(state, "returned" | "not_started" | "unknown") {
                    let finished = json!({
                        "toolCallId": event["toolCallId"],
                        "toolName": event["toolName"],
                        "executionEffect": event["executionEffect"],
                        "toolContent": event["toolContent"],
                        "status": if event["isError"] == true { "error" } else { "done" },
                    });
                    if let Some(prompt) = guard.tool_rounds.iter_mut().rev().find(|round| {
                        (journaled
                            && round["executionEffect"]["operationId"] == effect["operationId"])
                            || (round["toolCallId"] == event["toolCallId"]
                                && (round["status"] == "awaiting_human"
                                    || (round["stdinId"].is_string()
                                        && matches!(
                                            round["status"].as_str(),
                                            Some("awaiting_stdin" | "running")
                                        ))))
                    }) {
                        prompt
                            .as_object_mut()
                            .expect("guidance round is an object")
                            .extend(
                                finished
                                    .as_object()
                                    .expect("finished round is an object")
                                    .clone(),
                            );
                    } else {
                        guard.tool_rounds.push(finished);
                    }
                }
            }
            Some("round_usage") => {
                let round_num = event.get("roundNum").and_then(Value::as_u64).unwrap_or(1) as u32;
                let model = event.get("model").and_then(Value::as_str).unwrap_or("");
                let tag = event.get("tag").and_then(Value::as_str).unwrap_or("R1");
                if let Some(raw_usage) = event.get("usage") {
                    let _ = guard.usage.record_round(round_num, model, tag, raw_usage);
                }
            }
            _ => {}
        }
        let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
        let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
        let usage_json = guard.usage.to_projection_json();
        let mut projection = json!({
            "content": guard.content,
            "thinking": guard.thinking,
            "toolRounds": guard.tool_rounds,
            "usage": usage_json,
        })
        .as_object()
        .unwrap()
        .clone();
        if let Some(task) = &guard.file_task {
            // The Conversation Sync contract bounds projected file rows to 512.
            const MAX_PROJECTED_FILE_CHANGES: usize = 512;
            let count = guard.file_changes.len();
            projection.insert("fileChanges".into(), json!({
                "blockId":"file-changes","taskId":task,"count":count,"state":"applied","undoAvailable":false,
                "truncated":count > MAX_PROJECTED_FILE_CHANGES,
                "files":guard.file_changes.values().take(MAX_PROJECTED_FILE_CHANGES).collect::<Vec<_>>(),
            }));
        }
        if !guard.rolled_back.is_empty() {
            projection.insert("rolledBack".into(), json!(guard.rolled_back));
        }
        let mut attempt_error = Value::Null;
        let (status, event_type, settlement) = if let Some(summary) = terminal {
            let status = match summary.get("status").and_then(Value::as_str) {
                Some("aborted" | "interrupted") => "interrupted",
                Some("error") => "failed",
                _ => "completed",
            };
            if status == "completed"
                && guard.file_undo_exclusive
                && guard.file_changes.len() == 1
                && guard
                    .file_changes
                    .values()
                    .next()
                    .and_then(|file| file["changeId"].as_str())
                    == guard.file_undo_operation.as_deref()
            {
                if let Some(file_changes) = projection.get_mut("fileChanges") {
                    file_changes["undoAvailable"] = json!(true);
                }
            }
            let finish_reason = event
                .get("finishReason")
                .or_else(|| summary.get("finishReason"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut settlement_map = Map::new();
            settlement_map.insert("outcome".into(), Value::from(status));
            let user_stopped = summary["status"] == "aborted" && finish_reason == "aborted";
            if self.planner && status == "completed" && finish_reason == "stop" {
                if let Some(plan) = tofu_core_utils::turn_contracts::proposed_plan_document(
                    None,
                    true,
                    projection.get("content"),
                ) {
                    projection.insert("proposedPlan".into(), plan);
                }
            }
            settlement_map.insert("finishReason".into(), finish_reason);
            if summary["usageComplete"] == false {
                projection.insert("usageComplete".into(), Value::Bool(false));
                if guard.usage.rounds == 0 {
                    projection.remove("usage");
                } else {
                    settlement_map.insert("usage".into(), guard.usage.to_projection_json());
                }
            } else {
                settlement_map.insert("usage".into(), guard.usage.to_projection_json());
            }
            let error = &event["error"];
            if error["kind"] == "budget_exceeded" {
                if let Some(
                    detail @ (attended_deadline::EXCEEDED
                    | super::super::session::attended_tool_budget::EXHAUSTED
                    | super::super::session::attended_tool_budget::UNAVAILABLE),
                ) = error["detail"].as_str()
                {
                    settlement_map.insert("cause".into(), json!(detail));
                    attempt_error = json!({
                        "code": "budget_exceeded",
                        "kind": "budget_exceeded",
                        "message": detail,
                        "detail": detail,
                    });
                    settlement_map.insert("error".into(), attempt_error.clone());
                }
            }
            if attempt_error.is_null() && error.is_object() {
                if let Some(kind) = error
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let raw_detail = error
                        .get("detail")
                        .or_else(|| error.get("message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    let bounded_detail: String = raw_detail.chars().take(1200).collect();
                    let message = if bounded_detail.is_empty() {
                        kind.to_owned()
                    } else {
                        bounded_detail.clone()
                    };
                    let retryable =
                        matches!(kind, "network" | "ratelimit" | "timeout" | "upstream_error");
                    attempt_error = json!({
                        "kind": kind,
                        "code": kind,
                        "message": message,
                        "detail": bounded_detail,
                        "retryable": retryable,
                        "source": "tofu-engine",
                    });
                    settlement_map.insert("error".into(), attempt_error.clone());
                }
            }
            if status == "interrupted" {
                let (cause, evidence) = if user_stopped {
                    ("user_abort", "user_abort")
                } else {
                    ("server_restart", "system_recovery")
                };
                settlement_map.insert("cause".into(), json!(cause));
                settlement_map.insert("evidence".into(), json!(evidence));
                settlement_map.insert(
                    "resumeOptions".into(),
                    json!([
                        {"operation": "continue", "anchor": {}},
                        {"operation": "checkpoint_resume", "anchor": {}},
                    ]),
                );
            }
            (
                status.to_owned(),
                "terminal_settlement".to_owned(),
                settlement_map,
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
            error: attempt_error,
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

pub(super) struct NoopRequeue;

impl SteerRequeue for NoopRequeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }
    fn requeue(&self, _: &StorageIdentity, _: &Value, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

const CONVERSATION_WAKE_NAMESPACE: &str = "conversation_wake_v1";

/// Publishes best-effort owner-scoped conversation wake notifications into
/// `tofu-db` on milestone & terminal Turn events so SSE/push mirrors wake
/// promptly without ever blocking or failing Turn settlement.
pub(super) struct ConversationWakeSink {
    pub(super) client: Arc<StorageV2Client>,
    pub(super) owner_user_id: u64,
    pub(super) conversation_id: String,
    pub(super) task_id: String,
    pub(super) attempt_id: String,
    wake_seq: AtomicU64,
}

impl ConversationWakeSink {
    pub(super) fn new(
        client: Arc<StorageV2Client>,
        owner_user_id: u64,
        conversation_id: impl Into<String>,
        task_id: impl Into<String>,
        attempt_id: impl Into<String>,
    ) -> Self {
        Self {
            client,
            owner_user_id,
            conversation_id: conversation_id.into(),
            task_id: task_id.into(),
            attempt_id: attempt_id.into(),
            wake_seq: AtomicU64::new(1),
        }
    }
}

impl EventSink for ConversationWakeSink {
    fn publish(&self, event: &Value) {
        let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        if !matches!(
            ev_type,
            "done"
                | "aborted"
                | "error"
                | "stdin_request"
                | "stdin_resolved"
                | "human_guidance_request"
                | "approval_required"
                | "compaction_done"
                | "tool_complete"
                | "round_usage"
        ) {
            return;
        }
        let seq = self.wake_seq.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let payload = json!({
            "namespace": CONVERSATION_WAKE_NAMESPACE,
            "key": self.conversation_id,
            "value": {
                "owner_user_id": self.owner_user_id,
                "conversation_id": self.conversation_id,
                "task_id": self.task_id,
                "attempt_id": self.attempt_id,
                "event_type": ev_type,
                "seq": event.get("seq").cloned().unwrap_or(Value::Null),
                "updated_at_ms": now_ms,
            },
        });
        let cmd_id = format!("conv-wake:{}:{seq}", self.attempt_id);
        if let Err(err) =
            self.client
                .command("record.put", payload.as_object(), Some(&cmd_id), None)
        {
            eprintln!(
                "tofu-engine serve: failed publishing conversation wake ({ev_type}) for {}: {err}",
                self.conversation_id
            );
        }
    }
}

/// Offloads oversized tool outputs directly to owner-scoped `subagent_artifact_v1`
/// records readable via `read_artifact`.
pub struct StorageArtifactOffloader {
    pub(super) client: Arc<StorageV2Client>,
    pub(super) owner_user_id: u64,
    pub(super) conversation_id: String,
    pub(super) task_id: String,
    pub(super) attempt_id: String,
    pub(super) seq: AtomicU64,
}

impl StorageArtifactOffloader {
    pub fn new(
        client: Arc<StorageV2Client>,
        owner_user_id: u64,
        conversation_id: impl Into<String>,
        task_id: impl Into<String>,
        attempt_id: impl Into<String>,
    ) -> Self {
        Self {
            client,
            owner_user_id,
            conversation_id: conversation_id.into(),
            task_id: task_id.into(),
            attempt_id: attempt_id.into(),
            seq: AtomicU64::new(1),
        }
    }
}

impl ArtifactOffloadPort for StorageArtifactOffloader {
    fn offload_tool_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<String, String> {
        let idx = self.seq.fetch_add(1, Ordering::Relaxed);
        let content_digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let identity = json!([self.task_id, tool_name, tool_call_id, idx, content_digest]);
        let artifact_key = format!(
            "tool-{:x}",
            Sha256::digest(serde_json::to_vec(&identity).expect("native tool archive identity"))
        );
        let scoped = !self.conversation_id.is_empty();
        let mut payload = if scoped {
            let mut payload = tofu_contracts::tool_archive_records::request(
                self.owner_user_id,
                &self.conversation_id,
                &artifact_key,
            );
            payload.insert("expected_version".into(), 0.into());
            payload
        } else {
            Map::from_iter([
                ("namespace".into(), ARTIFACT_NAMESPACE.into()),
                ("key".into(), format!("global:{artifact_key}").into()),
            ])
        };
        payload.insert(
            "value".into(),
            json!({
                "key": artifact_key,
                "owner_user_id": self.owner_user_id,
                "conversation_id": self.conversation_id,
                "tool_name": tool_name,
                "tool_call_id": tool_call_id,
                "task_id": self.task_id,
                "content_sha256": content_digest,
                "content": content,
                "tags": ["tool_offload", tool_name],
                "updated_at_ms": now_unix_ms(),
            }),
        );
        let cmd_id = format!("artifact-offload:{}:{artifact_key}", self.attempt_id);
        let receipt = self
            .client
            .command("record.put", Some(&payload), Some(&cmd_id), None)
            .map_err(|err| err.message)?;
        if scoped && receipt["version"] != 1 {
            return Err("The tool archive write was not acknowledged".into());
        }
        Ok(artifact_key)
    }
}

/// Interactive human-approval gate backed by `PendingHumanGateRegistry` and
/// `ActiveTurnRegistry` (`command_control_v1` `guidance_answer`).
pub(super) struct ResidentApprovalGate {
    pub(super) require_tools: HashSet<String>,
    pub(super) owner_user_id: u64,
    pub(super) task_id: String,
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) human_gates: Arc<PendingHumanGateRegistry>,
}

impl ApprovalGatePort for ResidentApprovalGate {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        self.require_tools.contains("*") || self.require_tools.contains(&call.name)
    }

    fn await_approval(
        &self,
        guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        let Some(waiter) = self
            .human_gates
            .open_gate(self.owner_user_id, guidance_id, cancel)
        else {
            return ApprovalDecision::Denied("human guidance ID is already pending".into());
        };
        self.registry.set_status(&self.task_id, "waiting_human");
        let answer = loop {
            if cancel.is_cancelled() {
                break None;
            }
            if let Some(direct) = self
                .registry
                .drain_guidance_answers(&self.task_id)
                .into_iter()
                .next()
            {
                break Some(direct);
            }
            if let Some(ans) = waiter.wait_timeout(Duration::from_millis(50)) {
                break Some(ans);
            }
        };
        self.registry.set_status(&self.task_id, "running");
        match answer {
            None => ApprovalDecision::Cancelled,
            Some(resp) => {
                let norm = resp.trim().to_ascii_lowercase();
                if matches!(
                    norm.as_str(),
                    "approve" | "approved" | "yes" | "y" | "allow" | "ok" | "true"
                ) {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Denied(format!(
                        "human denied approval for tool {:?}: {}",
                        call.name,
                        resp.trim()
                    ))
                }
            }
        }
    }
}

/// Bridges `StorageV2DurableStore` with live steers enqueued over
/// `command_control_v1` in [`ActiveTurnRegistry`].
pub(super) struct ResidentDurableStore {
    pub(super) inner: StorageV2DurableStore,
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) task_id: String,
    live_steers: Mutex<Vec<Value>>,
    pub(super) working_view: Option<working_view::WorkingView>,
}

impl ResidentDurableStore {
    pub(super) fn new(
        inner: StorageV2DurableStore,
        registry: Arc<ActiveTurnRegistry>,
        task_id: String,
    ) -> Self {
        Self {
            inner,
            registry,
            task_id,
            live_steers: Mutex::new(Vec::new()),
            working_view: None,
        }
    }
}

impl DurableStore for ResidentDurableStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_intent(intent)
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_settlement(settlement)
    }

    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
        self.inner.save_checkpoint(checkpoint)
    }

    fn save_compaction_archive(&self, archive: &Value) -> Result<(), StoreError> {
        self.inner.save_compaction_archive(archive)
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.inner.record_events(events)
    }

    fn record_event_sequences(&self, events: &[Value]) -> Result<Option<Vec<u64>>, StoreError> {
        self.inner.record_event_sequences(events)
    }

    fn stage_completed_model_view(
        &self,
        turn_id: &str,
        model: &str,
        content: &str,
        messages: &[Message],
        compacted: bool,
        applied_scheduled_request: Option<&str>,
    ) {
        if let Some(candidate) = self.working_view.as_ref().and_then(|view| {
            view.candidate(
                messages,
                model,
                compacted,
                applied_scheduled_request,
                turn_id,
                content,
            )
        }) {
            self.inner.stage_model_continuation(candidate);
        }
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        self.inner.settle_terminal(terminal, projection)
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        let mut combined = self.inner.take_steers()?;
        let freshly_drained = self.registry.drain_steers(&self.task_id);
        let mut live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
        live.extend(freshly_drained);
        let mut seen: HashSet<String> = combined
            .iter()
            .filter_map(|v| v.get("blockId").and_then(Value::as_str).map(str::to_owned))
            .collect();
        for record in live.iter() {
            if let Some(block_id) = record.get("blockId").and_then(Value::as_str) {
                if seen.insert(block_id.to_owned()) {
                    combined.push(record.clone());
                }
            }
        }
        Ok(combined)
    }

    fn read_router_report_steer(
        &self,
        witness: &tofu_contracts::router_report_notice::SteerWitness,
        command: &str,
        preview: &str,
    ) -> Result<Option<String>, StoreError> {
        self.inner
            .read_router_report_steer(witness, command, preview)
    }

    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let delivered_ids: HashSet<&str> = steers
            .iter()
            .filter_map(|s| s.get("blockId").and_then(Value::as_str))
            .collect();
        {
            let mut live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
            for record in live.iter_mut() {
                if record
                    .get("blockId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| delivered_ids.contains(id))
                {
                    record["deliveryState"] = json!("delivered");
                }
            }
        }
        self.inner.confirm_steers(steers)
    }

    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let live_ids: HashSet<String> = {
            let live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
            live.iter()
                .filter_map(|r| r.get("blockId").and_then(Value::as_str).map(str::to_owned))
                .collect()
        };
        let storage_only: Vec<Value> = steers
            .iter()
            .filter(|s| {
                s.get("blockId")
                    .and_then(Value::as_str)
                    .is_none_or(|id| !live_ids.contains(id))
            })
            .cloned()
            .collect();
        if !storage_only.is_empty() {
            self.inner.requeue_steers(&storage_only)?;
        }
        Ok(())
    }
}

pub(super) type ResidentStreamingProvider = ResilientStreamingProvider<Arc<HttpStreamingTransport>>;

pub(super) struct HeartbeatGuard {
    pub(super) done: Arc<(Mutex<bool>, Condvar)>,
    pub(super) thread: Option<JoinHandle<()>>,
}

impl HeartbeatGuard {
    pub(super) fn start(
        client: Arc<StorageV2Client>,
        task_id: String,
        claim: WorkerClaim,
        cancel: CancelToken,
    ) -> Self {
        Self::start_with_shutdown(client, task_id, claim, cancel, None)
    }

    pub(super) fn start_with_shutdown(
        client: Arc<StorageV2Client>,
        task_id: String,
        claim: WorkerClaim,
        cancel: CancelToken,
        shutdown: Option<Arc<AtomicBool>>,
    ) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_clone = Arc::clone(&done);
        let thread = thread::spawn(move || {
            let mut seq: u64 = 1;
            let interval = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
            let (lock, cv) = &*done_clone;
            loop {
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = cv
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    break;
                }
                drop(guard);
                if shutdown
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst))
                {
                    cancel.cancel("server_shutdown");
                    break;
                }
                let cmd_id = format!("hb:{}:{}:{seq}", task_id, claim.fencing_token);
                seq += 1;
                match heartbeat_worker_job(
                    &client,
                    &task_id,
                    &claim,
                    now_unix_ms(),
                    WORKER_LEASE_MS,
                    0,
                    &cmd_id,
                ) {
                    Ok(reply) => {
                        if reply.get("ok") == Some(&Value::Bool(false)) {
                            cancel.cancel("worker_lease_lost");
                            break;
                        }
                        if worker_cancellation_requested(&reply["job"]) {
                            let reason = reply
                                .get("job")
                                .and_then(|j| j.get("cancelReason"))
                                .and_then(Value::as_str)
                                .filter(|r| !r.is_empty())
                                .unwrap_or("attempt_stopped_by_user");
                            cancel.cancel(reason);
                        }
                    }
                    Err(err) if !err.transient => {
                        cancel.cancel("worker_lease_lost");
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
        Self {
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.done;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod checkpoint_projection_tests {
    use super::*;

    #[test]
    fn rewound_projection_keeps_the_draft_out_of_the_live_reply() {
        let source = json!([{"attemptId":"source","content":"Abandoned draft"}]);
        let projection = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new())
            .with_recovery_history(
                TurnUsageTotals {
                    input_tokens: 90,
                    ..Default::default()
                },
                source.as_array().unwrap().clone(),
            );
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "successor".into(),
        };
        let delta = projection
            .prepare(
                &identity,
                &json!({"type":"delta","content":"New answer"}),
                None,
            )
            .unwrap();
        assert_eq!(delta.projection["content"], "New answer");
        assert_eq!(delta.projection["usage"]["inputTokens"], 90);
        assert_eq!(delta.projection["rolledBack"], source);
        let completed = projection
            .prepare(
                &identity,
                &json!({"type":"done","finishReason":"stop"}),
                Some(&json!({"status":"completed"})),
            )
            .unwrap();
        assert_eq!(completed.projection["content"], "New answer");
        assert_eq!(completed.projection["rolledBack"], source);
    }

    #[test]
    fn live_projection_emits_append_text_patches_after_initialization() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };
        let first = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Hello"}),
                None,
            )
            .unwrap();
        assert!(first.patch_operations.is_none());
        assert_eq!(first.projection["content"], "Hello");

        let second = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": " world", "thinking": "step1"}),
                None,
            )
            .unwrap();
        let ops = second
            .patch_operations
            .expect("second delta should use incremental append_text");
        assert!(second.projection.is_empty());
        assert_eq!(
            ops,
            vec![
                json!({"op": "append_text", "path": ["content"], "value": " world"}),
                json!({"op": "append_text", "path": ["thinking"], "value": "step1"}),
            ]
        );

        let completed = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert!(completed.patch_operations.is_none());
        assert_eq!(completed.projection["content"], "Hello world");
        assert_eq!(completed.projection["thinking"], "step1");
    }

    #[test]
    fn live_projection_persists_non_budget_terminal_error_details() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };
        let failed = projection
            .prepare(
                &identity,
                &json!({
                    "type": "done",
                    "finishReason": "error",
                    "error": {
                        "kind": "internal",
                        "detail": "ReasoningContractError: unsupported_reasoning"
                    }
                }),
                Some(&json!({"status": "error", "finishReason": "error"})),
            )
            .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error["kind"], "internal");
        assert_eq!(failed.error["code"], "internal");
        assert_eq!(
            failed.error["message"],
            "ReasoningContractError: unsupported_reasoning"
        );
        assert_eq!(
            failed.error["detail"],
            "ReasoningContractError: unsupported_reasoning"
        );
        assert_eq!(failed.error["retryable"], false);
        assert_eq!(failed.settlement.get("error"), Some(&failed.error));

        let budget_proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let budget_failed = budget_proj
            .prepare(
                &identity,
                &json!({
                    "type": "done",
                    "finishReason": "error",
                    "error": {
                        "kind": "budget_exceeded",
                        "detail": attended_deadline::EXCEEDED
                    }
                }),
                Some(&json!({"status": "error", "finishReason": "error"})),
            )
            .unwrap();
        assert_eq!(
            budget_failed.settlement.get("cause"),
            Some(&json!(attended_deadline::EXCEEDED))
        );
        assert_eq!(budget_failed.error["code"], "budget_exceeded");
        assert_eq!(budget_failed.error["kind"], "budget_exceeded");
        assert_eq!(budget_failed.error["detail"], attended_deadline::EXCEEDED);
    }
}
