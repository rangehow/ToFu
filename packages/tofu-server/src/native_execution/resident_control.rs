use crate::execution_host::engine::{ActiveTurnRegistry, CommandControlClient, ControlEndpoint};
use crate::execution_host::{deliver_swarm_complete, ExecutionHostPort};
use http::StatusCode;
use serde_json::{json, Value};
use tofu_front_host::routes::execution::{
    DurableJobAvailability, LiveGuidanceCommand, TaskExecutionFailure,
    MAX_HUMAN_GATE_REQUEST_ID_LENGTH, MAX_HUMAN_GATE_RESPONSE_LENGTH,
};

use super::*;

impl NativeExecution {
    pub(super) fn remote_control(
        &self,
        method: &str,
        owner: u64,
        task_id: &str,
        params: Value,
        result_flag: &str,
    ) -> Result<Option<Value>, TaskExecutionFailure> {
        let Some(path) = &self.resident_control else {
            return Ok(None);
        };
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The resident execution owner did not confirm the request.",
            )
        };
        let scoped_guidance = method == "guidance_answer" && params.get("liveCommand").is_some();
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        let result = CommandControlClient::call(&endpoint, method, task_id, owner, params, None)
            .map_err(|error| {
                if method == "guidance_answer" {
                    Self::guidance_storage_failure(&error.code, &error.detail)
                } else {
                    unavailable()
                }
            })?;
        if result.is_null() {
            return Ok(None);
        }
        let valid = match (result_flag, result[result_flag].as_bool()) {
            ("resolved", Some(true)) if scoped_guidance => {
                result.as_object().is_some_and(|row| row.len() == 2)
                    && result["acceptance"]
                        .as_object()
                        .is_some_and(|receipt| receipt.len() == 2)
                    && result["acceptance"]["conversationRevision"].is_u64()
                    && result["acceptance"]["idempotentReplay"].is_boolean()
            }
            ("resolved", Some(true)) => result.as_object().is_some_and(|row| row.len() == 1),
            ("aborted", Some(true)) => result.as_object().is_some_and(|row| row.len() == 1),
            ("known", Some(true)) if method == "swarm_status" => Self::valid_swarm_status(&result),
            ("stopped", Some(true)) => result["status"] == "stopped",
            ("stopped", Some(false)) => {
                result["reason"] == "not_running"
                    && result["status"]
                        .as_str()
                        .is_some_and(|status| !status.is_empty())
            }
            ("interrupted", Some(true)) => result["pid"].as_u64().is_some_and(|pid| pid > 0),
            ("backgrounded", Some(true)) => result["commandId"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
            ("interrupted" | "backgrounded", Some(false)) => result["reason"].is_string(),
            _ => false,
        };
        if valid {
            Ok(Some(result))
        } else {
            Err(unavailable())
        }
    }

    pub(super) fn deliver_client_tool(
        &self,
        owner: u64,
        task: &str,
        body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let params = ActiveTurnRegistry::client_tool_callback_params(task, body).ok_or_else(|| {
            TaskExecutionFailure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid client tool result",
                "Expected call_id, content, and optional boolean is_error within the callback limits.",
            )
        })?;
        let call_id = params["call_id"]
            .as_str()
            .expect("validated call ID")
            .to_owned();
        let local = self
            .commands
            .as_ref()
            .is_some_and(|registry| registry.resolve_client_tool(owner, task, &params));
        // Scoped standalone headless tasks start in this API host. A missed
        // callback is a replay or belongs to another task, never the resident.
        let local_headless =
            tofu_core_rs::engine::storage_v2::is_scoped_headless_tool_task_id(task);
        if !local
            && (local_headless
                || self
                    .remote_control(
                        "client_tool_result",
                        owner,
                        task,
                        Value::Object(params),
                        "resolved",
                    )?
                    .is_none())
        {
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "task_not_found",
                "Pending client tool not found",
                "No live client tool call with this ID belongs to this task.",
            ));
        }
        Ok(json!({"taskId": task, "callId": call_id, "resolved": true}))
    }

    pub(super) fn guidance_storage_failure(code: &str, detail: &str) -> TaskExecutionFailure {
        let status = match code {
            "database_not_found" => StatusCode::NOT_FOUND,
            "database_invalid_payload" => StatusCode::BAD_REQUEST,
            "database_conflict" | "turn_projection_stale" => StatusCode::CONFLICT,
            "database_forbidden" => StatusCode::FORBIDDEN,
            "control_unavailable" | "control_refused" => {
                return TaskExecutionFailure::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "execution_host_unavailable",
                    "Execution host unavailable",
                    "The resident execution owner did not confirm the guidance response.",
                )
            }
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        TaskExecutionFailure::new(status, code, "Guidance response rejected", detail)
    }

    pub(super) fn answer_guidance(
        &self,
        owner: u64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.deliver_guidance(owner, guidance_id, response, None)
    }

    pub(super) fn deliver_guidance(
        &self,
        owner: u64,
        guidance_id: &str,
        response: &str,
        command: Option<&LiveGuidanceCommand>,
    ) -> Result<Value, TaskExecutionFailure> {
        if guidance_id.trim().is_empty()
            || guidance_id.chars().count() > MAX_HUMAN_GATE_REQUEST_ID_LENGTH
            || response.trim().is_empty()
            || response.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH
        {
            return Err(TaskExecutionFailure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid guidance response",
                "A valid guidanceId and non-empty response are required.",
            ));
        }
        let gates = self.human_gates.as_ref().ok_or_else(|| {
            Self::unsupported("human-response", "no human guidance registry is composed")
        })?;
        let missing = || {
            TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Not found",
                "Guidance request not found or expired",
            )
        };
        let local = match command {
            Some(command) => gates.answer_attended(owner, guidance_id, response, command),
            None => gates.answer_owned(owner, guidance_id, response),
        };
        let receipt = match local {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                let mut params = json!({"response":response});
                if let Some(command) = command {
                    params["liveCommand"] = json!(command);
                }
                self.remote_control("guidance_answer", owner, guidance_id, params, "resolved")?
                    .ok_or_else(missing)?
            }
            Err(error) if error.code == "database_not_found" => return Err(missing()),
            Err(error) => return Err(Self::guidance_storage_failure(&error.code, &error.message)),
        };
        Ok(if command.is_some() {
            receipt["acceptance"].clone()
        } else {
            json!({"guidanceId": guidance_id})
        })
    }

    pub(super) fn send_stdin(
        &self,
        owner: u64,
        stdin_id: &str,
        line: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        if stdin_id.is_empty()
            || stdin_id.chars().count() > MAX_HUMAN_GATE_REQUEST_ID_LENGTH
            || line.is_some_and(|line| line.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH)
        {
            return Err(invalid(
                "stdinId/input",
                "empty stdinId or an oversized field",
            ));
        }
        let commands = self.commands.as_ref().ok_or_else(|| {
            Self::unsupported("stdin-response", "no command registry is composed")
        })?;
        if !commands.respond_to_command_stdin(owner, stdin_id, line)
            && self
                .remote_control(
                    "stdin_response",
                    owner,
                    stdin_id,
                    json!({"input": line}),
                    "resolved",
                )?
                .is_none()
        {
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Not found",
                "Stdin request not found or expired",
            ));
        }
        Ok(json!({"stdinId": stdin_id}))
    }

    pub(super) fn interrupt_command(
        &self,
        owner_user_id: u64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let commands = self.commands.as_ref().ok_or_else(|| {
            Self::unsupported("interrupt-command", "no command registry is composed")
        })?;
        if let Some(local) =
            commands.interrupt_owned(owner_user_id, task_id, "user_command_interrupt")
        {
            return Ok(local);
        }
        self.remote_control(
            "interrupt",
            owner_user_id,
            task_id,
            json!({}),
            "interrupted",
        )?
        .or_else(|| {
            // A known task can be admitted or settled with no live command.
            self.host.status(owner_user_id, task_id).ok().map(|task| {
                let reason = if task.status == "running" {
                    "no_active_command"
                } else {
                    "task_not_running"
                };
                json!({"interrupted": false, "reason": reason})
            })
        })
        .ok_or_else(|| TaskExecutionFailure::not_found(task_id))
    }

    pub(super) fn background_command(
        &self,
        owner: u64,
        task_id: &str,
        round: u32,
        call: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let registry = self.commands.as_ref().ok_or_else(|| {
            Self::unsupported("background-command", "no command registry is composed")
        })?;
        if let Some(local) = registry.background_command(owner, task_id, round, call) {
            return Ok(local);
        }
        self.remote_control(
            "background",
            owner,
            task_id,
            json!({"round_num": round, "tool_call_id": call}),
            "backgrounded",
        )?
        .or_else(|| {
            self.host.status(owner, task_id).ok().map(|task| {
                let reason = if task.status == "running" {
                    "no_active_command"
                } else {
                    "task_not_running"
                };
                json!({"backgrounded": false, "reason": reason})
            })
        })
        .ok_or_else(|| TaskExecutionFailure::not_found(task_id))
    }
}

