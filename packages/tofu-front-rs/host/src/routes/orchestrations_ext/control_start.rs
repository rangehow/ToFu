//! HTTP starts for the native deterministic orchestration executor.

use super::*;
use crate::routes::optional_str;
use tofu_orchestration::contracts::{inspection_response_fields, project_runtime_start};
use tofu_orchestration::engine_runtime::{
    plan_text_role_chain, plan_text_role_chain_with_tools, plan_text_role_flow,
    prepare_human_gate_continuation, start_control_flow, ControlFlowRunError, HumanGateFlow,
};
use tofu_orchestration::graph::project_definition_layout;
use tofu_orchestration::recovery_runtime::build_begin_events;
use tofu_orchestration::specs::MAX_RUN_INPUT_LENGTH;

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    owner_id: i64,
    tenant: &str,
    created_by: &str,
    durable: bool,
    request_id: &str,
) -> Response<BoxBody> {
    let body = match parse_json_body(body, headers, false, false, None) {
        Ok(body) => body,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let input = match optional_str(&body, "input", "", Some(MAX_RUN_INPUT_LENGTH)) {
        Ok(input) => input,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let storage_boundary = || {
        Map::from_iter([
            ("user_id".to_owned(), json!(owner_id)),
            ("tenant_id".to_owned(), json!(tenant)),
        ])
    };
    let (definition, source, orch_id) = if let Some(inline) =
        body.get("definition").filter(|value| value.is_object())
    {
        let origin = body
            .get("originId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        (inline.clone(), "inline".to_owned(), origin)
    } else if let Some(stored_id) = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        let mut boundary = storage_boundary();
        boundary.insert("orchestration_id".into(), json!(stored_id));
        match routes.query("orchestration.definition.get", boundary).await {
            Ok(row) if row["definition"].is_object() => (
                row["definition"].clone(),
                format!("stored:{stored_id}"),
                stored_id.to_owned(),
            ),
            Ok(_) => {
                return v4_bad_request(method, "definition or id is required", path, request_id)
            }
            Err(error) => {
                return crate::routes::v4_storage_problem(method, &error, path, request_id, false)
            }
        }
    } else {
        return v4_bad_request(method, "definition or id is required", path, request_id);
    };

    let run = match start_control_flow(&definition, &input) {
        Ok(run) => run,
        Err(ControlFlowRunError::InvalidDefinition(_)) => {
            return v4_bad_request(method, "Invalid orchestration definition", path, request_id);
        }
        Err(ControlFlowRunError::RequiresResidentExecutor) => {
            if durable && tenant.is_empty() {
                if let Ok(gate) = prepare_human_gate_continuation(&definition, &input) {
                    return start_human_gate(
                        routes,
                        method,
                        path,
                        storage_boundary(),
                        &source,
                        &orch_id,
                        &input,
                        created_by,
                        gate,
                        request_id,
                    )
                    .await;
                }
            }
            let single_role = plan_text_role_flow(&definition, &input).ok();
            if durable {
                use super::durable_role::RolePlan;
                let plan = single_role.map(RolePlan::Single).or_else(|| {
                    plan_text_role_chain(&definition, &input)
                        .ok()
                        .filter(|chain| chain.has_branches() || chain.node_ids().len() > 1)
                        .map(RolePlan::Chain)
                        .or_else(|| {
                            use tofu_contracts::orchestration_role_chain::{
                                permits_checklist_tools, Cursor,
                            };
                            plan_text_role_chain_with_tools(
                                &definition,
                                &input,
                                true,
                                permits_checklist_tools,
                            )
                            .ok()
                            .filter(|chain| {
                                chain
                                    .definition
                                    .as_object()
                                    .and_then(|definition| {
                                        if chain.has_branches() {
                                            Cursor::first_edge_with_checklist(definition)
                                        } else {
                                            Cursor::with_checklist(definition)
                                        }
                                    })
                                    .is_some()
                            })
                            .map(RolePlan::Checklist)
                        })
                });
                if let Some(plan) = plan {
                    if let Some(response) = super::durable_role::start(
                        routes, method, path, owner_id, tenant, &source, &orch_id, &input,
                        created_by, plan, request_id,
                    )
                    .await
                    {
                        return response;
                    }
                }
            } else if let Some(role) = single_role {
                let response = super::text_role::start(
                    routes, method, path, owner_id, tenant, &source, role, request_id,
                )
                .await;
                if let Some(response) = response {
                    return response;
                }
            }
            return runtime_unavailable(method, path, request_id);
        }
    };
    let run_id = match random_hex(16) {
        Ok(id) if !durable => format!("{}{id}", super::live_replay::ID_PREFIX),
        Ok(id) => id,
        Err(_) => return v4_internal_error(method, "RunServiceError", path, request_id),
    };
    let [start, finish] = run.events;
    let events = [start]
        .into_iter()
        .chain(run.control_events)
        .chain([finish]);
    if !durable {
        super::live_replay::publish(
            routes,
            owner_id,
            tenant,
            &run_id,
            request_id,
            run.result,
            events.collect(),
        );
        return start_response(method, &run_id, &source, &run.inspection, false, request_id);
    }
    let definition = project_definition_layout(&run.definition);
    let journal = build_begin_events(&definition, &input, &Map::new(), "", false, None);
    let events: Vec<Value> = [journal[0].clone(), journal[1].clone()]
        .into_iter()
        .chain(events)
        .collect();
    let mut payload = storage_boundary();
    payload.extend([
        ("run_id".into(), json!(run_id)),
        ("orch_id".into(), json!(orch_id)),
        ("name".into(), definition["name"].clone()),
        ("input".into(), json!(input)),
        ("created_by".into(), json!(created_by)),
        (
            "completed_control_flow".into(),
            json!({
                "definition": definition,
                "final": run.result["final"],
                "events": events,
            }),
        ),
    ]);
    match routes
        .command(
            "orchestration.run.create",
            payload,
            Some(format!("orchestration-control:{run_id}")),
        )
        .await
    {
        Ok(receipt) if receipt["completed_control_flow"] == true => {}
        Ok(_) => return v4_internal_error(method, "RunServiceError", path, request_id),
        Err(error) => {
            return crate::routes::v4_storage_problem(method, &error, path, request_id, false)
        }
    }
    start_response(method, &run_id, &source, &run.inspection, true, request_id)
}

#[allow(clippy::too_many_arguments)]
async fn start_human_gate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    mut payload: Map<String, Value>,
    source: &str,
    orch_id: &str,
    input: &str,
    created_by: &str,
    gate: HumanGateFlow,
    request_id: &str,
) -> Response<BoxBody> {
    use tofu_contracts::orchestration_human_gate::OPEN_FIELD;

    let Ok(run_id) = random_hex(16) else {
        return v4_internal_error(method, "RunServiceError", path, request_id);
    };
    let now = crate::routes::now_millis() as f64 / 1000.0;
    let Ok(opening) = gate.open(&run_id, input, now) else {
        return runtime_unavailable(method, path, request_id);
    };
    let mut opening_payload = json!({"definition":opening.definition,"events":opening.events});
    if opening.first_edge_branch {
        opening_payload["first_edge_branch"] = json!(true);
    }
    payload.extend([
        ("run_id".into(), json!(run_id)),
        ("orch_id".into(), json!(orch_id)),
        ("name".into(), opening.definition["name"].clone()),
        ("input".into(), json!(input)),
        ("created_by".into(), json!(created_by)),
        (OPEN_FIELD.into(), opening_payload),
    ]);
    match routes
        .command(
            "orchestration.run.create",
            payload,
            Some(format!("orchestration-human-gate:{run_id}")),
        )
        .await
    {
        Ok(receipt) if receipt["paused_human_gate"] == true => start_response(
            method,
            &run_id,
            source,
            &opening.inspection,
            true,
            request_id,
        ),
        Ok(_) => v4_internal_error(method, "RunServiceError", path, request_id),
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_protocol_error" | "database_unsupported"
            ) =>
        {
            runtime_unavailable(method, path, request_id)
        }
        Err(error) => crate::routes::v4_storage_problem(method, &error, path, request_id, false),
    }
}

fn runtime_unavailable(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    crate::routes::v4_problem(
        method,
        StatusCode::NOT_IMPLEMENTED,
        "execution_operation_unsupported",
        "Execution operation unsupported",
        "This orchestration requires the resident graph executor",
        path,
        request_id,
    )
}

pub(super) fn start_response(
    method: &Method,
    run_id: &str,
    source: &str,
    inspection: &Value,
    durable: bool,
    request_id: &str,
) -> Response<BoxBody> {
    let (kind, status) = if durable {
        ("durable", StatusCode::CREATED)
    } else {
        ("ephemeral", StatusCode::OK)
    };
    let mut response = inspection_response_fields(inspection, false);
    response["start"] = project_runtime_start(run_id, kind).expect("nonempty run ID");
    response["definitionSource"] = json!(source);
    v4_json_response(method, status, &response, request_id)
}
