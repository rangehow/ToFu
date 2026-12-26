//! Canonical classification of Turn stream event types for [`super::LiveProjection`].
//!
//! Replaces the historical inverse denylist (`!matches!(...)`) with an explicit
//! allowlist of known projection-no-op events so any newly added or unknown
//! event type fails closed through `apply_event` instead of silently vanishing
//! on the zero-clone no-op fast path.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProjectionEventClass {
    /// Event mutates Turn projection state (`content`, `thinking`, `toolRounds`,
    /// `segments`, `usage`, `model`, `fallback*`, `activityTimeline`,
    /// `fileChanges`, `evidenceLedger`, or `_bgCommandInjects`).
    Mutating,
    /// Known lifecycle, telemetry, or coordination event that does not mutate
    /// any Turn projection field (only observed for timing/phase telemetry).
    KnownNoop,
    /// Unclassified or newly introduced event type; never eligible for the
    /// empty-patch no-op fast path.
    Unknown,
}

pub(super) fn classify_projection_event(event_type_str: Option<&str>) -> ProjectionEventClass {
    match event_type_str {
        Some(
            "delta"
            | "delta_reset"
            | "retry_reset"
            | "model_fallback"
            | "tool_start"
            | "tool_progress"
            | "tool_result"
            | "tool_complete"
            | "tool_compacted"
            | "stdin_request"
            | "stdin_resolved"
            | "human_guidance_request"
            | "tool_effect"
            | "program_start"
            | "program_progress"
            | "program_output"
            | "round_usage"
            | "done"
            | "background_command_inject",
        ) => ProjectionEventClass::Mutating,
        Some(
            "state"
            | "phase"
            | "round_start"
            | "round_end"
            | "error"
            | "aborted"
            | "model_request_start"
            | "model_request_complete"
            | "supply_wait"
            | "workspace_admission_wait"
            | "tool_schema_rejected"
            | "tool_wire_projection"
            | "tool_call_replay"
            | "round_committed"
            | "messages_snapshot"
            | "compaction"
            | "compaction_start"
            | "compaction_done"
            | "compaction_resume"
            | "compaction_request_size"
            | "memory_prefetch"
            | "preferences_applied"
            | "preference_learned"
            | "related_conversations"
            | "project_external_edit"
            | "workspace_root_added"
            | "write_approval_request"
            | "approval_required"
            | "custom_tool_call"
            | "flow_iteration"
            | "flow_planner_done"
            | "flow_critic_msg"
            | "flow_new_turn"
            | "flow_complete"
            | "swarm_phase"
            | "swarm_inbox_inject"
            | "swarm_agent_phase"
            | "swarm_message_receipt"
            | "swarm_agent_progress"
            | "swarm_agent_complete"
            | "swarm_agent_error"
            | "swarm_agent_tool_call"
            | "autopilot_vu_start"
            | "autopilot_vu_event"
            | "autopilot_vu_done"
            | "autopilot_vu_cancel"
            | "autopilot_run_concluded"
            | "presence"
            | "peer_inbox_inject"
            | "user_steer_inject"
            | "artifact"
            | "timer_poll_check"
            | "sse_timeout"
            | "ping",
        ) => ProjectionEventClass::KnownNoop,
        _ => ProjectionEventClass::Unknown,
    }
}

/// True ONLY for explicitly allowlisted lifecycle/telemetry events known to be
/// projection no-ops. Unknown or newly introduced event types always return
/// `false` so they never silently drop their projection updates.
pub(super) fn is_projection_noop_event(event_type_str: Option<&str>) -> bool {
    classify_projection_event(event_type_str) == ProjectionEventClass::KnownNoop
}

use super::{non_empty_str, truncate_chars, SharedValue};
use serde_json::{json, Map, Value};

