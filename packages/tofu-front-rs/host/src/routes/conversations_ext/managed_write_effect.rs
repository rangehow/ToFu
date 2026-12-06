//! Resolve historical file publication from the owned Attempt and private journal.

use std::io;

use serde_json::{json, Value};
use tofu_project::file_write_journal::{retained_publication, PublicationEvidence};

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
    let fields = json!({
        "attempt_id":attempt,"user_id":owner,"include_execution_config":true,
    });
    let Ok(owned) = routes
        .query("turn.attempt.get", fields.as_object().unwrap().clone())
        .await
    else {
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
    match retained_publication(&routes.data_dir(), conversation, reference) {
        Ok(Some(PublicationEvidence::Committed)) => ("file_published", "undo_committed"),
        Ok(Some(PublicationEvidence::UnpublishedCreation)) => {
            ("file_not_published", "prepared_file_unpublished")
        }
        Ok(None) => ("unknown", "missing_evidence"),
        Err(error) => match error.kind() {
            io::ErrorKind::WouldBlock => ("unknown", "writer_active"),
            io::ErrorKind::NotFound => ("unknown", "missing_evidence"),
            io::ErrorKind::InvalidData => ("unknown", "evidence_conflict"),
            _ => ("unknown", "evidence_unavailable"),
        },
    }
}
