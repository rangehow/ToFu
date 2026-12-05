//! Identify conversations reserved for their declared execution owner.

use serde_json::{Map, Value};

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
