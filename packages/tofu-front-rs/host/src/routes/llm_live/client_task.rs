//! Admit an authenticated headless tool task and expose its durable stream.

use super::*;
use crate::routes::{execution::TaskExecutionFailure, tasks::handle_task_stream, v4_problem};
use tofu_contracts::headless_client_sqlite::{PaidRoute, PAID_CONTEXT};

pub(super) fn accepted(method: &Method, task_id: &str, request_id: &str) -> Response<BoxBody> {
    let loc = format!("/api/v4/tasks/{task_id}");
    let mut response = v4_json_response(
        method,
        StatusCode::ACCEPTED,
        &json!({"task_id": task_id, "status": "running", "location": loc}),
        request_id,
    );
    if let Ok(value) = HeaderValue::from_str(&loc) {
        response.headers_mut().insert(LOCATION, value);
    }
    if let Ok(value) = HeaderValue::from_str(task_id) {
        response.headers_mut().insert(X_TOFU_TASK_ID, value);
    }
    response
}

pub(super) const REPLAY_DIGEST: &str = "_headlessRequestDigest";

pub(super) async fn replay(
    routes: &NativeRoutes,
    ctx: &AuthContext,
    owner: i64,
    task_id: &str,
    digest: &str,
    is_async: bool,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let mut payload = serde_json::Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("include_metadata".to_owned(), Value::Bool(true));
    let result = routes.query("task_results.replay_get", payload).await;
    match result {
        Ok(record) if record.is_null() => None,
        Ok(record)
            if record["task_id"] == task_id
                && record["user_id"] == owner
                && record["conv_id"] == ""
                && record["metadata"][REPLAY_DIGEST] == digest =>
        {
            let mut response =
                task_response(routes, ctx, task_id, is_async, method, path, request_id).await;
            response.headers_mut().insert(
                http::header::HeaderName::from_static("idempotency-replay"),
                HeaderValue::from_static("true"),
            );
            Some(response)
        }
        Ok(_) => Some(super::v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "headless_idempotency_conflict",
            "The Idempotency-Key is already bound to a different request.",
            path,
            request_id,
        )),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
}

async fn task_response(
    routes: &NativeRoutes,
    ctx: &AuthContext,
    task_id: &str,
    is_async: bool,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    if is_async {
        return accepted(method, task_id, request_id);
    }
    let mut response =
        handle_task_stream(routes, method, path, task_id, None, Some(ctx), request_id)
            .await
            .unwrap_or_else(|| {
                v4_internal_error(method, "Task stream unavailable", path, request_id)
            });
    if let Ok(value) = HeaderValue::from_str(task_id) {
        response.headers_mut().insert(X_TOFU_TASK_ID, value);
    }
    response
}

pub(super) enum Provider<'a> {
    Direct(ResolvedProviderTarget),
    ScopedClientTools {
        target: ResolvedProviderTarget,
        billing: Option<Box<PaidRoute>>,
        birth_nonce: Option<String>,
        replay_digest: Option<String>,
        tofudb_tenant: Option<u64>,
    },
    OwnerRoute {
        model: &'a str,
        selection: Value,
    },
}

pub(super) fn owner_route<'a>(
    model: &'a Map<String, Value>,
    routing: Option<&Value>,
    preferred_provider: Option<&str>,
    tenant: &str,
) -> Result<Provider<'a>, &'static str> {
    if routing.is_some_and(|routing| {
        !routing.is_object()
            || routing.get("required_context").is_some()
            || routing.get("price_budget").is_some()
    }) {
        return Err("Headless client tools do not support routing context or price constraints.");
    }
    if model.len() != 2 {
        return Err("Expected creator_id and model_id, or provider_id and offering_id.");
    }
    let field = |key: &str| {
        model
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let selection = match (
        field("creator_id"),
        field("model_id"),
        field("provider_id"),
        field("offering_id"),
    ) {
        (Some(creator), Some(model), None, None) => Provider::OwnerRoute {
            model,
            selection: json!({"tenantId":tenant, "creatorId":creator, "preferredProviderId":preferred_provider}),
        },
        (None, None, Some(provider), Some(offering)) => Provider::OwnerRoute {
            model: offering,
            selection: json!({"tenantId":tenant, "providerId":provider, "offeringId":offering}),
        },
        _ => return Err("Expected creator_id and model_id, or provider_id and offering_id."),
    };
    Ok(selection)
}

pub(super) async fn start(
    routes: &NativeRoutes,
    ctx: &AuthContext,
    owner: i64,
    task_id: &str,
    conversation: Option<&str>,
    mut messages: Vec<Value>,
    system: Option<&str>,
    tools: &Value,
    target: Provider<'_>,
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
    let (model, provider_id, mut provider, route) = match &target {
        Provider::Direct(target) | Provider::ScopedClientTools { target, .. } => (
            target.model_id.as_str(),
            Some(target.provider_id.as_str()),
            json!({
                "baseUrl": target.base_url, "wireModel": target.wire_model, "apiKey": target.api_key,
                "protocol": target.protocol, "extraHeaders": target.extra_headers,
            }),
            Value::Null,
        ),
        Provider::OwnerRoute { model, selection } => (
            *model,
            selection["providerId"].as_str(),
            json!({}),
            selection.clone(),
        ),
    };
    let (mode, paid_route, replay_digest) = match &target {
        Provider::ScopedClientTools {
            billing,
            birth_nonce,
            replay_digest,
            tofudb_tenant,
            ..
        } => (
            Some(TaskJournalMode::ClientTools {
                birth_nonce: birth_nonce.clone(),
                replay_digest: replay_digest.clone(),
                tofudb_tenant: *tofudb_tenant,
            }),
            billing.as_deref(),
            replay_digest.as_deref(),
        ),
        _ => (None, None, None),
    };
    provider["temperature"] = json!(temperature);
    provider["maxTokens"] = json!(paid_route
        .map(|paid| paid.price.output_tokens)
        .or(max_tokens));
    provider["tools"] = tools.clone();
    let mut journal = match persist_task_upsert(
        &routes.store_arc(),
        owner,
        task_id,
        conversation,
        model,
        &messages,
        provider_id,
        mode,
    )
    .await
    {
        Ok(journal) => journal,
        Err(error) => {
            if let Some(digest) = replay_digest.filter(|_| error.code == "database_conflict") {
                if let Some(response) = replay(
                    routes, ctx, owner, task_id, digest, is_async, method, path, request_id,
                )
                .await
                {
                    return response;
                }
            }
            return v4_storage_problem(method, &error, path, request_id, false);
        }
    };

    let mut request = json!({
        "kind": "native-turn", "taskId": task_id, "conversationId": task_id,
        "turnId": task_id, "attemptId": task_id, "model": model,
        "messages": messages, "provider": provider, "headlessRoute": route,
        "checkpoint": journal.checkpoint_receipt(),
    });
    if let Some(paid_route) = paid_route {
        request[PAID_CONTEXT] = json!(paid_route);
    }
    let started =
        crate::spawn_blocking(move || execution.start_headless_client_task(owner, &request))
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

    task_response(routes, ctx, task_id, is_async, method, path, request_id).await
}
