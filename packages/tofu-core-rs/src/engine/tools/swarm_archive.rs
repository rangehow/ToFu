//! Named Swarm result reads through the same durable records as the HTTP status route.

use super::storage_tools::{storage_err_run, StorageToolContext};
use crate::engine::{cancel::CancelToken, types::ToolRun};
use serde_json::{json, Value};
use std::sync::Arc;
use tofu_storage_client::{swarm_archive, StorageError};

pub(in crate::engine) const NAME: &str = "get_agent_result";

pub(in crate::engine) fn specification() -> Value {
    json!({"type":"function","function":{
        "name": NAME,
        "description":"Read archived results for a named Swarm run in this conversation.",
        "parameters":{"type":"object","additionalProperties":false,"required":["swarm_run_id"],
            "properties":{
                "swarm_run_id":{"type":"string","description":"Exact run ID returned by spawn_agents."},
                "agent_id":{"type":"string"},
                "agent_ids":{"type":"array","minItems":1,"items":{"type":"string"}}
            },
            "oneOf":[{"required":["agent_id"]},{"required":["agent_ids"]}]
        }
    }})
}

fn nonempty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn result_missing(run: &str, agent: &str) -> Value {
    json!({"status":"error","error_code":"result_not_found","found":false,"agent_id":agent,"swarm_run_id":run})
}

pub(super) fn read(
    ctx: &StorageToolContext<'_>,
    run: &str,
    agent: &str,
    cancel: &CancelToken,
) -> Result<Option<Value>, StorageError> {
    if ctx.conversation_id.is_empty() || ctx.owner_user_id != ctx.client.owner_id() {
        return Ok(None);
    }
    let Ok(owner) = i64::try_from(ctx.owner_user_id) else {
        return Ok(None);
    };
    let cancellation = Arc::new(tofu_storage_client::Cancellation::new());
    let on_cancel = cancellation.clone();
    let _wake = cancel.on_cancel(move || on_cancel.cancel());
    let archive = ctx.client.query(
        "record.get",
        json!({
            "namespace":swarm_archive::NAMESPACE,
            "key":swarm_archive::key(owner, run, agent),
            "user_id":owner,
        })
        .as_object(),
        None,
        Some(&cancellation),
    )?;
    if archive.is_null() {
        return Ok(None);
    }
    let value = archive["value"]
        .as_object()
        .filter(|value| swarm_archive::matches_identity(value, owner, run, agent))
        .ok_or_else(|| {
            StorageError::new("database_integrity", "Invalid Swarm run result record")
        })?;
    let stored_tenant = value.get("tenantId").unwrap_or(&Value::Null);
    let tenant_matches = match ctx.client.tenant_id() {
        Some(tenant) => {
            stored_tenant.as_u64() == Some(tenant)
                || stored_tenant
                    .as_str()
                    .is_some_and(|text| text == tenant.to_string())
        }
        None => stored_tenant.is_null() || stored_tenant == "",
    };
    if !tenant_matches
        || value.get("conversationId").and_then(Value::as_str) != Some(ctx.conversation_id)
    {
        return Ok(None);
    }
    let persisted = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let result = &value["result"];
    let answer = result["final_answer"].as_str().unwrap_or("");
    let result_status = result["status"].as_str().unwrap_or("");
    let failures = ["failed", "cancelled", "aborted", "stalled", "interrupted"];
    let status = if failures.contains(&persisted) {
        persisted
    } else if persisted != "completed" {
        "unknown"
    } else if failures.contains(&result_status) {
        result_status
    } else if ["error_message", "contract_error"]
        .into_iter()
        .any(|field| {
            result[field]
                .as_str()
                .is_some_and(|error| !error.is_empty())
        })
    {
        "failed"
    } else if (result_status.is_empty() || result_status == "completed") && !answer.is_empty() {
        "completed"
    } else {
        "unknown"
    };
    let mut output = json!({
        "status":"ok","found":true,"source":"run_record","recovered":true,
        "agent_id":agent,"swarm_run_id":run,"agent_status":status,
        "persisted_status":persisted,"final_answer":if status == "completed" { answer } else { "" },
    });
    if status != "completed" && !answer.is_empty() {
        output["partial_output"] = json!(answer);
    }
    for field in ["role", "objective"] {
        if let Some(text) = value.get(field).and_then(Value::as_str) {
            output[field] = json!(text);
        }
    }
    for field in [
        "error_message",
        "contract_error",
        "recovery_reason",
        "rounds_used",
    ] {
        if let Some(item) = result.get(field) {
            output[field] = item.clone();
        }
    }
    Ok(Some(output))
}

pub(super) fn run(ctx: &StorageToolContext<'_>, args: &Value, cancel: &CancelToken) -> ToolRun {
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    if let Err(refused) = ctx.verify_owner() {
        return refused;
    }
    let refused = || ToolRun::RefusedBeforeEntry {
        reason: "get_agent_result requires an exact swarm_run_id and either agent_id or agent_ids"
            .into(),
    };
    let Some(run) = nonempty(&args["swarm_run_id"]) else {
        return refused();
    };
    let (batch, agents) = match (args.get("agent_id"), args.get("agent_ids")) {
        (Some(id), None) => (false, nonempty(id).into_iter().collect()),
        (None, Some(ids)) => {
            let Some(ids) = ids
                .as_array()
                .and_then(|ids| ids.iter().map(nonempty).collect::<Option<Vec<_>>>())
            else {
                return refused();
            };
            (true, ids)
        }
        _ => return refused(),
    };
    if agents.is_empty() {
        return refused();
    }

    let mut results = Vec::with_capacity(agents.len());
    for agent in agents {
        let result = read(ctx, run, agent, cancel);
        if cancel.is_cancelled() {
            return ToolRun::Cancelled { entered: true };
        }
        match result {
            Ok(result) => results.push(result.unwrap_or_else(|| result_missing(run, agent))),
            Err(error) => return storage_err_run(NAME, error),
        }
    }
    let value = if batch {
        json!({"status":"ok","results":results})
    } else {
        results.remove(0)
    };
    ToolRun::Finished {
        is_error: value["status"] == "error",
        output: value.to_string(),
    }
}
