//! Execute and reconcile an automation's owned deterministic orchestration.
use super::*;
use tofu_contracts::automation_agent::QueueClaim;
use tofu_contracts::automation_flow::{
    definition_digest, identity, Admission, Identity, ADMISSION,
};
use tofu_orchestration::engine_runtime::{start_control_flow, ControlFlowRunError};
use tofu_orchestration::graph::project_definition_layout;
use tofu_orchestration::recovery_runtime::build_begin_events;
use tofu_orchestration::specs::MAX_RUN_INPUT_LENGTH;

pub(super) use tofu_contracts::automation_flow::ACTION;

pub(super) fn active_step(run: &Value) -> Option<&str> {
    run["snapshot"]["steps"]
        .as_array()?
        .iter()
        .find_map(|step| {
            let id = step["id"].as_str()?;
            (step["action"] == ACTION
                && matches!(
                    run["steps"][id]["status"].as_str(),
                    Some("dispatching" | "reconciliation_required"),
                ))
            .then_some(id)
        })
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_result(controller: &Run<'_>, bound: &Identity) -> Result<Option<Value>, String> {
    let row = controller.query("orchestration.run.get", json!({
        "user_id":controller.ctx.owner_user_id,"tenant_id":controller.tenant,"run_id":bound.run_id,
    }))?;
    if row.is_null() {
        return Ok(None);
    }
    if !bound.matches_run(&row) {
        return Err("The orchestration result belongs to a different effect".into());
    }
    let conversation = controller.query(
        "conversation.get",
        json!({
            "user_id":controller.ctx.owner_user_id,"conv_id":bound.conversation_id,
            "include_messages":false,"derive_messages":false,
        }),
    )?;
    if conversation["metadata"]["id"] != bound.conversation_id {
        return Err("The owned orchestration conversation is unavailable".into());
    }
    let mut output = json!({"runId":bound.run_id,"conversationId":bound.conversation_id});
    output["status"] = match row["status"].as_str() {
        Some("done") => {
            let final_text = row["final"]
                .as_str()
                .ok_or("The completed flow result is absent")?;
            output["resultRef"] = json!(format!(
                "orchestration:{}:{}",
                bound.run_id,
                digest(final_text.as_bytes())
            ));
            json!("done")
        }
        Some("error") => json!("failed"),
        Some("aborted") => json!("cancelled"),
        _ => return Err("The owned deterministic orchestration is not settled".into()),
    };
    Ok(Some(output))
}

pub(super) fn progress(
    controller: &Run<'_>,
    run: &Value,
    step: &str,
    cancel: &CancelToken,
) -> Result<Option<Value>, String> {
    let now = now_secs();
    let expired = run["deadlineAt"]
        .as_f64()
        .is_some_and(|deadline| now >= deadline);
    let withdrawn = expired
        || run["status"] == "cancelling"
        || cancel.is_cancelled()
        || worker_cancellation_requested(controller.job);
    if withdrawn && run["status"] != "cancelling" {
        let reason = if expired {
            "deadline_exceeded"
        } else {
            "worker_cancelled"
        };
        return request_cancel_op(&json!({"run":run,"reason":reason,"now":now}))
            .map(Some)
            .map_err(|error| error.message);
    }
    let bound =
        identity(&controller.key, run, step, digest).ok_or("Invalid automation flow effect")?;
    let change = |output| {
        record_output_op(&json!({
            "run":run,"step_id":step,"fence":controller.fence,"now":now_secs(),"output":output,
        }))
        .map(Some)
        .map_err(|error| error.message)
    };
    let fail = |code: &str, message: &str| {
        record_failure_op(&json!({
            "run":run,"step_id":step,"fence":controller.fence,"now":now_secs(),
            "error":{"code":code,"message":message},
        }))
        .map(Some)
        .map_err(|error| error.message)
    };
    if let Some(output) = read_result(controller, &bound)? {
        return change(output);
    }
    if withdrawn {
        return fail(
            "flow_cancelled_before_entry",
            "The automation flow was withdrawn before entry",
        );
    }
    if bound.input.chars().count() > MAX_RUN_INPUT_LENGTH {
        return fail(
            "flow_input_invalid",
            "The automation inputs exceed the orchestration input limit",
        );
    }

    let source = controller.query(
        "orchestration.definition.get",
        json!({
            "user_id":controller.ctx.owner_user_id,"tenant_id":controller.tenant,
            "orchestration_id":bound.definition_id,
        }),
    )?;
    if source["id"] != bound.definition_id || !source["definition"].is_object() {
        return fail(
            "flow_definition_unavailable",
            "The owned orchestration definition is unavailable",
        );
    }
    let graph = match start_control_flow(&source["definition"], &bound.input) {
        Ok(graph) => graph,
        Err(ControlFlowRunError::InvalidDefinition(_)) => {
            return fail(
                "flow_definition_invalid",
                "The stored orchestration definition is invalid",
            )
        }
        Err(ControlFlowRunError::RequiresResidentExecutor) => {
            return fail(
                "flow_executor_unavailable",
                "This automation flow requires model or tool execution",
            )
        }
    };
    let definition = project_definition_layout(&graph.definition);
    let Value::Array(mut events) =
        build_begin_events(&definition, &bound.input, &Map::new(), "", false, None)
    else {
        return Err("The orchestration journal opening is invalid".into());
    };
    let [start, finish] = graph.events;
    events.extend(
        [start]
            .into_iter()
            .chain(graph.control_events)
            .chain([finish]),
    );
    let admission = Admission {
        run_key: controller.key.clone(),
        step_id: step.to_owned(),
        definition_digest: definition_digest(&source["definition"], digest),
        claim: QueueClaim {
            worker_id: controller.claim.worker_id.clone(),
            fencing_token: controller.claim.fencing_token,
        },
    };
    let payload = json!({
        "user_id":controller.ctx.owner_user_id,"tenant_id":controller.tenant,
        "run_id":bound.run_id,"orch_id":bound.definition_id,"input":bound.input,
        "created_by":bound.run_id,"name":definition["name"],
        "completed_control_flow":{"definition":definition,"final":graph.result["final"],"events":events},
        (ADMISSION):admission,
    });
    let command = format!("orchestration-control:{}", bound.run_id);
    let receipt = controller.ctx.client.command(
        "orchestration.run.create",
        payload.as_object(),
        Some(&command),
        None,
    );
    let observed = read_result(controller, &bound)?;
    match (observed, receipt) {
        (Some(output), _) => change(output),
        (None, Err(error)) => Err(error.message),
        (None, Ok(_)) => Err("The automation flow write did not yield an owned result".into()),
    }
}
