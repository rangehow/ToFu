//! Identify conversations reserved for their declared execution owner.

use serde_json::{Map, Value};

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
        "cinemaMode",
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
