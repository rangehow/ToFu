use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::dispatch_effects::content_addressed_command_id;
use crate::execution_host::engine::{CommandControlClient, ControlEndpoint};
use crate::execution_host::{
    deliver_swarm_autocontinue_started, deliver_swarm_started, AbortRequest, ExecutionHostPort,
    HostError, StartReceipt, StartRequest, TaskRemoval,
};
use http::StatusCode;
use serde_json::{json, Map, Value};
use tofu_bytes_util::sha256_hex;
use tofu_core_rs::engine::provider_routing::ModelRoutingStore;
use tofu_front_host::routes::execution::TaskExecutionFailure;

use super::start_request::*;
use super::*;

fn system_time_to_unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn row_created_at_ms(row: &Value) -> Option<u64> {
    row.get("createdAtMs")
        .or_else(|| row.get("created_at_ms"))
        .or_else(|| row.get("startedAtMs"))
        .or_else(|| row.get("started_at_ms"))
        .or_else(|| row.pointer("/payload/createdAtMs"))
        .or_else(|| row.pointer("/payload/startedAtMs"))
        .and_then(Value::as_u64)
}

fn bounded_abort_command_id(
    prefix: &str,
    owner_user_id: u64,
    task_id: &str,
    now_ms: i64,
    payload: Value,
) -> (Value, String) {
    let candidate = format!("{prefix}:{owner_user_id}:{task_id}:{now_ms}");
    let fallback = format!(
        "{prefix}:{owner_user_id}:{}:{now_ms}",
        &sha256_hex(task_id.as_bytes())[..32]
    );
    content_addressed_command_id(
        "worker_job.request_cancel",
        owner_user_id as i64,
        &candidate,
        &fallback,
        payload,
    )
}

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
        let stop_at_ms = system_time_to_unix_ms(stop_at);
        let mut aborted =
            self.host
                .abort_conversation_before(owner_user_id, conversation_id, stop_at);
        let mut resident_task_ids: HashSet<String> = HashSet::new();
        let mut newer_turn_observed = false;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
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
                    if row_created_at_ms(&row).is_some_and(|created_ms| created_ms > stop_at_ms) {
                        newer_turn_observed = true;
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
                    let payload = json!({
                        "task_id": task_id,
                        "user_id": owner_user_id,
                        "now_ms": now_ms,
                        "reason": "conversation_aborted_by_user",
                    });
                    let (payload, cid) = bounded_abort_command_id(
                        "abort-conv",
                        owner_user_id,
                        task_id,
                        now_ms,
                        payload,
                    );
                    if let Ok(res) = storage.command(
                        "worker_job.request_cancel",
                        payload.as_object(),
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
                                if row_created_at_ms(turn)
                                    .is_some_and(|started_ms| started_ms > stop_at_ms)
                                {
                                    newer_turn_observed = true;
                                    continue;
                                }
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
                // Only reap resident background commands when no replacement turn
                // started strictly after `stop_at` (avoiding killing commands
                // spawned by a newer turn), and pass `stopAtMs` for exact fencing.
                if !newer_turn_observed {
                    if let Ok(bg_res) = CommandControlClient::call(
                        &endpoint,
                        "abort_conversation_background_commands",
                        "",
                        owner_user_id,
                        json!({
                            "conversationId": conversation_id,
                            "reason": "conversation_aborted_by_user",
                            "stopAtMs": stop_at_ms,
                        }),
                        None,
                    ) {
                        let stopped = bg_res["stopped"].as_u64().unwrap_or(0) as usize;
                        aborted = aborted.saturating_add(stopped);
                    }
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
        let mut storage_error: Option<String> = None;
        let mut cancel_ids: Vec<String> = Vec::new();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        if let Some((storage, _)) = &self.compaction_storage {
            if task_id.starts_with("conversation-attempt:")
                || task_id.starts_with("conversation-plan:")
            {
                cancel_ids.push(task_id.to_owned());
            } else {
                match storage.query(
                    "worker_job.active.list",
                    json!({
                        "user_id": owner_user_id,
                        "task_kinds": ["conversation-attempt", "conversation-plan"],
                    })
                    .as_object(),
                    None,
                    None,
                ) {
                    Ok(Value::Array(rows)) => {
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
                                    if !cancel_ids.iter().any(|existing| existing == tid) {
                                        cancel_ids.push(tid.to_owned());
                                    }
                                }
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        storage_error = Some(format!("{}: {}", err.code, err.message));
                    }
                }
            }
            for tid in &cancel_ids {
                let payload = json!({
                    "task_id": tid,
                    "user_id": owner_user_id,
                    "now_ms": now_ms,
                    "reason": "user_abort",
                });
                let (payload, cid) =
                    bounded_abort_command_id("abort-task", owner_user_id, tid, now_ms, payload);
                match storage.command(
                    "worker_job.request_cancel",
                    payload.as_object(),
                    Some(&cid),
                    None,
                ) {
                    Ok(res) => {
                        if res["accepted"] == true {
                            durable_cancelled = true;
                        } else if res["alreadyTerminal"] == true {
                            durable_already_terminal = true;
                        }
                    }
                    Err(err) => {
                        storage_error = Some(format!("{}: {}", err.code, err.message));
                    }
                }
            }
        }

        // Forward `"abort"` RPC to live `tofu-engine serve` for every resolved
        // task id (and any active turn whose `attemptId` matches `task_id`) so
        // active turns cancel immediately without waiting for heartbeat expiry.
        let mut resident_aborted = false;
        let mut resident_already_cancelled = false;
        if let Some(path) = &self.resident_control {
            if let Ok(Some(endpoint)) = ControlEndpoint::probe_current_service_state(path) {
                let mut resident_targets = cancel_ids.clone();
                if !resident_targets.iter().any(|existing| existing == task_id) {
                    resident_targets.push(task_id.to_owned());
                }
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
                            let matches_attempt =
                                turn.get("attemptId").and_then(Value::as_str) == Some(task_id);
                            if matches_attempt {
                                if let Some(tid) = turn
                                    .get("id")
                                    .or_else(|| turn.get("taskId"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    if !resident_targets.iter().any(|existing| existing == tid) {
                                        resident_targets.push(tid.to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
                for target_id in &resident_targets {
                    if let Ok(res) = CommandControlClient::call(
                        &endpoint,
                        "abort",
                        target_id,
                        owner_user_id,
                        json!({"reason": "user_abort"}),
                        None,
                    ) {
                        if res["aborting"] == true
                            || res["accepted"] == true
                            || res["aborted"] == true
                        {
                            resident_aborted = true;
                        }
                        if res["alreadyCancelled"] == true {
                            resident_already_cancelled = true;
                        }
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
        if let Some(detail) = storage_error {
            return Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_unavailable",
                "Storage unavailable",
                format!("Failed to cancel durable task in storage: {detail}"),
            ));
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
                    let unavailable = || {
                        TaskExecutionFailure::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "execution_host_unavailable",
                            "Execution host unavailable",
                            "The resident execution owner could not be reached to delete the task.",
                        )
                    };
                    let endpoint = ControlEndpoint::from_current_service_state(path)
                        .map_err(|_| unavailable())?;
                    let result =
                        CommandControlClient::remove_settled_task(&endpoint, owner, task_id)
                            .map_err(|_| unavailable())?;
                    if result["removed"] == true {
                        return Ok(json!({"taskId": task_id, "status": "deleted"}));
                    }
                    if result["removed"] == false {
                        let reason = result["reason"].as_str().unwrap_or("");
                        if reason == "task_still_active" {
                            // Actually request cancellation on the active split-process
                            // task before returning 409 so callers waiting on
                            // cancellation do not hang indefinitely.
                            let _ = self.abort_task_impl(owner_user_id, task_id);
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
