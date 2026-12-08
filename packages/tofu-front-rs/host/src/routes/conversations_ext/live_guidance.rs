//! Authenticated answer to the current ask_human gate. The resident owns its write and wake.
use tofu_contracts::coordinator_report;
use tofu_contracts::live_guidance::managed_source;
use tofu_conversation_sync::command_policy::validate_create_attempt_request;

use super::turn_submit::{attended_tenant, AdmissionError};
use super::*;
use crate::routes::execution::{
    LiveGuidanceCommand, LiveGuidanceTarget, MAX_HUMAN_GATE_REQUEST_ID_LENGTH,
    MAX_HUMAN_GATE_RESPONSE_LENGTH,
};
use crate::routes::{v4_json_response, v4_problem};

#[allow(clippy::too_many_arguments)]
pub(super) async fn answer(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    principal: &AuthContext,
    owner: i64,
    conversation_id: &str,
    turn_id: &str,
    parsed: Map<String, Value>,
) -> Response<BoxBody> {
    let bad_request = |message: &str| v4_bad_request(method, message, path, request_id);
    let missing = || {
        v4_not_found(
            method,
            "Guidance request not found or expired",
            path,
            request_id,
        )
    };
    let stale = || {
        v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "turn_projection_stale",
            "The live guidance projection changed.",
            path,
            request_id,
        )
    };
    let answered = || {
        v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "database_conflict",
            "Guidance was already answered.",
            path,
            request_id,
        )
    };
    let unavailable = || AdmissionError::Unavailable.response(method, path, request_id);
    let normalized =
        match validate_create_attempt_request(&parsed, true, MAX_HUMAN_GATE_RESPONSE_LENGTH) {
            Ok(value) => value,
            Err((_, detail)) => return bad_request(&detail),
        };
    if normalized["mode"] != "live_guidance"
        || normalized["humanResponseValid"] != true
        || !parsed.get("config").is_some_and(Value::is_object)
        || parsed.keys().any(|key| {
            !matches!(
                key.as_str(),
                "commandId"
                    | "operation"
                    | "expectedProjectionRevision"
                    | "config"
                    | "guidanceId"
                    | "humanResponse"
            )
        })
    {
        return bad_request("Invalid live guidance answer");
    }
    let Some(guidance_id) = normalized["guidanceId"].as_str().filter(|value| {
        !value.is_empty()
            && value.trim() == *value
            && value.chars().count() <= MAX_HUMAN_GATE_REQUEST_ID_LENGTH
    }) else {
        return bad_request("Invalid guidanceId");
    };
    let Some(expected_revision) = parsed["expectedProjectionRevision"].as_u64() else {
        return bad_request("Invalid expectedProjectionRevision");
    };
    let Some(response) = normalized["humanResponse"].as_str() else {
        return bad_request("Invalid live guidance answer");
    };
    let Some(command_id) = normalized["commandId"].as_str() else {
        return bad_request("Invalid commandId");
    };
    if parsed["config"]
        .get(coordinator_report::ATTEMPT_SCOPE)
        .is_some()
    {
        return v4_forbidden(
            method,
            "Coordinator scope is assigned by the server",
            path,
            request_id,
        );
    }
    let tenant = match attended_tenant(routes, principal, owner) {
        Ok(Some(tenant)) => match tenant.parse::<u64>().ok().filter(|id| *id > 0) {
            Some(tenant) => Some(tenant),
            None => return unavailable(),
        },
        Ok(None) => None,
        Err(error) => return error.response(method, path, request_id),
    };
    let turn_query = match json!({"conversation_id":conversation_id,"turn_id":turn_id,"user_id":owner})
    {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let turn = match routes.query("turn.get", turn_query.clone()).await {
        Ok(turn) if turn["conversationId"] == conversation_id && turn["turnId"] == turn_id => turn,
        Ok(_) => return missing(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(attempt_id) = turn["currentAttemptId"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return missing();
    };
    let Some(question) = guidance_round(&turn, guidance_id) else {
        return missing();
    };
    let command = LiveGuidanceCommand {
        target: LiveGuidanceTarget {
            tenant_id: tenant,
            conversation_id: conversation_id.to_owned(),
            turn_id: turn_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
        },
        command_id: command_id.to_owned(),
        expected_projection_revision: expected_revision,
    };
    if !command.is_valid() {
        return bad_request("Invalid live guidance command scope");
    }
    let replay = accepted_command(&turn, guidance_id, response, &command);
    if !replay {
        if question
            .get("guidanceAnswerCommandId")
            .is_some_and(Value::is_string)
        {
            return answered();
        }
        if turn["projectionRevision"] != expected_revision {
            return stale();
        }
        if turn["status"] != "running" || question["status"] != "awaiting_human" {
            return missing();
        }
    }

    let attempt_query = match json!({"attempt_id":attempt_id,"user_id":owner,"include_execution_config":tenant.is_none()})
    {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let mut attempt = match routes.query("turn.attempt.get", attempt_query).await {
        Ok(attempt)
            if attempt["conversationId"] == conversation_id
                && attempt["turnId"] == turn_id
                && attempt["attemptId"] == attempt_id
                && attempt["taskId"] == format!("conversation-attempt:{attempt_id}") =>
        {
            attempt
        }
        Ok(_) => return missing(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if tenant.is_none() {
        let private_config = attempt
            .as_object_mut()
            .and_then(|attempt| attempt.remove("config"));
        let Some(config) = private_config.as_ref().and_then(Value::as_object) else {
            return unavailable();
        };
        let Ok(owner_id) = u64::try_from(owner) else {
            return missing();
        };
        if let Some(saved) = config.get(coordinator_report::ATTEMPT_SCOPE) {
            let scope =
                serde_json::from_value::<coordinator_report::ReportScope>(saved.clone()).ok();
            if !scope.is_some_and(|scope| {
                scope.owner == owner_id && scope.coordinator_id == conversation_id
            }) {
                return missing();
            }
        } else {
            #[cfg(unix)]
            {
                let verified_managed = managed_source(config, owner_id, conversation_id)
                    && super::turn_submit::verify_managed_owner_workspace(
                        routes,
                        principal,
                        config,
                        owner_id,
                        conversation_id,
                    )
                    .is_some();
                let verified_personal_project = routes.store.bound_sqlite_owner().is_none()
                    && config
                        .get("_conversationExecutionIdentity")
                        .and_then(|id| id.get("principal"))
                        .and_then(|p| p.get("owner_user_id").or_else(|| p.get("user_id")))
                        .and_then(Value::as_u64)
                        == Some(owner_id);
                if !verified_managed && !verified_personal_project {
                    return unavailable();
                }
            }
            #[cfg(not(unix))]
            return unavailable();
        }
    }

    let (receipt, latest_turn) = if replay {
        let Some(revision) = replay_revision(routes, owner, conversation_id).await else {
            return unavailable();
        };
        (
            json!({"conversationRevision":revision,"idempotentReplay":true}),
            Some(turn),
        )
    } else {
        let Some(execution) = routes.task_execution().cloned() else {
            return unavailable();
        };
        let (bound, guidance, reply) =
            (command.clone(), guidance_id.to_owned(), response.to_owned());
        let result = tokio::task::spawn_blocking(move || {
            execution.answer_attended_guidance(owner, &guidance, &reply, &bound)
        })
        .await;
        let latest = routes
            .query("turn.get", turn_query.clone())
            .await
            .ok()
            .filter(|turn| turn["currentAttemptId"] == attempt_id);
        match result {
            Ok(Ok(receipt)) if receipt["conversationRevision"].is_u64() => (receipt, latest),
            other => {
                if let Some(turn) =
                    latest.filter(|turn| accepted_command(turn, guidance_id, response, &command))
                {
                    let Some(revision) = replay_revision(routes, owner, conversation_id).await
                    else {
                        return unavailable();
                    };
                    (
                        json!({"conversationRevision":revision,"idempotentReplay":true}),
                        Some(turn),
                    )
                } else {
                    return match other {
                        Ok(Err(error)) => v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        ),
                        _ => unavailable(),
                    };
                }
            }
        }
    };
    let cursor = attempt["lastEventSeq"].as_u64().unwrap_or(0);
    let mut result = json!({"ok":true,"conversationId":conversation_id,
        "conversationRevision":receipt["conversationRevision"],"idempotentReplay":receipt["idempotentReplay"],
        "attempt":attempt,"streamCursor":cursor});
    if let Some(turn) = latest_turn {
        result["turn"] = turn;
    }
    v4_json_response(method, StatusCode::OK, &result, request_id)
}

fn guidance_round<'a>(turn: &'a Value, guidance_id: &str) -> Option<&'a Value> {
    let mut rounds = turn["projection"]["toolRounds"]
        .as_array()?
        .iter()
        .filter(|round| round["guidanceId"] == guidance_id);
    let round = rounds.next()?;
    (round["toolName"] == "ask_human" && rounds.next().is_none()).then_some(round)
}

fn accepted_command(
    turn: &Value,
    guidance_id: &str,
    response: &str,
    command: &LiveGuidanceCommand,
) -> bool {
    guidance_round(turn, guidance_id).is_some_and(|round| {
        round["guidanceAnswerCommandId"] == command.command_id
            && round["guidanceAnswerAttemptId"] == command.target.attempt_id
            && round["guidanceResponse"] == response
    })
}

async fn replay_revision(routes: &NativeRoutes, owner: i64, conversation_id: &str) -> Option<u64> {
    load_conversation_meta(routes, owner, conversation_id, false)
        .await
        .ok()
        .flatten()?["metadata"]["rev"]
        .as_u64()
}
