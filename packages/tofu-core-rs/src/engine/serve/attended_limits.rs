//! Resolve an explicit saved limit under the attended Turn owner.
use serde_json::Value;
use tofu_agent_core::limits::{
    evaluate_local_limit_reason, validate_execution_limits, ExecutionLimits,
};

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
    (limits.max_tokens.is_some() || (limits.deadline.is_some() ^ limits.max_tool_calls.is_some()))
        .then_some(limits)
}

// The ordinary provider port cannot reserve the measured sealed request and
// settle it under the same wallet and Attempt before opening transport.
pub(super) fn model_preflight_refusal(
    limits: &ExecutionLimits,
    now_s: f64,
) -> Option<&'static str> {
    limits.max_tokens?;
    Some(
        evaluate_local_limit_reason(&limits.to_value(), 0, 0, 0, now_s)
            .unwrap_or("execution_token_budget_unavailable"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_cap_and_expired_limits_keep_definitive_refusals() {
        let mut limits = ExecutionLimits {
            max_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(
            model_preflight_refusal(&limits, 20.0),
            Some("execution_token_budget_exhausted")
        );
        limits.max_tokens = Some(9_007_199_254_740_991);
        assert_eq!(
            model_preflight_refusal(&limits, 20.0),
            Some("execution_token_budget_unavailable")
        );
        limits.deadline = Some(20.0);
        assert_eq!(
            model_preflight_refusal(&limits, 20.0),
            Some("execution_deadline_exceeded")
        );
        limits.max_tokens = None;
        assert_eq!(model_preflight_refusal(&limits, 20.0), None);
    }
}
