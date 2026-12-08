//! Create a supported timer from the exact live owner Attempt.

use serde_json::{json, Value};
use tofu_contracts::timer_management::{
    workspace_file_path, LiteralTimerArguments, LiteralTimerCreation,
};

use super::super::{cancel::CancelToken, types::ToolRun};
use super::storage_tools::{storage_err_run, StorageToolContext};

pub(in crate::engine) struct Binding {
    pub attempt: String,
    pub turn: String,
    pub worker_claim: Value,
}

pub(super) fn execute(
    ctx: &StorageToolContext<'_>,
    binding: &Binding,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    if ctx.task_id != format!("conversation-attempt:{}", binding.attempt) {
        return ToolRun::RefusedBeforeEntry {
            reason: "Timer creation requires the current owner conversation attempt".into(),
        };
    }
    let Ok(arguments) = serde_json::from_value::<LiteralTimerArguments>(args.clone()) else {
        return unsupported();
    };
    if !arguments.valid() {
        return unsupported();
    }
    let command = ctx.cmd_id("timer-create");
    let request = LiteralTimerCreation {
        timer_id: command.clone(),
        conversation_id: ctx.conversation_id.to_owned(),
        turn_id: binding.turn.clone(),
        attempt_id: binding.attempt.clone(),
        worker_claim: binding.worker_claim.clone(),
        arguments,
    };
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let payload = json!({"user_id":ctx.owner_user_id,"literal_creation":request});
    let receipt =
        match ctx
            .client
            .command("timer.create", payload.as_object(), Some(&command), None)
        {
            Ok(receipt) => receipt,
            Err(error) => return storage_err_run("timer.create", error),
        };
    if receipt["applied"] != true
        || receipt["timer"]["id"] != request.timer_id
        || receipt["timer"]["conv_id"] != request.conversation_id
    {
        return ToolRun::LostAfterEntry {
            detail: "Timer creation returned no exact receipt".into(),
        };
    }
    let manual = workspace_file_path(&request.arguments.condition_command).is_some();
    let (readiness, message) = if manual {
        (
            "manual",
            "Saved for this conversation. Use Check to evaluate the managed workspace file.",
        )
    } else {
        ("scheduled", "Saved for this conversation. The server checks this timer on its interval. Use Check for an immediate evaluation.")
    };
    ToolRun::Finished {
        output: json!({
            "timer_id":request.timer_id, "status":"active", "readiness":readiness,
            "message":message,
        })
        .to_string(),
        is_error: false,
    }
}

fn unsupported() -> ToolRun {
    ToolRun::RefusedBeforeEntry {
        reason: "timer_create requires true, false, or test -f with one plain relative path, plus a continuation message".into(),
    }
}
