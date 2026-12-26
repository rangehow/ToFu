//! `PushHub`-backed [`EventSink`] and contracted `"swarm"` push emitters.
//!
//! Bridges live events emitted by `tofu-core-rs::engine::session` into the
//! shared owner-scoped [`PushHub`] without breaking event counting, without
//! leaking ownerless or cross-owner frames, and without ever panicking.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock, RwLock};

use serde::ser::{Serialize, SerializeMap, Serializer};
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
    let owner = owner_user_id.to_string();
    push.deliver_lazy(SWARM_PUSH_CHANNEL, conv, &owner, None, || {
        let mut frame = Map::new();
        frame.insert("channel".to_owned(), json!(SWARM_PUSH_CHANNEL));
        frame.insert("task".to_owned(), json!(conv));
        frame.insert("type".to_owned(), json!("swarm_started"));
        if let Some(id) = swarm_id.map(str::trim).filter(|s| !s.is_empty()) {
            frame.insert("swarmId".to_owned(), json!(id));
        }
        frame.insert("convId".to_owned(), json!(conv));
        frame.insert("conversationId".to_owned(), json!(conv));
        Arc::from(Value::Object(frame).to_string())
    })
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
    let owner = owner_user_id.to_string();
    push.deliver_lazy(SWARM_PUSH_CHANNEL, conv, &owner, None, || {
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
        Arc::from(Value::Object(frame).to_string())
    })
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
    let owner = owner_user_id.to_string();
    push.deliver_lazy(SWARM_PUSH_CHANNEL, conv, &owner, None, || {
        let frame = json!({
            "channel": SWARM_PUSH_CHANNEL,
            "task": conv,
            "type": "swarm_autocontinue_started",
            "convId": conv,
            "newTaskId": new_task,
        });
        Arc::from(frame.to_string())
    })
}

/// Bounded `ResourceClass::Retention` cache limit for immutable per-task
/// `(owner, conv_id)` routing scopes. Entries are evicted on terminal events
/// and FIFO-bounded so long-running processes never accumulate stale keys.
const SCOPE_CACHE_MAX_ENTRIES: usize = 4096;

#[derive(Clone)]
struct CachedTaskScope {
    owner: u64,
    owner_str: Arc<str>,
    conv_id: Option<Arc<str>>,
}

#[derive(Default)]
struct TaskScopeCache {
    entries: HashMap<String, CachedTaskScope>,
    order: VecDeque<String>,
}

impl TaskScopeCache {
    fn get(&self, task_id: &str) -> Option<&CachedTaskScope> {
        self.entries.get(task_id)
    }

    fn insert(&mut self, task_id: String, scope: CachedTaskScope) {
        if self.entries.insert(task_id.clone(), scope).is_none() {
            self.order.push_back(task_id);
        }
        while self.entries.len() > SCOPE_CACHE_MAX_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        if self.order.len() > self.entries.len().saturating_mul(2).saturating_add(64) {
            self.order.retain(|id| self.entries.contains_key(id));
        }
    }

    fn remove(&mut self, task_id: &str) {
        self.entries.remove(task_id);
        if self.order.len() > self.entries.len().saturating_mul(2).saturating_add(64) {
            self.order.retain(|id| self.entries.contains_key(id));
        }
    }
}

/// Zero-copy `Serialize` wrapper that stamps `"channel"` and `"task"` onto a
/// borrowed event object without cloning `event` or its `Map`.
struct BorrowedPushFrame<'a> {
    event: &'a Map<String, Value>,
    channel: &'static str,
    task: &'a str,
}

impl Serialize for BorrowedPushFrame<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(None)?;
        for (key, value) in self.event {
            if key != "channel" && key != "task" {
                map.serialize_entry(key, value)?;
            }
        }
        map.serialize_entry("channel", self.channel)?;
        map.serialize_entry("task", self.task)?;
        map.end()
    }
}

/// Live [`EventSink`] that forwards contracted swarm, compaction, and task
/// events into the shared [`PushHub`].
pub struct PushHubEventSink {
    hub: Arc<PushHub>,
    scope_lookup: OnceLock<Arc<TaskScopeLookup>>,
    scope_cache: RwLock<TaskScopeCache>,
}

impl PushHubEventSink {
    pub fn new(hub: Arc<PushHub>) -> Self {
        Self {
            hub,
            scope_lookup: OnceLock::new(),
            scope_cache: RwLock::new(TaskScopeCache::default()),
        }
    }

    pub fn bind_scope_lookup(&self, lookup: Arc<TaskScopeLookup>) {
        let _ = self.scope_lookup.set(lookup);
    }

    pub fn hub(&self) -> &Arc<PushHub> {
        &self.hub
    }

