//! Resolve an explicit saved limit under the attended Turn owner.
use serde_json::Value;
use tofu_agent_core::limits::{validate_execution_limits, ExecutionLimits};

pub(super) fn read(attempt: &Value, job: &Value, owner: u64) -> Option<ExecutionLimits> {
    let config = &attempt["config"];
    let principal = &job["payload"]["principal"];
    if config["_conversationExecutionIdentity"]["principal"] != *principal {
        return None;
    }
    from_saved_config(config, owner)
}

pub(super) fn from_saved_config(config: &Value, owner: u64) -> Option<ExecutionLimits> {
    let identity = &config["_conversationExecutionIdentity"];
    if identity["version"] != 1
        || identity["attended"] != true
        || identity["principal"]["kind"] != "user"
        || identity["principal"]["owner_user_id"] != owner
    {
        return None;
    }
    let limits = validate_execution_limits(&config["executionLimits"]).ok()??;
    ((limits.deadline.is_some() ^ limits.max_tool_calls.is_some()) && limits.max_tokens.is_none())
        .then_some(limits)
}
