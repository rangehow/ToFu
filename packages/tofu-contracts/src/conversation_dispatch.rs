//! Identify conversations reserved for their declared execution owner.

use serde_json::{Map, Value};

/// The `turn.create_pair` `dispatch_mode` that makes the conversation executor
/// claim the Turn's attempt. Every producer that sends `dispatch_worker: true`
/// must pair it with this exact wire value; `tofu-db` refuses a dispatching
/// Turn that names any other mode, so the literal lives here once instead of
/// being re-typed at each producer.
pub const CONVERSATION_EXECUTOR_DISPATCH_MODE: &str = "conversation_executor";
pub const PLANNER_DISPATCH_MODE: &str = "managed_planner_executor";
pub const PLANNER_JOB_KIND: &str = "conversation-planner";
pub const PLANNER_JOB_CONTRACT: &str = "tofu.conversation-planner-job/v1";
pub const CONVERSATION_JOB_KIND: &str = "conversation-attempt";
pub const CONVERSATION_JOB_CONTRACT: &str = "tofu.conversation-attempt-job/v1";
pub const USAGE_RECOVERY_CONFIRMATION_FIELD: &str = "usageRecovery";
pub const OWNER_SCOPED_SETTLED_EDIT_CAPABILITY: &str = "ownerScopedSettledTurnEdit";

/// A projection edit must preserve the confirmation committed when the Turn was created.
pub fn retain_usage_recovery_confirmation(
    previous: &Map<String, Value>,
    updated: &mut Map<String, Value>,
) {
    match previous.get(USAGE_RECOVERY_CONFIRMATION_FIELD) {
        Some(confirmation) => {
            updated.insert(
                USAGE_RECOVERY_CONFIRMATION_FIELD.into(),
                confirmation.clone(),
            );
        }
        None => {
            updated.remove(USAGE_RECOVERY_CONFIRMATION_FIELD);
        }
    }
}

/// Resolve the dispatch mode a dispatching Turn ends up with.
///
/// `dispatch_worker: true` is a request to run the Turn's attempt, and
/// [`CONVERSATION_EXECUTOR_DISPATCH_MODE`] is the only mode that may dispatch,
/// so an unspecified mode (`""`/absent — what every engine build before the
/// 2026-12-10 pairing fix sent) resolves to executor dispatch instead of
/// turning the whole delegation channel into a non-retryable protocol error.
/// Any other stated mode is returned unchanged so callers keep refusing it.
pub fn resolved_dispatch_mode(stated: &str, dispatch_worker: bool) -> &str {
    if stated.is_empty() && dispatch_worker {
        CONVERSATION_EXECUTOR_DISPATCH_MODE
    } else {
        stated
    }
}

pub fn managed_planner(plan_mode: &Value, actor: &str, kind: &str) -> bool {
    plan_mode == &Value::Bool(true) && actor == "planner" && kind == "plan"
}

/// The durable Turn actor determines the worker kind, including on retries.
pub fn attempt_job_kind(actor: &str) -> (&'static str, &'static str) {
    if actor == "planner" {
        (PLANNER_JOB_KIND, PLANNER_JOB_CONTRACT)
    } else {
        (CONVERSATION_JOB_KIND, CONVERSATION_JOB_CONTRACT)
    }
}

pub fn is_conversation_job(kind: &str) -> bool {
    matches!(kind, CONVERSATION_JOB_KIND | PLANNER_JOB_KIND)
}

pub fn meaningful(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => true,
    }
}

pub fn protected(conversation_id: &str, settings: &Map<String, Value>) -> bool {
    if ["coordinator-", "worker-"]
        .iter()
        .any(|prefix| conversation_id.starts_with(prefix))
    {
        return true;
    }
    [
        "projectPath",
        "projectPaths",
        "readOnlyPaths",
        "project_remote",
        "projectRole",
        "conversationRole",
        "workerBinding",
        "workerId",
        "coordinatorId",
        "autopilotEnabled",
        "activeFlow",
        "flowId",
        "flowBuiltin",
        "autopilot",
        "delegateMode",
        "imageGenMode",
        "planMode",
    ]
    .iter()
    .any(|key| settings.get(*key).is_some_and(meaningful))
        || settings.keys().any(|key| {
            key.starts_with("_project")
                || key.starts_with("_worker")
                || key.starts_with("_coordinator")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire value is shared by the engine producers and the `tofu-db`
    /// admission check; both sides read this one constant so they cannot drift
    /// back into the state that refused every delegated Worker birth.
    #[test]
    fn conversation_executor_dispatch_mode_is_the_documented_wire_value() {
        assert_eq!(CONVERSATION_EXECUTOR_DISPATCH_MODE, "conversation_executor");
        assert_ne!(CONVERSATION_EXECUTOR_DISPATCH_MODE, PLANNER_DISPATCH_MODE);
    }

    #[test]
    fn a_dispatching_turn_without_a_stated_mode_resolves_to_executor_dispatch() {
        assert_eq!(
            resolved_dispatch_mode("", true),
            CONVERSATION_EXECUTOR_DISPATCH_MODE
        );
        // A stated mode always wins, so a foreign contract is still refused.
        assert_eq!(resolved_dispatch_mode("", false), "");
        assert_eq!(
            resolved_dispatch_mode(PLANNER_DISPATCH_MODE, true),
            PLANNER_DISPATCH_MODE
        );
        assert_eq!(resolved_dispatch_mode("worker_queue", true), "worker_queue");
    }
}
