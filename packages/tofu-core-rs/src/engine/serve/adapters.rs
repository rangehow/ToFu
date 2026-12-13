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
    evidence_ledger: Option<Value>,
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
                evidence_ledger: None,
                usage: TurnUsageTotals::default(),
                projection_initialized: false,
            }),
        }
    }
}

impl LiveProjection {
    pub fn current_content(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .content
            .clone()
    }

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

    pub(super) fn with_initial_evidence_ledger(self, ledger: Option<Value>) -> Self {
        if let Some(value) = ledger.filter(Value::is_object) {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.evidence_ledger = Some(value);
        }
        self
    }
}

impl StorageProjection for LiveProjection {
    fn sync_revision(&self, revision: u64) {
        self.next_revision.store(revision, Ordering::SeqCst);
    }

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
                    segments_stable: false,
                    base_revision,
                    status: "running".to_owned(),
                    settlement: Map::new(),
                    error: Value::Null,
                    event_type: "projection_updated".to_owned(),
                    event_payload: json!({
                        "updateKind": event["type"],
                        "phase": Value::Null,
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    sequence: seq,
                    now_ms: now_unix_ms(),
                });
            }
        }
        let prev_rounds_len = guard.tool_rounds.len();
        let mut touched_round_idx: Option<usize> = None;
        let mut removed_round_idx: Option<usize> = None;
        let mut evidence_ledger_updated = false;
        let mut file_changes_updated = false;
        let mut usage_updated = false;
        match event_type_str {
            Some("delta") => {
                if let Some(chunk) = event.get("content").and_then(Value::as_str) {
                    guard.content.push_str(chunk);
                }
                if let Some(chunk) = event.get("thinking").and_then(Value::as_str) {
                    guard.thinking.push_str(chunk);
                }
            }
            Some("delta_reset") => {
                let discard = event
                    .get("discard")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !discard
                    && (!guard.content.trim().is_empty() || !guard.thinking.trim().is_empty())
                {
                    let target_llm_round = event
                        .get("roundNum")
                        .and_then(Value::as_i64)
                        .map(|r| r.saturating_sub(1));
                    let target_round_num = event.get("roundNum").and_then(Value::as_i64);
                    let target_idx = guard
                        .tool_rounds
                        .iter()
                        .position(|row| {
                            row.get("_programSynthetic") != Some(&Value::Bool(true))
                                && target_llm_round.is_some()
                                && row.get("llmRound").and_then(Value::as_i64) == target_llm_round
                        })
                        .or_else(|| {
                            guard.tool_rounds.iter().position(|row| {
                                row.get("_programSynthetic") != Some(&Value::Bool(true))
                                    && target_round_num.is_some()
                                    && row.get("roundNum").and_then(Value::as_i64)
                                        == target_round_num
                            })
                        });
                    if let Some(idx) = target_idx {
                        let content_snapshot = guard.content.clone();
                        let thinking_snapshot = guard.thinking.clone();
                        if let Some(obj) = guard.tool_rounds[idx].as_object_mut() {
                            if !content_snapshot.trim().is_empty()
                                && obj
                                    .get("assistantContent")
                                    .and_then(Value::as_str)
                                    .is_none_or(|s| s.trim().is_empty())
                            {
                                obj.insert("assistantContent".into(), json!(content_snapshot));
                            }
                            if !thinking_snapshot.trim().is_empty()
                                && obj
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .is_none_or(|s| s.trim().is_empty())
                            {
                                obj.insert("thinking".into(), json!(thinking_snapshot));
                            }
                        }
                    }
                }
                guard.content.clear();
                guard.thinking.clear();
            }
            Some("retry_reset") => {
                guard.content.clear();
                guard.thinking.clear();
            }
            Some("tool_start") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, None)
                    .unwrap_or(guard.tool_rounds.len());
                let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, None);
                copy_non_null_fields(
                    row,
                    event,
                    &[
                        "roundNum",
                        "llmRound",
                        "toolCallId",
                        "toolName",
                        "query",
                        "toolArgs",
                        "tStart",
                        "attentionKind",
                        "source",
                        "parentToolCallId",
                        "programCallId",
                        "_programCallId",
                        "_toolRoot",
                        "_hiddenToolAdapter",
                        "_repaired",
                        "_batchQueries",
                        "_batchUrls",
                        "_mcpLinks",
                        "_serverDownload",
                        "_swarm",
                        "assistantContent",
                        "thinking",
                        "rejection",
                        "_rejected",
                    ],
                );
                if let Some(pid) = non_empty_str(event, "programCallId") {
                    row.entry("_programCallId".to_owned())
                        .or_insert_with(|| json!(pid));
                }
                if !identity.task_id.is_empty() {
                    row.entry("taskId".to_owned())
                        .or_insert_with(|| json!(identity.task_id));
                }
                if !identity.attempt_id.is_empty() {
                    row.entry("attemptId".to_owned())
                        .or_insert_with(|| json!(identity.attempt_id));
                }
                let status = non_empty_str(event, "status").unwrap_or("searching");
                row.insert("status".into(), json!(status));
                touched_round_idx = Some(idx);
            }
            Some("tool_progress") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if let Some(idx) = find_tool_round_idx(&guard.tool_rounds, cid, rn, None) {
                    if let Some(row) = guard.tool_rounds[idx].as_object_mut() {
                        copy_non_null_fields(
                            row,
                            event,
                            &[
                                "status",
                                "query",
                                "toolArgs",
                                "_repaired",
                                "tStart",
                                "execStartTs",
                                "deadlineTs",
                            ],
                        );
                    }
                    touched_round_idx = Some(idx);
                }
            }
            Some("tool_result") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if event.get("_providerAttemptDiscarded") == Some(&Value::Bool(true)) {
                    if let Some(idx) = find_tool_round_idx(&guard.tool_rounds, cid, rn, None) {
                        let is_unexecuted = matches!(
                            guard.tool_rounds[idx].get("status").and_then(Value::as_str),
                            None | Some("searching" | "queued")
                        );
                        if is_unexecuted {
                            guard.tool_rounds.remove(idx);
                            removed_round_idx = Some(idx);
                        }
                    }
                } else {
                    let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, None)
                        .unwrap_or(guard.tool_rounds.len());
                    let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, None);
                    copy_non_null_fields(
                        row,
                        event,
                        &[
                            "roundNum",
                            "llmRound",
                            "toolCallId",
                            "toolName",
                            "results",
                            "query",
                            "status",
                            "tStart",
                            "tEnd",
                            "toolSearchTotal",
                            "toolSearchFailOpen",
                            "engineBreakdown",
                            "vertical",
                            "verticals",
                            "searchDiag",
                            "searchDiags",
                            "rejection",
                            "_rejected",
                            "_repaired",
                            "_batchQueries",
                        ],
                    );
                    if let Some(cursor) = event.get("toolSearchNextCursor") {
                        row.insert("toolSearchNextCursor".into(), cursor.clone());
                    }
                    touched_round_idx = Some(idx);
                    if let Some(ledger) = event.get("evidenceLedger").filter(|v| v.is_object()) {
                        guard.evidence_ledger = Some(ledger.clone());
                        evidence_ledger_updated = true;
                    }
                }
            }
            Some("tool_complete") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, None)
                    .unwrap_or(guard.tool_rounds.len());
                let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, None);
                copy_non_null_fields(
                    row,
                    event,
                    &[
                        "roundNum",
                        "llmRound",
                        "toolCallId",
                        "toolName",
                        "toolArgs",
                        "query",
                        "toolContent",
                        "results",
                        "tStart",
                        "tEnd",
                        "toolTokens",
                        "rawToolTokens",
                        "compactionLayer",
                        "compactedFromChars",
                        "compactedToChars",
                        "toolSearchTotal",
                        "toolSearchFailOpen",
                        "rejection",
                        "_rejected",
                        "isError",
                    ],
                );
                if let Some(cursor) = event.get("toolSearchNextCursor") {
                    row.insert("toolSearchNextCursor".into(), cursor.clone());
                }
                if !identity.task_id.is_empty() {
                    row.entry("taskId".to_owned())
                        .or_insert_with(|| json!(identity.task_id));
                }
                if !identity.attempt_id.is_empty() {
                    row.entry("attemptId".to_owned())
                        .or_insert_with(|| json!(identity.attempt_id));
                }
                let explicit_status = non_empty_str(event, "status");
                let existing_status = row.get("status").and_then(Value::as_str).unwrap_or("");
                let final_status = if let Some(st) = explicit_status {
                    st.to_owned()
                } else if event.get("isError") == Some(&Value::Bool(true)) {
                    "error".to_owned()
                } else if matches!(existing_status, "rejected" | "aborted" | "error") {
                    existing_status.to_owned()
                } else {
                    "done".to_owned()
                };
                row.insert("status".into(), json!(final_status));
                touched_round_idx = Some(idx);
                if let Some(ledger) = event.get("evidenceLedger").filter(|v| v.is_object()) {
                    guard.evidence_ledger = Some(ledger.clone());
                    evidence_ledger_updated = true;
                }
            }
            Some("tool_compacted") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if let Some(idx) = find_tool_round_idx(&guard.tool_rounds, cid, rn, None) {
                    if let Some(row) = guard.tool_rounds[idx].as_object_mut() {
                        copy_non_null_fields(
                            row,
                            event,
                            &[
                                "compactionLayer",
                                "compactedFromChars",
                                "compactedToChars",
                                "toolTokens",
                            ],
                        );
                        if let Some(compacted) =
                            event.get("compactedContent").filter(|v| !v.is_null())
                        {
                            row.insert("toolContent".into(), compacted.clone());
                        }
                    }
                    touched_round_idx = Some(idx);
                }
            }
            Some("stdin_request") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, None)
                    .unwrap_or(guard.tool_rounds.len());
                let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, None);
                copy_non_null_fields(row, event, &["roundNum", "toolCallId"]);
                row.entry("toolName".to_owned())
                    .or_insert_with(|| json!("run_command"));
                row.insert("status".into(), json!("awaiting_stdin"));
                row.insert("stdinId".into(), event["stdinId"].clone());
                row.insert("stdinPrompt".into(), event["prompt"].clone());
                touched_round_idx = Some(idx);
            }
            Some("stdin_resolved") => {
                if let Some((idx, waiting)) =
                    guard.tool_rounds.iter_mut().enumerate().find(|(_, round)| {
                        round["stdinId"] == event["stdinId"] && round["status"] == "awaiting_stdin"
                    })
                {
                    waiting["status"] = json!("running");
                    touched_round_idx = Some(idx);
                }
            }
            Some("human_guidance_request") => {
                let gid = non_empty_str(event, "guidanceId").unwrap_or("");
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if gid.starts_with("hg_") {
                    let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, None)
                        .unwrap_or(guard.tool_rounds.len());
                    let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, None);
                    copy_non_null_fields(row, event, &["roundNum", "toolCallId"]);
                    row.entry("toolName".to_owned())
                        .or_insert_with(|| json!("ask_human"));
                    row.insert("status".into(), json!("awaiting_human"));
                    row.insert("guidanceId".into(), json!(gid));
                    row.insert("guidanceType".into(), event["responseType"].clone());
                    row.insert("guidanceQuestion".into(), event["question"].clone());
                    row.insert("guidanceOptions".into(), event["options"].clone());
                    touched_round_idx = Some(idx);
                } else if gid.starts_with("approve:") {
                    let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, None)
                        .unwrap_or(guard.tool_rounds.len());
                    let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, None);
                    copy_non_null_fields(row, event, &["roundNum", "toolCallId"]);
                    row.insert("status".into(), json!("pending_approval"));
                    row.insert("approvalId".into(), json!(gid));
                    row.insert("guidanceId".into(), json!(gid));
                    row.insert("guidanceType".into(), event["responseType"].clone());
                    row.insert("guidanceQuestion".into(), event["question"].clone());
                    row.insert("guidanceOptions".into(), event["options"].clone());
                    touched_round_idx = Some(idx);
                }
            }
            Some("tool_effect") => {
                let effect = &event["executionEffect"];
                let state = effect["state"].as_str().unwrap_or("");
                let reference = &effect["reconciliation"];
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let op_id = effect
                    .get("operationId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                let file_tool = event["toolName"]
                    .as_str()
                    .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement);
                let journaled = file_tool && reference["kind"] == "project_file_write";
                if effect["recovery"] != "read_only" {
                    if !file_tool
                        || op_id.is_none()
                        || guard
                            .file_undo_operation
                            .as_deref()
                            .is_some_and(|known| Some(known) != op_id)
                    {
                        guard.file_undo_exclusive = false;
                    } else if let Some(operation) = op_id {
                        guard
                            .file_undo_operation
                            .get_or_insert_with(|| operation.to_owned());
                    }
                }
                if journaled && state == "entered" {
                    let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, op_id)
                        .unwrap_or(guard.tool_rounds.len());
                    let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, op_id);
                    copy_non_null_fields(
                        row,
                        event,
                        &[
                            "roundNum",
                            "llmRound",
                            "toolCallId",
                            "toolName",
                            "toolArgs",
                            "query",
                        ],
                    );
                    row.insert("taskId".into(), reference["taskId"].clone());
                    row.insert("attemptId".into(), json!(identity.attempt_id));
                    row.insert("executionEffect".into(), effect.clone());
                    row.insert("status".into(), json!("running"));
                    touched_round_idx = Some(idx);
                } else if state == "entered" {
                    if let Some(idx) = find_tool_round_idx(&guard.tool_rounds, cid, rn, op_id) {
                        if let Some(row) = guard.tool_rounds[idx].as_object_mut() {
                            row.insert("executionEffect".into(), effect.clone());
                            copy_missing_non_null_fields(
                                row,
                                event,
                                &["roundNum", "llmRound", "toolArgs", "query"],
                            );
                        }
                        touched_round_idx = Some(idx);
                    }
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
                                file_changes_updated = true;
                            }
                        }
                    }
                }
                if matches!(state, "returned" | "not_started" | "unknown") {
                    let idx = find_tool_round_idx(&guard.tool_rounds, cid, rn, op_id)
                        .unwrap_or(guard.tool_rounds.len());
                    let row = find_or_insert_tool_round(&mut guard.tool_rounds, cid, rn, op_id);
                    copy_non_null_fields(
                        row,
                        event,
                        &[
                            "roundNum",
                            "llmRound",
                            "toolCallId",
                            "toolName",
                            "toolArgs",
                            "query",
                            "executionEffect",
                            "toolContent",
                        ],
                    );
                    row.insert(
                        "status".into(),
                        json!(if event["isError"] == true {
                            "error"
                        } else {
                            "done"
                        }),
                    );
                    touched_round_idx = Some(idx);
                }
            }
            Some("program_start") => {
                let pid = non_empty_str(event, "programCallId").unwrap_or("");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let row = find_or_insert_program_round(&mut guard.tool_rounds, pid, rn);
                copy_non_null_fields(row, event, &["roundNum", "llmRound", "tStart"]);
                if !identity.task_id.is_empty() {
                    row.entry("taskId".to_owned())
                        .or_insert_with(|| json!(identity.task_id));
                }
                if !identity.attempt_id.is_empty() {
                    row.entry("attemptId".to_owned())
                        .or_insert_with(|| json!(identity.attempt_id));
                }
                row.insert("status".into(), json!("searching"));
                row.insert("attentionKind".into(), json!("important"));
                row.insert("_programSynthetic".into(), Value::Bool(true));
                row.insert("_programCallId".into(), json!(pid));
                if let Some(code) = event.get("code").filter(|v| !v.is_null()) {
                    row.insert("programCode".into(), code.clone());
                }
                let pstatus = non_empty_str(event, "status").unwrap_or("running");
                row.insert("programStatus".into(), json!(pstatus));
                if let Some(src) = event.get("source").filter(|v| !v.is_null()) {
                    row.insert("programSource".into(), src.clone());
                }
                if let Some(backend) = event.get("backend").filter(|v| !v.is_null()) {
                    row.insert("programBackend".into(), backend.clone());
                }
                if let Some(limits) = event.get("limits").filter(|v| !v.is_null()) {
                    row.insert("programLimits".into(), limits.clone());
                }
                row.entry("childCallIds".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                row.entry("childToolNames".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                merge_dedup_string_list(row, "childCallIds", event.get("childCallIds"));
                merge_dedup_string_list(row, "childToolNames", event.get("childToolNames"));
                touched_round_idx = find_program_round_idx(&guard.tool_rounds, pid, rn);
            }
            Some("program_progress") => {
                let pid = non_empty_str(event, "programCallId").unwrap_or("");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let row = find_or_insert_program_round(&mut guard.tool_rounds, pid, rn);
                copy_missing_non_null_fields(row, event, &["roundNum", "llmRound"]);
                if let Some(src) = event.get("source").filter(|v| !v.is_null()) {
                    row.entry("programSource".to_owned())
                        .or_insert_with(|| src.clone());
                }
                if let Some(backend) = event.get("backend").filter(|v| !v.is_null()) {
                    row.entry("programBackend".to_owned())
                        .or_insert_with(|| backend.clone());
                }
                merge_dedup_string_list(row, "childCallIds", event.get("childCallIds"));
                merge_dedup_string_list(row, "childToolNames", event.get("childToolNames"));
                touched_round_idx = find_program_round_idx(&guard.tool_rounds, pid, rn);
            }
            Some("program_output") => {
                let pid = non_empty_str(event, "programCallId").unwrap_or("");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let row = find_or_insert_program_round(&mut guard.tool_rounds, pid, rn);
                copy_missing_non_null_fields(row, event, &["roundNum", "llmRound", "tStart"]);
                if let Some(t_end) = event.get("tEnd").filter(|v| !v.is_null()) {
                    row.insert("tEnd".into(), t_end.clone());
                }
                let pstatus = non_empty_str(event, "status").unwrap_or("completed");
                row.insert("programStatus".into(), json!(pstatus));
                if let Some(res) = event.get("result") {
                    row.insert("programResult".into(), res.clone());
                }
                if let Some(stats) = event.get("stats").filter(|v| !v.is_null()) {
                    row.insert("programStats".into(), stats.clone());
                }
                if let Some(src) = event.get("source").filter(|v| !v.is_null()) {
                    row.entry("programSource".to_owned())
                        .or_insert_with(|| src.clone());
                }
                if let Some(backend) = event.get("backend").filter(|v| !v.is_null()) {
                    row.entry("programBackend".to_owned())
                        .or_insert_with(|| backend.clone());
                }
                merge_dedup_string_list(row, "childCallIds", event.get("childCallIds"));
                merge_dedup_string_list(row, "childToolNames", event.get("childToolNames"));
                row.insert(
                    "status".into(),
                    json!(if pstatus == "completed" {
                        "done"
                    } else {
                        "error"
                    }),
                );
                touched_round_idx = find_program_round_idx(&guard.tool_rounds, pid, rn);
            }
            Some("round_usage") => {
                let round_num = event.get("roundNum").and_then(Value::as_u64).unwrap_or(1) as u32;
                let model = event.get("model").and_then(Value::as_str).unwrap_or("");
                let tag = event.get("tag").and_then(Value::as_str).unwrap_or("R1");
                if let Some(raw_usage) = event.get("usage") {
                    let _ = guard.usage.record_round(round_num, model, tag, raw_usage);
                    usage_updated = true;
                }
            }
            _ => {}
        }
        // Incremental O(1) structural patch path for non-terminal tool/program/usage
        // events once the Turn projection has been initialized: avoids cloning all
        // prior `toolRounds` and rebuilding `segments` on every tool event.
        let incremental_event = matches!(
            event_type_str,
            Some(
                "tool_start"
                    | "tool_progress"
                    | "tool_result"
                    | "tool_complete"
                    | "tool_compacted"
                    | "tool_effect"
                    | "stdin_request"
                    | "stdin_resolved"
                    | "human_guidance_request"
                    | "program_start"
                    | "program_progress"
                    | "program_output"
                    | "round_usage"
            )
        );
        if terminal.is_none() && guard.projection_initialized && incremental_event {
            let mut ops = Vec::with_capacity(3);
            if let Some(idx) = removed_round_idx {
                ops.push(json!({
                    "op": "remove",
                    "path": ["toolRounds", idx],
                }));
            } else if guard.tool_rounds.len() > prev_rounds_len {
                ops.push(json!({
                    "op": "append",
                    "path": ["toolRounds"],
                    "value": &guard.tool_rounds[prev_rounds_len..],
                }));
            } else if let Some(idx) = touched_round_idx {
                if let Some(row) = guard.tool_rounds.get(idx) {
                    ops.push(json!({
                        "op": "set",
                        "path": ["toolRounds", idx],
                        "value": row,
                    }));
                }
            }
            if usage_updated {
                ops.push(json!({
                    "op": "set",
                    "path": ["usage"],
                    "value": guard.usage.to_projection_json(),
                }));
            }
            if evidence_ledger_updated {
                if let Some(ref ledger) = guard.evidence_ledger {
                    ops.push(json!({
                        "op": "set",
                        "path": ["evidenceLedger"],
                        "value": ledger,
                    }));
                }
            }
            if file_changes_updated {
                if let Some(task) = &guard.file_task {
                    const MAX_PROJECTED_FILE_CHANGES: usize = 512;
                    let count = guard.file_changes.len();
                    ops.push(json!({
                        "op": "set",
                        "path": ["fileChanges"],
                        "value": {
                            "blockId": "file-changes",
                            "taskId": task,
                            "count": count,
                            "state": "applied",
                            "undoAvailable": false,
                            "truncated": count > MAX_PROJECTED_FILE_CHANGES,
                            "files": guard.file_changes.values().take(MAX_PROJECTED_FILE_CHANGES).collect::<Vec<_>>(),
                        },
                    }));
                }
            }
            let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
            let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
            let mut event_payload = json!({"updateKind": event["type"]})
                .as_object()
                .unwrap()
                .clone();
            if let Some(phase_value) =
                derive_live_phase_for_event(event_type_str, false, &guard.tool_rounds)
            {
                event_payload.insert("phase".into(), phase_value);
            }
            return Ok(PreparedTurnEvent {
                projection: Map::new(),
                patch_operations: Some(ops),
                segments_stable: false,
                base_revision,
                status: "running".to_owned(),
                settlement: Map::new(),
                error: Value::Null,
                event_type: "projection_updated".to_owned(),
                event_payload,
                sequence: seq,
                now_ms: now_unix_ms(),
            });
        }
        let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
        let base_revision = self.next_revision.fetch_add(1, Ordering::SeqCst);
        let terminal_status =
            terminal.map(
                |summary| match summary.get("status").and_then(Value::as_str) {
                    Some("aborted" | "interrupted") => "interrupted",
                    Some("error") => "failed",
                    _ => "completed",
                },
            );
        let effective_status = terminal_status.unwrap_or("running");
        let usage_json = guard.usage.to_projection_json();
        let segments = build_projection_segments(
            &guard.tool_rounds,
            &guard.content,
            &guard.thinking,
            effective_status,
        );
        let mut projection = json!({
            "content": guard.content,
            "thinking": guard.thinking,
            "toolRounds": guard.tool_rounds,
            "segments": segments,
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
        if let Some(ref ledger) = guard.evidence_ledger {
            projection.insert("evidenceLedger".into(), ledger.clone());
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
                if !guard.usage.has_any_rounds() {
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
        let mut event_payload = json!({"updateKind": event["type"]})
            .as_object()
            .unwrap()
            .clone();
        if let Some(phase_value) =
            derive_live_phase_for_event(event_type_str, terminal.is_some(), &guard.tool_rounds)
        {
            event_payload.insert("phase".into(), phase_value);
        }
        guard.projection_initialized = true;
        Ok(PreparedTurnEvent {
            projection,
            patch_operations: None,
            segments_stable: false,
            base_revision,
            status,
            settlement,
            error: attempt_error,
            event_type,
            event_payload,
            sequence: seq,
            now_ms: now_unix_ms(),
        })
    }
}

fn active_tool_names_for_phase(tool_rounds: &[Value]) -> Vec<String> {
    let mut names = Vec::new();
    for round in tool_rounds {
        let status = round
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(
            status,
            "done" | "error" | "failed" | "aborted" | "rejected" | "cancelled"
        ) {
            continue;
        }
        if let Some(name) = round
            .get("toolName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !names.iter().any(|existing: &String| existing == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

fn derive_live_phase_for_event(
    event_type: Option<&str>,
    is_terminal: bool,
    tool_rounds: &[Value],
) -> Option<Value> {
    if is_terminal {
        return Some(Value::Null);
    }
    match event_type {
        Some("delta") => Some(Value::Null),
        Some("round_start") => Some(json!({"phase": "waiting_model"})),
        Some("retry_reset") => Some(json!({"phase": "retrying"})),
        Some("tool_start" | "tool_progress" | "tool_result" | "tool_complete") => {
            let tools = active_tool_names_for_phase(tool_rounds);
            if tools.is_empty() {
                Some(Value::Null)
            } else {
                Some(json!({"phase": "tool_exec", "tools": tools}))
            }
        }
        _ => None,
    }
}

fn non_empty_str<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn copy_non_null_fields(dst: &mut Map<String, Value>, src: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(val) = src.get(key).filter(|v| !v.is_null()) {
            dst.insert(key.to_owned(), val.clone());
        }
    }
}

fn copy_missing_non_null_fields(dst: &mut Map<String, Value>, src: &Value, keys: &[&str]) {
    for &key in keys {
        if !dst.contains_key(key) {
            if let Some(val) = src.get(key).filter(|v| !v.is_null()) {
                dst.insert(key.to_owned(), val.clone());
            }
        }
    }
}

fn find_tool_round_idx(
    rounds: &[Value],
    tool_call_id: Option<&str>,
    round_num: Option<i64>,
    operation_id: Option<&str>,
) -> Option<usize> {
    if let Some(op) = operation_id.filter(|s| !s.is_empty()) {
        if let Some((idx, _)) = rounds.iter().enumerate().rev().find(|(_, row)| {
            row.get("_programSynthetic") != Some(&Value::Bool(true))
                && row
                    .get("executionEffect")
                    .and_then(|e| e.get("operationId"))
                    .and_then(Value::as_str)
                    == Some(op)
        }) {
            return Some(idx);
        }
    }
    if let Some(cid) = tool_call_id.filter(|s| !s.is_empty()) {
        if let Some((idx, _)) = rounds.iter().enumerate().rev().find(|(_, row)| {
            row.get("_programSynthetic") != Some(&Value::Bool(true))
                && row.get("toolCallId").and_then(Value::as_str) == Some(cid)
                && (round_num.is_none()
                    || row.get("roundNum").and_then(Value::as_i64).is_none()
                    || row.get("roundNum").and_then(Value::as_i64) == round_num)
        }) {
            return Some(idx);
        }
        if let Some((idx, _)) = rounds.iter().enumerate().rev().find(|(_, row)| {
            row.get("_programSynthetic") != Some(&Value::Bool(true))
                && row.get("toolCallId").and_then(Value::as_str) == Some(cid)
        }) {
            return Some(idx);
        }
    } else if let Some(rn) = round_num {
        if let Some((idx, _)) = rounds.iter().enumerate().rev().find(|(_, row)| {
            row.get("_programSynthetic") != Some(&Value::Bool(true))
                && row.get("roundNum").and_then(Value::as_i64) == Some(rn)
                && non_empty_str(row, "toolCallId").is_none()
        }) {
            return Some(idx);
        }
    }
    None
}

fn find_or_insert_tool_round<'a>(
    rounds: &'a mut Vec<Value>,
    tool_call_id: Option<&str>,
    round_num: Option<i64>,
    operation_id: Option<&str>,
) -> &'a mut Map<String, Value> {
    let idx = if let Some(existing) =
        find_tool_round_idx(rounds, tool_call_id, round_num, operation_id)
    {
        existing
    } else {
        rounds.push(Value::Object(Map::new()));
        rounds.len() - 1
    };
    rounds[idx]
        .as_object_mut()
        .expect("tool_rounds entries are JSON objects")
}

fn find_program_round_idx(
    rounds: &[Value],
    program_call_id: &str,
    round_num: Option<i64>,
) -> Option<usize> {
    rounds
        .iter()
        .enumerate()
        .rev()
        .find(|(_, row)| {
            row.get("_programSynthetic") == Some(&Value::Bool(true))
                && row.get("_programCallId").and_then(Value::as_str) == Some(program_call_id)
                && (round_num.is_none()
                    || row.get("roundNum").and_then(Value::as_i64).is_none()
                    || row.get("roundNum").and_then(Value::as_i64) == round_num)
        })
        .or_else(|| {
            rounds.iter().enumerate().rev().find(|(_, row)| {
                row.get("_programSynthetic") == Some(&Value::Bool(true))
                    && row.get("_programCallId").and_then(Value::as_str) == Some(program_call_id)
            })
        })
        .map(|(idx, _)| idx)
}

fn find_or_insert_program_round<'a>(
    rounds: &'a mut Vec<Value>,
    program_call_id: &str,
    round_num: Option<i64>,
) -> &'a mut Map<String, Value> {
    let existing = find_program_round_idx(rounds, program_call_id, round_num);
    let idx = if let Some(idx) = existing {
        idx
    } else {
        let mut obj = Map::new();
        obj.insert("_programSynthetic".into(), Value::Bool(true));
        obj.insert("_programCallId".into(), json!(program_call_id));
        rounds.push(Value::Object(obj));
        rounds.len() - 1
    };
    rounds[idx]
        .as_object_mut()
        .expect("program round entries are JSON objects")
}

fn merge_dedup_string_list(dst: &mut Map<String, Value>, key: &str, incoming: Option<&Value>) {
    let Some(incoming_arr) = incoming.and_then(Value::as_array) else {
        return;
    };
    let mut merged: Vec<Value> = dst
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in incoming_arr {
        if !merged.contains(item) {
            merged.push(item.clone());
        }
    }
    dst.insert(key.to_owned(), Value::Array(merged));
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn projection_round_is_synthetic(round: &Map<String, Value>) -> bool {
    [
        "_inboxInject",
        "_peerInject",
        "_userSteerInject",
        "_stallNudge",
        "_programSynthetic",
    ]
    .iter()
    .any(|marker| json_truthy(round.get(*marker)))
}

fn projection_round_llm_round(round: &Map<String, Value>) -> Option<Value> {
    let val = round.get("llmRound")?;
    if let Some(n) = val.as_u64() {
        return Some(json!(n));
    }
    if let Some(n) = val.as_i64().filter(|&n| n >= 0) {
        return Some(json!(n));
    }
    None
}

fn projection_round_identity(round: &Map<String, Value>) -> (String, String) {
    let attempt_id = round
        .get("attemptId")
        .or_else(|| round.get("_attemptId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let task_id = round
        .get("taskId")
        .or_else(|| round.get("_taskId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    (attempt_id, task_id)
}

/// Build the canonical ordered `segments` array matching `tofu-db`'s
/// `turn_projection_segments` & `visible_stable_segments` contract so live
/// and terminal full-document projection updates always carry complete,
/// valid `tool_use`, pre-tool narration, and terminal `thinking`/`text` blocks.
fn build_projection_segments(
    tool_rounds: &[Value],
    content: &str,
    thinking: &str,
    status: &str,
) -> Vec<Value> {
    const MAX_PUBLIC_ROUND_NUMBER: u64 = 9_007_199_254_740_991;
    let mut segments = Vec::new();
    let mut previous_batch: Option<(String, String)> = None;

    for (position, value) in tool_rounds.iter().enumerate() {
        let Some(round) = value.as_object() else {
            continue;
        };
        if projection_round_is_synthetic(round) {
            continue;
        }
        let (attempt_id, task_id) = projection_round_identity(round);
        let scope = if attempt_id.is_empty() {
            task_id.clone()
        } else {
            attempt_id.clone()
        };
        let llm_round = projection_round_llm_round(round);
        let suffix = if let Some(lr) = &llm_round {
            if scope.is_empty() {
                format!("llm-{lr}")
            } else {
                format!("attempt-{scope}:llm-{lr}")
            }
        } else if let Some(rn) = round.get("roundNum") {
            if scope.is_empty() {
                format!("round-{rn}")
            } else {
                format!("attempt-{scope}:round-{rn}")
            }
        } else {
            format!("legacy-{position}")
        };

        let batch = (
            scope.clone(),
            llm_round
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("position-{position}")),
        );
        if previous_batch.as_ref() != Some(&batch) {
            previous_batch = Some(batch);
            for (field, seg_type) in [("thinking", "thinking"), ("assistantContent", "text")] {
                if let Some(text) = round
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mut seg = json!({
                        "type": seg_type,
                        "text": text,
                        "blockId": format!("{seg_type}:{suffix}"),
                        "deliverable": false,
                        "llmRound": llm_round.clone().unwrap_or(Value::Null),
                    });
                    if !attempt_id.is_empty() {
                        seg["attemptId"] = json!(attempt_id);
                    }
                    if !task_id.is_empty() {
                        seg["taskId"] = json!(task_id);
                    }
                    segments.push(seg);
                }
            }
        }

        let mut result = Map::from_iter([(
            "content".to_owned(),
            round.get("toolContent").cloned().unwrap_or(Value::Null),
        )]);
        if let Some(Value::String(st)) = round.get("status") {
            if !st.is_empty() {
                result.insert("status".to_owned(), json!(st));
            }
        }
        if let Some(model_content) = round.get("toolModelContent").filter(|v| !v.is_null()) {
            result.insert("modelContent".to_owned(), model_content.clone());
        }
        let call_id = round
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mut tool_seg = Map::from_iter([
            ("type".to_owned(), json!("tool_use")),
            (
                "blockId".to_owned(),
                json!(if call_id.is_empty() {
                    format!("tool:{suffix}")
                } else {
                    format!("tool:{call_id}")
                }),
            ),
            ("id".to_owned(), json!(call_id)),
            (
                "name".to_owned(),
                round.get("toolName").cloned().unwrap_or_else(|| json!("")),
            ),
            (
                "input".to_owned(),
                round.get("toolArgs").cloned().unwrap_or_else(|| json!("")),
            ),
            ("llmRound".to_owned(), llm_round.unwrap_or(Value::Null)),
            ("result".to_owned(), Value::Object(result)),
        ]);
        if let Some(round_number) = round
            .get("roundNum")
            .and_then(Value::as_u64)
            .filter(|number| *number <= MAX_PUBLIC_ROUND_NUMBER)
        {
            tool_seg.insert("roundNum".to_owned(), json!(round_number));
        }
        if !attempt_id.is_empty() {
            tool_seg.insert("attemptId".to_owned(), json!(attempt_id));
        }
        if !task_id.is_empty() {
            tool_seg.insert("taskId".to_owned(), json!(task_id));
        }
        segments.push(Value::Object(tool_seg));
    }

    if !thinking.is_empty() {
        segments.push(json!({
            "type": "thinking",
            "blockId": "thinking:terminal",
            "text": thinking,
            "deliverable": false,
            "terminal": true,
        }));
    }
    let mut terminal_text = json!({
        "type": "text",
        "blockId": "text:terminal",
        "text": content,
        "deliverable": true,
        "terminal": true,
    });
    if status == "interrupted" {
        terminal_text["resumable"] = Value::Bool(true);
    }
    segments.push(terminal_text);
    segments
}

/// Requeues undelivered committed steers into the durable conversation queue
/// (`queue.enqueue`) so steers pending at abort/error are never silently lost.
pub struct StorageQueueSteerRequeue {
    client: Arc<StorageV2Client>,
    config: Value,
}

impl StorageQueueSteerRequeue {
    pub fn new(client: Arc<StorageV2Client>, config: Value) -> Self {
        Self { client, config }
    }
}

impl SteerRequeue for StorageQueueSteerRequeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }

    fn requeue(
        &self,
        identity: &StorageIdentity,
        committed_record: &Value,
        command_id: &str,
    ) -> Result<(), StoreError> {
        let text = committed_record
            .pointer("/author/text")
            .or_else(|| committed_record.get("text"))
            .or_else(|| committed_record.pointer("/previews/0/text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() || identity.conversation_id.is_empty() {
            return Ok(());
        }
        let author = committed_record.get("author").and_then(Value::as_object);
        let is_human = author.is_some_and(|a| {
            a.get("actor")
                .or_else(|| a.get("kind"))
                .and_then(Value::as_str)
                .is_none_or(|actor| actor == "human")
        });
        let kind = if is_human { "real" } else { "peer_msg" };
        let digest = {
            let mut hasher = Sha256::new();
            hasher.update(identity.conversation_id.as_bytes());
            hasher.update(b"\n");
            hasher.update(identity.attempt_id.as_bytes());
            hasher.update(b"\n");
            hasher.update(command_id.as_bytes());
            format!("{:x}", hasher.finalize())
        };
        let queue_id = format!("steer-rq-{}", &digest[..32]);
        let now_ms = now_unix_ms();
        let mut message = Map::new();
        message.insert("role".into(), json!("user"));
        message.insert("content".into(), json!(text));
        message.insert("text".into(), json!(text));
        message.insert("timestamp".into(), json!(now_ms));
        message.insert("_msgId".into(), json!(command_id));
        if is_human {
            message.insert("_steerFallback".into(), json!(true));
        } else {
            message.insert("_isVirtualUser".into(), json!(true));
        }
        if let Some(block_id) = committed_record.get("blockId").and_then(Value::as_str) {
            message.insert("_requeuedFromSteer".into(), json!(block_id));
        }
        if let Some(author) = author {
            message.insert("author".into(), Value::Object(author.clone()));
            if let Some(origin) = author.get("origin") {
                message.insert("origin".into(), origin.clone());
            }
        }
        if let Some(images) = committed_record
            .get("images")
            .and_then(Value::as_array)
            .filter(|images| !images.is_empty())
        {
            message.insert("images".into(), Value::Array(images.clone()));
        }
        let mut config_obj = self.config.as_object().cloned().unwrap_or_default();
        super::execute_job::sanitize_queued_turn_config(&mut config_obj, is_human);
        let payload = json!({
            "user_id": identity.owner_user_id,
            "conv_id": identity.conversation_id,
            "queue_id": queue_id,
            "kind": kind,
            "priority": if is_human {
                tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
            } else {
                tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE
            },
            "message": Value::Object(message),
            "config": Value::Object(config_obj),
            "created_at_ms": now_ms,
        });
        let enqueue_cmd = format!("steer-requeue-enqueue:{}", &digest[..32]);
        self.client
            .command(
                "queue.enqueue",
                payload.as_object(),
                Some(&enqueue_cmd),
                None,
            )
            .map(|_| ())
            .map_err(|err| StoreError {
                code: err.code,
                message: err.message,
                transient: err.retryable,
                not_dispatched: err.request_not_dispatched,
            })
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
                | "tool_start"
                | "tool_result"
                | "tool_complete"
                | "program_start"
                | "program_progress"
                | "program_output"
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
        messages: &[std::sync::Arc<Message>],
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
        // Requeue EVERY unconsumed steer that has a committed storage record,
        // even when it was also mirrored into `live_steers` via `notify_steer`
        // (dropping `live_ids` here would silently lose live-notified user steers
        // whenever a turn finishes or aborts before consuming them).
        let committed_ids: HashSet<String> = self
            .inner
            .take_steers()?
            .into_iter()
            .filter_map(|r| r.get("blockId").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let committed_to_requeue: Vec<Value> = steers
            .iter()
            .filter(|s| {
                s.get("blockId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| committed_ids.contains(id))
            })
            .cloned()
            .collect();
        if !committed_to_requeue.is_empty() {
            self.inner.requeue_steers(&committed_to_requeue)?;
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
                            cancel.cancel(&attempt_abort_reason(&reply["job"]));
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

/// The abort reason of a cancellation a heartbeat reports (`cancelReason`).
///
/// A structured record (`engine::cancel_cause`) renders its machine-readable
/// cause plus the actor that cancelled, e.g.
/// `cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 tool=cancel_project_work`,
/// so the Coordinator settlement never repeats an opaque sentence. A record
/// written before that contract keeps its prose, and a job that stamped no
/// reason at all still reads as `attempt_stopped_by_user` (a person's Stop).
pub(super) fn attempt_abort_reason(job: &Value) -> String {
    job.get("cancelReason")
        .and_then(Value::as_str)
        .and_then(crate::engine::cancel_cause::abort_reason)
        .unwrap_or_else(|| "attempt_stopped_by_user".to_owned())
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
mod attempt_abort_reason_tests {
    use super::*;

    fn structured(cause: &str, note: &str) -> String {
        crate::engine::cancel_cause::CancelRecord::new(
            cause,
            crate::engine::cancel_cause::CancelActor::new(
                "conv-a",
                "turn-1",
                crate::engine::cancel_cause::CANCEL_TOOL,
            ),
            note,
        )
        .encode()
    }

    /// The heartbeat read-back prefers the structured cause and actor, and the
    /// reason it stamps is a registered person-owned stop rather than an
    /// opaque sentence or an unregistered reason.
    #[test]
    fn a_structured_cancel_reason_renders_the_cause_and_actor() {
        let reason = structured(crate::engine::cancel_cause::COORDINATOR_CANCEL, "stop it");
        let job = json!({"status": "running", "cancelReason": reason, "cancelSequence": 2});
        let abort_reason = attempt_abort_reason(&job);
        assert_eq!(abort_reason, reason);
        assert!(
            abort_reason.starts_with(
                "cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 tool=cancel_project_work"
            ),
            "got {abort_reason}"
        );
        let lookup = crate::engine::abort::abort_cause(&abort_reason);
        assert_eq!(
            lookup.cause.initiator,
            crate::engine::abort::AbortInitiator::Person
        );
        assert!(!lookup.unregistered, "got {abort_reason}");
    }

    /// A legacy row keeps its prose, and an unstamped cancellation keeps the
    /// pre-existing `attempt_stopped_by_user` fallback.
    #[test]
    fn a_legacy_prose_reason_is_passed_through_and_an_unstamped_one_falls_back() {
        let legacy = "cancelled — the stop that is in effect";
        assert_eq!(
            attempt_abort_reason(&json!({"cancelReason": legacy})),
            legacy
        );
        for job in [
            json!({}),
            json!({"cancelReason": ""}),
            json!({"cancelReason": null}),
        ] {
            assert_eq!(attempt_abort_reason(&job), "attempt_stopped_by_user");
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
        assert_eq!(second.event_payload.get("phase"), Some(&Value::Null));
        assert_eq!(
            ops,
            vec![
                json!({"op": "append_text", "path": ["content"], "value": " world"}),
                json!({"op": "append_text", "path": ["thinking"], "value": "step1"}),
            ]
        );

        let waiting = projection
            .prepare(
                &identity,
                &json!({"type": "round_start", "roundNum": 1}),
                None,
            )
            .unwrap();
        assert_eq!(
            waiting.event_payload.get("phase"),
            Some(&json!({"phase": "waiting_model"}))
        );

        let completed = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert!(completed.patch_operations.is_none());
        assert_eq!(completed.event_payload.get("phase"), Some(&Value::Null));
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

    #[test]
    fn live_projection_folds_readonly_tool_lifecycle_into_one_rich_row() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-ro".into(),
            turn_id: "turn".into(),
            attempt_id: "att-ro".into(),
        };

        let started = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-search-1",
                    "toolName": "search_tools",
                    "query": "Search tools: \"git\"",
                    "toolArgs": "{\"query\":\"git\"}",
                    "status": "searching",
                    "attentionKind": "routine",
                    "source": "native_direct",
                    "tStart": 1000.0
                }),
                None,
            )
            .unwrap();
        let rounds = started.projection["toolRounds"].as_array().unwrap();
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0]["status"], "searching");
        assert_eq!(rounds[0]["query"], "Search tools: \"git\"");
        assert_eq!(rounds[0]["toolArgs"], "{\"query\":\"git\"}");
        assert_eq!(rounds[0]["llmRound"], 0);
        assert_eq!(rounds[0]["taskId"], "task-ro");
        assert_eq!(rounds[0]["attemptId"], "att-ro");

        let patched = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_progress",
                    "roundNum": 1,
                    "toolCallId": "call-search-1",
                    "query": "Search tools: \"git status\"",
                    "_repaired": {"label": "Auto-repaired arguments", "detail": "alias:q->query", "patterns": ["alias:q->query"]}
                }),
                None,
            )
            .unwrap();
        let patched_ops = patched
            .patch_operations
            .as_ref()
            .expect("tool_progress must emit incremental patch after initialization");
        assert_eq!(patched_ops[0]["op"], "set");
        assert_eq!(patched_ops[0]["path"], json!(["toolRounds", 0]));
        assert_eq!(
            patched_ops[0]["value"]["query"],
            "Search tools: \"git status\""
        );
        assert_eq!(
            patched_ops[0]["value"]["_repaired"]["label"],
            "Auto-repaired arguments"
        );

        let result_ev = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_result",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-search-1",
                    "toolName": "search_tools",
                    "query": "Search tools: \"git status\"",
                    "results": [{"type": "tool_catalog_match", "toolName": "git_status"}],
                    "status": "done",
                    "toolSearchTotal": 3,
                    "toolSearchNextCursor": null,
                    "toolSearchFailOpen": false,
                    "tStart": 1000.0,
                    "tEnd": 1050.0
                }),
                None,
            )
            .unwrap();
        let result_ops = result_ev
            .patch_operations
            .as_ref()
            .expect("tool_result must emit incremental patch");
        assert_eq!(result_ops[0]["op"], "set");
        assert_eq!(result_ops[0]["path"], json!(["toolRounds", 0]));
        assert_eq!(result_ops[0]["value"]["toolSearchTotal"], 3);
        assert_eq!(result_ops[0]["value"]["toolSearchNextCursor"], Value::Null);

        let completed = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_complete",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-search-1",
                    "toolName": "search_tools",
                    "toolContent": "{\"items\":[]}",
                    "isError": false,
                    "status": "done",
                    "tStart": 1000.0,
                    "tEnd": 1055.0
                }),
                None,
            )
            .unwrap();
        let comp_ops = completed
            .patch_operations
            .as_ref()
            .expect("tool_complete must emit incremental patch");
        assert_eq!(comp_ops[0]["op"], "set");
        assert_eq!(comp_ops[0]["path"], json!(["toolRounds", 0]));
        assert_eq!(comp_ops[0]["value"]["status"], "done");
        assert_eq!(comp_ops[0]["value"]["toolArgs"], "{\"query\":\"git\"}");
        assert_eq!(comp_ops[0]["value"]["toolSearchTotal"], 3);
        assert_eq!(comp_ops[0]["value"]["results"][0]["toolName"], "git_status");

        let usage_ev = projection
            .prepare(
                &identity,
                &json!({
                    "type": "round_usage",
                    "roundNum": 1,
                    "model": "gpt-5.4",
                    "tag": "R1",
                    "usage": {"prompt_tokens": 100, "completion_tokens": 25}
                }),
                None,
            )
            .unwrap();
        let usage_ops = usage_ev
            .patch_operations
            .as_ref()
            .expect("round_usage must emit incremental usage-only patch");
        assert_eq!(usage_ops.len(), 1);
        assert_eq!(usage_ops[0]["op"], "set");
        assert_eq!(usage_ops[0]["path"], json!(["usage"]));

        // Terminal settlement rebuilds full canonical projection & segments.
        let terminal = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop", "error": null}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert!(terminal.patch_operations.is_none());
        let final_rounds = terminal.projection["toolRounds"].as_array().unwrap();
        assert_eq!(final_rounds.len(), 1, "must never create duplicate rows");
        let segs = terminal.projection["segments"].as_array().unwrap();
        assert!(segs
            .iter()
            .any(|s| s["type"] == "tool_use" && s["id"] == "call-search-1"));
    }

    #[test]
    fn live_projection_folds_mutating_effect_and_guidance_gates_without_duplication() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-mut".into(),
            turn_id: "turn".into(),
            attempt_id: "att-mut".into(),
        };

        projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-cmd-1",
                    "toolName": "run_command",
                    "query": "$ echo hi",
                    "toolArgs": "{\"command\":\"echo hi\"}",
                    "status": "searching"
                }),
                None,
            )
            .unwrap();

        let pending = projection
            .prepare(
                &identity,
                &json!({
                    "type": "human_guidance_request",
                    "roundNum": 1,
                    "toolCallId": "call-cmd-1",
                    "guidanceId": "approve:att-mut:1:0",
                    "question": "Approve run_command",
                    "responseType": "choice",
                    "options": [{"id": "approve", "label": "Approve"}]
                }),
                None,
            )
            .unwrap();
        let pending_ops = pending.patch_operations.as_ref().unwrap();
        assert_eq!(pending_ops[0]["op"], "set");
        assert_eq!(pending_ops[0]["path"], json!(["toolRounds", 0]));
        assert_eq!(pending_ops[0]["value"]["status"], "pending_approval");
        assert_eq!(pending_ops[0]["value"]["approvalId"], "approve:att-mut:1:0");

        let settled = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_effect",
                    "roundNum": 1,
                    "toolCallId": "call-cmd-1",
                    "toolName": "run_command",
                    "executionEffect": {"operationId": "op-1", "state": "returned", "recovery": "reconcile", "scope": "attempt"},
                    "toolContent": "hi\n",
                    "isError": false
                }),
                None,
            )
            .unwrap();
        let settled_ops = settled.patch_operations.as_ref().unwrap();
        assert_eq!(settled_ops[0]["op"], "set");
        assert_eq!(settled_ops[0]["path"], json!(["toolRounds", 0]));
        assert_eq!(settled_ops[0]["value"]["query"], "$ echo hi");
        assert_eq!(
            settled_ops[0]["value"]["toolArgs"],
            "{\"command\":\"echo hi\"}"
        );
        assert_eq!(settled_ops[0]["value"]["status"], "done");
        assert_eq!(settled_ops[0]["value"]["toolContent"], "hi\n");

        let ask = projection
            .prepare(
                &identity,
                &json!({
                    "type": "human_guidance_request",
                    "roundNum": 2,
                    "toolCallId": "call-ask-1",
                    "guidanceId": "hg_op2",
                    "question": "Which option?",
                    "responseType": "free_text",
                    "options": []
                }),
                None,
            )
            .unwrap();
        let ask_ops = ask.patch_operations.as_ref().unwrap();
        assert_eq!(ask_ops[0]["op"], "append");
        assert_eq!(ask_ops[0]["path"], json!(["toolRounds"]));
        assert_eq!(ask_ops[0]["value"][0]["status"], "awaiting_human");
        assert_eq!(ask_ops[0]["value"][0]["toolName"], "ask_human");
    }

    #[test]
    fn live_projection_preserves_narration_on_non_discard_reset_and_folds_programs() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-prog".into(),
            turn_id: "turn".into(),
            attempt_id: "att-prog".into(),
        };

        projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Let me inspect the files.", "thinking": "Checking README first."}),
                None,
            )
            .unwrap();
        assert_eq!(projection.current_content(), "Let me inspect the files.");

        projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-exec-1",
                    "toolName": "execute",
                    "query": "Run JavaScript program",
                    "toolArgs": "{\"input\":\"return 1;\"}",
                    "_hiddenToolAdapter": true
                }),
                None,
            )
            .unwrap();

        let after_reset = projection
            .prepare(
                &identity,
                &json!({"type": "delta_reset", "roundNum": 1, "discard": false, "contentEpoch": 1}),
                None,
            )
            .unwrap();
        assert_eq!(projection.current_content(), "");
        assert_eq!(after_reset.projection["content"], "");
        assert_eq!(after_reset.projection["thinking"], "");
        assert_eq!(
            after_reset.projection["toolRounds"][0]["assistantContent"],
            "Let me inspect the files."
        );
        assert_eq!(
            after_reset.projection["toolRounds"][0]["thinking"],
            "Checking README first."
        );

        projection
            .prepare(
                &identity,
                &json!({
                    "type": "program_start",
                    "roundNum": 8_800_000,
                    "llmRound": 0,
                    "programCallId": "call-exec-1",
                    "code": "const x = await tools.invoke('read_file', {path:'a.txt'}); return x;",
                    "childCallIds": [],
                    "childToolNames": [],
                    "limits": {"maxChildCalls": 16},
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "status": "running",
                    "tStart": 2000.0
                }),
                None,
            )
            .unwrap();
        projection
            .prepare(
                &identity,
                &json!({
                    "type": "program_progress",
                    "roundNum": 8_800_000,
                    "llmRound": 0,
                    "programCallId": "call-exec-1",
                    "childCallIds": ["child-1", "child-1", "child-2"],
                    "childToolNames": ["read_file", "read_file"],
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "status": "running"
                }),
                None,
            )
            .unwrap();
        let finished_prog = projection
            .prepare(
                &identity,
                &json!({
                    "type": "program_output",
                    "roundNum": 8_800_000,
                    "llmRound": 0,
                    "programCallId": "call-exec-1",
                    "result": {"kind": "observation", "reason": "need_review", "data": {"n": 2}},
                    "stats": {"engine": "tofu_ptc_rust", "outcome": "needs_model", "tool_calls": 2},
                    "status": "completed",
                    "childCallIds": ["child-1", "child-2"],
                    "childToolNames": ["read_file"],
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "tStart": 2000.0,
                    "tEnd": 2040.0
                }),
                None,
            )
            .unwrap();
        let finished_ops = finished_prog
            .patch_operations
            .as_ref()
            .expect("program_output must emit incremental patch");
        assert_eq!(finished_ops[0]["op"], "set");
        assert_eq!(finished_ops[0]["path"], json!(["toolRounds", 1]));
        let prog_row = &finished_ops[0]["value"];
        assert_eq!(prog_row["_programSynthetic"], true);
        assert_eq!(prog_row["_programCallId"], "call-exec-1");
        assert_eq!(prog_row["programStatus"], "completed");
        assert_eq!(prog_row["status"], "done");
        assert_eq!(prog_row["childCallIds"], json!(["child-1", "child-2"]));
        assert_eq!(prog_row["childToolNames"], json!(["read_file"]));
        assert_eq!(prog_row["programStats"]["outcome"], "needs_model");
        assert_eq!(prog_row["programResult"]["kind"], "observation");

        // Orphaned early-announced row is removed cleanly via incremental `remove` patch.
        let orphan_start = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 2,
                    "llmRound": 1,
                    "toolCallId": "call-orphan",
                    "toolName": "read_file",
                    "query": "Read orphan.txt",
                    "status": "searching"
                }),
                None,
            )
            .unwrap();
        assert_eq!(
            orphan_start.patch_operations.as_ref().unwrap()[0]["op"],
            "append"
        );
        let cleaned = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_result",
                    "roundNum": 2,
                    "llmRound": 1,
                    "toolCallId": "call-orphan",
                    "toolName": "read_file",
                    "query": "Read orphan.txt",
                    "results": [],
                    "status": "aborted",
                    "_providerAttemptDiscarded": true
                }),
                None,
            )
            .unwrap();
        let cleaned_ops = cleaned.patch_operations.as_ref().unwrap();
        assert_eq!(cleaned_ops[0]["op"], "remove");
        assert_eq!(cleaned_ops[0]["path"], json!(["toolRounds", 2]));

        let done = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop", "error": null}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        let rounds = done.projection["toolRounds"].as_array().unwrap();
        assert_eq!(
            rounds.len(),
            2,
            "outer execute row + one synthetic program row after orphan removal"
        );
        assert_eq!(rounds[0]["toolCallId"], "call-exec-1");
        assert_eq!(rounds[0]["_hiddenToolAdapter"], true);
    }

    #[test]
    fn build_projection_segments_stamps_task_id_and_attempt_id_on_round_prose() {
        let rounds = vec![json!({
            "roundNum": 1,
            "llmRound": 0,
            "toolCallId": "call-1",
            "toolName": "read_file",
            "toolArgs": "{\"path\":\"a.txt\"}",
            "attemptId": "att-42",
            "taskId": "task-42",
            "thinking": "Inspect a.txt first.",
            "assistantContent": "Reading a.txt now.",
            "status": "done",
            "toolContent": "hello",
        })];
        let segments =
            build_projection_segments(&rounds, "Final answer.", "Final thought.", "completed");
        assert_eq!(segments.len(), 5);
        for seg in &segments[..3] {
            assert_eq!(
                seg["attemptId"], "att-42",
                "segment missing attemptId: {seg}"
            );
            assert_eq!(seg["taskId"], "task-42", "segment missing taskId: {seg}");
            assert_eq!(seg["llmRound"], 0);
        }
    }

    #[test]
    fn live_projection_persists_evidence_ledger_from_tool_events_before_prose() {
        let proj = LiveProjection::new(1, 1, String::new(), String::new(), Vec::new());
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-ev".into(),
            turn_id: "turn-ev".into(),
            attempt_id: "att-ev".into(),
            task_id: "task-ev".into(),
        };
        let ledger = json!({
            "version": 1,
            "sources": [{
                "id": "S1",
                "url": "https://blog.rust-lang.org/2025/02/20/Rust-1.85.0/",
                "domain": "blog.rust-lang.org",
                "title": "Announcing Rust 1.85.0",
                "fetched": true
            }],
            "media": []
        });
        let after_tool = proj
            .prepare(
                &id,
                &json!({
                    "type": "tool_result",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-web-1",
                    "toolName": "web_search",
                    "query": "rust 1.85",
                    "results": [{"sourceId": "S1", "title": "Announcing Rust 1.85.0", "url": "https://blog.rust-lang.org/2025/02/20/Rust-1.85.0/"}],
                    "evidenceLedger": ledger,
                    "status": "done"
                }),
                None,
            )
            .unwrap();
        assert_eq!(after_tool.projection["evidenceLedger"], ledger);

        let completed = proj
            .prepare(
                &id,
                &json!({"type": "delta", "content": "Rust 1.85 stabilized async closures [S1]."}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert_eq!(completed.projection["evidenceLedger"], ledger);
    }
}
