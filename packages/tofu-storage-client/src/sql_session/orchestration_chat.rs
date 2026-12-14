use serde_json::{Map, Value};

use crate::session::WireResponse;

use super::connector::SqlSession;
use super::refusal;

pub(super) struct OrchestrationChatScope {
    pub(super) role_admission: bool,
    pub(super) role_record: bool,
    pub(super) client_tool_replay_page: bool,
    pub(super) client_tool_checkpoint: bool,
    pub(super) client_tool_events: bool,
    pub(super) blocking_chat_checkpoint: bool,
    pub(super) streaming_chat_checkpoint: bool,
    pub(super) free_agent_checkpoint: bool,
    pub(super) streaming_chat_delta: bool,
    pub(super) chat_stop_kind: Option<&'static str>,
    pub(super) blocking_chat_replay: bool,
    pub(super) blocking_chat_event_read: bool,
    pub(super) definition_kind: Option<&'static str>,
    pub(super) role_operation: Option<&'static str>,
}

impl SqlSession {
    pub(super) fn evaluate_orchestration_chat(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<OrchestrationChatScope, WireResponse> {
        let is_chain_id = |id: &Value| {
            id.as_str()
                .is_some_and(|id| id.starts_with("orchestration-role-step:"))
        };
        let prepared_version = payload
            .get("native_text_role")
            .and_then(|role| role["version"].as_u64());
        if prepared_version == Some(3) && !self.orchestration_first_edge_branch {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar first-edge orchestration branches are unavailable",
            ));
        }
        if prepared_version == Some(4) && !self.orchestration_checklist_role {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar checklist orchestration roles are unavailable",
            ));
        }
        if prepared_version == Some(5) && !self.orchestration_first_edge_checklist {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar first-edge checklist roles are unavailable",
            ));
        }
        let chain_request = matches!(prepared_version, Some(2..=5))
            || payload.contains_key("native_text_role_stop")
            || ["task_id", "key"]
                .iter()
                .any(|field| payload.get(*field).is_some_and(is_chain_id))
            || [
                "native_text_role_entry",
                "native_text_role_finish",
                "native_text_role_progress",
            ]
            .iter()
            .any(|field| {
                payload
                    .get(*field)
                    .is_some_and(|body| is_chain_id(&body["task_id"]))
            });
        if chain_request && !self.orchestration_role_chain {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar orchestration role chains are unavailable",
            ));
        }
        let control_recovery = operation == "orchestration.run.update_status"
            && payload.contains_key("native_control_recovery");
        if control_recovery && !self.orchestration_control_recovery {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar deterministic orchestration recovery is unavailable",
            ));
        }
        let human_decision = operation == "orchestration.run.update_status"
            && payload.contains_key("native_human_gate_decision");
        if human_decision && !self.orchestration_human_gate {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar durable human decisions are unavailable",
            ));
        }
        let human_opening = operation == "orchestration.run.create"
            && payload.contains_key("native_human_gate_open");
        if human_opening && !self.orchestration_human_gate_open {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar durable human gate admission is unavailable",
            ));
        }
        let role_admission = self.orchestration_role_admission
            && operation == "orchestration.run.create"
            && payload.contains_key("native_text_role");
        let role_key = |field: &str| {
            payload.get(field).is_some_and(|value| {
                is_chain_id(value)
                    || value
                        .as_str()
                        .is_some_and(|id| id.starts_with("orchestration-role:"))
            })
        };
        let role_record = operation == "record.get"
            && payload.get("namespace").and_then(Value::as_str) == Some("task_results")
            && role_key("key");
        use tofu_contracts::{
            headless_client_sqlite as client_tools, headless_completion_sqlite as blocking_chat,
        };
        let client_tool_replay_page = operation == client_tools::REPLAY_PAGE_OPERATION;
        if client_tool_replay_page {
            if !self.headless_client_tools {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar headless client-tool scope is unavailable",
                ));
            }
            let valid =
                serde_json::from_value::<client_tools::ReplayPage>(Value::Object(payload.clone()))
                    .is_ok_and(|request| request.valid_for(self.owner));
            if !valid {
                return Err(refusal(
                    "database_forbidden",
                    "Invalid owner-scoped headless replay page",
                ));
            }
        }
        let client_tool_checkpoint = operation == "task_results.checkpoint"
            && payload.contains_key(client_tools::CHECKPOINT_SCOPE);
        let client_tool_events = operation == "event.append_batch"
            && payload.contains_key(client_tools::EVENT_BATCH_SCOPE);
        if (client_tool_checkpoint && !client_tools::checkpoint(payload, self.owner))
            || (client_tool_events && client_tools::event_batch(payload, self.owner).is_none())
        {
            return Err(refusal(
                "database_forbidden",
                "Invalid owner-scoped headless client-tool write",
            ));
        }
        if (client_tool_checkpoint || client_tool_events) && !self.headless_client_tools {
            return Err(refusal(
                "database_unsupported",
                "SQL Sidecar headless client-tool scope is unavailable",
            ));
        }
        let blocking_chat_checkpoint = operation == "task_results.checkpoint"
            && payload.contains_key(blocking_chat::CHECKPOINT_SCOPE);
        if blocking_chat_checkpoint && !blocking_chat::checkpoint(payload, self.owner) {
            return Err(refusal(
                "database_forbidden",
                "Invalid owner-scoped blocking completion checkpoint",
            ));
        }
        let streaming_chat_checkpoint = blocking_chat_checkpoint
            && payload
                .get("value")
                .is_some_and(|record| record[blocking_chat::STREAM_RECORD_SCOPE] == true);
        let free_agent_checkpoint = blocking_chat_checkpoint
            && payload
                .get("value")
                .is_some_and(|record| record[blocking_chat::FREE_AGENT_RECORD_SCOPE] == true);
        let streaming_chat_delta =
            operation == "event.append" && payload.contains_key(blocking_chat::DELTA_SCOPE);
        if streaming_chat_delta && !blocking_chat::delta(payload, self.owner) {
            return Err(refusal(
                "database_forbidden",
                "Invalid owner-scoped streaming completion delta",
            ));
        }
        let chat_stop_kind = self
            .chat_stream_stop
            .then(|| match operation {
                "task_results.abort" if blocking_chat::stop(payload, self.owner, true) => {
                    Some("command")
                }
                "task_results.abort_requested"
                    if blocking_chat::stop(payload, self.owner, false) =>
                {
                    Some("query")
                }
                _ => None,
            })
            .flatten();
        let blocking_chat_replay = self.blocking_chat_completion
            && operation == "task_results.replay_get"
            && blocking_chat::replay(payload);
        let blocking_chat_event_read = self.blocking_chat_events
            && matches!(operation, "event.bounds" | "event.list")
            && blocking_chat::event_read(payload, operation == "event.list");
        let definition_kind = match operation {
            "orchestration.definition.get" | "orchestration.definition.list" => Some("query"),
            "orchestration.definition.create"
            | "orchestration.definition.update"
            | "orchestration.definition.delete" => Some("command"),
            _ => None,
        };
        if definition_kind.is_some()
            && (payload
                .get("user_id")
                .or_else(|| payload.get("owner_user_id"))
                .and_then(Value::as_u64)
                != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Orchestration definition escaped the configured owner",
            ));
        }
        let role_operation = self
            .orchestration_role_execution
            .then(|| match operation {
                "orchestration.run.get" | "orchestration.run.list" | "orchestration.event.page" => {
                    Some("query")
                }
                "orchestration.run.create" if human_opening => Some("command"),
                "orchestration.run.create"
                    if self.automation_execution
                        && payload.len() == 9
                        && payload
                            .get(tofu_contracts::automation_flow::ADMISSION)
                            .is_some_and(Value::is_object)
                        && payload
                            .get("completed_control_flow")
                            .is_some_and(Value::is_object)
                        && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
                        && payload.get("tenant_id").is_some_and(|tenant| tenant == "")
                        && ["run_id", "orch_id", "name", "input", "created_by"]
                            .iter()
                            .all(|field| payload.get(*field).is_some_and(Value::is_string)) =>
                {
                    Some("command")
                }
                "orchestration.run.create"
                    if payload.len() == 8
                        && payload
                            .get("completed_control_flow")
                            .is_some_and(Value::is_object)
                        && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
                        && payload.get("tenant_id").is_some_and(|tenant| tenant == "")
                        && ["run_id", "orch_id", "name", "input", "created_by"]
                            .iter()
                            .all(|field| payload.get(*field).is_some_and(Value::is_string)) =>
                {
                    Some("command")
                }
                "record.get" if role_record => Some("query"),
                "task_results.replay_get" if role_key("key") => Some("query"),
                "event.bounds" | "event.list" if role_key("task_id") => Some("query"),
                "orchestration.run.update_status"
                    if payload.contains_key("native_text_role_entry")
                        || payload.contains_key("native_text_role_finish")
                        || payload.contains_key("native_text_role_stop")
                        || control_recovery
                        || human_decision =>
                {
                    Some("command")
                }
                "orchestration.event.project"
                    if payload.contains_key("native_text_role_progress") =>
                {
                    Some("command")
                }
                "task_results.checkpoint" if role_key("key") => Some("command"),
                _ => None,
            })
            .flatten();
        Ok(OrchestrationChatScope {
            role_admission,
            role_record,
            client_tool_replay_page,
            client_tool_checkpoint,
            client_tool_events,
            blocking_chat_checkpoint,
            streaming_chat_checkpoint,
            free_agent_checkpoint,
            streaming_chat_delta,
            chat_stop_kind,
            blocking_chat_replay,
            blocking_chat_event_read,
            definition_kind,
            role_operation,
        })
    }
}
