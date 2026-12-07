//! Resolve historical file publication from the owned Attempt and private journal.

use serde_json::{json, Value};
use tofu_project::file_write_journal::observe_retained_publication;

use super::{turn_submit::verify_managed_owner_workspace, AuthContext, NativeRoutes};

pub(in crate::routes) async fn inspect_managed_file_effect(
    routes: &NativeRoutes,
    principal: &AuthContext,
    owner: i64,
    conversation: &str,
    turn: &str,
    operation: &str,
    reference: &Value,
) -> (&'static str, &'static str) {
    let Some(task) = reference["taskId"].as_str() else {
        return ("unknown", "evidence_conflict");
    };
    let Some(attempt) = task.strip_prefix("conversation-attempt:") else {
        return ("unknown", "unsupported");
    };
    if !principal.has_scope("chat") || reference["kind"] != "project_file_write" {
        return ("unknown", "unsupported");
    }
    if attempt.is_empty() || reference["changeId"] != operation {
        return ("unknown", "evidence_conflict");
    }
    let fields = match json!({
        "attempt_id":attempt,"user_id":owner,"include_execution_config":true,
    }) {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let Ok(owned) = routes.query("turn.attempt.get", fields).await else {
        return ("unknown", "evidence_unavailable");
    };
    if owned["attemptId"] != attempt
        || owned["taskId"] != task
        || owned["conversationId"] != conversation
        || owned["turnId"] != turn
    {
        return ("unknown", "evidence_conflict");
    }
    let (Ok(owner), Some(config)) = (u64::try_from(owner), owned["config"].as_object()) else {
        return ("unknown", "unsupported");
    };
    if !verify_managed_owner_workspace(routes, principal, config, owner, conversation)
        .is_some_and(|root| root.to_str() == reference["basePath"].as_str())
    {
        return ("unknown", "evidence_conflict");
    }
    observe_retained_publication(&routes.data_dir(), conversation, reference)
}
