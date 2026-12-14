//! Prepare one conversational question and bind its answer to the owned Turn.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tofu_contracts::live_guidance::LiveGuidanceTarget;
use tofu_storage_client::StorageBackend;

use super::super::cancel::CancelToken;
use super::super::ports::PreparedHumanGuidance;
use super::super::resident::PendingHumanGateRegistry;
use super::super::storage_v2::commit_human_guidance_answer;
use super::super::types::{ToolCall, ToolRun};
use super::ProductionToolPort;

impl ProductionToolPort {
    /// Delegated actors use the project decision gate for human interaction.
    pub fn permits_conversation_input(context: Option<&Map<String, Value>>) -> bool {
        let Some(context) = context else { return true };
        let delegated = ["dagNodeId", "dag_node_id"].iter().any(|key| {
            context
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        });
        let role = context
            .get("sessionRole")
            .or_else(|| context.get("session_role"))
            .and_then(Value::as_str)
            .map(|role| role.trim().to_ascii_lowercase());
        !delegated
            && role.as_deref().is_none_or(|role| {
                matches!(
                    role,
                    "" | "unspecified"
                        | "global_router_l0"
                        | "l0"
                        | "global_router"
                        | "attended_project_coordinator"
                        | "attended_coordinator"
                )
            })
    }

    pub(super) fn permits_owner_conversation_tools(context: &Map<String, Value>) -> bool {
        Self::permits_conversation_input(Some(context))
            && context
                .get("sessionRole")
                .or_else(|| context.get("session_role"))
                .and_then(Value::as_str)
                .is_none_or(|role| {
                    role.trim().is_empty() || role.eq_ignore_ascii_case("unspecified")
                })
    }

    pub fn with_command_stdin(mut self) -> Self {
        self.command_stdin = true;
        self
    }

