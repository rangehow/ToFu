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
        crate::manual_compaction::compact(
            self.compaction_storage.as_ref(),
            owner,
            tenant,
            conversation,
            document,
            billing,
            self.compaction_transport(),
            self.push_hub.as_ref(),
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
}