    fn resolve_scope<'a>(
        &self,
        event: &'a Value,
        is_terminal: bool,
    ) -> (Option<CachedTaskScope>, Option<&'a str>) {
        let task_id = event
            .get("taskId")
            .or_else(|| event.get("task_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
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
            .filter(|s| !s.is_empty());

        if let Some(tid) = task_id {
            let cached = {
                let cache = self
                    .scope_cache
                    .read()
                    .unwrap_or_else(|poison| poison.into_inner());
                cache.get(tid).cloned()
            };
            if let Some(entry) = cached {
                let owner_matches = explicit_owner.is_none_or(|o| o == entry.owner);
                let conv_matches =
                    explicit_conv.is_none_or(|c| entry.conv_id.as_deref() == Some(c));
                if owner_matches && conv_matches {
                    if is_terminal {
                        self.scope_cache
                            .write()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .remove(tid);
                    }
                    return (Some(entry), Some(tid));
                }
            }
        }

        let looked_up = if explicit_owner.is_none() || explicit_conv.is_none() {
            task_id.and_then(|tid| self.scope_lookup.get().and_then(|lookup| lookup(tid)))
        } else {
            None
        };
        let Some(owner) = explicit_owner.or_else(|| looked_up.as_ref().map(|(o, _)| *o)) else {
            return (None, task_id);
        };
        let conv_id: Option<Arc<str>> = explicit_conv.map(Arc::from).or_else(|| {
            looked_up
                .map(|(_, c)| c)
                .filter(|c| !c.trim().is_empty())
                .map(Arc::from)
        });
        let scope = CachedTaskScope {
            owner,
            owner_str: Arc::from(owner.to_string()),
            conv_id,
        };
        if let Some(tid) = task_id {
            let mut cache = self
                .scope_cache
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            if is_terminal {
                cache.remove(tid);
            } else {
                cache.insert(tid.to_owned(), scope.clone());
            }
        }
        (Some(scope), task_id)
    }
}

impl EventSink for PushHubEventSink {
    fn publish(&self, event: &Value) {
        let Some(event_type) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        let is_terminal = matches!(event_type, "done" | "error" | "aborted");
        if self.hub.client_count() == 0 && !self.hub.has_observers() {
            if is_terminal {
                if let Some(tid) = event
                    .get("taskId")
                    .or_else(|| event.get("task_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.scope_cache
                        .write()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(tid);
                }
            }
            return;
        }
        let (Some(scope), task_id) = self.resolve_scope(event, is_terminal) else {
            return;
        };
        let owner = scope.owner;
        let conv_id = scope.conv_id.as_deref();
        let swarm_id = event
            .get("swarmId")
            .or_else(|| event.get("swarm_id"))
            .or_else(|| event.get("swarm_run_id"))
            .and_then(Value::as_str);
        match event_type {
            "swarm_started" => {
                if let Some(conv) = conv_id {
                    deliver_swarm_started(&self.hub, owner, conv, swarm_id);
                }
                return;
            }
            "swarm_complete" | "swarm_completed" | "swarm_aborted" => {
                if let Some(conv) = conv_id {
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
                    conv_id,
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
                if let Some(conv) = conv_id {
                    deliver_summary_start(&self.hub, owner, conv, event.get("archiveId").cloned());
                }
                return;
            }
            "summary_delta" => {
                if let (Some(conv), Some(text)) =
                    (conv_id, event.get("text").and_then(Value::as_str))
                {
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
                if let Some(conv) = conv_id {
                    deliver_summary_done(&self.hub, owner, conv, event);
                }
                return;
            }
            "summary_failed" => {
                if let Some(conv) = conv_id {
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
            "human_guidance_request" | "approval_required" | "stdin_request" | "stdin_resolved" => {
                self.hub
                    .deliver_lazy("notify", "__attention__", &scope.owner_str, None, || {
                        let frame = json!({
                            "type": "attention.changed",
                            "userId": owner,
                            "reason": event_type,
                            "channel": "notify",
                            "taskId": "__attention__",
                        });
                        Arc::from(frame.to_string())
                    });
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
                let is_attention_tool = matches!(
                    tool_name,
                    "update_task_progress"
                        | "request_user_decision"
                        | "report_to_user"
                        | "ask_human"
                        | "channel_outbox"
                        | "channel_outbox_approve"
                        | "restart_server"
                        | "pd_dag_park_redline"
                        | "pd_dag_resolve_redline"
                );
                let is_error = event
                    .get("isError")
                    .or_else(|| event.get("is_error"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_attention_tool && !is_error {
                    self.hub.deliver_lazy(
                        "notify",
                        "__attention__",
                        &scope.owner_str,
                        None,
                        || {
                            let frame = json!({
                                "type": "attention.changed",
                                "userId": owner,
                                "reason": tool_name,
                                "channel": "notify",
                                "taskId": "__attention__",
                            });
                            Arc::from(frame.to_string())
                        },
                    );
                }
                if is_board_or_worker_tool && !is_error {
                    if let Some(conv) = conv_id {
                        self.hub
                            .deliver_lazy("project", conv, &scope.owner_str, None, || {
                                let frame = json!({
                                    "channel": "project",
                                    "type": "project_brain_changed",
                                    "kind": "coordinator_progress",
                                    "conversationId": conv,
                                    "tool": tool_name,
                                });
                                Arc::from(frame.to_string())
                            });
                    }
                }
                if is_spawn_agents && !is_error {
                    if let Some(conv) = conv_id {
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

        if is_terminal {
            self.hub
                .deliver_lazy("notify", "__attention__", &scope.owner_str, None, || {
                    let frame = json!({
                        "type": "attention.changed",
                        "userId": owner,
                        "reason": event_type,
                        "channel": "notify",
                        "taskId": "__attention__",
                    });
                    Arc::from(frame.to_string())
                });
        }
        let Some(task_id) = task_id else {
            return;
        };
        let Some(obj) = event.as_object() else {
            return;
        };
        self.hub
            .deliver_lazy(CHAT_PUSH_CHANNEL, task_id, &scope.owner_str, None, || {
                Arc::from(
                    serde_json::to_string(&BorrowedPushFrame {
                        event: obj,
                        channel: CHAT_PUSH_CHANNEL,
                        task: task_id,
                    })
                    .unwrap_or_default(),
                )
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_front_host::push::client::{Outgoing, PushClient};

    #[test]
    fn scope_cache_avoids_repeated_lookups_evicts_on_terminal_and_serializes_borrowed_frame() {
        let hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new("7".into(), String::new(), 64));
        let socket_id = hub
            .register(Arc::clone(&client), hub.generation())
            .expect("register socket");
        hub.subscribe(socket_id, CHAT_PUSH_CHANNEL, "task-1");

        let lookups = Arc::new(AtomicUsize::new(0));
        let lookups_ref = Arc::clone(&lookups);
        let sink = PushHubEventSink::new(Arc::clone(&hub));
        sink.bind_scope_lookup(Arc::new(move |_task_id| {
            lookups_ref.fetch_add(1, Ordering::SeqCst);
            Some((7, "conv-1".to_owned()))
        }));

        // First delta populates scope cache; second delta hits cache without lookup.
        sink.publish(&json!({
            "type": "delta",
            "taskId": "task-1",
            "content": "hello",
            "channel": "stale",
            "task": "stale"
        }));
        sink.publish(&json!({
            "type": "delta",
            "taskId": "task-1",
            "content": " world"
        }));
        assert_eq!(lookups.load(Ordering::SeqCst), 1);

        // Terminal event evicts the task from the scope cache.
        sink.publish(&json!({
            "type": "done",
            "taskId": "task-1"
        }));
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
        assert!(sink.scope_cache.read().unwrap().get("task-1").is_none());

        let mut frames = Vec::new();
        while let Some(Outgoing::Text(text)) = client.try_next() {
            frames.push(serde_json::from_str::<Value>(&text).expect("valid json"));
        }
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["channel"], CHAT_PUSH_CHANNEL);
        assert_eq!(frames[0]["task"], "task-1");
        assert_eq!(frames[0]["content"], "hello");
        assert_eq!(frames[1]["content"], " world");
        assert_eq!(frames[2]["type"], "done");
    }

    #[test]
    fn scope_cache_evicts_terminal_task_even_when_zero_clients_connected() {
        let hub = Arc::new(PushHub::new());
        let client = Arc::new(PushClient::new("7".into(), String::new(), 64));
        let socket_id = hub
            .register(Arc::clone(&client), hub.generation())
            .expect("register socket");
        hub.subscribe(socket_id, CHAT_PUSH_CHANNEL, "task-evict");

        let sink = PushHubEventSink::new(Arc::clone(&hub));
        sink.bind_scope_lookup(Arc::new(|_| Some((7, "conv-evict".to_owned()))));

        sink.publish(&json!({"type": "delta", "taskId": "task-evict", "content": "a"}));
        assert!(sink.scope_cache.read().unwrap().get("task-evict").is_some());

        // Disconnect all clients before terminal event arrives.
        hub.unregister(socket_id);
        assert_eq!(hub.client_count(), 0);
        assert!(!hub.has_observers());

        sink.publish(&json!({"type": "done", "taskId": "task-evict"}));
        assert!(
            sink.scope_cache.read().unwrap().get("task-evict").is_none(),
            "terminal event must evict scope_cache entry even when zero clients are connected"
        );
    }
}