impl NativeExecution {
    pub(super) fn valid_swarm_status(result: &Value) -> bool {
        let nonempty = |value: &Value| value.as_str().is_some_and(|text| !text.is_empty());
        if !nonempty(&result["swarm_id"])
            || !nonempty(&result["swarm_run_id"])
            || !result["active"].is_boolean()
            || !result["terminated"].is_boolean()
            || !result["awaitingContinue"].is_boolean()
            || (result["active"] == true && result["terminated"] == true)
        {
            return false;
        }
        let Some(agents) = result["agents"].as_array() else {
            return false;
        };
        let mut ids = std::collections::HashSet::new();
        agents.iter().all(|agent| {
            agent["agent_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && ids.insert(id))
                && agent["role"].is_string()
                && nonempty(&agent["status"])
                && agent["aborted"].is_boolean()
        })
    }

    pub(super) fn send_swarm_control(
        &self,
        owner: u64,
        swarm: &str,
        agent: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        if self.resident_control.is_none() {
            return Err(TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The swarm execution owner is unavailable.",
            ));
        }
        let mut params = json!({});
        if let Some((storage, _)) = &self.compaction_storage {
            params["tenantId"] = json!(storage.tenant_id());
        }
        match agent {
            None => {
                if self
                    .remote_control("swarm_abort", owner, swarm, params, "aborted")?
                    .is_none()
                {
                    return Err(TaskExecutionFailure::new(
                        StatusCode::NOT_FOUND,
                        "not_found",
                        "Swarm not found",
                        "Swarm not found",
                    ));
                }
                if let Some(hub) = &self.push_hub {
                    deliver_swarm_complete(hub, owner, swarm, Some(swarm), Some("aborted"));
                }
                Ok(json!({"message": "Swarm abort requested"}))
            }
            Some(agent) => {
                params["agent_id"] = json!(agent);
                let result = self
                    .remote_control("swarm_agent_stop", owner, swarm, params, "stopped")?
                    .ok_or_else(|| {
                        TaskExecutionFailure::new(
                            StatusCode::NOT_FOUND,
                            "swarm_agent_not_found",
                            "Swarm agent not found",
                            "No live swarm agent with this run and agent ID",
                        )
                    })?;
                if result["stopped"] == false {
                    return Err(TaskExecutionFailure::new(
                        StatusCode::CONFLICT,
                        "swarm_agent_not_running",
                        "Swarm agent not running",
                        format!(
                            "Agent {agent:?} has no live invocation to stop (status: {})",
                            result["status"].as_str().unwrap_or("")
                        ),
                    ));
                }
                Ok(json!({"stopped":true, "swarmId":swarm, "agentId":agent}))
            }
        }
    }
}

