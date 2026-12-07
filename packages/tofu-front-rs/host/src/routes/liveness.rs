//! Liveness window trackers and best-effort push / SSE wake notifiers attached
//! to [`NativeRoutes`].

use super::{now_millis, project_channel_key, NativeRoutes};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::Arc;

const DESKTOP_POLL_LIVENESS_WINDOW_MS: u64 = 30_000;
const MCP_ACTIVITY_LIVENESS_WINDOW_MS: u64 = 300_000;
const PROBE_CELLS_START_WINDOW_MS: u64 = 300_000;
const OAUTH_FLOW_LIVENESS_WINDOW_MS: u64 = 1_800_000;
const PAPER_TASK_LIVENESS_WINDOW_MS: u64 = 3_600_000;
const PAPER_RECOMMEND_LIVENESS_WINDOW_MS: u64 = 600_000;

impl NativeRoutes {
    /// Record that a desktop bridge long-poll (`POST /api/desktop/poll`) was
    /// proxied to Python, activating the live-presence proxy window for
    /// `/devices/permissions`, `/desktop/nodes`, and `/desktop/devices`.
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

    pub fn note_mcp_bridge_activity(&self) {
        self.last_mcp_activity_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_mcp_activity(&self) -> bool {
        let last = self.last_mcp_activity_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = now_millis().max(0) as u64;
        now.saturating_sub(last) <= MCP_ACTIVITY_LIVENESS_WINDOW_MS
    }

    pub fn note_daily_report_generate(&self) {
        self.last_daily_report_generate_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub fn note_probe_cells_start(&self) {
        self.last_probe_cells_start_ms
            .store(now_millis().max(0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_probe_cells_start(&self) -> bool {
        let last = self.last_probe_cells_start_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = now_millis().max(0) as u64;
        now.saturating_sub(last) <= PROBE_CELLS_START_WINDOW_MS
    }

    pub(crate) fn has_ever_seen_desktop_poll(&self) -> bool {
        self.last_desktop_poll_ms.load(Ordering::Relaxed) != 0
    }

    pub fn note_vlm_parse_start(&self) {
        self.last_vlm_parse_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub fn note_oauth_accounts_command(&self) {
        self.last_oauth_accounts_cmd_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_oauth_accounts_command(&self) -> bool {
        let last = self.last_oauth_accounts_cmd_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        (now_millis().max(0) as u64).saturating_sub(last) <= OAUTH_FLOW_LIVENESS_WINDOW_MS
    }

    pub fn note_database_migration_mutation(&self) {
        self.last_db_migration_mutation_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_database_migration_mutation(&self) -> bool {
        self.last_db_migration_mutation_ms.load(Ordering::Relaxed) != 0
    }

    pub fn note_paper_translate_start(&self) {
        self.last_paper_translate_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_translate_start(&self) -> bool {
        let last = self.last_paper_translate_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_report_start(&self) {
        self.last_paper_report_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_report_start(&self) -> bool {
        let last = self.last_paper_report_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_podcast_start(&self) {
        self.last_paper_podcast_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_podcast_start(&self) -> bool {
        let last = self.last_paper_podcast_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_qa_start(&self) {
        self.last_paper_qa_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_qa_start(&self) -> bool {
        let last = self.last_paper_qa_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_recommend_start(&self) {
        self.last_paper_recommend_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_recommend_start(&self) -> bool {
        let last = self.last_paper_recommend_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last)
                <= PAPER_RECOMMEND_LIVENESS_WINDOW_MS
    }

    pub fn note_paper_deepen_start(&self) {
        self.last_paper_deepen_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_paper_deepen_start(&self) -> bool {
        let last = self.last_paper_deepen_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_motion_start(&self) {
        self.last_motion_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_motion_start(&self) -> bool {
        let last = self.last_motion_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_orch_run_start(&self) {
        self.last_orch_run_start_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_recent_orch_run_start(&self) -> bool {
        let last = self.last_orch_run_start_ms.load(Ordering::Relaxed);
        last != 0
            && (now_millis().max(0) as u64).saturating_sub(last) <= PAPER_TASK_LIVENESS_WINDOW_MS
    }

    pub fn note_execution_activity(&self) {
        self.last_execution_activity_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_execution_activity(&self) -> bool {
        self.last_execution_activity_ms.load(Ordering::Relaxed) != 0
    }

    pub fn note_proxied_api_traffic(&self) {
        self.last_proxied_api_traffic_ms
            .store(now_millis().max(1) as u64, Ordering::Relaxed);
    }

    pub(crate) fn has_proxied_api_traffic(&self) -> bool {
        self.last_proxied_api_traffic_ms.load(Ordering::Relaxed) != 0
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

    /// Best-effort push wake + SSE wake after a committed conversation mutation
    /// (mirrors `lib/conversations/change_notifications.py:notify_conv_changed`).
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
        if let Some(hub) = &self.push_hub {
            let kind = if deleted {
                "conv_deleted"
            } else {
                "conv_changed"
            };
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
                hub.deliver(
                    "notify",
                    conv_id,
                    &owner_user_id.to_string(),
                    None,
                    Arc::from(text),
                );
            }
        }
    }

    /// Best-effort push wake on the `"project"` channel
    /// (mirrors `lib/conversations/project_identity.py:project_channel_key` + `push_event`).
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

    /// Best-effort push wake after a committed folder mutation
    /// (mirrors `routes/api_v1/folders.py:_notify_folders_changed`).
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
}
