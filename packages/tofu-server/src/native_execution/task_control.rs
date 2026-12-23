use std::collections::HashSet;

use crate::execution_host::engine::{CommandControlClient, ControlEndpoint};
use crate::execution_host::{ExecutionHostPort, HostError};
use http::StatusCode;
use serde_json::{json, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::{
    CompactionBilling, LiveGuidanceCommand, TaskExecutionFailure,
};

use super::start_request::*;
use super::*;

impl NativeExecution {
    pub(super) fn compact_idle_conversation_impl(
        &self,
        owner: i64,
        tenant: &str,
        conversation: &str,
        document: &Value,
        billing: Option<&CompactionBilling>,
    ) -> Result<Value, TaskExecutionFailure> {
        crate::manual_compaction::compact_with_resilience(
            self.compaction_storage.as_ref(),
            owner,
            tenant,
            conversation,
            document,
            billing,
            self.compaction_transport(),
            self.push_hub.as_ref(),
            Some(self.circuit_breaker()),
            self.oauth_manager(),
        )
    }

    pub(super) fn hint_scheduled_compaction_impl(
        &self,
        owner: i64,
        tenant: &str,
        conversation: &str,
        request: &str,
    ) -> bool {
        let Ok(owner) = u64::try_from(owner) else {
            return false;
        };
        let Some(state) = self.resident_control.as_ref() else {
            return false;
        };
        let Ok(endpoint) = ControlEndpoint::from_current_service_state(state) else {
            return false;
        };
        CommandControlClient::call(
            &endpoint,
            "scheduled_compaction_hint",
            "",
            owner,
            json!({"tenantId": tenant, "conversationId": conversation, "requestId": request}),
            None,
        )
        .is_ok_and(|receipt| {
            receipt["requestId"] == request
                && receipt["attemptId"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty())
        })
    }

    pub(super) fn swarm_status_impl(
        &self,
        principal: &AuthContext,
        task_id: &str,
    ) -> Result<Option<Value>, TaskExecutionFailure> {
        if self.resident_control.is_none() {
            return Ok(None);
        }
        let owner = principal
            .owner_user_id
            .and_then(|owner| u64::try_from(owner).ok())
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let (storage, _) = self.compaction_storage.as_ref().ok_or_else(|| {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The resident swarm owner has no selected storage scope.",
            )
        })?;
        if !Self::control_tenant_matches(principal, storage.tenant_id()) {
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "not_found",
                "Swarm not found",
                "Swarm not found in the current tenant",
            ));
        }
        self.remote_control(
            "swarm_status",
            owner,
            task_id,
            json!({"tenantId":storage.tenant_id()}),
            "known",
        )
    }

    pub(super) fn control_swarm_impl(
        &self,
        principal: &AuthContext,
        swarm: &str,
        agent: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = principal
            .owner_user_id
            .and_then(|owner| u64::try_from(owner).ok())
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let tenant = self
            .compaction_storage
            .as_ref()
            .and_then(|(storage, _)| storage.tenant_id());
        if !Self::control_tenant_matches(principal, tenant) {
            let (code, title, detail) = if agent.is_some() {
                (
                    "swarm_agent_not_found",
                    "Swarm agent not found",
                    "No live swarm agent with this run and agent ID",
                )
            } else {
                ("not_found", "Swarm not found", "Swarm not found")
            };
            return Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                code,
                title,
                detail,
            ));
        }
        self.send_swarm_control(owner, swarm, agent)
    }

    pub(super) fn start_headless_client_task_impl(
        &self,
        owner: i64,
        request: &Value,
    ) -> Result<(), TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut route = request.clone();
        let paid_scope = tofu_core_rs::engine::storage_v2::PAID_CONTEXT;
        let paid = route
            .as_object_mut()
            .and_then(|fields| fields.remove(paid_scope));
        let mut task = to_start_request(owner, &route)?;
        if let Some(paid) = paid {
            task.context[paid_scope] = paid;
            task.auto_turn_retry_max = 0;
        }
        let checkpoint = request
            .get("checkpoint")
            .filter(|value| value.is_object())
            .ok_or_else(|| {
                invalid(
                    "checkpoint",
                    "Expected the accepted headless task checkpoint.",
                )
            })?;
        task.context["headlessCheckpoint"] = checkpoint.clone();
        self.host.start(task).map_err(Self::failure)?;
        Ok(())
    }

    pub(super) fn run_headless_agent_impl(
        &self,
        owner: i64,
        request: &tofu_front_host::routes::execution::HeadlessAgentRunRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        use std::path::PathBuf;
        use tofu_core_rs::engine::agent_runner::{
            infer_protocol, AgentRunner, StandaloneRunConfig,
        };
        use tofu_core_rs::engine::cancel::CancelToken;
        use tofu_core_rs::engine::jsonl_session::build_trajectory_payload;
        use tofu_core_rs::engine::settlement::TerminalKind;
        use tofu_core_rs::engine::tools::surface::ToolProfile;
        use tofu_core_rs::engine::types::{Message, Role};

        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let workspace = PathBuf::from(&request.workspace);
        if !workspace.is_dir() {
            return Err(TaskExecutionFailure::new(
                StatusCode::BAD_REQUEST,
                "invalid_workspace",
                "Invalid workspace",
                format!("Workspace directory does not exist: {}", request.workspace),
            ));
        }
        let profile = ToolProfile::parse(&request.profile).unwrap_or(ToolProfile::MinimalCoding);
        let protocol = infer_protocol(
            &request.base_url,
            &request.wire_model,
            Some(&request.protocol),
        );
        let mut run_cfg = StandaloneRunConfig::new(
            workspace.clone(),
            request.model_id.clone(),
            request.base_url.clone(),
            request.api_key.clone(),
        );
        run_cfg.wire_model = Some(request.wire_model.clone());
        run_cfg.provider_id = request.provider_id.clone();
        run_cfg.protocol = protocol;
        run_cfg.extra_headers = request.extra_headers.clone();
        run_cfg.profile = profile;
        run_cfg.system_prompt = request.system_prompt.clone();
        run_cfg.temperature = request.temperature;
        run_cfg.reasoning_effort = request.reasoning_effort.clone();
        if let Some(mt) = request.max_tokens.filter(|&m| m > 0) {
            run_cfg.max_tokens = mt;
        }
        run_cfg.owner_user_id = owner;
        if !request.conversation_id.is_empty() {
            run_cfg.conversation_id = request.conversation_id.clone();
        }
        run_cfg.task_id = request.task_id.clone();
        if let Some(names) = &request.allowed_tool_names {
            run_cfg.allowed_tool_names = Some(names.iter().cloned().collect());
        }

        let mut history: Vec<Message> = Vec::with_capacity(request.messages.len());
        for row in &request.messages {
            let role = match row["role"].as_str().unwrap_or("user") {
                "system" => Role::System,
                "assistant" => Role::Assistant,
                "tool" => Role::Tool,
                _ => Role::User,
            };
            let content = row["content"].as_str().unwrap_or("").to_owned();
            let mut msg = Message::text(role, content);
            if let Some(cid) = row.get("tool_call_id").and_then(Value::as_str) {
                msg.tool_call_id = Some(cid.to_owned());
            }
            history.push(msg);
        }

        let runner = AgentRunner::new(run_cfg);
        let cancel = CancelToken::new();
        let result = runner
            .run_turn(&history, None, None, &cancel)
            .map_err(|e| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "headless_agent_failed",
                    "Headless agent execution failed",
                    e,
                )
            })?;
        let status_str = match result.outcome.kind {
            TerminalKind::Done => "done",
            TerminalKind::Aborted => "aborted",
            TerminalKind::Error => "error",
        };
        let usage = json!({
            "prompt_tokens": result.outcome.usage_totals.input_tokens,
            "completion_tokens": result.outcome.usage_totals.output_tokens,
            "total_tokens": result.outcome.usage_totals.input_tokens
                .saturating_add(result.outcome.usage_totals.output_tokens),
            "cache_read_tokens": result.outcome.usage_totals.cache_read_tokens,
            "cost_usd": result.outcome.usage_totals.estimated_cost_usd,
        });
        let mut out = serde_json::Map::new();
        out.insert("task_id".into(), json!(request.task_id));
        out.insert("status".into(), json!(status_str));
        out.insert("output".into(), json!(result.output));
        out.insert("content".into(), json!(result.outcome.content));
        out.insert("model".into(), json!(result.model));
        out.insert("provider_id".into(), json!(request.provider_id));
        out.insert(
            "finish_reason".into(),
            json!(result.outcome.finish_reason.as_deref().unwrap_or("stop")),
        );
        out.insert("usage".into(), usage);
        out.insert("rounds".into(), json!(result.outcome.request_count));
        out.insert("wire_tools".into(), json!(result.wire_tools.len()));
        out.insert(
            "system_prompt_bytes".into(),
            json!(result.system_prompt_bytes),
        );
        out.insert("tool_schema_bytes".into(), json!(result.tool_schema_bytes));
        if let Some(detail) = result.outcome.error_detail.as_deref() {
            out.insert("error".into(), json!(detail));
        }
        if request.trajectory_mode == "atif" {
            out.insert("trajectory".into(), result.atif_trajectory);
        } else if let Some(traj) = build_trajectory_payload(
            &request.trajectory_mode,
            &request.conversation_id,
            &request.model_id,
            profile.as_str(),
            Some(&workspace),
            &result.outcome,
        ) {
            out.insert("trajectory".into(), traj);
        }
        Ok(Value::Object(out))
    }

    pub(super) fn answer_client_tool_impl(
        &self,
        owner: i64,
        task: &str,
        body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.deliver_client_tool(owner, task, body)
    }

    pub(super) fn answer_command_stdin_impl(
        &self,
        owner: i64,
        stdin_id: &str,
        line: Option<&str>,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.send_stdin(owner, stdin_id, line)
    }

    pub(super) fn answer_human_guidance_impl(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.answer_guidance(owner, guidance_id, response)
    }

    pub(super) fn answer_attended_guidance_impl(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
        command: &LiveGuidanceCommand,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.deliver_guidance(owner, guidance_id, response, Some(command))
    }

    pub(super) fn background_task_command_impl(
        &self,
        owner: i64,
        task_id: &str,
        round: u32,
        call: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut result = self.background_command(owner, task_id, round, call)?;
        // The handle is published in the tool result after the command transfer.
        if let Some(payload) = result.as_object_mut() {
            payload.remove("commandId");
        }
        Ok(result)
    }

    pub(super) fn background_activity_impl(
        &self,
        owner: i64,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        let mut local_commands = self
            .commands
            .as_ref()
            .map(|commands| commands.list_background_commands_owned(owner))
            .unwrap_or_default();
        let Some(path) = &self.resident_control else {
            return Ok(json!({"swarms": [], "backgroundCommands": local_commands}));
        };
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Execution host unavailable",
                "The resident execution owner did not confirm background activity.",
            )
        };
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        let snapshot = CommandControlClient::call(
            &endpoint,
            "background_activity",
            "",
            owner,
            json!({}),
            None,
        )
        .map_err(|_| unavailable())?;
        let swarms = snapshot["swarms"].as_array().ok_or_else(unavailable)?;
        let remote_commands = snapshot["backgroundCommands"]
            .as_array()
            .ok_or_else(unavailable)?;
        let mut known: HashSet<String> = local_commands
            .iter()
            .filter_map(|row| row["command_id"].as_str().map(str::to_owned))
            .collect();
        for command in remote_commands {
            let id = command["command_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(unavailable)?;
            if known.insert(id.to_owned()) {
                local_commands.push(command.clone());
            }
        }
        Ok(json!({"swarms": swarms, "backgroundCommands": local_commands}))
    }

    pub(super) fn interrupt_task_command_impl(
        &self,
        owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner = u64::try_from(owner_user_id)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(|| Self::failure(HostError::UnauthorizedOwner))?;
        self.interrupt_command(owner, task_id)
    }

    pub(super) fn start_task_impl(
        &self,
        owner_user_id: i64,
        body: &Value,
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
        let (kind, start) = self.build_start_request(owner_user_id, body)?;
        let receipt = self.start_and_notify(owner_user_id, body, start)?;
        Ok(json!({
            "taskId": receipt.task_id,
            "task_id": receipt.task_id,
            "kind": kind,
            "deduped": receipt.duplicate,
        }))
    }

    pub(super) fn prepare_github_account_impl(
        &self,
        owner: i64,
        token: &str,
        plan: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "github_unavailable",
                "GitHub unavailable",
                "The resident GitHub account probe is unavailable.",
            )
        };
        let owner = u64::try_from(owner)
            .ok()
            .filter(|owner| *owner > 0)
            .ok_or_else(unavailable)?;
        let path = self.resident_control.as_ref().ok_or_else(unavailable)?;
        let endpoint =
            ControlEndpoint::from_current_service_state(path).map_err(|_| unavailable())?;
        CommandControlClient::call(
            &endpoint,
            "channel_github_account_probe",
            "",
            owner,
            json!({"token": token, "plan": plan}),
            None,
        )
        .map_err(|_| unavailable())
    }

    pub(super) fn wake_channel_outbox_impl(&self, owner: i64) -> bool {
        let Ok(owner) = u64::try_from(owner) else {
            return false;
        };
        if owner == 0 {
            return false;
        }
        let Some(path) = &self.resident_control else {
            return false;
        };
        let Ok(endpoint) = ControlEndpoint::from_current_service_state(path) else {
            return false;
        };
        CommandControlClient::call(&endpoint, "channel_outbox_wake", "", owner, json!({}), None)
            .is_ok_and(|response| response["woken"] == true)
    }

    pub(super) fn ingest_supply_health_impl(
        &self,
        owner: i64,
        tenant: &str,
        observation: &Value,
    ) -> bool {
        let Ok(owner) = u64::try_from(owner) else {
            return false;
        };
        if owner == 0 {
            return false;
        }
        let Some(path) = &self.resident_control else {
            return false;
        };
        let Ok(endpoint) = ControlEndpoint::from_current_service_state(path) else {
            return false;
        };
        CommandControlClient::call(
            &endpoint,
            "supply_health_ingest",
            "",
            owner,
            json!({
                "tenantId": tenant,
                "observation": observation,
            }),
            None,
        )
        .is_ok_and(|response| response["bound"] == true)
    }

    pub(super) fn snapshot_supply_health_impl(
        &self,
        owner: i64,
        tenant: &str,
        routing_revision: u64,
    ) -> Option<Vec<Value>> {
        let owner = u64::try_from(owner).ok().filter(|&id| id > 0)?;
        let path = self.resident_control.as_ref()?;
        let endpoint = ControlEndpoint::from_current_service_state(path).ok()?;
        let response = CommandControlClient::call(
            &endpoint,
            "supply_health_snapshot",
            "",
            owner,
            json!({
                "tenantId": tenant,
                "routingRevision": routing_revision,
            }),
            None,
        )
        .ok()?;
        response.get("records").and_then(Value::as_array).cloned()
    }

    pub(super) fn reload_catalog_overlay_impl(&self, owner: i64) -> bool {
        let Ok(owner) = u64::try_from(owner) else {
            return false;
        };
        if owner == 0 {
            return false;
        }
        let Some(path) = &self.resident_control else {
            return false;
        };
        let Ok(endpoint) = ControlEndpoint::from_current_service_state(path) else {
            return false;
        };
        CommandControlClient::call(
            &endpoint,
            "catalog_overlay_reload",
            "",
            owner,
            json!({}),
            None,
        )
        .is_ok_and(|response| response["reloaded"] == true)
    }
}
