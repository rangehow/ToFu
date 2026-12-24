use std::collections::HashSet;
use std::time::SystemTime;

use crate::execution_host::engine::{CommandControlClient, ControlEndpoint};
use crate::execution_host::{
    deliver_swarm_autocontinue_started, deliver_swarm_started, AbortRequest, ExecutionHostPort,
    HostError, StartReceipt, StartRequest, TaskRemoval,
};
use http::StatusCode;
use serde_json::{json, Map, Value};
use tofu_core_rs::engine::provider_routing::ModelRoutingStore;
use tofu_front_host::routes::execution::TaskExecutionFailure;

use super::start_request::*;
use super::*;

impl NativeExecution {
    pub(super) fn abort_conversation_before_impl(
        &self,
        owner_user_id: i64,
        conversation_id: &str,
        stop_at: SystemTime,
    ) -> usize {
        let Ok(owner_user_id) = u64::try_from(owner_user_id) else {
            return 0;
        };
        if owner_user_id == 0 {
            return 0;
        }
        let mut aborted =
            self.host
                .abort_conversation_before(owner_user_id, conversation_id, stop_at);
        let mut resident_task_ids: HashSet<String> = HashSet::new();
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if let Some((storage, _)) = &self.compaction_storage {
            if let Ok(Value::Array(rows)) = storage.query(
                "worker_job.active.list",
                json!({
                    "user_id": owner_user_id,
                    "task_kinds": ["conversation-attempt", "conversation-plan"],
                })
                .as_object(),
                None,
                None,
            ) {
                for row in rows {
                    let matches = row
                        .get("conversationId")
                        .or_else(|| row.get("convId"))
                        .or_else(|| row.pointer("/payload/conversationId"))
                        .and_then(Value::as_str)
                        == Some(conversation_id);
                    if !matches {
                        continue;
                    }
                    let Some(task_id) = row
                        .get("taskId")
                        .or_else(|| row.get("task_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    resident_task_ids.insert(task_id.to_owned());
                    let cid = format!("abort-conv:{owner_user_id}:{task_id}:{now_ms}");
                    if let Ok(res) = storage.command(
                        "worker_job.request_cancel",
                        json!({
                            "task_id": task_id,
                            "user_id": owner_user_id,
                            "now_ms": now_ms,
                            "reason": "conversation_aborted_by_user",
                        })
                        .as_object(),
                        Some(&cid),
                        None,
                    ) {
                        if res["accepted"] == true {
                            aborted += 1;
                        }
                    }
                }
            }
        }
        if let Some(path) = &self.resident_control {
            if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                if let Ok(resp) = CommandControlClient::call(
                    &endpoint,
                    "active_turns",
                    "",
                    owner_user_id,
                    json!({}),
                    None,
                ) {
                    if let Some(turns) = resp["turns"].as_array() {
                        for turn in turns {
                            if turn["conversationId"].as_str() == Some(conversation_id) {
                                if let Some(tid) = turn
                                    .get("id")
                                    .or_else(|| turn.get("taskId"))
                                    .and_then(Value::as_str)
                                {
                                    resident_task_ids.insert(tid.to_owned());
                                }
                            }
                        }
                    }
                }
                for task_id in resident_task_ids {
                    if CommandControlClient::call(
                        &endpoint,
                        "abort",
                        &task_id,
                        owner_user_id,
                        json!({"reason": "conversation_aborted_by_user"}),
                        None,
                    )
                    .is_ok_and(|res| {
                        res["aborting"] == true || res["accepted"] == true || res["aborted"] == true
                    }) && aborted == 0
                    {
                        aborted += 1;
                    }
                }
                if let Ok(bg_res) = CommandControlClient::call(
                    &endpoint,
                    "abort_conversation_background_commands",
                    "",
                    owner_user_id,
                    json!({
                        "conversationId": conversation_id,
                        "reason": "conversation_aborted_by_user",
                    }),
                    None,
                ) {
                    let stopped = bg_res["stopped"].as_u64().unwrap_or(0) as usize;
                    aborted = aborted.saturating_add(stopped);
                }
            }
        }
        aborted
    }

    pub(super) fn abort_task_impl(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner_user_id = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| {
                TaskExecutionFailure::new(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "Authentication required",
                    "resident execution requires an authenticated positive owner",
                )
            })?;
        let local = self.host.abort(AbortRequest {
            owner_user_id,
            task_id: task_id.to_owned(),
            reason: "user_abort".to_owned(),
        });
        let local_receipt = match local {
            Ok(receipt) => Some(receipt),
            Err(HostError::TaskNotFound { .. }) => None,
            Err(other) => return Err(Self::failure(other)),
        };

        // Also cancel any matching durable worker job (`conversation-attempt`,
        // `conversation-plan`) in storage so split-process workers observe it.
        let mut durable_cancelled = false;
        let mut durable_already_terminal = false;
        let now_ms = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if let Some((storage, _)) = &self.compaction_storage {
            let mut cancel_ids: Vec<String> = Vec::new();
            if task_id.starts_with("conversation-attempt:")
                || task_id.starts_with("conversation-plan:")
            {
                cancel_ids.push(task_id.to_owned());
            } else if let Ok(Value::Array(rows)) = storage.query(
                "worker_job.active.list",
                json!({
                    "user_id": owner_user_id,
                    "task_kinds": ["conversation-attempt", "conversation-plan"],
                })
                .as_object(),
                None,
                None,
            ) {
                for row in rows {
                    let row_tid = row
                        .get("taskId")
                        .or_else(|| row.get("task_id"))
                        .and_then(Value::as_str);
                    let row_attempt = row
                        .get("attemptId")
                        .or_else(|| row.pointer("/payload/attemptId"))
                        .and_then(Value::as_str);
                    if row_tid == Some(task_id) || row_attempt == Some(task_id) {
                        if let Some(tid) = row_tid {
                            cancel_ids.push(tid.to_owned());
                        }
                    }
                }
            }
            for tid in &cancel_ids {
                let cid = format!("abort-task:{owner_user_id}:{tid}:{now_ms}");
                if let Ok(res) = storage.command(
                    "worker_job.request_cancel",
                    json!({
                        "task_id": tid,
                        "user_id": owner_user_id,
                        "now_ms": now_ms,
                        "reason": "user_abort",
                    })
                    .as_object(),
                    Some(&cid),
                    None,
                ) {
                    if res["accepted"] == true {
                        durable_cancelled = true;
                    } else if res["alreadyTerminal"] == true {
                        durable_already_terminal = true;
                    }
                }
            }
        }

        // Forward `"abort"` RPC to live `tofu-engine serve` so active turns
        // cancel immediately without waiting for heartbeat expiry.
        let mut resident_aborted = false;
        let mut resident_already_cancelled = false;
        if let Some(path) = &self.resident_control {
            if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                if let Ok(res) = CommandControlClient::call(
                    &endpoint,
                    "abort",
                    task_id,
                    owner_user_id,
                    json!({"reason": "user_abort"}),
                    None,
                ) {
                    if res["aborting"] == true || res["accepted"] == true || res["aborted"] == true
                    {
                        resident_aborted = true;
                    }
                    if res["alreadyCancelled"] == true {
                        resident_already_cancelled = true;
                    }
                }
            }
        }

