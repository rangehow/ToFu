//! Admit owned Turn file commands and replay retained receipts.
use super::*;
use crate::routes::conversations::prepare_public_point_turn;
use crate::routes::project_workspace::file_history_mutation_unsupported;
use tofu_conversation_sync::command_policy::plan_file_changes_command;

#[allow(clippy::too_many_arguments)]
pub(super) async fn mutate_or_replay(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
    conversation: &str,
    turn_id: &str,
    operation: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    let bad_request = |message| v4_bad_request(method, message, path, request_id);
    let request = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["commandId", "expectedProjectionRevision"]),
    ) {
        Ok(request) => request,
        Err(error) => return bad_request(&error),
    };
    if request
        .get("commandId")
        .and_then(Value::as_str)
        .is_none_or(|command| command.is_empty() || command.chars().count() > 256)
    {
        return bad_request("commandId must contain 1 to 256 characters");
    }
    let Some(revision) = request
        .get("expectedProjectionRevision")
        .and_then(Value::as_u64)
    else {
        return bad_request("expectedProjectionRevision must be a non-negative integer");
    };

    let document = match load_conversation_meta(routes, owner, conversation, false).await {
        Ok(Some(document)) => document,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut turn = match routes
        .query(
            "turn.get",
            Map::from_iter([
                ("conversation_id".to_owned(), json!(conversation)),
                ("user_id".to_owned(), json!(owner)),
                ("turn_id".to_owned(), json!(turn_id)),
            ]),
        )
        .await
    {
        Ok(turn) if turn.is_object() => turn,
        Ok(_) => return v4_not_found(method, "Turn not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    #[cfg(unix)]
    if matches!(operation, "undo" | "redo") {
        use super::managed_undo::{apply, UndoError};
        if let Some(principal) = principal {
            match apply(
                routes,
                principal,
                owner,
                conversation,
                turn_id,
                &turn,
                operation,
                request["commandId"].as_str().unwrap(),
                revision,
            )
            .await
            {
                Ok(Some(response)) => return raw_v3_ok(method, &response),
                Ok(None) => {}
                Err(UndoError::Storage(error)) => {
                    return v4_storage_problem(method, &error, path, request_id, false);
                }
                Err(UndoError::Stale) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::CONFLICT,
                        "stale_projection",
                        "The Turn projection revision has changed",
                        path,
                        request_id,
                    );
                }
                Err(UndoError::Changed) => {
                    return v4_problem_with_code(
                        method,
                        StatusCode::CONFLICT,
                        "file_history_image_changed",
                        "The current file or retained write evidence has changed",
                        path,
                        request_id,
                    );
                }
                Err(UndoError::Journal(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    return v4_problem_with_code(
                        method,
                        StatusCode::CONFLICT,
                        "file_history_busy",
                        "A project file operation is still running",
                        path,
                        request_id,
                    );
                }
                Err(UndoError::Journal(error)) => {
                    eprintln!(
                        "Managed file history reconciliation failed: {:?}",
                        error.kind()
                    );
                    return v4_problem_with_code(
                        method,
                        StatusCode::CONFLICT,
                        "file_history_reconciliation_required",
                        "The retained undo could not be reconciled",
                        path,
                        request_id,
                    );
                }
            }
        }
    }
    let decision = plan_file_changes_command(operation, &request, turn.as_object().unwrap(), None);
    if decision["ok"] != true {
        return bad_request(
            decision["message"]
                .as_str()
                .unwrap_or("Invalid file history command"),
        );
    }
    let plan = &decision["plan"];
    if plan["action"] == "idempotent_replay" {
        let Some(revision) = document
            .get("metadata")
            .and_then(|meta| meta["rev"].as_u64())
        else {
            return v4_internal_error(
                method,
                "Conversation revision is unavailable",
                path,
                request_id,
            );
        };
        if !prepare_public_point_turn(&mut turn) {
            return v4_internal_error(
                method,
                "Turn receipt projection is unavailable",
                path,
                request_id,
            );
        }
        let mut response = json!({
            "turn":turn,"conversationRevision":revision,"idempotentReplay":true
        });
        if plan["effect"]
            .as_object()
            .is_some_and(|effect| !effect.is_empty())
        {
            response["effect"] = plan["effect"].clone();
        }
        return raw_v3_ok(method, &response);
    }
    if plan["needsPendingWrite"] == true && turn["projectionRevision"].as_u64() != Some(revision) {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "stale_projection",
            "The Turn projection revision has changed",
            path,
            request_id,
        );
    }
    if plan["blockTaskId"].as_str().is_none_or(str::is_empty) {
        let Some(attempt_id) = decision["currentAttemptId"]
            .as_str()
            .filter(|id| !id.is_empty())
        else {
            return bad_request("Turn has no executor task identity");
        };
        match routes
            .query(
                "turn.attempt.get",
                Map::from_iter([
                    ("attempt_id".to_owned(), json!(attempt_id)),
                    ("user_id".to_owned(), json!(owner)),
                    ("include_execution_config".to_owned(), json!(false)),
                ]),
            )
            .await
        {
            Ok(attempt)
                if attempt["conversationId"] == conversation
                    && attempt["turnId"] == turn_id
                    && attempt["taskId"].as_str().is_some_and(|id| !id.is_empty()) => {}
            Ok(_) => return bad_request("Turn has no executor task identity"),
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    }
    file_history_mutation_unsupported(method, path, request_id)
}
