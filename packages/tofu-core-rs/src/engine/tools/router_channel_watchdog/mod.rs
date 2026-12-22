//! Storage-backed Global Router, Channel, and Watchdog built-in tool handlers
//! executed directly in-process by `ProductionToolPort`.
//!
//! Uses the exact durable `record.*` namespaces owned by `tofu-front-host`
//! (`project.coordination.binding.v1`, `router.instruction.v1`,
//! `router.portfolio.opportunity.v1`, `channels.v1`, `watchdog.signals.v1`) so
//! UI views, HTTP routes, and LLM tool calls share one authoritative state.

#![forbid(unsafe_code)]

mod channel_outbox;
mod channel_send;
mod channel_threads;
mod coordinator_boards;
mod router_governance;
mod router_projects;
mod router_routing;
#[cfg(test)]
mod tests;
mod watchdog_actions;
mod watchdog_signals;
mod watchdog_snapshot;

pub(super) use channel_outbox::{tool_channel_outbox, tool_channel_outbox_approve};
pub(super) use channel_send::{
    tool_channel_configure_thread, tool_channel_send, tool_channel_subscription,
};
pub(super) use channel_threads::{tool_channel_read, tool_channel_threads};
pub(super) use coordinator_boards::tool_get_coordinator_task_boards;
pub(super) use router_governance::{
    tool_owner_settings, tool_router_instruction_cancel, tool_router_instruction_create,
    tool_router_instruction_list, tool_router_portfolio,
};
pub(super) use router_projects::{tool_get_router_projects, tool_router_project};
pub(super) use router_routing::tool_route_to_project;
pub(super) use watchdog_actions::{
    tool_resume_stalled_continuation, tool_watchdog_configure_review, tool_watchdog_notify_router,
};
pub(crate) use watchdog_signals::{
    auto_resolve_conversation_fault_signals, drain_pending_watchdog_messages,
    emit_watchdog_fault_signal, emit_watchdog_fault_signal_with_context,
    record_watchdog_review_watermark,
};
pub(super) use watchdog_signals::{
    tool_watchdog_message, tool_watchdog_resolve_signals, tool_watchdog_schedule_recheck,
};
pub(super) use watchdog_snapshot::tool_watchdog_snapshot;

pub(super) const INSTRUCTION_NAMESPACE: &str = "router.instruction.v1";
pub(super) const PORTFOLIO_NAMESPACE: &str = "router.portfolio.opportunity.v1";
pub(super) const CHANNELS_NAMESPACE: &str = "channels.v1";
pub(super) const WATCHDOG_SIGNALS_NAMESPACE: &str = "watchdog.signals.v1";
pub(super) const WATCHDOG_OPEN_SIGNALS_NAMESPACE: &str = "router.watchdog.open.v1";
pub(super) const WATCHDOG_RECHECKS_NAMESPACE: &str = "watchdog.rechecks.v1";
pub(super) const WATCHDOG_MESSAGES_NAMESPACE: &str = "watchdog.messages.v1";
pub(super) const WATCHDOG_META_NAMESPACE: &str = "watchdog.meta.v1";

/// Explicit allowlist of reversible conversation/composer settings writable
/// under the owner's standing delegation (`docs/ROUTER.md` R11 & R12).
/// Internal authority/identity keys (`_globalRouter`, `externalRuntime`,
/// `_conversationExecutionIdentity`, `projectPath`, etc.) are never admitted.
pub(super) const REVERSIBLE_OWNER_SETTINGS_ALLOWLIST: &[&str] = &[
    "model",
    "fallbackModel",
    "preferredProviderId",
    "workerModel",
    "fastWorkerModel",
    "reviewerModel",
    "workerThinkingDepth",
    "thinkingDepth",
    "reasoningEffort",
    "uiLang",
    "autoTranslate",
    "searchMode",
    "memoryEnabled",
    "browserEnabled",
    "fetchEnabled",
    "codeExecEnabled",
    "imageGenEnabled",
    "schedulerEnabled",
];

pub(super) const REVERSIBLE_PROJECT_SETTINGS_ALLOWLIST: &[&str] = &[
    "name",
    "color",
    "projectPaths",
    "readOnlyPaths",
    "collapsed",
    "order",
    "model",
    "fallbackModel",
    "preferredProviderId",
    "workerModel",
    "fastWorkerModel",
    "reviewerModel",
    "workerThinkingDepth",
    "thinkingDepth",
    "reasoningEffort",
    "searchMode",
    "memoryEnabled",
    "browserEnabled",
    "fetchEnabled",
    "codeExecEnabled",
    "imageGenEnabled",
    "schedulerEnabled",
];

pub(super) fn owner_prefixed_key(owner: u64, id: &str) -> String {
    let prefix = format!("{owner}:");
    if id.starts_with(&prefix) {
        id.to_owned()
    } else {
        format!("{prefix}{id}")
    }
}