        if let Some(receipt) = local_receipt {
            return Ok(json!({
                "aborted": receipt.accepted || durable_cancelled || resident_aborted,
                "taskId": receipt.task_id,
                "alreadyCancelled": receipt.already_cancelled || resident_already_cancelled,
            }));
        }
        if durable_cancelled || resident_aborted || resident_already_cancelled {
            return Ok(json!({
                "aborted": durable_cancelled || resident_aborted,
                "taskId": task_id,
                "alreadyCancelled": resident_already_cancelled,
            }));
        }
        if durable_already_terminal {
            return Ok(json!({
                "aborted": false,
                "taskId": task_id,
                "alreadyCancelled": true,
            }));
        }
        Err(TaskExecutionFailure::not_found(task_id))
    }

    pub(super) fn snapshot_tasks_impl(
        &self,
        owner_user_id: i64,
    ) -> Result<Vec<Value>, TaskExecutionFailure> {
        let owner_user_id = u64::try_from(owner_user_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut rows = self.host.snapshot_owned(owner_user_id);
        if let Some(path) = &self.resident_control {
            let unavailable = || {
                TaskExecutionFailure::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "execution_host_unavailable",
                    "Execution host unavailable",
                    "The resident execution owner did not confirm the task list.",
                )
            };
            let endpoint =
                ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
            let snapshot = CommandControlClient::list_active_tasks(&endpoint, owner_user_id, true)
                .map_err(|_| unavailable())?;
            let remote_tasks = snapshot["tasks"].as_array().ok_or_else(unavailable)?;
            let mut seen: HashSet<String> = rows
                .iter()
                .filter_map(|row| row["task_id"].as_str().map(str::to_owned))
                .collect();
            for remote in remote_tasks {
                let task_id = remote
                    .get("id")
                    .or_else(|| remote.get("task_id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(unavailable)?;
                if seen.insert(task_id.to_owned()) {
                    rows.push(project_resident_task_row(task_id, remote));
                }
            }
        }
        // Preserve active-first ordering across merged local + resident rows.
        let mut active_rows = Vec::with_capacity(rows.len());
        let mut settled_rows = Vec::new();
        for row in rows {
            if is_active_task_row(&row) {
                active_rows.push(row);
            } else {
                settled_rows.push(row);
            }
        }
        active_rows.extend(settled_rows);
        Ok(active_rows)
    }

    pub(super) fn remove_task_impl(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner_user_id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| TaskExecutionFailure::not_found(task_id))?;
        match self.host.remove_owned_task(owner, task_id) {
            TaskRemoval::Removed => Ok(json!({"taskId": task_id, "status": "deleted"})),
            TaskRemoval::Active => Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "task_active",
                "Task is still active",
                "Cancellation was requested. Delete the task after it reaches a terminal state.",
            )),
            TaskRemoval::Settling => Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "task_settling",
                "Task is still settling",
                "Retry deletion after terminal settlement.",
            )),
            TaskRemoval::Missing => {
                if let Some(path) = &self.resident_control {
                    if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                        if let Ok(result) =
                            CommandControlClient::remove_settled_task(&endpoint, owner, task_id)
                        {
                            if result["removed"] == true {
                                return Ok(json!({"taskId": task_id, "status": "deleted"}));
                            }
                            if result["removed"] == false {
                                let reason = result["reason"].as_str().unwrap_or("");
                                if reason == "task_still_active" {
                                    return Err(TaskExecutionFailure::new(
                                        StatusCode::CONFLICT,
                                        "task_active",
                                        "Task is still active",
                                        "Cancellation was requested. Delete the task after it reaches a terminal state.",
                                    ));
                                }
                                return Err(TaskExecutionFailure::new(
                                    StatusCode::CONFLICT,
                                    "task_settling",
                                    "Task is still settling",
                                    "Retry deletion after terminal settlement.",
                                ));
                            }
                        }
                    }
                }
                Err(TaskExecutionFailure::not_found(task_id))
            }
        }
    }
}

