//! Publish a Coordinator report from the live, bound conversation Attempt.

use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::coordinator_report::{
    Publication, ReportRequest, ReportScope, WorkerClaim, PUBLISH_OPERATION,
};

use super::super::cancel::CancelToken;
use super::super::types::ToolRun;
use super::coordinator_report_tasks;
use super::storage_tools::{storage_err_run, StorageToolContext};

pub(in crate::engine) const NAME: &str = "report_to_user";

pub(in crate::engine) fn specification() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let contract = coordinator_report_tasks::project_contract();
        let report = &contract["$defs"]["reportRequest"]["properties"];
        json!({
            "type": "function",
            "function": {
                "name": NAME,
                "description": "Publish a concise project report to the owner in this Coordinator conversation.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "kind": report["kind"],
                        "title": report["title"],
                        "message": report["message"],
                        "tasks": contract["$defs"]["reportTaskTitles"],
                    },
                    "required": ["title", "message"],
                    "additionalProperties": false,
                },
            },
        })
    })
}

pub(in crate::engine) struct Binding {
    pub scope: ReportScope,
    pub turn_id: String,
    pub attempt_id: String,
    pub worker_claim: WorkerClaim,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    kind: Option<String>,
    title: String,
    message: String,
    tasks: Option<Value>,
}

pub(super) fn execute(
    ctx: &StorageToolContext<'_>,
    binding: &Binding,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    if binding.scope.owner != ctx.owner_user_id
        || binding.scope.coordinator_id != ctx.conversation_id
    {
        return ToolRun::RefusedBeforeEntry {
            reason: "The current Turn has no Coordinator report authority".into(),
        };
    }
    let Ok(args) = serde_json::from_value::<Arguments>(args.clone()) else {
        return ToolRun::RefusedBeforeEntry {
            reason: "Expected a report title, message and optional kind or task titles".into(),
        };
    };
    let publication = Publication {
        scope: binding.scope.clone(),
        request: ReportRequest {
            kind: args.kind.unwrap_or_else(|| "progress".into()),
            title: args.title,
            message: args.message,
            idempotency_key: ctx.cmd_id("report-to-user"),
        },
        turn_id: binding.turn_id.clone(),
        attempt_id: binding.attempt_id.clone(),
        task_id: ctx.task_id.to_owned(),
        worker_claim: binding.worker_claim.clone(),
    };
    if !publication.valid() {
        return ToolRun::RefusedBeforeEntry {
            reason: "The report does not satisfy the Coordinator report contract".into(),
        };
    }
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let command_id =
        publication.command_id(|text| format!("{:x}", Sha256::digest(text.as_bytes())));
    let payload = serde_json::to_value(&publication).expect("serialize Coordinator report");
    let mut receipt = match ctx.client.command(
        PUBLISH_OPERATION,
        payload.as_object(),
        Some(&command_id),
        None,
    ) {
        Ok(receipt) => receipt,
        Err(error) if error.is_transient() && !error.request_not_dispatched => {
            return ToolRun::LostAfterEntry {
                detail: format!(
                    "Coordinator report receipt unavailable: [{}] {}",
                    error.code, error.message
                ),
            };
        }
        Err(error) => return storage_err_run(NAME, error),
    };
    if receipt["published"] != true
        || receipt["conversationId"] != binding.scope.coordinator_id
        || receipt["turnId"].as_str().is_none_or(str::is_empty)
    {
        return ToolRun::LostAfterEntry {
            detail: "Coordinator report returned an invalid publication receipt".into(),
        };
    }
    coordinator_report_tasks::enrich_receipt(ctx, &binding.scope, args.tasks.as_ref(), cancel, &mut receipt);
    ToolRun::Finished {
        output: receipt.to_string(),
        is_error: false,
    }
}
