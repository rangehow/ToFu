//! Liveness window trackers and best-effort push / SSE wake notifiers attached
//! to [`NativeRoutes`].

use super::{normalize_project_path, now_millis, project_channel_key, NativeRoutes};
use crate::push::hub::PushHub;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;

const DESKTOP_POLL_LIVENESS_WINDOW_MS: u64 = 30_000;
const CONVERSATION_SYNC_INVALIDATION_CONTRACT: &str = "tofu.conversation-sync.invalidation/v1";

pub(crate) fn deliver_codex_reset_offer_updated(
    hub: &PushHub,
    owner_user_id: i64,
    reset_offer: &Value,
) {
    let offer_obj = if reset_offer.is_object() {
        reset_offer.clone()
    } else {
        json!({})
    };
    let frame = json!({
        "type": "codex.reset_offer.updated",
        "provider": "codex",
        "reset_offer": offer_obj,
        "channel": "oauth",
        "taskId": "codex-reset",
    });
    let Ok(text) = serde_json::to_string(&frame) else {
        return;
    };
    hub.deliver(
        "oauth",
        "codex-reset",
        &owner_user_id.to_string(),
        None,
        Arc::from(text),
    );
}

impl NativeRoutes {
    /// Record that a native desktop bridge poll (`POST /api/desktop/poll` or
    /// `POST /api/v4/desktop/poll`) succeeded, activating the live-presence
    /// window for in-process desktop nodes without a registry row.
    pub fn note_desktop_poll(&self) {
        self.last_desktop_poll_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_desktop_poll(&self) -> bool {
        let last = self.last_desktop_poll_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = now_millis().max(0) as u64;
        now.saturating_sub(last) <= DESKTOP_POLL_LIVENESS_WINDOW_MS
    }

    pub(crate) fn notify_devices_changed(&self, owner_user_id: i64) {
        if let Some(hub) = &self.push_hub {
            let rev = now_millis();
            let text = format!(
                "{{\"type\":\"devices.changed\",\"userId\":{owner_user_id},\"rev\":{rev},\"channel\":\"notify\",\"taskId\":\"__devices__\"}}"
            );
            hub.deliver(
                "notify",
                "__devices__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    pub(crate) fn notify_model_routing_changed(&self, owner_user_id: i64) {
        super::model_routing::bump_model_routing_epoch(owner_user_id);
        if let Some(hub) = &self.push_hub {
            let rev = now_millis();
            let text = format!(
                "{{\"type\":\"model_routing.changed\",\"userId\":{owner_user_id},\"rev\":{rev},\"channel\":\"notify\",\"taskId\":\"__model_routing__\"}}"
            );
            hub.deliver(
                "notify",
                "__model_routing__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    pub(crate) fn notify_codex_reset_offer_updated(&self, owner_user_id: i64, reset_offer: &Value) {
        if let Some(hub) = &self.push_hub {
            deliver_codex_reset_offer_updated(hub, owner_user_id, reset_offer);
        }
    }

    /// Best-effort push wake + SSE wake after a committed conversation mutation
    /// (mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs`).
    pub(crate) fn notify_conv_changed(
        &self,
        owner_user_id: i64,
        conv_id: &str,
        rev: Option<i64>,
        deleted: bool,
    ) {
        if let Some(broker) = &self.wake_broker {
            broker.wake(owner_user_id, conv_id, None);
        }
        super::conversations::supervision::wake_all_watch_streams();
        if let Some(hub) = &self.push_hub {
            let kind = if deleted {
                "conv_deleted"
            } else {
                "conv_changed"
            };
            let owner_str = owner_user_id.to_string();
            if let (Ok(kind_json), Ok(conv_json)) =
                (serde_json::to_string(kind), serde_json::to_string(conv_id))
            {
                let text = match rev {
                    Some(r) => format!(
                        "{{\"type\":{kind_json},\"convId\":{conv_json},\"userId\":{owner_user_id},\"rev\":{r},\"channel\":\"notify\",\"taskId\":{conv_json}}}"
                    ),
                    None => format!(
                        "{{\"type\":{kind_json},\"convId\":{conv_json},\"userId\":{owner_user_id},\"channel\":\"notify\",\"taskId\":{conv_json}}}"
                    ),
                };
                hub.deliver("notify", conv_id, &owner_str, None, Arc::from(text));
            }
            if !deleted {
                let cursor_hint = rev
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| now_millis().to_string());
                let invalidation = json!({
                    "type": "conversation.invalidated",
                    "contract": CONVERSATION_SYNC_INVALIDATION_CONTRACT,
                    "conversationId": conv_id,
                    "cursorHint": cursor_hint,
                    "userId": owner_user_id,
                    "channel": "notify",
                    "taskId": conv_id,
                });
                if let Ok(inv_text) = serde_json::to_string(&invalidation) {
                    hub.deliver("notify", conv_id, &owner_str, None, Arc::from(inv_text));
                }
            }
        }
    }

    /// Best-effort push wake on the `"project"` channel
    /// (mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs` + `push_event`).
    pub(crate) fn notify_project_push(
        &self,
        owner_user_id: i64,
        project_key: &str,
        payload: &Value,
    ) {
        let Some(hub) = &self.push_hub else {
            return;
        };
        let task_key = project_channel_key(project_key);
        if task_key.is_empty() {
            return;
        }
        let mut obj = payload.as_object().cloned().unwrap_or_default();
        let has_type = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_type {
            obj.insert(
                "type".to_owned(),
                Value::String("project_brain_changed".to_owned()),
            );
            obj.entry("projectSequence".to_owned())
                .or_insert_with(|| Value::from(now_millis()));
        }
        obj.entry("channel".to_owned())
            .or_insert_with(|| Value::String("project".to_owned()));
        obj.entry("taskId".to_owned())
            .or_insert_with(|| Value::String(task_key.clone()));
        let Ok(text) = serde_json::to_string(&Value::Object(obj)) else {
            return;
        };
        hub.deliver(
            "project",
            &task_key,
            &owner_user_id.to_string(),
            None,
            Arc::from(text),
        );
    }

    /// Best-effort push wake for `"integration"` mutations on the `"project"` channel.
    pub(crate) fn notify_project_integration(&self, owner_user_id: i64, project_path: &str) {
        let normalized = normalize_project_path(project_path);
        if normalized.is_empty() {
            return;
        }
        self.notify_project_push(
            owner_user_id,
            &normalized,
            &json!({
                "type": "integration",
                "projectPath": normalized,
                "projectKey": normalized,
            }),
        );
    }

    /// Best-effort push wake for `"path_overlap"` advisories on the `"project"` channel.
    pub(crate) fn notify_project_path_overlap(
        &self,
        owner_user_id: i64,
        project_path: &str,
        paths: &[String],
        conversation_id: Option<&str>,
    ) {
        let normalized = normalize_project_path(project_path);
        if normalized.is_empty() || paths.is_empty() {
            return;
        }
        let mut payload = json!({
            "type": "path_overlap",
            "projectKey": normalized,
            "paths": paths,
        });
        if let Some(cid) = conversation_id.filter(|s| !s.is_empty()) {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("conversationId".to_owned(), Value::String(cid.to_owned()));
            }
        }
        self.notify_project_push(owner_user_id, &normalized, &payload);
    }

    /// Best-effort push wake after a committed folder mutation
    /// (mirrors `packages/tofu-front-rs/host/src/routes`).
    pub(crate) fn notify_folders_changed(
        &self,
        owner_user_id: i64,
        deleted_folder_id: Option<&str>,
    ) {
        if let Some(hub) = &self.push_hub {
            let text = match deleted_folder_id {
                Some(fid) => {
                    let Ok(fid_json) = serde_json::to_string(fid) else {
                        return;
                    };
                    format!(
                        "{{\"type\":\"folders_changed\",\"userId\":{owner_user_id},\"deletedFolderId\":{fid_json},\"channel\":\"notify\",\"taskId\":\"__folders__\"}}"
                    )
                }
                None => format!(
                    "{{\"type\":\"folders_changed\",\"userId\":{owner_user_id},\"channel\":\"notify\",\"taskId\":\"__folders__\"}}"
                ),
            };
            hub.deliver(
                "notify",
                "__folders__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    /// Best-effort push wake when any owner-attention source changes
    /// (`contracts/events_v1.json`: `attention.changed` on channel `"notify"`,
    /// task `"__attention__"`). Clients reconcile via `GET /api/v4/attention`.
    pub(crate) fn notify_attention_changed(&self, owner_user_id: i64, reason: &str) {
        if owner_user_id <= 0 {
            return;
        }
        self.owner_coordination_cache
            .invalidate(Some(owner_user_id));
        let Some(hub) = &self.push_hub else {
            return;
        };
        let reason_trimmed = reason.trim();
        let frame = if reason_trimmed.is_empty() {
            json!({
                "type": "attention.changed",
                "userId": owner_user_id,
                "channel": "notify",
                "taskId": "__attention__",
            })
        } else {
            json!({
                "type": "attention.changed",
                "userId": owner_user_id,
                "reason": reason_trimmed,
                "channel": "notify",
                "taskId": "__attention__",
            })
        };
        if let Ok(text) = serde_json::to_string(&frame) {
            hub.deliver(
                "notify",
                "__attention__",
                &owner_user_id.to_string(),
                None,
                Arc::from(text),
            );
        }
    }

    /// Project Office report facts from the existing conversation commit watch.
    pub(crate) fn observe_office_reports(
        self: &Arc<Self>,
        sse: &Arc<crate::conversation_sse::ConversationSse>,
    ) {
        if self.owner_coordination_cache.observe(sse) {
            let routes_weak = Arc::downgrade(self);
            sse.broker().add_scope_listener(Arc::new(move |scopes| {
                if let Some(routes) = routes_weak.upgrade() {
                    routes
                        .owner_coordination_cache
                        .invalidate_for_scopes(scopes);
                }
            }));
        }
        if self.push_hub.is_some() {
            self.office_reports.observe(self, sse);
        }
    }
}
