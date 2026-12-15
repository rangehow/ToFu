//! `PushHub`-backed [`EventSink`] and contracted `"swarm"` push emitters.
//!
//! Bridges live events emitted by `tofu-core-rs::engine::session` into the
//! shared owner-scoped [`PushHub`] without breaking event counting, without
//! leaking ownerless or cross-owner frames, and without ever panicking.

use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};
use tofu_core_rs::engine::ports::EventSink;
use tofu_front_host::push::hub::PushHub;

use crate::execution_host::compaction_worker::{
    deliver_summary_delta, deliver_summary_done, deliver_summary_failed, deliver_summary_start,
};

/// Contracted PushHub channel for live task stream events.
pub const CHAT_PUSH_CHANNEL: &str = "chat";

/// Contracted PushHub channel for swarm lifecycle wake hints.
pub const SWARM_PUSH_CHANNEL: &str = "swarm";

/// Resolves `(owner_user_id, conversation_id)` for a live `task_id` when an
/// event frame does not already carry owner/conversation metadata.
pub type TaskScopeLookup = dyn Fn(&str) -> Option<(u64, String)> + Send + Sync;

/// Emit a contracted `swarm_started` frame on the `"swarm"` PushHub channel.
///
/// Validates against `tofu_contracts::generated_events_v1::ContractedPushFrame::SwarmStarted`.
pub fn deliver_swarm_started(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    swarm_id: Option<&str>,
) -> usize {
    let conv = conversation_id.trim();
    if owner_user_id == 0 || conv.is_empty() {
        return 0;
    }
    let mut frame = Map::new();
    frame.insert("channel".to_owned(), json!(SWARM_PUSH_CHANNEL));
    frame.insert("task".to_owned(), json!(conv));
    frame.insert("type".to_owned(), json!("swarm_started"));
    if let Some(id) = swarm_id.map(str::trim).filter(|s| !s.is_empty()) {
        frame.insert("swarmId".to_owned(), json!(id));
    }
    frame.insert("convId".to_owned(), json!(conv));
    frame.insert("conversationId".to_owned(), json!(conv));
    push.deliver(
        SWARM_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        Arc::from(Value::Object(frame).to_string()),
    )
}

/// Emit a contracted `swarm_complete` frame on the `"swarm"` PushHub channel.
///
/// Validates against `tofu_contracts::generated_events_v1::ContractedPushFrame::SwarmComplete`.
pub fn deliver_swarm_complete(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    swarm_id: Option<&str>,
    status: Option<&str>,
) -> usize {
    let conv = conversation_id.trim();
    if owner_user_id == 0 || conv.is_empty() {
        return 0;
    }
    let mut frame = Map::new();
    frame.insert("channel".to_owned(), json!(SWARM_PUSH_CHANNEL));
    frame.insert("task".to_owned(), json!(conv));
    frame.insert("type".to_owned(), json!("swarm_complete"));
    if let Some(id) = swarm_id.map(str::trim).filter(|s| !s.is_empty()) {
        frame.insert("swarmId".to_owned(), json!(id));
    }
    frame.insert("convId".to_owned(), json!(conv));
    frame.insert("conversationId".to_owned(), json!(conv));
    if let Some(status) = status.map(str::trim).filter(|s| !s.is_empty()) {
        frame.insert("status".to_owned(), json!(status));
    }
    push.deliver(
        SWARM_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        Arc::from(Value::Object(frame).to_string()),
    )
}

/// Emit a contracted `swarm_autocontinue_started` frame on the `"swarm"` PushHub channel.
///
/// Validates against `tofu_contracts::generated_events_v1::ContractedPushFrame::SwarmAutocontinueStarted`.
pub fn deliver_swarm_autocontinue_started(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    new_task_id: &str,
) -> usize {
    let conv = conversation_id.trim();
    let new_task = new_task_id.trim();
    if owner_user_id == 0 || conv.is_empty() || new_task.is_empty() {
        return 0;
    }
    let frame = json!({
        "channel": SWARM_PUSH_CHANNEL,
        "task": conv,
        "type": "swarm_autocontinue_started",
        "convId": conv,
        "newTaskId": new_task,
    });
    push.deliver(
        SWARM_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        Arc::from(frame.to_string()),
    )
}

/// Live [`EventSink`] that forwards contracted swarm, compaction, and task
/// events into the shared [`PushHub`].
pub struct PushHubEventSink {
    hub: Arc<PushHub>,
    scope_lookup: OnceLock<Arc<TaskScopeLookup>>,
}

impl PushHubEventSink {
    pub fn new(hub: Arc<PushHub>) -> Self {
        Self {
            hub,
            scope_lookup: OnceLock::new(),
        }
    }

    pub fn bind_scope_lookup(&self, lookup: Arc<TaskScopeLookup>) {
        let _ = self.scope_lookup.set(lookup);
    }

    pub fn hub(&self) -> &Arc<PushHub> {
        &self.hub
    }

