//! Admit an authenticated headless tool task and expose its durable stream.

use super::*;
use crate::routes::{execution::TaskExecutionFailure, tasks::handle_task_stream, v4_problem};

pub(super) fn accepted(method: &Method, task_id: &str, request_id: &str) -> Response<BoxBody> {
    let loc = format!("/api/v4/tasks/{task_id}");
    let mut response = v4_json_response(
        method,
        StatusCode::ACCEPTED,
        &json!({"task_id": task_id, "status": "running", "location": loc}),
        request_id,
    );
    response.headers_mut().insert(
        LOCATION,
        HeaderValue::from_str(&loc).expect("generated path"),
    );
    response.headers_mut().insert(
        X_TOFU_TASK_ID,
        HeaderValue::from_str(task_id).expect("generated task id"),
    );
    response
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn start(
    routes: &NativeRoutes,
    ctx: &AuthContext,
    owner: i64,
    task_id: &str,
    conversation: Option<&str>,
    mut messages: Vec<Value>,
    system: Option<&str>,
    tools: &Value,
    target: ResolvedProviderTarget,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    is_async: bool,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(execution) = routes.task_execution().cloned() else {
        return v4_service_unavailable(
            method,
            "Headless execution is unavailable.",
            path,
            request_id,
        );
    };
    if let Some(system) = system.filter(|_| !messages.iter().any(|row| row["role"] == "system")) {
        messages.insert(0, json!({"role": "system", "content": system}));
    }
    let mut journal = match persist_task_upsert(
        &routes.store_arc(),
        owner,
        task_id,
        conversation,
        &target.model_id,
        &messages,
        Some(&target.provider_id),
    )
    .await
    {
        Ok(journal) => journal,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let request = json!({
        "kind": "native-turn", "taskId": task_id, "conversationId": task_id,
        "turnId": task_id, "attemptId": task_id, "model": target.model_id,
        "messages": messages,
        "provider": {
            "baseUrl": target.base_url, "wireModel": target.wire_model, "apiKey": target.api_key,
            "protocol": target.protocol, "extraHeaders": target.extra_headers,
            "temperature": temperature, "maxTokens": max_tokens, "tools": tools,
        },
        "checkpoint": journal.checkpoint_receipt(),
    });
    let started =
        tokio::task::spawn_blocking(move || execution.start_headless_client_task(owner, &request))
            .await
            .unwrap_or_else(|_| {
                Err(TaskExecutionFailure::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "execution_start_failed",
                    "Execution start failed",
                    "The task launch did not finish.",
                ))
            });
    if let Err(failure) = started {
        if let Err(error) = journal
            .checkpoint("error", json!({"error": failure.detail}))
            .await
        {
            return v4_storage_problem(method, &error, path, request_id, false);
        }
        return v4_problem(
            method,
            failure.status,
            &failure.code,
            &failure.title,
            &failure.detail,
            path,
            request_id,
        );
    }

    if is_async {
        return accepted(method, task_id, request_id);
    }
    let mut response =
        handle_task_stream(routes, method, path, task_id, None, Some(ctx), request_id)
            .await
            .expect("task stream always returns a response");
    response.headers_mut().insert(
        X_TOFU_TASK_ID,
        HeaderValue::from_str(task_id).expect("generated task id"),
    );
    response
}
