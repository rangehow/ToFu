//! Resolve legacy project file commands to the exact managed Turn operation.

use super::super::conversations_ext::{
    apply_managed_file_history, attach_legacy_file_history_resume, replay_managed_file_history,
    ManagedFileHistoryError,
};
use super::*;

const TASK_PREFIX: &str = "conversation-attempt:";

pub(super) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some((principal, owner)) = principal.zip(require_owner_id(principal)) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !principal.has_scope("chat") {
        return v4_forbidden(method, "Missing required scope: chat", path, request_id);
    }
    let operation = path.rsplit('/').next().expect("registered project route");
    let allowed: &[&str] = if operation == "undo" {
        &["convId", "projectPath", "taskId"]
    } else {
        &["projectPath", "taskId"]
    };
    let input = match parse_json_body(body, headers, false, false, Some(allowed)) {
        Ok(value) => value,
        Err(message) => return v4_bad_request(method, &message, path, request_id),
    };
    for field in allowed {
        if input.get(*field).is_some_and(|value| !value.is_string()) {
            return v4_bad_request(
                method,
                "File history selectors must be strings",
                path,
                request_id,
            );
        }
    }
    let selector = |field| {
        input
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let Some(task) = selector("taskId") else {
        if selector("convId").is_some() {
            return file_history_mutation_unsupported(method, path, request_id);
        }
        return v4_bad_request(method, "An exact taskId is required", path, request_id);
    };
    let Some(attempt) = task.strip_prefix(TASK_PREFIX).filter(|id| !id.is_empty()) else {
        return file_history_mutation_unsupported(method, path, request_id);
    };
    let Some((conversation, turn)) =
        (match resolve_turn(routes, owner, task, attempt, selector("convId")).await {
            Ok(target) => target,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        })
    else {
        return v4_not_found(
            method,
            "Owned file history task not found",
            path,
            request_id,
        );
    };
    let block = &turn["projection"]["fileChanges"];
    if let Some(project) = selector("projectPath") {
        let matches = block["files"].as_array().is_some_and(|files| {
            !files.is_empty() && files.iter().all(|file| file["rootPath"] == project)
        });
        if !matches {
            return v4_not_found(
                method,
                "Owned task file history does not match this project",
                path,
                request_id,
            );
        }
    }
    let selected = if matches!(block["state"].as_str(), Some("undoing" | "redoing"))
        && block["effect"]["resumeRequest"].is_null()
    {
        // The recovered request selects the command. Applying it still compares
        // the exact persisted Turn block with the private reservation.
        let mut with_resume = turn.clone();
        attach_legacy_file_history_resume(
            routes,
            principal,
            owner,
            &conversation,
            &mut with_resume,
        )
        .await;
        select_command(&with_resume, operation)
    } else {
        select_command(&turn, operation)
    };
    let command = match selected {
        Ok(Some(command)) => command,
        Ok(None) => return file_history_mutation_unsupported(method, path, request_id),
        Err(error) => return error.into_problem(method, path, request_id),
    };
    let Some(turn_id) = turn["turnId"].as_str() else {
        return v4_internal_error(
            method,
            "Owned Turn identity is unavailable",
            path,
            request_id,
        );
    };
    let result = match command {
        Command::Apply { id, revision } => {
            apply_managed_file_history(
                routes,
                principal,
                owner,
                &conversation,
                turn_id,
                &turn,
                operation,
                &id,
                revision,
            )
            .await
        }
        Command::Replay => {
            replay_managed_file_history(
                routes,
                principal,
                owner,
                &conversation,
                turn_id,
                &turn,
                operation,
            )
            .await
        }
    };
    match result {
        Ok(Some(result)) => {
            let Some(effect) = result["effect"].as_object() else {
                return v4_internal_error(
                    method,
                    "File history receipt is unavailable",
                    path,
                    request_id,
                );
            };
            let mut data = effect.clone();
            data.insert("taskId".into(), json!(task));
            data.insert(
                "conversationRevision".into(),
                result["conversationRevision"].clone(),
            );
            data.insert(
                "idempotentReplay".into(),
                result["idempotentReplay"].clone(),
            );
            v4_json_response(method, StatusCode::OK, &Value::Object(data), request_id)
        }
        Ok(None) => file_history_mutation_unsupported(method, path, request_id),
        Err(error) => error.into_problem(method, path, request_id),
    }
}

async fn resolve_turn(
    routes: &NativeRoutes,
    owner: i64,
    task: &str,
    attempt: &str,
    expected_conversation: Option<&str>,
) -> Result<Option<(String, Value)>, super::super::RouteStorageError> {
    let source = routes
        .query(
            "turn.attempt.get",
            Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("attempt_id".into(), json!(attempt)),
            ]),
        )
        .await?;
    let (Some(conversation), Some(turn_id)) =
        (source["conversationId"].as_str(), source["turnId"].as_str())
    else {
        return Ok(None);
    };
    if source["taskId"] != task
        || source["attemptId"] != attempt
        || expected_conversation.is_some_and(|expected| expected != conversation)
    {
        return Ok(None);
    }
    let turn = routes
        .query(
            "turn.get",
            Map::from_iter([
                ("user_id".into(), json!(owner)),
                ("conversation_id".into(), json!(conversation)),
                ("turn_id".into(), json!(turn_id)),
            ]),
        )
        .await?;
    Ok((turn["turnId"] == turn_id
        && turn["conversationId"] == conversation
        && turn["currentAttemptId"] == attempt
        && turn["projection"]["fileChanges"]["taskId"] == task)
        .then(|| (conversation.to_owned(), turn)))
}

enum Command {
    Apply { id: String, revision: u64 },
    Replay,
}

fn select_command(
    turn: &Value,
    operation: &str,
) -> Result<Option<Command>, ManagedFileHistoryError> {
    let block = &turn["projection"]["fileChanges"];
    let Some(revision) = turn["projectionRevision"].as_u64() else {
        return Ok(None);
    };
    let (starting, pending, complete) = if operation == "undo" {
        ("applied", "undoing", "undone")
    } else {
        ("undone", "redoing", "applied")
    };
    let state = block["state"].as_str().unwrap_or("applied");
    if state == starting {
        return Ok(Some(Command::Apply {
            id: format!("project-file-{operation}:{revision}"),
            revision,
        }));
    }
    if state == pending {
        let request = &block["effect"]["resumeRequest"];
        return request["commandId"]
            .as_str()
            .zip(request["expectedProjectionRevision"].as_u64())
            .filter(|(command, revision)| {
                block["commandId"] == *command
                    && revision.checked_add(1) == turn["projectionRevision"].as_u64()
            })
            .map(|(command, revision)| {
                Some(Command::Apply {
                    id: command.to_owned(),
                    revision,
                })
            })
            .ok_or(ManagedFileHistoryError::Changed);
    }
    if state == complete && block["commandId"].as_str().is_some_and(|id| !id.is_empty()) {
        return Ok(Some(Command::Replay));
    }
    Err(ManagedFileHistoryError::Changed)
}