impl NativeExecution {
    pub(super) fn supports_orchestration_jobs(
        &self,
        owner: i64,
        expected: &str,
        capability: Option<&str>,
    ) -> bool {
        self.orchestration_job_availability(
            owner,
            expected,
            capability,
            DurableJobAvailability::ProbeUnavailable,
        ) == DurableJobAvailability::Available
    }

    pub(super) fn sidecar_health_capability(&self, field: &'static str) -> Option<&'static str> {
        self.compaction_storage
            .as_ref()
            .filter(|(client, _)| client.capabilities().requires_health_capability_probe())
            .map(|_| field)
    }

    pub(super) fn orchestration_job_availability(
        &self,
        owner: i64,
        expected: &str,
        capability: Option<&str>,
        gone: DurableJobAvailability,
    ) -> DurableJobAvailability {
        use DurableJobAvailability::{Available, ProbeUnavailable, Unsupported};
        let (Some((client, _)), Some(path), Ok(owner)) = (
            &self.compaction_storage,
            &self.resident_control,
            u64::try_from(owner),
        ) else {
            return Unsupported;
        };
        if client.owner_id() != owner {
            return Unsupported;
        }
        let caps = client.capabilities();
        if !caps.supports_native_execution {
            return Unsupported;
        }
        let capability = if caps.requires_health_capability_probe() {
            capability.or(Some("ownerScopedOrchestrationRoleExecution"))
        } else {
            capability
        };
        let endpoint = match ControlEndpoint::probe_current_service_state(path) {
            Ok(Some(endpoint)) => endpoint,
            Ok(None) => return gone,
            Err(_) => return ProbeUnavailable,
        };
        if let Some(capability) = capability {
            let health = client.health(None);
            if health[capability] != 1 {
                return if health["ready"] == true {
                    Unsupported
                } else {
                    ProbeUnavailable
                };
            }
        }
        let Ok(report) =
            CommandControlClient::call(&endpoint, "health", "", owner, json!({}), None)
        else {
            return ProbeUnavailable;
        };
        if report["state"] != "ready" {
            return ProbeUnavailable;
        }
        let (host, port) = client.endpoint();
        let jobs = &report["durableJobs"];
        if jobs["storageEndpoint"] == json!([host, port])
            && jobs["storageTenantId"] == json!(client.tenant_id())
            && jobs["kinds"]
                .as_array()
                .is_some_and(|kinds| kinds.iter().any(|kind| kind == expected))
        {
            Available
        } else {
            Unsupported
        }
    }
}

impl NativeExecution {
    /// Startup handshake: this server build can execute Antigravity and
    /// OpenCode CLI turns, but only a resident engine advertising the
    /// matching capabilities can run them. Warn once at boot (instead of
    /// failing silently per feature later) when the paired engine predates
    /// this build; native turns are unaffected, so startup still proceeds.
    pub(crate) fn log_capability_handshake(&self) {
        if self.resident_control.is_none() || self.compaction_storage.is_none() {
            return;
        }
        for capability in [
            tofu_oauth::antigravity::RESIDENT_CAPABILITY,
            tofu_oauth::opencode::RESIDENT_CAPABILITY,
        ] {
            if !self.resident_turn_ready(capability) {
                eprintln!(
                    "tofu-server: runtime handshake: resident engine does not advertise {capability}; \
                     CLI turns are unavailable until the runtime generation is updated"
                );
            }
        }
    }

    pub(super) fn resident_turn_ready(&self, capability: &str) -> bool {
        let (Some(path), Some((storage, _))) = (&self.resident_control, &self.compaction_storage)
        else {
            return false;
        };
        let Some(endpoint) = ControlEndpoint::current_service_with_capability(path, capability)
        else {
            return false;
        };
        let Ok(health) = CommandControlClient::call(
            &endpoint,
            "health",
            "",
            storage.owner_id(),
            json!({}),
            None,
        ) else {
            return false;
        };
        let (host, port) = storage.endpoint();
        health["state"] == "ready"
            && health["durableJobs"]["storageEndpoint"] == json!([host, port])
            && health["durableJobs"]["storageTenantId"] == json!(storage.tenant_id())
    }
}
