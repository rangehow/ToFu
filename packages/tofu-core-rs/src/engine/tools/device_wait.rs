//! Register a durable wait from one live, owned conversation attempt.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use tofu_contracts::desktop_device_waits::{self as waits, REGISTER, WAITS};
use tofu_contracts::desktop_pairing::{DESKTOP_RECORD_LIST_LIMIT, NODES};
use tofu_runtime_ops::desktop::device_waits::dispatch;

use super::super::cancel::CancelToken;
use super::super::types::ToolRun;
use super::storage_tools::{storage_err_run, StorageToolContext};
use super::ProductionToolPort;

pub(in crate::engine) const NAME: &str = "await_device";

pub(in crate::engine) fn specification() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/device_waits_v1.schema.json"
        )).expect("device wait schema parses");
        let parameters = crate::schema::inline_schema_defs_with_root(
            &contract["$defs"]["awaitDeviceArguments"],
            &contract,
        );
        json!({
            "type":"function",
            "function":{
                "name":NAME,
                "description":"Wait for your desktop device by ID or name. If it is already online, no wait is registered. Otherwise register the wait, tell the user and end your turn. A later device connection can continue this conversation with its existing tools and approvals.",
                "parameters":parameters,
            },
        })
    })
}

pub(in crate::engine) struct Binding {
    pub attempt: String,
    pub turn: String,
    pub worker_claim: Value,
    pub allow_selector: bool,
}

#[derive(Default)]
pub(in crate::engine) struct Capabilities {
    pub wait: bool,
    pub control: bool,
}

pub(in crate::engine) fn enabled(
    client: &tofu_storage_client::StorageV2Client,
    owner: u64,
    conversation: &str,
    config: &Map<String, Value>,
) -> Capabilities {
    if conversation.is_empty()
        || !ProductionToolPort::permits_owner_conversation_tools(config)
        || config
            .get("planMode")
            .or_else(|| config.get("plan_mode"))
            .is_some_and(|value| value == true)
    {
        return Capabilities::default();
    }
    let payload = json!({"user_id":owner,"conv_id":conversation,"derive_messages":false});
    client
        .query("conversation.get", payload.as_object(), None, None)
        .ok()
        .and_then(|record| {
            let settings = record["metadata"]["settings"].as_object()?;
            let wait = waits::permits_ordinary_desktop_conversation(conversation, settings)
                && config.get("project_remote").is_none_or(Value::is_null)
                && config
                    .get("_projectDispatchAdmission")
                    .is_none_or(Value::is_null);
            Some(Capabilities {
                wait,
                control: wait && tofu_contracts::desktop_step::permitted(conversation, settings),
            })
        })
        .unwrap_or_default()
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
    let refused = |reason: String| ToolRun::RefusedBeforeEntry { reason };
    if ctx.task_id != format!("conversation-attempt:{}", binding.attempt) {
        return refused("await_device requires the current conversation attempt".into());
    }
    let parsed = match dispatch("desktop_waits_await_parse_args", &json!({"arguments":args})) {
        Ok(parsed) => parsed,
        Err(error) => return refused(format!("Invalid await_device arguments: {error}")),
    };
    let agents = match registered_devices(ctx, cancel, None) {
        Ok(agents) => agents,
        Err(failure) => return failure,
    };
    let resolved = match dispatch(
        "desktop_waits_resolve_device",
        &json!({"selector":parsed["selector"],"agents":agents}),
    ) {
        Ok(resolved) => resolved,
        Err(error) => return refused(format!("Device selection failed: {error}")),
    };
    if resolved["ambiguous"] == true {
        return refused(format!(
            "More than one registered device matches: {}. Pass its agent ID.",
            resolved["labels"].as_str().unwrap_or("")
        ));
    }
    let device = &resolved["device"];
    if !binding.allow_selector && device["agentId"].as_str().is_none() {
        return refused("No active registered device matches that name or ID.".into());
    }
    if cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: false };
    }
    let payload = json!({
        "namespace":WAITS,"user_id":ctx.owner_user_id,
        REGISTER:{
            "conversationId":ctx.conversation_id,"turnId":binding.turn,"attemptId":binding.attempt,
            "workerClaim":binding.worker_claim,"device":device,"reason":parsed["reason"],
        },
    });
    let result = match ctx.client.command(
        "record.put",
        payload.as_object(),
        Some(&ctx.cmd_id("tool-await-device")),
        None,
    ) {
        Ok(result) => result,
        Err(error) => return storage_err_run("record.put/device_wait_registration", error),
    };
    if result["outcome"] == "online" {
        return ToolRun::Finished {
            output: format!(
                "{} is online now, so no wait was registered.",
                parsed["selector"].as_str().unwrap_or("The device")
            ),
            is_error: false,
        };
    }
    let wait = &result["wait"];
    if wait["state"] != "pending"
        || wait["waitId"].as_str().is_none()
        || !result["created"].is_boolean()
    {
        return ToolRun::LostAfterEntry {
            detail: "Desktop wait registration returned no durable record".into(),
        };
    }
    match dispatch(
        "desktop_waits_await_render_result",
        &json!({
            "wait":wait,"device":device,"created":result["created"],"agents":agents,
        }),
    ) {
        Ok(output) if output.is_string() => ToolRun::Finished {
            output: output.as_str().expect("validated result").to_owned(),
            is_error: false,
        },
        _ => ToolRun::LostAfterEntry {
            detail: "Desktop wait was stored but its tool result could not be rendered".into(),
        },
    }
}

pub(super) fn registered_devices(
    ctx: &StorageToolContext<'_>,
    cancel: &CancelToken,
    kind: Option<&str>,
) -> Result<Vec<Value>, ToolRun> {
    let owner = ctx.owner_user_id;
    let prefix = format!("{owner}:");
    let mut after = String::new();
    let mut agents = Vec::new();
    let invalid = || ToolRun::RefusedBeforeEntry {
        reason: "Invalid owned desktop registry page".into(),
    };
    loop {
        if cancel.is_cancelled() {
            return Err(ToolRun::Cancelled { entered: false });
        }
        let payload = json!({
            "namespace":NODES,"user_id":owner,"prefix":prefix,"after_key":after,
            "limit":DESKTOP_RECORD_LIST_LIMIT,
        });
        let result = ctx
            .client
            .query("record.list", payload.as_object(), None, None)
            .map_err(|error| storage_err_run("record.list/desktop.node.v1", error))?;
        let rows = result
            .as_array()
            .filter(|rows| rows.len() <= DESKTOP_RECORD_LIST_LIMIT as usize)
            .ok_or_else(invalid)?;
        for row in rows {
            let node = &row["value"];
            let id = node["nodeId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(invalid)?;
            let key = row["key"]
                .as_str()
                .filter(|key| *key > after.as_str())
                .ok_or_else(invalid)?;
            if key != format!("{owner}:{id}") || node["owner"] != owner || node["version"] != 1 {
                return Err(invalid());
            }
            if node["state"] == "active" && kind.is_none_or(|k| node["kind"] == k) {
                agents.push(json!({"agent_id":id,"name":node["name"]}));
            }
            after = key.to_owned();
        }
        if rows.len() < DESKTOP_RECORD_LIST_LIMIT as usize {
            return Ok(agents);
        }
    }
}
