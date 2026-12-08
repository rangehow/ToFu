//! Request a scheduled agent's durable Turn without running its readiness poll.

use super::*;

pub(super) async fn deliver(
    routes: &NativeRoutes,
    task: &Map<String, Value>,
    owner: i64,
    task_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(target) = task
        .get("target_conv_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "scheduled_target_unavailable",
            "The scheduled task has no target conversation",
            path,
            request_id,
        );
    };
    let metadata = match routes
        .query(
            "conversation.get",
            Map::from_iter([
                ("conv_id".into(), json!(target)),
                ("user_id".into(), json!(owner)),
                ("derive_messages".into(), json!(false)),
            ]),
        )
        .await
    {
        Ok(value) => value.get("metadata").cloned(),
        Err(error) if error.code == "database_not_found" => None,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(revision) = metadata.as_ref().and_then(|value| value["rev"].as_u64()) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "scheduled_target_unavailable",
            "The target conversation is unavailable",
            path,
            request_id,
        );
    };
    if let Some(refusal) =
        super::project_follow_up_refusal(routes, owner, metadata.as_ref(), method, path, request_id)
            .await
    {
        return refusal;
    }
    let tools_config = task.get("tools_config").cloned().unwrap_or(Value::Null);
    let tools = tools_config
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let config = super::scheduled_config(
        routes,
        tools.as_ref().unwrap_or(&tools_config),
        metadata.as_ref().and_then(|value| value.get("settings")),
    );
    let delivery_id = match random_hex(16) {
        Ok(nonce) => format!("proactive:manual:{nonce}"),
        Err(_) => {
            return v4_internal_error(
                method,
                "Cannot assign scheduled delivery request",
                path,
                request_id,
            )
        }
    };
    let command = Map::from_iter([
        ("task_id".into(), json!(task_id)),
        ("user_id".into(), json!(owner)),
        (
            "manual_delivery".into(),
            json!({
                "target":target,"tools_config":tools_config,"config":config,
                "command_id":delivery_id,"now":local_iso_now(),"expected_revision":revision,
            }),
        ),
    ]);
    match routes
        .command("scheduler.task.update", command, Some(delivery_id))
        .await
    {
        Ok(value) => match value["outcome"].as_str() {
            Some("started")
                if value["execution_task_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()) =>
            {
                v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"execution_task_id":value["execution_task_id"]}),
                    request_id,
                )
            }
            Some("missing") => v4_not_found(method, "Task not found", path, request_id),
            Some("not_agent") => v4_bad_request(method, "Not an agent task", path, request_id),
            Some("invalid_task") => {
                v4_bad_request(method, "The task has no instruction", path, request_id)
            }
            Some("busy") => delivery_conflict(method, path, request_id),
            Some("changed") => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "scheduled_task_changed",
                "The scheduled task changed during delivery",
                path,
                request_id,
            ),
            Some("target_missing") => v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "scheduled_target_unavailable",
                "The target conversation is unavailable",
                path,
                request_id,
            ),
            Some("model_missing") => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The scheduled task has no model configuration",
                path,
                request_id,
            ),
            _ => v4_internal_error(
                method,
                "Storage did not confirm scheduled delivery",
                path,
                request_id,
            ),
        },
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_in_progress" | "turn_lane_advanced" | "database_conflict"
            ) =>
        {
            delivery_conflict(method, path, request_id)
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

fn delivery_conflict(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "scheduled_delivery_busy",
        "The task or target conversation cannot accept a new Turn right now",
        path,
        request_id,
    )
}
