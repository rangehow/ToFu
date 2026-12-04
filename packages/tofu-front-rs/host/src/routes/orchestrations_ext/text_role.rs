//! Native ephemeral graph calls share the headless Session and its durable event stream.

use super::*;
use crate::routes::llm_live::task_journal::TaskJournal;
use crate::routes::tasks::{
    owned_task_replay_record, project_bounded_replay_payload, read_durable_events,
    TASK_REPLAY_FORMAT,
};
use crate::routes::{raw_json_response, v4_problem, v4_storage_problem};
use tofu_orchestration::engine_runtime::{
    execution_finish_plan, role_step_complete, role_step_start, text_role_trace, TextRoleFlow,
};
use tofu_orchestration::lifecycle::{classify_terminal_outcome, mutation_response, MutationResult};
use tofu_orchestration::runner_policy::project_child_event;
use tofu_orchestration::runtime_state::append_role_context;
use tofu_orchestration::usage_accounting::{
    accumulate_usage_into, project_child_accounting, summarize_usage_receipts,
};

pub(super) const ID_PREFIX: &str = "orch_live_role_";
const METADATA: &str = "orchestrationTextRole";

#[allow(clippy::too_many_arguments)]
pub(super) async fn start(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    owner: i64,
    tenant: &str,
    source: &str,
    plan: TextRoleFlow,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !tenant.is_empty() {
        return None;
    }
    let execution = routes.task_execution()?.clone();
    let (Some(process_id), Ok(id)) = (routes.orchestration_replay.process_id(), random_hex(16))
    else {
        return Some(v4_internal_error(
            method,
            "RunServiceError",
            path,
            request_id,
        ));
    };
    let id = format!("{ID_PREFIX}{id}");
    let model = plan.model_route["resolved_model"].as_str()?;
    let messages = plan.messages();
    let mut journal = TaskJournal::new(routes.store_arc(), owner, &id, None, model, &messages);
    journal.set_metadata(
        METADATA,
        json!({
            "processId":process_id,"requestId":request_id,"tenant":tenant,
            "node":plan.node,"modelRoute":plan.model_route,"inputContext":plan.input_context,"brief":plan.objective,
            "startEvent":plan.start_event,
        }),
    );
    if let Err(error) = journal.checkpoint("running", json!({"model":model})).await {
        if error.code == "database_unsupported" {
            return None;
        }
        return Some(v4_storage_problem(method, &error, path, request_id, false));
    }

    let request = json!({
        "kind":"native-turn","taskId":id,"conversationId":id,"turnId":id,"attemptId":id,
        "model":model,"messages":messages,"provider":{"tools":[]},"headlessRoute":{"tenantId":tenant},
        "checkpoint":journal.checkpoint_receipt(),
    });
    let launched =
        tokio::task::spawn_blocking(move || execution.start_headless_client_task(owner, &request))
            .await;
    let failure = match launched {
        Ok(Ok(())) => {
            return Some(super::control_start::start_response(
                method,
                &id,
                source,
                &plan.inspection,
                false,
                request_id,
            ));
        }
        Ok(Err(error)) => error,
        Err(_) => crate::routes::execution::TaskExecutionFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "execution_start_failed",
            "Execution start failed",
            "The orchestration invocation did not start.",
        ),
    };
    if let Err(error) = journal
        .checkpoint("error", json!({"error":failure.detail}))
        .await
    {
        return Some(v4_storage_problem(method, &error, path, request_id, false));
    }
    Some(v4_problem(
        method,
        failure.status,
        &failure.code,
        &failure.title,
        &failure.detail,
        path,
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn poll(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    id: &str,
    owner: i64,
    tenant: &str,
    abort: bool,
    cursor: i64,
    request_id: &str,
) -> Response<BoxBody> {
    let (record, updated_at) = match owned_task_replay_record(routes, id, owner, true, true).await {
        Ok(Some(record)) => record,
        Ok(None) => return missing(method, path, id, abort, request_id),
        Err(error) if error.code == "database_unsupported" => {
            return missing(method, path, id, abort, request_id)
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let record = Value::Object(record);
    let metadata = &record["metadata"][METADATA];
    if metadata["tenant"] != tenant
        || metadata["processId"].as_str() != routes.orchestration_replay.process_id()
        || !metadata["node"].is_object()
        || !metadata["startEvent"].is_object()
    {
        return missing(method, path, id, abort, request_id);
    }
    let finished = record["completed_at"].as_i64().unwrap_or(0);
    if finished > 0 && super::live_replay::expired(finished) {
        return missing(method, path, id, abort, request_id);
    }
    let status = record["status"].as_str().unwrap_or("running");
    let terminal = matches!(status, "done" | "error" | "aborted");
    if abort {
        return cancel(routes, method, id, owner, status, terminal, request_id).await;
    }
    let rows = match read_durable_events(
        routes,
        id,
        0,
        crate::routes::tasks::MAX_DURABLE_EVENT_READ,
    )
    .await
    {
        Ok(rows) => rows,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let start = role_step_start(&metadata["node"]);
    let node = &start["node_id"];
    let role = start["role"].as_str().unwrap_or("general");
    let emits = &start["emits"];
    let route = &metadata["modelRoute"];
    let mut events = vec![
        metadata["startEvent"].clone(),
        start["step_start_event"].clone(),
    ];
    let mut api_rounds = Vec::new();
    let mut usage = Map::new();
    for (_, event) in rows {
        if event["type"] == "round_usage" {
            let mut round = json!({"round":event["roundNum"],"model":event["model"],"tag":event["tag"],"usage":event["usage"]});
            if let Some(estimate) = event["usage"]["estimated_cost_usd"]
                .as_f64()
                .filter(|amount| *amount > 0.0)
            {
                round["cost"] = json!({"costUsd":estimate,"pricingSource":"estimated"});
            }
            api_rounds.push(round);
            accumulate_usage_into(&mut usage, &event["usage"]);
        }
        events.extend(project_child_event(&event, node, role, emits, route));
    }

    let result = if terminal {
        let output = record["content"].as_str().unwrap_or_default();
        let error = record["error"]
            .as_str()
            .or_else(|| record["error"]["message"].as_str())
            .or_else(|| record["error"]["detail"].as_str())
            .unwrap_or_default();
        let model = route["resolved_model"].as_str().unwrap_or_default();
        let (engine_status, step_status) = match status {
            "done" => ("completed", "completed"),
            "aborted" => ("aborted", "cancelled"),
            _ => ("failed", "failed"),
        };
        let accounting =
            project_child_accounting(&json!({"usage":usage,"apiRounds":api_rounds}), id);
        events.push(role_step_complete(
            node,
            role,
            emits,
            output,
            step_status,
            error,
            "",
            model,
            Some(route),
            &[],
            Some(&accounting),
            0,
            0,
            &[],
        ));
        let outcome = classify_terminal_outcome(engine_status, error, "", "", None, &[], &[]);
        let context = metadata["inputContext"].as_str().unwrap_or_default();
        let created = record["created_at"].as_i64().unwrap_or(finished);
        let elapsed = finished.saturating_sub(created) as f64 / 1000.0;
        let finish = execution_finish_plan(
            &outcome.as_dict(),
            1,
            elapsed,
            &append_role_context(context, role, output),
            &record["error"],
        );
        events.push(finish["flow_complete_event"].clone());
        let mut result = finish["result_base"].clone();
        result["transcript"] = json!([{"node_id":node,"role":role,"emits":emits,"output":output,"status":step_status}]);
        result["trace"] = json!([text_role_trace(
            &metadata["node"],
            metadata["brief"].as_str().unwrap_or_default(),
            context,
            output,
            step_status,
            error,
            elapsed,
            finished,
        )]);
        for field in ["loop_exits", "artifacts"] {
            result[field] = json!([]);
        }
        result["usageAccounting"] = summarize_usage_receipts(&[accounting]);
        events.push(json!({"type":status,"status":status,"workerActive":false,"result":result}));
        result
    } else {
        Value::Null
    };
    for (seq, event) in events.iter_mut().enumerate() {
        event["seq"] = json!(seq);
        event["taskId"] = json!(id);
        event["requestId"] = metadata["requestId"].clone();
    }
    let next = events.len() as i64;
    let effective = cursor.min(next);
    let mut payload = json!({
        "format":TASK_REPLAY_FORMAT,"events":&events[effective as usize..],"next_cursor":next,
        "status":status,"done":terminal,"workerActive":!terminal,
        "cursor":{"requested":cursor,"next":next,"reset":cursor!=effective},
        "taskId":id,"requestId":metadata["requestId"],"createdAt":record["created_at"],"updatedAt":updated_at,
    });
    if terminal {
        payload["finishedAt"] = json!(finished);
        payload["result"] = result;
    }
    let data = project_bounded_replay_payload(payload.as_object().expect("role replay object"));
    v4_json_response(method, StatusCode::OK, &Value::Object(data), request_id)
}

fn missing(
    method: &Method,
    path: &str,
    id: &str,
    abort: bool,
    request_id: &str,
) -> Response<BoxBody> {
    if abort {
        return crate::routes::orchestrations::completed_live_abort(method, id, false, request_id);
    }
    v4_not_found(method, "not_found", path, request_id)
}

async fn cancel(
    routes: &NativeRoutes,
    method: &Method,
    id: &str,
    owner: i64,
    status: &str,
    terminal: bool,
    request_id: &str,
) -> Response<BoxBody> {
    let mut mutation = MutationResult {
        ok: false,
        action: "abort_run".into(),
        target_id: id.into(),
        reason: if terminal { "terminal" } else { "conflict" }.into(),
        run_status: status.into(),
    };
    if !terminal {
        if let Some(execution) = routes.task_execution().cloned() {
            let task_id = id.to_owned();
            let confirmation =
                tokio::task::spawn_blocking(move || execution.abort_task(owner, &task_id)).await;
            if matches!(confirmation, Ok(Ok(ref receipt)) if receipt["aborted"] == true || receipt["alreadyCancelled"] == true)
            {
                mutation.ok = true;
                mutation.reason.clear();
                mutation.run_status = "aborting".into();
            }
        }
    }
    let (data, status) = mutation_response(&mutation);
    let mut data = data;
    data["request_id"] = json!(request_id);
    raw_json_response(
        method,
        StatusCode::from_u16(status).expect("mutation status"),
        &data,
    )
}