fn active_tool_names_for_phase(tool_rounds: &[SharedValue]) -> Vec<String> {
    let mut names = Vec::new();
    for round in tool_rounds {
        let status = round
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(
            status,
            "done" | "error" | "failed" | "aborted" | "rejected" | "cancelled"
        ) {
            continue;
        }
        if let Some(name) = round
            .get("toolName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !names.iter().any(|existing: &String| existing == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

pub(super) fn derive_live_phase_for_event(
    event_type: Option<&str>,
    event: Option<&Value>,
    is_terminal: bool,
    tool_rounds: &[SharedValue],
    model: Option<&str>,
) -> Option<Value> {
    if is_terminal {
        return Some(Value::Null);
    }
    match event_type {
        Some("delta") => Some(Value::Null),
        Some("round_start") => {
            if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
                Some(json!({"phase": "waiting_model", "model": m}))
            } else {
                Some(json!({"phase": "waiting_model"}))
            }
        }
        Some("retry_reset") => Some(json!({"phase": "retrying"})),
        Some("model_fallback") => {
            let from = event.and_then(|e| non_empty_str(e, "fallbackFrom"));
            let to = event
                .and_then(|e| non_empty_str(e, "fallbackModel"))
                .or_else(|| model.map(str::trim).filter(|m| !m.is_empty()));
            let mut obj = Map::new();
            obj.insert("phase".into(), json!("retrying"));
            if let Some(m) = to {
                obj.insert("model".into(), json!(m));
            }
            if let Some(p) = event.and_then(|e| non_empty_str(e, "toProvider")) {
                obj.insert("providerId".into(), json!(p));
            }
            if let (Some(f), Some(t)) = (from, to) {
                obj.insert("detailKey".into(), json!("activity.model.switched"));
                obj.insert("detailArgs".into(), json!({"from": f, "to": t}));
                obj.insert(
                    "detail".into(),
                    json!(truncate_chars(&format!("Model switched: {f} → {t}"), 180)),
                );
            } else if let Some(reason) = event.and_then(|e| non_empty_str(e, "fallbackReason")) {
                obj.insert("detail".into(), json!(truncate_chars(reason, 400)));
            }
            Some(Value::Object(obj))
        }
        Some("supply_wait") => {
            let mut obj = Map::new();
            obj.insert("phase".into(), json!("retrying"));
            obj.insert("statusCode".into(), json!(429));
            let resuming_model = event
                .and_then(|e| non_empty_str(e, "resumingModel"))
                .or_else(|| model.map(str::trim).filter(|m| !m.is_empty()));
            if let Some(m) = resuming_model {
                obj.insert("model".into(), json!(m));
            }
            if let Some(p) = event.and_then(|e| non_empty_str(e, "resumingProvider")) {
                obj.insert("providerId".into(), json!(p));
            }
            if let Some(detail) = event.and_then(|e| non_empty_str(e, "reason")) {
                obj.insert("detail".into(), json!(detail));
            }
            if let Some(wake_at) = event
                .and_then(|e| e.get("wakeAtMs"))
                .and_then(Value::as_u64)
            {
                obj.insert("wakeAtMs".into(), json!(wake_at));
            }
            if let Some(wait_ms) = event.and_then(|e| e.get("waitMs")).and_then(Value::as_u64) {
                obj.insert("waitMs".into(), json!(wait_ms));
            }
            if let Some(tried) = event
                .and_then(|e| e.get("triedRoutes"))
                .and_then(Value::as_array)
                .map(Vec::len)
            {
                obj.insert("triedCount".into(), json!(tried));
            }
            let mut detail_args = Map::new();
            detail_args.insert("reasonKey".into(), json!("stream.retryReason.rateLimited"));
            if let Some(m) = resuming_model {
                detail_args.insert("model".into(), json!(m));
            }
            obj.insert("detailArgs".into(), Value::Object(detail_args));
            Some(Value::Object(obj))
        }
        Some("tool_start" | "tool_progress" | "tool_result" | "tool_complete") => {
            let tools = active_tool_names_for_phase(tool_rounds);
            if tools.is_empty() {
                Some(Value::Null)
            } else {
                Some(json!({"phase": "tool_exec", "tools": tools}))
            }
        }
        _ => None,
    }
}