impl NativeExecution {
    pub(super) fn resolve_default_model(&self, owner_user_id: u64) -> Option<String> {
        if let Some((client, _)) = self
            .compaction_storage
            .as_ref()
            .filter(|(client, _)| client.owner_id() == owner_user_id)
        {
            let tenant = client
                .tenant_id()
                .map(|id| id.to_string())
                .unwrap_or_default();
            if let Ok(Some(authority)) = client.get_authority(owner_user_id, &tenant) {
                if let Some(default_chat) = authority
                    .pointer("/document/defaults/chat")
                    .or_else(|| authority.pointer("/document/default_model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(default_chat.to_owned());
                }
                if let Some(offerings) = authority
                    .pointer("/document/offerings")
                    .and_then(Value::as_array)
                {
                    for offering in offerings {
                        if offering.get("identity_state").and_then(Value::as_str)
                            == Some("pending_identity")
                        {
                            continue;
                        }
                        if let Some(model_id) = offering
                            .pointer("/model/model_id")
                            .or_else(|| offering.get("logical_model_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return Some(model_id.to_owned());
                        }
                    }
                }
            }
        }
        std::env::var("TOFU_NATIVE_DEFAULT_MODEL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    pub(super) fn build_start_request(
        &self,
        owner_user_id: u64,
        body: &Value,
    ) -> Result<(&'static str, StartRequest), TaskExecutionFailure> {
        let default_model = self.resolve_default_model(owner_user_id);
        parse_start_request(owner_user_id, body, default_model.as_deref())
    }

    pub(super) fn start_and_notify(
        &self,
        owner_user_id: u64,
        body: &Value,
        start: StartRequest,
    ) -> Result<StartReceipt, TaskExecutionFailure> {
        let conversation_id = start.identity.conversation_id.clone();
        let receipt = self.host.start(start).map_err(Self::failure)?;
        if receipt.accepted && !receipt.duplicate {
            if let Some(hub) = &self.push_hub {
                let autocontinue = body
                    .get("swarmAutoContinue")
                    .or_else(|| body.get("swarm_autocontinue"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if autocontinue {
                    deliver_swarm_autocontinue_started(
                        hub,
                        owner_user_id,
                        &conversation_id,
                        &receipt.task_id,
                    );
                }
                if let Some(swarm_id) = body
                    .get("swarmId")
                    .or_else(|| body.get("swarm_id"))
                    .or_else(|| body.get("swarmRunId"))
                    .or_else(|| body.get("swarm_run_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    deliver_swarm_started(hub, owner_user_id, &conversation_id, Some(swarm_id));
                }
            }
        }
        Ok(receipt)
    }
}

pub(super) fn project_resident_task_row(task_id: &str, remote: &Value) -> Value {
    let kind = remote
        .get("kind")
        .and_then(Value::as_str)
        .or_else(|| remote.pointer("/workUnit/kind").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or("native-turn");
    let status = remote
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("running");
    let created_at = remote
        .get("startedAtMs")
        .or_else(|| remote.get("created_at"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let finished_at = remote
        .get("finishedAtMs")
        .or_else(|| remote.get("finished_at"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut meta = Map::new();
    if let Some(conv_id) = remote
        .get("conversationId")
        .or_else(|| remote.get("conversation_id"))
        .and_then(Value::as_str)
    {
        meta.insert("conversation_id".to_owned(), json!(conv_id));
    }
    if let Some(turn_id) = remote
        .get("turnId")
        .or_else(|| remote.get("turn_id"))
        .and_then(Value::as_str)
    {
        meta.insert("turn_id".to_owned(), json!(turn_id));
    }
    if let Some(attempt_id) = remote
        .get("attemptId")
        .or_else(|| remote.get("attempt_id"))
        .and_then(Value::as_str)
    {
        meta.insert("attempt_id".to_owned(), json!(attempt_id));
    }
    if let Some(aborted) = remote.get("aborted").and_then(Value::as_bool) {
        meta.insert("aborted".to_owned(), json!(aborted));
    }
    if let Some(reason) = remote.get("abortReason").filter(|v| !v.is_null()) {
        meta.insert("abort_reason".to_owned(), reason.clone());
    }
    if let Some(steers) = remote.get("pendingSteers").and_then(Value::as_u64) {
        meta.insert("pending_steers".to_owned(), json!(steers));
    }
    if let Some(work_unit) = remote.get("workUnit").filter(|v| !v.is_null()) {
        meta.insert("work_unit".to_owned(), work_unit.clone());
    }
    meta.insert("source".to_owned(), json!("resident"));
    let mut row = json!({
        "id": task_id,
        "task_id": task_id,
        "kind": kind,
        "status": status,
        "created_at": created_at,
        "finished_at": finished_at,
        "meta": Value::Object(meta),
    });
    if let Some(active) = remote.get("active").and_then(Value::as_bool) {
        row["active"] = json!(active);
    }
    if let Some(settled) = remote.get("settled").and_then(Value::as_bool) {
        row["settled"] = json!(settled);
    }
    row
}

pub(super) fn is_active_task_row(row: &Value) -> bool {
    if let Some(active) = row.get("active").and_then(Value::as_bool) {
        return active;
    }
    matches!(
        row.get("status").and_then(Value::as_str),
        Some("pending" | "running" | "cancelling" | "waiting_human")
    )
}
