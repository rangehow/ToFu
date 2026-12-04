//! Read-only HTTP admission for the resource panel mounted on an owned Turn.

use http::{header, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use crate::{auth::AuthContext, BoxBody};

use super::{json_bytes_response, mcp, parse_query_pairs, require_owner_id, NativeRoutes};

struct Scope {
    conversation: String,
    turn: String,
}

impl Scope {
    fn parse(query: Option<&str>, list: bool) -> Option<Self> {
        let mut values = std::collections::HashMap::new();
        for (key, value) in parse_query_pairs(query) {
            let valid = match key.as_str() {
                "conversationId" | "queue" => value.chars().count() <= 256,
                // The storage Turn key is bounded to 128 characters.
                "turnId" => value.chars().count() <= 128,
                "provider" => valid_name(&value, 64, false),
                "connection" => valid_name(&value, 128, true),
                _ => false,
            };
            if !valid
                || value.is_empty()
                || value.chars().any(char::is_control)
                || values.insert(key, value).is_some()
            {
                return None;
            }
        }
        let conversation = values.remove("conversationId")?;
        let turn = values.remove("turnId")?;
        if (list && !values.is_empty())
            || (!list
                && (!values.contains_key("provider")
                    || (values.contains_key("queue") && !values.contains_key("connection"))))
        {
            return None;
        }
        Some(Self { conversation, turn })
    }
}

fn valid_name(value: &str, max: usize, allow_dot: bool) -> bool {
    value.len() <= max
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-')
                || (allow_dot && byte == b'.')
        })
}

fn reply(method: &Method, status: StatusCode, value: Value) -> Response<BoxBody> {
    json_bytes_response(
        method,
        status,
        value.to_string().into_bytes(),
        Some("private, no-store"),
        &[(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        )],
    )
}

fn error(method: &Method, status: StatusCode, kind: &str) -> Response<BoxBody> {
    reply(method, status, json!({ "ok": false, "error": kind }))
}

async fn owned_record(
    routes: &NativeRoutes,
    op: &'static str,
    fields: Value,
) -> Result<Map<String, Value>, StatusCode> {
    match routes
        .query(op, fields.as_object().cloned().unwrap_or_default())
        .await
    {
        Ok(Value::Object(record)) => Ok(record),
        Ok(_) => Err(StatusCode::NOT_FOUND),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            Err(StatusCode::NOT_FOUND)
        }
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn authorize_scope(
    routes: &NativeRoutes,
    scope: &Scope,
    owner: i64,
) -> Result<(), StatusCode> {
    let turn = owned_record(
        routes,
        "turn.get",
        json!({
            "user_id": owner, "conversation_id": scope.conversation, "turn_id": scope.turn,
            "include_projection": false,
        }),
    )
    .await?;
    if turn.get("conversationId").and_then(Value::as_str) != Some(scope.conversation.as_str())
        || turn.get("turnId").and_then(Value::as_str) != Some(scope.turn.as_str())
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let attempt_id = turn
        .get("currentAttemptId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or(StatusCode::NOT_FOUND)?;
    let attempt = owned_record(
        routes,
        "turn.attempt.get",
        json!({
            "user_id": owner, "attempt_id": attempt_id, "include_execution_config": false,
        }),
    )
    .await?;
    if attempt.get("conversationId").and_then(Value::as_str) != Some(scope.conversation.as_str())
        || attempt.get("turnId").and_then(Value::as_str) != Some(scope.turn.as_str())
        || attempt.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
    {
        return Err(StatusCode::NOT_FOUND);
    }
    owned_record(
        routes,
        "conversation.get",
        json!({
            "user_id": owner, "conv_id": scope.conversation, "include_messages": false,
        }),
    )
    .await?;
    Ok(())
}

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
) -> Response<BoxBody> {
    let unavailable = || {
        error(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "resource_unavailable",
        )
    };
    let Some(owner) = require_owner_id(principal) else {
        return error(method, StatusCode::UNAUTHORIZED, "authentication_required");
    };
    let list = path == "/api/response-surfaces/providers";
    let Some(scope) = Scope::parse(query, list) else {
        return error(method, StatusCode::BAD_REQUEST, "invalid_surface_query");
    };
    match authorize_scope(routes, &scope, owner).await {
        Ok(()) => {}
        Err(StatusCode::NOT_FOUND) => return error(method, StatusCode::NOT_FOUND, "not_found"),
        Err(_) => return unavailable(),
    }
    // An enabled but uninspected MCP server may advertise a resource provider.
    // The HTTP host has no live resource-catalog binding for it yet.
    if list
        && !routes.has_recent_mcp_activity()
        && mcp::load_config(routes, owner)
            .is_some_and(|config| !mcp::has_any_enabled_server(&config))
    {
        return reply(method, StatusCode::OK, json!({ "providers": [] }));
    }
    unavailable()
}