    fn resolve_scope(&self, event: &Value) -> (Option<u64>, Option<String>, Option<String>) {
        let task_id = event
            .get("taskId")
            .or_else(|| event.get("task_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let explicit_owner = event
            .get("ownerUserId")
            .or_else(|| event.get("owner_user_id"))
            .or_else(|| event.get("userId"))
            .and_then(Value::as_u64)
            .filter(|owner| *owner > 0);
        let explicit_conv = event
            .get("conversationId")
            .or_else(|| event.get("convId"))
            .or_else(|| event.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let looked_up = if explicit_owner.is_none() || explicit_conv.is_none() {
            task_id
                .as_deref()
                .and_then(|tid| self.scope_lookup.get().and_then(|lookup| lookup(tid)))
        } else {
            None
        };
        let owner = explicit_owner.or_else(|| looked_up.as_ref().map(|(o, _)| *o));
        let conv =
            explicit_conv.or_else(|| looked_up.map(|(_, c)| c).filter(|c| !c.trim().is_empty()));
        (owner, task_id, conv)
    }
}

impl EventSink for PushHubEventSink {
    fn publish(&self, event: &Value) {
        if self.hub.client_count() == 0 && !self.hub.has_observers() {
            return;
        }
        let Some(event_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        let (Some(owner), task_id, conv_id) = self.resolve_scope(event) else {
            return;
        };
        let swarm_id = event
            .get("swarmId")
            .or_else(|| event.get("swarm_id"))
            .or_else(|| event.get("swarm_run_id"))
            .and_then(Value::as_str);
        match event_type {
            "swarm_started" => {
                if let Some(conv) = conv_id.as_deref() {
                    deliver_swarm_started(&self.hub, owner, conv, swarm_id);
                }
                return;
            }
            "swarm_complete" | "swarm_completed" | "swarm_aborted" => {
                if let Some(conv) = conv_id.as_deref() {
                    let status = event.get("status").and_then(Value::as_str).or(
                        if event_type == "swarm_aborted" {
                            Some("aborted")
                        } else {
                            None
                        },
                    );
                    deliver_swarm_complete(&self.hub, owner, conv, swarm_id, status);
                }
                return;
            }
            "swarm_autocontinue_started" => {
                if let (Some(conv), Some(new_task)) = (
                    conv_id.as_deref(),
                    event
                        .get("newTaskId")
                        .or_else(|| event.get("new_task_id"))
                        .and_then(Value::as_str),
                ) {
                    deliver_swarm_autocontinue_started(&self.hub, owner, conv, new_task);
                }
                return;
            }
            "summary_start" => {
                if let Some(conv) = conv_id.as_deref() {
                    deliver_summary_start(&self.hub, owner, conv, event.get("archiveId").cloned());
                }
                return;
            }
            "summary_delta" => {
                if let (Some(conv), Some(text)) = (
                    conv_id.as_deref(),
                    event.get("text").and_then(Value::as_str),
                ) {
                    deliver_summary_delta(
                        &self.hub,
                        owner,
                        conv,
                        event.get("archiveId").cloned(),
                        text,
                    );
                }
                return;
            }
            "summary_done" => {
                if let Some(conv) = conv_id.as_deref() {
                    deliver_summary_done(&self.hub, owner, conv, event);
                }
                return;
            }
            "summary_failed" => {
                if let Some(conv) = conv_id.as_deref() {
                    let reason = event
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("compaction_summary_failed");
                    let receipt = event.get("receipt").and_then(Value::as_object).cloned();
                    deliver_summary_failed(
                        &self.hub,
                        owner,
                        conv,
                        event.get("archiveId").cloned(),
                        reason,
                        receipt,
                    );
                }
                return;
            }
            "tool_complete" => {
                // Detect native `spawn_agents` tool completions and emit the
                // contracted `swarm_started` wake hint on the `"swarm"` channel.
                let tool_name = event
                    .get("name")
                    .or_else(|| event.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let is_spawn_agents = tool_name == "spawn_agents";
                let is_board_or_worker_tool = matches!(
                    tool_name,
                    "update_task_progress"
                        | "delegate_project_work"
                        | "cancel_project_work"
                        | "review_project_work"
                        | "dispatch_project_assignment"
                );
                let is_error = event
                    .get("isError")
                    .or_else(|| event.get("is_error"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_board_or_worker_tool && !is_error {
                    if let Some(conv) = conv_id.as_deref() {
                        let frame = json!({
                            "channel": "project",
                            "type": "project_brain_changed",
                            "kind": "coordinator_progress",
                            "conversationId": conv,
                            "tool": tool_name,
                        });
                        self.hub.deliver(
                            "project",
                            conv,
                            &owner.to_string(),
                            None,
                            Arc::from(frame.to_string()),
                        );
                    }
                }
                if is_spawn_agents && !is_error {
                    if let Some(conv) = conv_id.as_deref() {
                        let parsed = event
                            .get("result")
                            .and_then(Value::as_str)
                            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                            .or_else(|| event.get("result").filter(|v| v.is_object()).cloned());
                        if let Some(receipt) = parsed.filter(|v| v["ok"] == true) {
                            let sid = receipt
                                .get("swarm_run_id")
                                .or_else(|| receipt.get("swarm_key"))
                                .and_then(Value::as_str);
                            deliver_swarm_started(&self.hub, owner, conv, sid);
                        }
                    }
                }
            }
            _ => {}
        }

        let Some(task_id) = task_id.as_deref() else {
            return;
        };
        let Some(mut obj) = event.as_object().cloned() else {
            return;
        };
        obj.insert("channel".to_owned(), json!(CHAT_PUSH_CHANNEL));
        obj.insert("task".to_owned(), json!(task_id));
        self.hub.deliver(
            CHAT_PUSH_CHANNEL,
            task_id,
            &owner.to_string(),
            None,
            Arc::from(Value::Object(obj).to_string()),
        );
    }
}