    pub(crate) fn with_owner_command_background(
        mut self,
        context: &Map<String, Value>,
        data_root: &std::path::Path,
        attempt_id: &str,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.command_background_root =
            Self::permits_owner_conversation_tools(context).then(|| data_root.to_path_buf());
        self.command_stop_allowed = super::command_background::permits_stop(context);
        self.command_poll_allowed = super::command_background::permits_poll(context);
        #[cfg(target_os = "linux")]
        if self.command_background_root.is_some()
            && context
                .get("_projectDispatchAdmission")
                .is_none_or(Value::is_null)
        {
            self.command_background_wake = Some((attempt_id.to_owned(), shutdown));
        }
        #[cfg(target_os = "linux")]
        if let (Some(registry), Ok(delivery)) = (
            &self.registry,
            super::command_background::Delivery::owned(&self),
        ) {
            let stop_scope = self
                .storage_client
                .as_ref()
                .filter(|_| self.command_stop_allowed)
                .and_then(|storage| {
                    crate::engine::resident::BackgroundCommandScope::from_storage(storage)
                });
            registry.bind_handoff_delivery(
                self.owner_user_id,
                &self.task_id,
                &self.conversation_id,
                delivery,
                stop_scope,
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (attempt_id, shutdown);
        self
    }

    pub fn with_conversation_human_gates(
        mut self,
        gates: Arc<PendingHumanGateRegistry>,
        turn_id: impl Into<String>,
    ) -> Self {
        self.human_gates = Some(gates);
        self.guidance_turn_id = Some(turn_id.into());
        self
    }

    pub(in crate::engine) fn with_managed_owner_guidance(mut self, admitted: bool) -> Self {
        self.managed_owner_guidance = admitted;
        self
    }

    pub(super) fn prepare_conversation_question<'a>(
        &'a self,
        call: &ToolCall,
        guidance_id: &str,
        cancel: &'a CancelToken,
    ) -> Result<Option<PreparedHumanGuidance<'a>>, String> {
        let (Some(gates), Some(turn_id), Some(client)) = (
            &self.human_gates,
            &self.guidance_turn_id,
            &self.storage_client,
        ) else {
            return Ok(None);
        };
        if !matches!(
            call.name.as_str(),
            "ask_human" | "ask_user_question" | "request_approval"
        ) {
            return Ok(None);
        }
        let args: Value =
            serde_json::from_str(&call.arguments).map_err(|error| error.to_string())?;
        let question = args["question"]
            .as_str()
            .or_else(|| args["prompt"].as_str())
            .or_else(|| args["detail"].as_str())
            .filter(|value| !value.trim().is_empty())
            .ok_or("ask_human requires a question")?
            .to_owned();
        let response_type = args["response_type"]
            .as_str()
            .unwrap_or("free_text")
            .to_owned();
        let options = match response_type.as_str() {
            "free_text" => Vec::new(),
            "choice" => {
                let options = args["options"]
                    .as_array()
                    .filter(|options| !options.is_empty())
                    .ok_or("ask_human choice requires options")?;
                options
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        let label = value
                            .as_str()
                            .or_else(|| value["label"].as_str())
                            .filter(|label| !label.trim().is_empty())
                            .ok_or("ask_human choice options require labels")?;
                        let id = value["id"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| (index + 1).to_string());
                        Ok(json!({"id": id, "label": label}))
                    })
                    .collect::<Result<Vec<_>, &str>>()?
            }
            _ => return Err("ask_human response_type must be free_text or choice".into()),
        };
        let guidance_id = guidance_id.to_owned();
        let answer_guidance_id = guidance_id.clone();
        let owner = self.owner_user_id;
        let conversation = self.conversation_id.clone();
        let turn = turn_id.clone();
        let client = Arc::clone(client);
        let watch_client = Arc::clone(&client);
        let tenant_id = client.tenant_id();
        let target = self
            .task_id
            .strip_prefix("conversation-attempt:")
            .filter(|_| {
                tenant_id.is_some()
                    || (matches!(
                        client.backend(),
                        StorageBackend::Sqlite | StorageBackend::TofuDb
                    ) && (self.coordinator_report.is_some() || self.managed_owner_guidance))
            })
            .map(|attempt| LiveGuidanceTarget {
                tenant_id,
                conversation_id: conversation.clone(),
                turn_id: turn.clone(),
                attempt_id: attempt.to_owned(),
            });
        let waiter = gates
            .open_scoped_gate(
                owner,
                guidance_id.clone(),
                cancel,
                target,
                Box::new(move |response, command| {
                    commit_human_guidance_answer(
                        &client,
                        owner,
                        &conversation,
                        &turn,
                        &answer_guidance_id,
                        response,
                        command,
                    )
                }),
            )
            .ok_or("human guidance ID is already pending")?;

        let prompt_question = question.clone();
        let watch_conv = self.conversation_id.clone();
        let watch_turn = turn_id.clone();
        let watch_gid = guidance_id.clone();
        let watch_question = question.clone();
        let watch_response_type = response_type.clone();
        let watch_options = options.clone();
        let watch_tool_name = call.name.clone();
        let watch_data_root = self.data_root.clone();
        Ok(Some(PreparedHumanGuidance {
            question,
            response_type,
            options,
            wait: Box::new(move || {
                // `session.rs` enters `wait` only after `human_guidance_request` is committed
                // to durable storage, so firing watch dispatch here has zero race condition:
                // subscribers immediately observe the open question and can wake the live gate.
                let _ = super::conversation_supervision::dispatch_conversation_watch_transition(
                    &watch_client,
                    owner,
                    &watch_conv,
                    tofu_contracts::conversation_supervision::WatchEvent::WaitingForUser,
                    Some(&watch_turn),
                    Some(&watch_gid),
                    json!({
                        "guidance_id": watch_gid,
                        "source": "turn_gate",
                        "tool_name": watch_tool_name,
                        "question": watch_question,
                        "response_type": watch_response_type,
                        "options": watch_options,
                    }),
                    watch_data_root.as_deref(),
                );
                loop {
                    if cancel.is_cancelled() {
                        return ToolRun::Cancelled { entered: true };
                    }
                    if let Some(response) = waiter.wait_timeout(Duration::from_millis(50)) {
                        return ToolRun::Finished {
                            output: json!({
                                "guidance_id": guidance_id,
                                "question": prompt_question,
                                "response": response,
                            })
                            .to_string(),
                            is_error: false,
                        };
                    }
                }
            }),
        }))
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;

    #[test]
    fn delegated_actors_cannot_request_conversation_input() {
        for context in [
            json!({"sessionRole": "project_coordinator_l1"}),
            json!({"session_role": "task_worker_l2"}),
            json!({"dag_node_id": "actual-node", "sessionRole": "l0"}),
        ] {
            assert!(!ProductionToolPort::permits_conversation_input(
                context.as_object()
            ));
        }
        assert!(ProductionToolPort::permits_conversation_input(
            json!({"sessionRole":"l0"}).as_object()
        ));
    }
}
