//! Delegated worker attempt/turn settlement, restart handoff, and parent wake dispatch.

use super::*;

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

pub(in crate::engine::tools) fn is_terminal_assignment_status(status: Option<&str>) -> bool {
    tofu_contracts::worker_assignment::is_terminal_status(status)
}

pub(in crate::engine::tools) fn worker_restart_handoff_command_id(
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

pub(in crate::engine::tools) fn push_restart_predecessor(
    predecessors: &mut Vec<String>,
    attempt_id: &str,
) {
    let attempt_id = attempt_id.trim();
    if !attempt_id.is_empty() && !predecessors.iter().any(|known| known == attempt_id) {
        predecessors.push(attempt_id.to_owned());
    }
}

/// Every attempt id a restart chain replaced, oldest first. `restart_predecessors`
/// is the durable append-only list; records written before that list existed
/// carry only `restart_resumed_from`, which also names a replaced attempt and is
/// therefore treated as a member.
pub(in crate::engine::tools) fn restart_predecessor_attempts(doc: &Value) -> Vec<String> {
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

pub(in crate::engine::tools) fn worker_wake_command_id(
    assignment_id: &str,
    attempt_token: &str,
    mapped_status: &str,
) -> String {
    format!("worker-wake:{assignment_id}:{attempt_token}:{mapped_status}")
}

/// Per-dispatch token binding a re-dispatch command id to the attempt it
/// supersedes and the exact instruction it carries. Storage rejects a reused
/// `command_id` whose request payload changed (`is_command_id_reused_error`),
/// so a fixed `dispatch-asgn:{assignment_id}` made every dispatch after a
/// completed attempt fail (or silently replay the old receipt). Including the
/// prior settled/active attempt id and an instruction digest keeps an identical
/// retry idempotent while giving a changed instruction/attempt a fresh receipt.
pub(in crate::engine::tools) fn dispatch_attempt_token(doc: &Value, instruction: &str) -> String {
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

pub(in crate::engine::tools) fn needs_parent_wake(doc: &Value) -> bool {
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
pub(in crate::engine::tools) fn structured_trace_token(raw: Option<&str>) -> Option<String> {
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
pub(in crate::engine::tools) fn cancellation_trace_token(raw: Option<&str>) -> Option<String> {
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
pub(in crate::engine::tools) fn settlement_trace_reason(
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

pub(in crate::engine::tools) struct ParentWakeContext<'a> {
    pub(in crate::engine::tools) assignment_id: &'a str,
    pub(in crate::engine::tools) worker_conv_id: &'a str,
    pub(in crate::engine::tools) parent_conv_id: &'a str,
    pub(in crate::engine::tools) scope_project_path: &'a str,
    pub(in crate::engine::tools) workspace: &'a str,
    pub(in crate::engine::tools) branch: Option<&'a str>,
    pub(in crate::engine::tools) title: &'a str,
    pub(in crate::engine::tools) mapped_status: &'a str,
    pub(in crate::engine::tools) attempt_token: &'a str,
    pub(in crate::engine::tools) head_sha: Option<&'a str>,
    pub(in crate::engine::tools) diff_stat: Option<&'a str>,
    pub(in crate::engine::tools) final_content: &'a str,
    pub(in crate::engine::tools) error_detail: Option<&'a str>,
    pub(in crate::engine::tools) cancellation: Option<&'a str>,
    pub(in crate::engine::tools) auto_launched_deps: &'a [Value],
    pub(in crate::engine::tools) blocked_deps: &'a [Value],
    pub(in crate::engine::tools) advanced_review_loops: &'a [Value],
    pub(in crate::engine::tools) settled_empty: bool,
}

pub(in crate::engine::tools) fn mark_parent_notified_cas(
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

pub(in crate::engine::tools) fn send_and_record_parent_wake(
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
    let wake_res = crate::engine::tools::lead_inbox::deliver_or_coalesce_lead_wake(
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

pub(in crate::engine::tools) fn is_auto_checkpoint_excluded_path(path: &str) -> bool {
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
pub(in crate::engine::tools) fn auto_checkpoint_worker_worktree(
    project_path: &Path,
    workspace: &Path,
    assignment_id: &str,
) -> Option<String> {
    if !is_managed_worker_worktree(project_path, workspace) || !is_git_repo(workspace) {
        return None;
    }
    let timeout = crate::engine::tools::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT;
    let raw_out = run_git_bounded(
        "git",
        workspace,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        timeout,
    )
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
    let mut add_args: Vec<&str> = Vec::with_capacity(allowed.len() + 3);
    add_args.extend_from_slice(&["add", "-A", "--"]);
    for path in &allowed {
        add_args.push(path.as_str());
    }
    if !run_git_bounded("git", workspace, &add_args, timeout)
        .ok()?
        .status
        .success()
    {
        return None;
    }
    let has_staged = run_git_bounded("git", workspace, &["diff", "--cached", "--quiet"], timeout)
        .ok()
        .is_some_and(|out| out.status.code() == Some(1));
    if !has_staged {
        return None;
    }
    let mut commit_args: Vec<&str> = Vec::with_capacity(11);
    let has_name = git_output(workspace, &["config", "--get", "user.name"])
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    let has_email = git_output(workspace, &["config", "--get", "user.email"])
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_name {
        commit_args.extend_from_slice(&["-c", "user.name=ToFu Worker"]);
    }
    if !has_email {
        commit_args.extend_from_slice(&["-c", "user.email=worker@tofu.local"]);
    }
    let commit_msg = format!("chore(worker): auto-checkpoint verified edits for {assignment_id}");
    commit_args.extend_from_slice(&["-c", "commit.gpgsign=false", "commit", "-m", &commit_msg]);
    if !run_git_bounded("git", workspace, &commit_args, timeout)
        .ok()?
        .status
        .success()
    {
        return None;
    }
    git_output(workspace, &["rev-parse", "HEAD"]).ok()
}

/// Wire `tofu_turn_lifecycle::review_loops::ready_to_advance_on_settlement`
/// directly into worker settlement so open review loops immediately spawn
/// independent reviewers, trigger rework rounds, or settle without waiting for
/// a manual Coordinator `poll` turn.
pub(in crate::engine::tools) fn auto_advance_review_loops_on_settlement(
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

struct SettlementGitEvidence<'a> {
    auto_checkpoint_commit: Option<String>,
    head_sha: Option<String>,
    diff_stat: Option<String>,
    settled_empty: bool,
    mapped_status: &'static str,
    error_detail: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
fn collect_settlement_git_evidence<'a>(
    declared_status: &'static str,
    read_only: bool,
    workspace: &str,
    scope_project_path: &str,
    assignment_id: &str,
    base_commit: Option<&str>,
    final_content: &str,
    error_detail: Option<&'a str>,
    allow_auto_checkpoint: bool,
) -> SettlementGitEvidence<'a> {
    // Auto-stage and commit verified worker changes in writable isolated
    // worktrees on `completed` settlement so `review_project_work(accept, land=true)`
    // never hits `uncommitted_worktree_changes`. Callers invoke this strictly
    // AFTER `find_assignment` + stale-attempt fencing so a late predecessor
    // never commits a live successor's WIP edits.
    let auto_checkpoint_commit = if allow_auto_checkpoint
        && declared_status == "completed"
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
    let settled_empty =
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
    SettlementGitEvidence {
        auto_checkpoint_commit,
        head_sha,
        diff_stat,
        settled_empty,
        mapped_status,
        error_detail,
    }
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

    let mut cancellation: Option<String> = stop_attribution.map(|stop| stop.render());
    let explicit_attempt = worker_attempt_id.map(str::trim).filter(|s| !s.is_empty());
    let mut resolved_attempt_key = explicit_attempt.map(str::to_owned);
    let mut proj_for_cleanup = scope["projectPath"].as_str().unwrap_or("").to_owned();
    let mut just_settled = true;
    let mut auto_retry_requested = false;
    let mut settled_record: Option<(String, Value, Option<u64>)> = None;
    let mut trace_turn_id = String::new();
    let mut trace_task_id = String::new();
    let mut cached_evidence: Option<SettlementGitEvidence<'_>> = None;
    let mut settled_empty_override: Option<bool> = None;

    // Retry on `database_conflict` (e.g., concurrent `delegate_work` `pending -> running`
    // bump or concurrent sibling writer), re-reading the fresh assignment row and
    // re-checking every stale-attempt and terminal-finality fence before writing.
    const SETTLE_CAS_ATTEMPTS: u32 = 8;
    for cas_attempt in 0..SETTLE_CAS_ATTEMPTS {
        let (stored_key, mut doc, version) = match find_assignment(client, owner, assignment_id) {
            Ok(Some(found)) => found,
            Ok(None) => break,
            Err(_) => {
                if cas_attempt == 0 {
                    break;
                }
                return;
            }
        };
        proj_for_cleanup = doc["project_path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| scope["projectPath"].as_str().unwrap_or("").to_owned());
        trace_turn_id = doc["turn_id"].as_str().unwrap_or("").to_owned();
        trace_task_id = doc["task_id"].as_str().unwrap_or("").to_owned();
        cancellation = stop_attribution
            .map(|stop| stop.render())
            .or_else(|| cancellation_attribution(&doc));
        resolved_attempt_key = explicit_attempt.map(str::to_owned).or_else(|| {
            doc.get("attempt_id")
                .or_else(|| doc.get("turn_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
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
        // late predecessor settlement from overwriting a live successor or
        // committing its worktree WIP edits while still letting the successor
        // complete first and wake the parent.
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
            let caller_is_handoff_predecessor = !caller_is_current
                && restart_predecessor_attempts(&doc)
                    .iter()
                    .any(|predecessor| predecessor == caller_attempt);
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
        let already_terminally_settled_for_attempt = is_terminal_assignment_status(current_status)
            && settled_this_attempt
            && !inferred_orphan_settlement;

        // Collect git evidence (including auto-checkpointing writable worktree edits)
        // strictly AFTER `find_assignment` + stale-attempt fencing, and cache it
        // across CAS retries so git runs at most once per settlement.
        let evidence = cached_evidence.get_or_insert_with(|| {
            collect_settlement_git_evidence(
                declared_status,
                read_only,
                workspace,
                scope_project_path,
                assignment_id,
                base_commit,
                final_content,
                error_detail,
                !already_terminally_settled_for_attempt,
            )
        });
        let mapped_status = evidence.mapped_status;
        let effective_error_detail = evidence.error_detail;
        let incoming_inferred_orphan = matches!(
            effective_error_detail,
            Some("orphaned_no_live_worker" | "orphaned_launching_no_payload")
        );
        // Same-attempt terminal finality fence: once this exact attempt has a
        // durable terminal outcome, a later settlement of the same attempt must
        // not rewrite that outcome (status, error, final answer, commit
        // evidence) or emit another parent wake.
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
        let already_settled_this_attempt =
            current_status == Some(mapped_status) && settled_this_attempt;
        if already_settled_this_attempt {
            // Terminal state already persisted, but the prior parent wake failed
            // or crashed before acknowledgment; retry the idempotent wake below.
            just_settled = false;
            settled_empty_override = doc.get("settled_empty").and_then(Value::as_bool);
            let effective_empty = settled_empty_override.unwrap_or(evidence.settled_empty);
            auto_retry_requested = effective_empty
                && doc
                    .get("auto_retry_requested")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            settled_record = Some((stored_key, doc, version));
            break;
        }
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
                if evidence.settled_empty {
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
        auto_retry_requested = evidence.settled_empty && decision_requested;
        if let Some(obj) = doc.as_object_mut() {
            obj.entry("owner".to_owned())
                .or_insert_with(|| json!(owner));
            obj.insert("status".into(), json!(mapped_status));
            obj.insert("settled_attempt_id".into(), json!(attempt_token));
            if evidence.settled_empty {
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
            obj.insert("head_commit".into(), json!(evidence.head_sha));
            obj.insert("diff_stat".into(), json!(evidence.diff_stat));
            if let Some(ref cp_sha) = evidence.auto_checkpoint_commit {
                obj.insert("auto_checkpoint_commit".into(), json!(cp_sha));
            }
            let summary: String = final_content
                .chars()
                .take(FINAL_ANSWER_SUMMARY_CHARS)
                .collect();
            obj.insert("final_answer".into(), json!(summary));
            if let Some(err) = effective_error_detail {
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
        match record_put(
            client,
            owner,
            WORKER_ASSIGNMENT_NAMESPACE,
            &stored_key,
            doc.clone(),
            version,
            &cmd,
        ) {
            Ok(rec) => {
                let settled_ver = rec.get("version").and_then(Value::as_u64);
                settled_record = Some((stored_key, doc, settled_ver));
                break;
            }
            Err(err)
                if err.contains("database_conflict") && cas_attempt + 1 < SETTLE_CAS_ATTEMPTS =>
            {
                continue;
            }
            Err(_) => {
                return;
            }
        }
    }

    let evidence = cached_evidence.unwrap_or_else(|| {
        collect_settlement_git_evidence(
            declared_status,
            read_only,
            workspace,
            scope_project_path,
            assignment_id,
            base_commit,
            final_content,
            error_detail,
            true,
        )
    });
    let settled_empty = settled_empty_override.unwrap_or(evidence.settled_empty);
    let mapped_status = evidence.mapped_status;
    let error_detail = evidence.error_detail;
    let head_sha = evidence.head_sha;
    let diff_stat = evidence.diff_stat;

    // First empty settlement requests an automatic retry decision and stays
    // silent to the parent; only a subsequent empty (or non-retryable)
    // settlement emits the ordinary single parent failure notice.
    if auto_retry_requested {
        return;
    }

    if just_settled
        && matches!(mapped_status, "completed" | "failed" | "cancelled")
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
