//! Admit an ordinary human reply Attempt with its durable worker job.

use tofu_conversation_sync::command_policy::{
    validate_create_attempt_request, ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
};

use tofu_contracts::document_attachments::submitted_document_ids;
use tofu_contracts::image_attachments::submitted_image_ids;
use tofu_contracts::video_attachments::submitted_video_ids;

use super::turn_references::owned_references;
use super::turn_submit::{
    attended_tenant, coordinator_session_role, coordinator_workspace_matches, meaningful,
    ordinary_config, ordinary_project_chat, protected, valid_reply_quotes, AdmissionError,
};
use super::*;
use crate::routes::projects::{coordinator_turn_scope, project_error_response};
use crate::routes::{raw_json_response, sha256_hex, v4_json_response, v4_problem_with_code};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;

#[allow(clippy::too_many_arguments)]
pub(super) async fn submit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    principal: &AuthContext,
    owner: i64,
    conversation_id: &str,
    turn_id: &str,
    parsed: Map<String, Value>,
    request_started_at_ms: i64,
) -> Response<BoxBody> {
    let bad_request = |message: &str| v4_bad_request(method, message, path, request_id);
    let unsupported = || {
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "This Turn requires its declared execution owner",
            path,
            request_id,
        )
    };
    let unavailable = || AdmissionError::Unavailable.response(method, path, request_id);
    let normalized = match validate_create_attempt_request(&parsed, true, 0) {
        Ok(value) => value,
        Err((_, message)) => return bad_request(&message),
    };
    let Some(operation) = normalized["operation"].as_str() else {
        return bad_request("Invalid operation");
    };
    let regenerate = operation == "regenerate";
    let late_guidance = operation == "answer_guidance";
    if !regenerate && !late_guidance && !parsed.get("resumeAnchor").is_some_and(Value::is_object) {
        return bad_request("Resume requires the advertised resumeAnchor");
    }
    let Some(command) = normalized["commandId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.trim() == *id && id.chars().count() <= 256)
    else {
        return bad_request("Invalid commandId");
    };
    let Some(projection_revision) = parsed
        .get("expectedProjectionRevision")
        .and_then(Value::as_u64)
    else {
        return bad_request("Invalid expectedProjectionRevision");
    };
    let Some(config) = parsed.get("config").and_then(Value::as_object) else {
        return bad_request("config object required");
    };
    let acknowledged = normalized
        .get("discardLaterTurnIds")
        .filter(|ids| !ids.is_null());
    if !regenerate
        && acknowledged
            .and_then(Value::as_array)
            .is_some_and(|ids| !ids.is_empty())
    {
        return bad_request("Resume preserves later Turns");
    }
    let review_revision = config
        .get("discardLaterTurnsReviewRevision")
        .and_then(Value::as_u64);
    if acknowledged
        .and_then(Value::as_array)
        .is_some_and(|ids| !ids.is_empty())
        && review_revision.is_none()
    {
        return bad_request("A reviewed conversation revision is required to discard later Turns");
    }
    let input = match parsed.get("inputUpdate") {
        None | Some(Value::Null) => None,
        Some(Value::Object(input)) if !regenerate => {
            if input.len() != 1
                || !input.get("contextSnapshot").is_some_and(|context| {
                    context.is_null() || context.get("snapshot").is_some_and(Value::is_object)
                })
            {
                return bad_request("Resume accepts only a contextSnapshot refresh");
            }
            let Some(revision) = parsed
                .get("expectedInputProjectionRevision")
                .and_then(Value::as_u64)
            else {
                return bad_request(
                    "expectedInputProjectionRevision is required for a context refresh",
                );
            };
            Some((Value::Object(input.clone()), revision))
        }
        Some(Value::Object(input)) => {
            if input.get("pdfTexts").is_some_and(meaningful) {
                return unsupported();
            }
            let attachments = if let Some(attachments) = input.get("attachments") {
                match submitted_document_ids(attachments) {
                    Ok(ids) => Some(ids),
                    Err(_) => return unsupported(),
                }
            } else {
                None
            };
            let images = if let Some(images) = input.get("images") {
                if !images.is_array() {
                    return bad_request("images must be an array");
                }
                match submitted_image_ids(images) {
                    Ok(ids) => Some(ids),
                    Err(_) => return unsupported(),
                }
            } else {
                None
            };
            let videos = if let Some(videos) = input.get("videos") {
                if !videos.is_array() {
                    return bad_request("videos must be an array");
                }
                match submitted_video_ids(videos) {
                    Ok(ids) => Some(ids),
                    Err(message) => return bad_request(message),
                }
            } else {
                None
            };
            let references = match owned_references(
                routes,
                principal,
                owner,
                conversation_id,
                input.get("convRefs"),
            )
            .await
            {
                Ok(references) => references,
                Err(error) => return error.response(method, path, request_id),
            };
            let empty_input =
                "Edited input must contain text, an attachment or a conversation reference";
            let Some(content) = input.get("content").and_then(Value::as_str) else {
                return bad_request(empty_input);
            };
            if content.trim().is_empty()
                && references.as_ref().is_none_or(Vec::is_empty)
                && attachments.as_ref().is_none_or(Vec::is_empty)
                && images.as_ref().is_none_or(Vec::is_empty)
                && videos.as_ref().is_none_or(Vec::is_empty)
            {
                return bad_request(empty_input);
            }
            let mut projection = Map::from_iter([("content".into(), json!(content))]);
            if let Some(attachments) = attachments {
                projection.insert(
                    "attachments".into(),
                    Value::Array(
                        attachments
                            .into_iter()
                            .map(|id| json!({"kind":"document", "attachmentId":id}))
                            .collect(),
                    ),
                );
            }
            if let Some(images) = images {
                projection.insert(
                    "images".into(),
                    Value::Array(
                        images
                            .into_iter()
                            .map(|id| json!({"kind":"image", "attachmentId":id}))
                            .collect(),
                    ),
                );
            }
            if let Some(videos) = videos {
                projection.insert(
                    "videos".into(),
                    Value::Array(
                        videos
                            .into_iter()
                            .map(|id| json!({"kind":"video", "attachmentId":id}))
                            .collect(),
                    ),
                );
            }
            if let Some(references) = references {
                projection.insert("convRefs".into(), Value::Array(references));
            }
            if let Some(quotes) = input.get("replyQuotes").filter(|quotes| !quotes.is_null()) {
                if !valid_reply_quotes(quotes) {
                    return bad_request("replyQuotes must be an array of strings");
                }
                projection.insert("replyQuotes".into(), quotes.clone());
            }
            if let Some(context) = input.get("contextSnapshot") {
                if !context.is_null() && !context.get("snapshot").is_some_and(Value::is_object) {
                    return bad_request("contextSnapshot must contain a snapshot object");
                }
                projection.insert("contextSnapshot".into(), context.clone());
            }
            let Some(revision) = parsed
                .get("expectedInputProjectionRevision")
                .and_then(Value::as_u64)
            else {
                return bad_request(
                    "expectedInputProjectionRevision is required for an input edit",
                );
            };
            Some((Value::Object(projection), revision))
        }
        Some(_) => return bad_request("inputUpdate must be a projection object"),
    };
    if input.is_none()
        && parsed
            .get("expectedInputProjectionRevision")
            .is_some_and(|value| !value.is_null())
    {
        return bad_request("expectedInputProjectionRevision requires an input edit");
    }
    if parsed.keys().any(|field| {
        !matches!(
            field.as_str(),
            "commandId"
                | "operation"
                | "expectedProjectionRevision"
                | "config"
                | "resumeAnchor"
                | "discardLaterTurnIds"
                | "inputUpdate"
                | "expectedInputProjectionRevision"
                | "humanResponse"
        )
    }) || [
        "externalRuntime",
        "tools",
        "_explicitToolSchemas",
        "providerRoute",
    ]
    .iter()
    .any(|key| config.get(*key).is_some_and(meaningful))
    {
        return unsupported();
    }
    // `autoTranslate` is a presentation preference, not an execution owner:
    // a resume/regenerate reuses the submitted Turn's already-translated
    // input projection, so carrying the conversation's setting must not turn
    // every retry into a 501.
    let tenant = match attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(error) => return error.response(method, path, request_id),
    };
    let document = match load_conversation_meta(routes, owner, conversation_id, false).await {
        Ok(Some(document)) => document,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(metadata) = document.get("metadata").and_then(Value::as_object) else {
        return unavailable();
    };
    let settings = document
        .get("settings")
        .or_else(|| metadata.get("settings"))
        .and_then(Value::as_object);
    if settings
        .and_then(|settings| settings.get("externalRuntime"))
        .is_some_and(meaningful)
    {
        return unsupported();
    }
    let protected_selection = protected(conversation_id, config)
        || protected(conversation_id, metadata)
        || settings.is_some_and(|settings| protected(conversation_id, settings));
    let project_ordinary =
        ordinary_project_chat(conversation_id, &[Some(config), settings, Some(metadata)]);
    let coordinator_required = protected_selection && !project_ordinary;
    let coordinator = if (coordinator_required || project_ordinary)
        && !conversation_id.starts_with("worker-")
        && principal.has_scope("conversations")
    {
        let project = settings
            .and_then(|settings| settings.get("projectPath"))
            .and_then(Value::as_str)
            .filter(|project| !project.is_empty())
            .or_else(|| {
                config
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .filter(|project| !project.is_empty())
            });
        match project {
            None if coordinator_required => return unsupported(),
            None => None,
            Some(project) => {
                match coordinator_turn_scope(routes, owner, project, conversation_id).await {
                    Ok(Some(scope)) => {
                        let Some(canonical) = scope["projectPath"].as_str() else {
                            return unsupported();
                        };
                        if !coordinator_workspace_matches(config, canonical, false)
                            || settings.is_some_and(|settings| {
                                !coordinator_workspace_matches(settings, canonical, true)
                            })
                            || !coordinator_workspace_matches(metadata, canonical, true)
                        {
                            return v4_forbidden(
                                method,
                                "Coordinator request exceeds its bound project scope",
                                path,
                                request_id,
                            );
                        }
                        Some(scope)
                    }
                    Ok(None) if coordinator_required => return unsupported(),
                    Ok(None) => None,
                    Err(error) => return project_error_response(method, path, request_id, error),
                }
            }
        }
    } else if coordinator_required {
        return unsupported();
    } else {
        None
    };
    let Some(conversation_revision) = metadata.get("rev").and_then(Value::as_u64) else {
        return unavailable();
    };
    let mut config = match ordinary_config(
        routes,
        principal,
        owner,
        conversation_id,
        tenant.as_deref(),
        config,
        settings,
        None,
    ) {
        Ok(config) => config,
        Err(error) => return error.response(method, path, request_id),
    };
    config.insert(
        ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.into(),
        json!(request_started_at_ms),
    );
    let relay_destination = tofu_contracts::router_report_notice::ATTEMPT_DESTINATION;
    config.remove(relay_destination);
    if let Some(scope) = coordinator {
        let role = coordinator_session_role(routes, owner, &scope);
        config.insert("sessionRole".into(), json!(role));
        if let Some(destination) =
            crate::routes::router::coordinator_report_destination(routes, owner, &scope).await
        {
            config.insert(relay_destination.into(), json!(destination));
        }
        config.insert(COORDINATOR_REPORT_SCOPE.into(), scope);
    }
    if late_guidance {
        config.insert(
            "_humanGuidanceAnswer".into(),
            json!({"response": normalized["humanResponse"]}),
        );
    }
    let payload = json!({
        "conversation_id":conversation_id, "turn_id":turn_id, "user_id":owner, "command_id":command,
        "expected_conversation_revision":conversation_revision,
        "expected_projection_revision":projection_revision,
        "operation":operation, "dispatch_mode":"conversation_executor",
        "target_actor":regenerate.then_some("assistant"), "target_kind":regenerate.then_some("reply"),
        "resume_anchor":parsed.get("resumeAnchor"),
        "input_update":input.as_ref().map(|(projection, _)| projection),
        "expected_input_projection_revision":input.as_ref().map(|(_, revision)| revision),
        "discard_later_turn_ids":acknowledged, "reviewed_conversation_revision":review_revision,
        "dispatch_principal":config["_conversationExecutionIdentity"]["principal"], "config":config,
    });
    let receipt_id = format!(
        "conversation-{operation}:{}",
        sha256_hex(format!("{conversation_id}\n{turn_id}\n{command}").as_bytes())
    );
    let payload = match payload {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    match routes
        .command("turn.attempt.create", payload, Some(receipt_id))
        .await
    {
        Ok(Value::Object(mut result)) => {
            if result.get("laterTurns").is_some_and(Value::is_object) {
                return raw_json_response(method, StatusCode::CONFLICT, &Value::Object(result));
            }
            let aborted = result.get("aborted") == Some(&Value::Bool(true));
            if aborted {
                result.insert("conversationRevision".into(), json!(conversation_revision));
            } else if !result
                .get("attempt")
                .is_some_and(|attempt| attempt["taskId"].as_str().is_some_and(|id| !id.is_empty()))
            {
                return unavailable();
            }
            result.remove("_needsStart");
            result.insert("conversationId".into(), json!(conversation_id));
            v4_json_response(method, StatusCode::OK, &Value::Object(result), request_id)
        }
        Ok(_) => unavailable(),
        Err(error) if error.code == "database_not_found" => {
            v4_not_found(method, "Turn not found", path, request_id)
        }
        Err(error) if error.http_status() == StatusCode::CONFLICT => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            &error.code,
            "Conversation Turn changed before the Attempt could start",
            path,
            request_id,
        ),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}
