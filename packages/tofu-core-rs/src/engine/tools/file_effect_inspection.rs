//! Read publication evidence for one owned conversation tool occurrence.

use serde_json::{json, Value};

pub(in crate::engine) const NAME: &str = "inspect_tool_effect";

pub(in crate::engine) fn specification() -> Value {
    json!({
        "type":"function",
        "function":{
            "name": NAME,
            "description": "Check recorded publication evidence for a file write in this conversation. This read does not grant permission to repeat the write.",
            "parameters":{
                "type":"object",
                "properties":{
                    "operation_id":{"type":"string","pattern":"^[a-f0-9]{32}$"},
                    "turn_id":{"type":"string","minLength":1,"maxLength":128},
                },
                "required":["operation_id"],
                "additionalProperties":false,
            },
        },
    })
}

#[cfg(unix)]
pub(super) fn run(
    context: &super::StorageToolContext<'_>,
    binding: &super::managed_file_write::Binding,
    args: &Value,
    cancel: &super::CancelToken,
) -> super::ToolRun {
    use super::ToolRun;
    use crate::engine::storage_v2::{read_attempt, read_turn_record};
    use tofu_contracts::project_file_write::supports_managed_replacement;
    use tofu_project::file_write_journal::observe_retained_publication;

    if args.as_object().is_none_or(|fields| {
        fields
            .keys()
            .any(|key| key != "operation_id" && key != "turn_id")
            || fields.get("turn_id").is_some_and(|turn| {
                turn.as_str()
                    .is_none_or(|id| id.is_empty() || id.chars().count() > 128)
            })
    }) {
        return refused(
            "File paths come from recorded evidence. Supply an operation_id and optional turn_id.",
        );
    }
    let Some(operation) = args["operation_id"].as_str() else {
        return refused("A valid operation_id is required.");
    };
    let turn_id = args["turn_id"].as_str().unwrap_or(&binding.turn_id);
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let Ok(turn) = read_turn_record(
        context.client,
        context.owner_user_id,
        context.conversation_id,
        turn_id,
    ) else {
        return refused("Tool occurrence not found in this conversation.");
    };
    if turn["turnId"] != turn_id || turn["conversationId"] != context.conversation_id {
        return refused("Tool occurrence not found in this conversation.");
    }
    let rows = turn["projection"]["toolRounds"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut matching = rows
        .iter()
        .filter(|row| row["executionEffect"]["operationId"] == operation);
    let Some(row) = matching.next() else {
        return refused("Tool occurrence not found in this conversation.");
    };
    let effect = &row["executionEffect"];
    let reference = &effect["reconciliation"];
    let result = |(outcome, reason)| ToolRun::Finished {
        output: json!({
            "ok":true,"contract":"tofu.conversation-sync.tool-effect-inspection/v1",
            "conversationId":context.conversation_id,"turnId":turn_id,"operationId":operation,
            "outcome":outcome,"reason":reason,
        })
        .to_string(),
        is_error: false,
    };
    if matching.next().is_some() {
        return result(("unknown", "evidence_conflict"));
    }
    if !row["toolName"]
        .as_str()
        .is_some_and(supports_managed_replacement)
        || effect["scope"] != "attempt"
        || effect["recovery"] != "reconcile"
        || reference["kind"] != "project_file_write"
    {
        return result(("unknown", "unsupported"));
    }
    let Some(task) = reference["taskId"].as_str() else {
        return result(("unknown", "evidence_conflict"));
    };
    let Some(attempt_id) = task.strip_prefix("conversation-attempt:") else {
        return result(("unknown", "unsupported"));
    };
    if attempt_id.is_empty() || row["taskId"] != task || reference["changeId"] != operation {
        return result(("unknown", "evidence_conflict"));
    }
    let Ok(attempt) = read_attempt(context.client, context.owner_user_id, attempt_id, true) else {
        return result(("unknown", "evidence_unavailable"));
    };
    if attempt["attemptId"] != attempt_id
        || attempt["taskId"] != task
        || attempt["conversationId"] != context.conversation_id
        || attempt["turnId"] != turn_id
    {
        return result(("unknown", "evidence_conflict"));
    }
    let Some(config) = attempt["config"].as_object() else {
        return result(("unknown", "unsupported"));
    };
    if !super::response_documents::verified_attended_workspace(
        &binding.data_root,
        context.owner_user_id,
        context.conversation_id,
        context.client,
        config,
    )
    .is_some_and(|root| root.to_str() == reference["basePath"].as_str())
    {
        return result(("unknown", "evidence_conflict"));
    }
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    result(observe_retained_publication(
        &binding.data_root,
        context.conversation_id,
        reference,
    ))
}

#[cfg(unix)]
fn refused(reason: &str) -> super::ToolRun {
    super::ToolRun::RefusedBeforeEntry {
        reason: reason.into(),
    }
}
