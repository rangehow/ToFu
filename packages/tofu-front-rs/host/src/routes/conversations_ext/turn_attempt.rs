//! Admit an ordinary human reply Attempt with its durable worker job.

use tofu_conversation_sync::command_policy::{
    validate_create_attempt_request, ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
};

use tofu_contracts::document_attachments::submitted_document_ids;
use tofu_contracts::image_attachments::submitted_image_ids;
use tofu_contracts::video_attachments::submitted_video_ids;

use super::turn_references::owned_references;
use super::turn_submit::{
    attended_tenant, authorize_external_runtime_selection, coordinator_session_role,
    coordinator_workspace_matches_for_role, external_runtime_display_name,
    is_supported_external_runtime_selection, meaningful, ordinary_project_chat,
    protected_except_plan, resolve_explicit_external_runtime, resolve_local_cli_external_pair,
    valid_reply_quotes, AdmissionError, ExternalTurnSelection, LocalCliAutoPolicy,
};
use super::*;
use crate::routes::projects::{coordinator_turn_scope, project_error_response};
use crate::routes::{raw_json_response, sha256_hex, v4_json_response, v4_problem_with_code};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;

fn resume_anchor_is_empty(parsed: &Map<String, Value>) -> bool {
    parsed
        .get("resumeAnchor")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
}

fn is_unproduced_recoverable_reply(turn: &Value) -> bool {
    if !matches!(
        turn.get("status").and_then(Value::as_str),
        Some("interrupted" | "failed")
    ) || turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || turn.get("kind").and_then(Value::as_str) != Some("reply")
    {
        return false;
    }
    let projection = turn.get("projection").and_then(Value::as_object);
    let usage_rounds = |usage: Option<&Value>| {
        usage
            .and_then(|u| u.get("rounds"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let usage_tokens = |usage: Option<&Value>| {
        usage
            .and_then(|u| u.get("totalTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let settlement_usage = turn.get("settlement").and_then(|s| s.get("usage"));
    let projection_usage = projection.and_then(|p| p.get("usage"));
    projection.is_none_or(|p| {
        p.get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            && p.get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            && p.get("toolRounds")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
    }) && usage_rounds(settlement_usage) == 0
        && usage_rounds(projection_usage) == 0
        && usage_tokens(settlement_usage) == 0
        && usage_tokens(projection_usage) == 0
}

async fn load_turn_for_resume_check(
    routes: &NativeRoutes,
    owner: i64,
    conversation_id: &str,
    turn_id: &str,
) -> Option<Value> {
    let mut payload = Map::new();
    payload.insert("conversation_id".into(), json!(conversation_id));
    payload.insert("turn_id".into(), json!(turn_id));
    payload.insert("user_id".into(), json!(owner));
    routes.query("turn.get", payload).await.ok()
}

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
    let unsupported_msg = |message: &str| {
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            message,
            path,
            request_id,
        )
    };
    let unsupported = || unsupported_msg("This Turn requires its declared execution owner");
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
    }) || config.get("_explicitToolSchemas").is_some_and(meaningful)
        || config
            .get("externalRuntime")
            .filter(|v| meaningful(v))
            .is_some_and(|v| !is_supported_external_runtime_selection(v))
    {
        return unsupported();
    }
    // `autoTranslate` is a presentation preference, not an execution owner:
    // a resume/regenerate reuses the submitted Turn's already-translated
    // input projection, so carrying the conversation's setting must not turn
    // every retry into a 501. Browser-supplied `tools` and `providerRoute`
    // are likewise not execution authority: `ordinary_config` rebuilds the
    // attempt config from the server-owned whitelist, matching `turn_submit`.
    let tenant = match attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(error) => return error.response(method, path, request_id),
    };
    let principal_tenant =
        crate::licensing::crypto::normalize_tenant(principal.tenant_id.as_deref());
    let (meta_res, prefetched_routing) = if principal_tenant.is_none() {
        let (meta_res, routing_res) = tokio::join!(
            load_conversation_meta(routes, owner, conversation_id, false),
            routes.query(
                "model_routing.get",
                super::super::model_routing::model_routing_boundary(owner, ""),
            ),
        );
        (meta_res, Some(routing_res))
    } else {
        (
            load_conversation_meta(routes, owner, conversation_id, false).await,
            None,
        )
    };
    let document = match meta_res {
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
    let protected_selection = [Some(config), settings, Some(metadata)]
        .into_iter()
        .flatten()
        .any(|source| protected_except_plan(conversation_id, source));
    let project_ordinary =
        ordinary_project_chat(conversation_id, &[Some(config), settings, Some(metadata)]);
    let coordinator_required = protected_selection && !project_ordinary;
    let has_input_images = input.as_ref().is_some_and(|(projection, _)| {
        projection
            .get("images")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    let has_input_videos = input.as_ref().is_some_and(|(projection, _)| {
        projection
            .get("videos")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    let has_input_attachments = input.as_ref().is_some_and(|(projection, _)| {
        projection
            .get("attachments")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    let has_input_non_image_media = has_input_videos || has_input_attachments;
    let has_input_media = has_input_images || has_input_non_image_media;
    let can_promote_unproduced = !regenerate
        && !late_guidance
        && resume_anchor_is_empty(&parsed)
        && load_turn_for_resume_check(routes, owner, conversation_id, turn_id)
            .await
            .is_some_and(|turn| is_unproduced_recoverable_reply(&turn));
    let mid_turn_resume = !regenerate && (late_guidance || !can_promote_unproduced);
    let explicit_external = resolve_explicit_external_runtime(config, None, settings);
    let resolved_external_pair = match resolve_local_cli_external_pair(
        routes,
        method,
        path,
        request_id,
        principal,
        owner,
        principal_tenant,
        config,
        None,
        settings,
        explicit_external,
        LocalCliAutoPolicy {
            plan_mode: false,
            has_media: has_input_media,
            has_images: has_input_images,
            has_videos: has_input_videos,
            has_non_image_media: has_input_non_image_media,
            mid_turn_resume,
        },
        coordinator_required,
        prefetched_routing.as_ref(),
    )
    .await
    {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let external_selection: Option<ExternalTurnSelection> =
        if let Some(resolved) = resolved_external_pair {
            let sources: Vec<&Map<String, Value>> = [Some(config), settings, Some(metadata)]
                .into_iter()
                .flatten()
                .collect();
            match authorize_external_runtime_selection(
                routes,
                method,
                path,
                request_id,
                principal,
                owner,
                principal_tenant,
                &resolved.selection,
                resolved.wire_model,
                coordinator_required,
                false,
                false,
                has_input_images,
                has_input_non_image_media,
                &sources,
                prefetched_routing,
                true,
            )
            .await
            {
                Ok(selection) => Some(selection),
                Err(_) if !resolved.explicit && resolved.has_configured_native_route => None,
                Err(response) => return response,
            }
        } else {
            None
        };
    let mut effective_regenerate = regenerate;
    if let Some(ref ext) = external_selection {
        let vendor = external_runtime_display_name(ext.action, &ext.selection);
        if !regenerate {
            if late_guidance {
                return unsupported_msg(&format!(
                    "{vendor} cannot answer a native guidance checkpoint; switch to a native model to continue"
                ));
            }
            if can_promote_unproduced {
                effective_regenerate = true;
            } else {
                return unsupported_msg(&format!(
                    "{vendor} cannot resume from a mid-turn checkpoint; regenerate from turn start or switch to a native model to continue"
                ));
            }
        }
    }
    // A declared-owner Turn needs its own binding. An ordinary project chat
    // needs one only when this conversation is that project's bound lead.
    // Always perform the server-side binding lookup regardless of caller scopes
    // so a chat-only token cannot bypass coordinator workspace fences.
    let coordinator = if (coordinator_required || project_ordinary)
        && !conversation_id.starts_with("worker-")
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
        if project.is_none() && coordinator_required {
            return unsupported();
        }
        match project {
            None => None,
            Some(project) => {
                match coordinator_turn_scope(routes, owner, project, conversation_id).await {
                    Ok(Some(scope)) => {
                        if !principal.has_scope("conversations") {
                            return unsupported();
                        }
                        let Some(canonical) = scope["projectPath"].as_str() else {
                            return unsupported();
                        };
                        let allow_extra_roots =
                            coordinator_session_role(routes, owner, &scope) == "global_router_l0";
                        if !coordinator_workspace_matches_for_role(
                            config,
                            canonical,
                            false,
                            allow_extra_roots,
                        ) || settings.is_some_and(|settings| {
                            !coordinator_workspace_matches_for_role(
                                settings,
                                canonical,
                                true,
                                allow_extra_roots,
                            )
                        }) || !coordinator_workspace_matches_for_role(
                            metadata,
                            canonical,
                            true,
                            allow_extra_roots,
                        ) {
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
    let bound_coordinator_root = coordinator
        .as_ref()
        .and_then(|scope| scope["projectPath"].as_str())
        .map(std::path::Path::new);
    let mut config = match super::turn_submit::ordinary_config_async_with_bound_root(
        routes,
        principal,
        owner,
        conversation_id,
        tenant.as_deref(),
        config,
        settings,
        external_selection.as_ref(),
        bound_coordinator_root,
    )
    .await
    {
        Ok(config) => config,
        Err(error) => return error.response(method, path, request_id),
    };
    config.insert(
        ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.into(),
        json!(request_started_at_ms),
    );
    if has_input_images {
        config.insert("hasImages".into(), Value::Bool(true));
    }
    if has_input_videos {
        config.insert("hasVideos".into(), Value::Bool(true));
    }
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
    let promoted_from_resume = effective_regenerate && !regenerate;
    let build_payload = |as_regenerate: bool, drop_resume_input: bool| -> Map<String, Value> {
        let effective_op = if as_regenerate {
            "regenerate"
        } else {
            operation
        };
        let payload = json!({
            "conversation_id":conversation_id, "turn_id":turn_id, "user_id":owner, "command_id":command,
            "expected_conversation_revision":conversation_revision,
            "expected_projection_revision":projection_revision,
            "operation":effective_op, "dispatch_mode":"conversation_executor",
            "target_actor":as_regenerate.then_some("assistant"),
            "target_kind":as_regenerate.then_some("reply"),
            "resume_anchor":if as_regenerate { None } else { parsed.get("resumeAnchor") },
            "input_update":if drop_resume_input { None } else { input.as_ref().map(|(projection, _)| projection) },
            "expected_input_projection_revision":if drop_resume_input { None } else { input.as_ref().map(|(_, revision)| revision) },
            "discard_later_turn_ids":acknowledged, "reviewed_conversation_revision":review_revision,
            "dispatch_principal":config["_conversationExecutionIdentity"]["principal"], "config":config,
        });
        match payload {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    };
    let tenant_scope = tenant.as_deref().unwrap_or("");
    let receipt_id = format!(
        "conversation-{operation}:{}",
        sha256_hex(
            format!("{tenant_scope}\n{owner}\n{conversation_id}\n{turn_id}\n{command}").as_bytes()
        )
    );
    let initial_payload = build_payload(effective_regenerate, promoted_from_resume);
    let mut attempt_res = routes
        .command(
            "turn.attempt.create",
            initial_payload,
            Some(receipt_id.clone()),
        )
        .await;
    if let Err(ref error) = attempt_res {
        // An interrupted Turn that died before producing any output or
        // checkpoint (e.g. a legacy external-runtime or pre-round-1 failure
        // whose stored settlement still advertised `continue`) has nothing to
        // checkpoint-replay; promote an empty-anchor `continue` to a clean
        // turn-start `regenerate` while keeping later-turn discard guards.
        if external_selection.is_none()
            && !effective_regenerate
            && operation == "continue"
            && can_promote_unproduced
            && error.code == "database_conflict"
            && error.message.contains("no eligible checkpoint")
        {
            attempt_res = routes
                .command(
                    "turn.attempt.create",
                    build_payload(true, true),
                    Some(receipt_id),
                )
                .await;
        }
    }
    match attempt_res {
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

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct Store {
        settings: Value,
        tenant: u64,
        writes: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl crate::routes::ApiStoragePort for Store {
        fn bound_tenant_id(&self) -> Option<u64> {
            Some(self.tenant)
        }

        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            match operation {
                "conversation.get" => {
                    assert_eq!(payload["user_id"], 7);
                    Ok(json!({"metadata": {"rev": 12, "settings": self.settings}}))
                }
                "record.get" => Ok(Value::Null),
                other => panic!("unexpected query {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            assert_eq!(operation, "turn.attempt.create");
            self.writes
                .lock()
                .unwrap()
                .push((command_id.unwrap().to_owned(), payload.clone()));
            Ok(json!({
                "ok": true,
                "_needsStart": false,
                "conversationRevision": 13,
                "attempt": {"attemptId": "att-1", "taskId": "conversation-attempt:att-1"},
            }))
        }
    }

    async fn post_attempt(
        routes: &NativeRoutes,
        conv_id: &str,
        turn_id: &str,
        scopes: &[&str],
        body: Value,
    ) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "account-seven".into(),
            tenant_id: Some("37".into()),
        };
        let headers = [(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        )]
        .into_iter()
        .collect();
        let response = routes
            .handle_with_peer(
                &Method::POST,
                &format!("/api/v4/conversations/{conv_id}/turns/{turn_id}/attempts"),
                None,
                &headers,
                Bytes::from(body.to_string()),
                None,
                Some(&principal),
                "test",
            )
            .await
            .expect("attempt route must be claimed");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn ordinary_project_chat_admits_regenerate_continue_resume_and_guidance() {
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();

        let store = Arc::new(Store {
            settings: json!({
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
            }),
            tenant: 37,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

        let base_config = || {
            json!({
                "model": "mock-model",
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
                "tools": {"run_command": true},
                "providerRoute": {"provider_id": "stale"},
            })
        };

        let cases = [
            (
                &["chat"][..],
                json!({
                    "commandId": "regen-1",
                    "operation": "regenerate",
                    "expectedProjectionRevision": 2,
                    "config": base_config(),
                }),
            ),
            (
                &["chat", "conversations"][..],
                json!({
                    "commandId": "cont-1",
                    "operation": "continue",
                    "expectedProjectionRevision": 2,
                    "resumeAnchor": {"kind": "continue"},
                    "config": base_config(),
                }),
            ),
            (
                &["chat", "conversations"][..],
                json!({
                    "commandId": "ckpt-1",
                    "operation": "checkpoint_resume",
                    "expectedProjectionRevision": 2,
                    "resumeAnchor": {"kind": "checkpoint"},
                    "config": base_config(),
                }),
            ),
            (
                &["chat"][..],
                json!({
                    "commandId": "guid-1",
                    "operation": "answer_guidance",
                    "expectedProjectionRevision": 2,
                    "humanResponse": "go ahead",
                    "config": base_config(),
                }),
            ),
        ];

        for (scopes, body) in cases {
            let (status, resp) =
                post_attempt(&routes, "project-chat", "turn-1", scopes, body).await;
            assert_eq!(status, StatusCode::OK, "{resp}");
            assert_eq!(resp["data"]["conversationId"], "project-chat");
        }

        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 4);
        for (_, payload) in writes.iter() {
            let cfg = &payload["config"];
            assert_eq!(cfg["projectPath"], project_value);
            assert_eq!(cfg["workspace"], project_value);
            assert!(cfg.get("tools").is_none());
            assert!(cfg.get("providerRoute").is_none());
        }
        assert_eq!(
            writes[3].1["config"]["_humanGuidanceAnswer"]["response"],
            "go ahead"
        );
    }

    #[tokio::test]
    async fn attempt_still_refuses_protected_roles_and_explicit_schemas_or_external_runtime() {
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();

        let store = Arc::new(Store {
            settings: json!({
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
            }),
            tenant: 37,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

        let base = json!({
            "commandId": "deny-1",
            "operation": "regenerate",
            "expectedProjectionRevision": 2,
            "config": {"model": "mock-model", "projectPath": project_value.clone()},
        });

        // Worker and unbound Coordinator stay refused with 501.
        for conv_id in ["worker-1", "coordinator-1"] {
            let (status, _) = post_attempt(
                &routes,
                conv_id,
                "turn-1",
                &["chat", "conversations"],
                base.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{conv_id}");
        }

        // Explicit tool schemas and unsupported custom externalRuntime stay refused with 501.
        let mut with_schemas = base.clone();
        with_schemas["config"]["_explicitToolSchemas"] = json!([{"name": "bash"}]);
        let (status, _) =
            post_attempt(&routes, "project-chat", "turn-1", &["chat"], with_schemas).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        let mut with_custom_ext = base.clone();
        with_custom_ext["config"]["externalRuntime"] = json!({"provider": "custom"});
        let (status, _) = post_attempt(
            &routes,
            "project-chat",
            "turn-1",
            &["chat"],
            with_custom_ext,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        // Supported externalRuntime still fails closed with 403 for non-personal/non-admin callers.
        let mut with_ext = base;
        with_ext["config"]["externalRuntime"] =
            json!({"runtime": "acp", "subscription": "antigravity"});
        let (status, _) =
            post_attempt(&routes, "project-chat", "turn-1", &["chat"], with_ext).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        assert!(store.writes.lock().unwrap().is_empty());
    }

    struct PersonalAttemptStore {
        settings: Value,
        routing: Value,
        turn: Value,
        fail_continue_no_checkpoint: bool,
        writes: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl crate::routes::ApiStoragePort for PersonalAttemptStore {
        fn bound_tenant_id(&self) -> Option<u64> {
            Some(1)
        }

        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            match operation {
                "conversation.get" => {
                    Ok(json!({"metadata": {"rev": 12, "settings": self.settings}}))
                }
                "model_routing.get" => Ok(self.routing.clone()),
                "turn.get" => Ok(self.turn.clone()),
                "record.get" => Ok(Value::Null),
                other => panic!("unexpected query {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            assert_eq!(operation, "turn.attempt.create");
            if self.fail_continue_no_checkpoint
                && payload.get("operation").and_then(Value::as_str) == Some("continue")
            {
                return Err(crate::routes::RouteStorageError::new(
                    "database_conflict",
                    "The interrupted Turn has no eligible checkpoint for the requested resume",
                    false,
                    None,
                    None,
                ));
            }
            self.writes
                .lock()
                .unwrap()
                .push((command_id.unwrap().to_owned(), payload.clone()));
            Ok(json!({
                "ok": true,
                "_needsStart": false,
                "conversationRevision": 13,
                "attempt": {"attemptId": "att-2", "taskId": "conversation-attempt:att-2"},
            }))
        }
    }

    struct ReadyExternalExecution;

    impl crate::routes::execution::TaskExecutionPort for ReadyExternalExecution {
        fn antigravity_turn_ready(&self) -> bool {
            true
        }

        fn opencode_turn_ready(&self) -> bool {
            true
        }

        fn start_task(
            &self,
            _owner_user_id: i64,
            _body: &Value,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            Ok(json!({}))
        }

        fn abort_task(
            &self,
            _owner_user_id: i64,
            _task_id: &str,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            Ok(json!({}))
        }
    }

    async fn post_personal_attempt(
        routes: &NativeRoutes,
        conv_id: &str,
        turn_id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "admin".into(),
            name: "admin".into(),
            scopes: ["admin", "chat", "conversations"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: true,
            owner_user_id: Some(crate::auth::PERSONAL_USER_ID),
            account_user_id: "personal-admin".into(),
            tenant_id: None,
        };
        let headers = [(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        )]
        .into_iter()
        .collect();
        let response = routes
            .handle_with_peer(
                &Method::POST,
                &format!("/api/v4/conversations/{conv_id}/turns/{turn_id}/attempts"),
                None,
                &headers,
                Bytes::from(body.to_string()),
                None,
                Some(&principal),
                "test",
            )
            .await
            .expect("attempt route must be claimed");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn attempt_switches_from_stale_stored_external_runtime_to_native_and_promotes_unproduced_continue(
    ) {
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();

        let store = Arc::new(PersonalAttemptStore {
            settings: json!({
                "model": "opencode-go/muse-ember-1.1",
                "preferredProviderId": "local_cli:opencode",
                "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"},
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
            }),
            routing: Value::Null,
            turn: json!({
                "turnId": "turn-interrupted",
                "actor": "assistant",
                "kind": "reply",
                "status": "interrupted",
                "projection": {"content": "", "thinking": "", "toolRounds": []},
                "settlement": {"outcome": "interrupted", "cause": "server_restart"},
            }),
            fail_continue_no_checkpoint: true,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

        // Switching to a native model on a conversation whose stored settings
        // still carry `externalRuntime` must NOT 501, must strip stale
        // `local_cli:*` provider, and must promote an unproduced no-checkpoint
        // `continue` cleanly to `regenerate`.
        let (status, resp) = post_personal_attempt(
            &routes,
            "mxwwc241cp0hk4",
            "turn-interrupted",
            json!({
                "commandId": "cont-native-switch",
                "operation": "continue",
                "expectedProjectionRevision": 6,
                "resumeAnchor": {},
                "inputUpdate": {"contextSnapshot": {"blockId": "turn-context", "snapshot": {"model": "gemini-3.5-flash"}}},
                "expectedInputProjectionRevision": 1,
                "config": {
                    "model": "gemini-3.5-flash",
                    "projectPath": project_value.clone(),
                    "projectPaths": [project_value.clone()],
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1["operation"], "regenerate");
        assert_eq!(writes[0].1["target_actor"], "assistant");
        assert_eq!(writes[0].1["target_kind"], "reply");
        assert!(writes[0].1["resume_anchor"].is_null());
        assert!(writes[0].1["input_update"].is_null());
        assert!(writes[0].1["config"].get("externalRuntime").is_none());
        assert!(writes[0].1["config"].get("preferredProviderId").is_none());
        assert_eq!(writes[0].1["config"]["model"], "gemini-3.5-flash");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn attempt_admits_personal_external_runtime_regenerate_and_unproduced_continue() {
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();
        let routing = json!({
            "document": {
                "subscription_accounts": [{
                    "account_id": "oa_11111111111111111111111111111111",
                    "provider": "antigravity",
                    "method": "local_cli",
                    "expires_at": 9999999999.0,
                    "secret_reference": "",
                    "credential_id": null,
                }]
            }
        });
        let unproduced_turn = json!({
            "turnId": "turn-ext-1",
            "actor": "assistant",
            "kind": "reply",
            "status": "interrupted",
            "projection": {"content": "", "thinking": "", "toolRounds": []},
            "settlement": {"outcome": "interrupted", "cause": "server_restart"},
        });
        let store = Arc::new(PersonalAttemptStore {
            settings: json!({
                "model": "gemini-3.5-pro",
                "externalRuntime": {"runtime": "acp", "subscription": "antigravity"},
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
            }),
            routing: routing.clone(),
            turn: unproduced_turn,
            fail_continue_no_checkpoint: false,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(data_dir.path())
            .with_task_execution(Arc::new(ReadyExternalExecution));

        // 1. Explicit regenerate with authorized personal externalRuntime succeeds.
        let (status, resp) = post_personal_attempt(
            &routes,
            "conv-ext",
            "turn-ext-1",
            json!({
                "commandId": "regen-ext-1",
                "operation": "regenerate",
                "expectedProjectionRevision": 6,
                "config": {
                    "model": "gemini-3.5-pro",
                    "externalRuntime": {"runtime": "acp", "subscription": "antigravity"},
                    "projectPath": project_value.clone(),
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");

        // 2. Empty-anchor `continue` on an unproduced interrupted external-runtime
        //    reply promotes cleanly to turn-start `regenerate`.
        let (status, resp) = post_personal_attempt(
            &routes,
            "conv-ext",
            "turn-ext-1",
            json!({
                "commandId": "cont-ext-1",
                "operation": "continue",
                "expectedProjectionRevision": 6,
                "resumeAnchor": {},
                "config": {
                    "model": "gemini-3.5-pro",
                    "projectPath": project_value.clone(),
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        {
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes.len(), 2);
            for (_, payload) in writes.iter() {
                assert_eq!(payload["operation"], "regenerate");
                assert_eq!(
                    payload["config"]["externalRuntime"],
                    json!({"runtime": "acp", "subscription": "antigravity"})
                );
                assert_eq!(
                    payload["config"]["_antigravityAccountId"],
                    "oa_11111111111111111111111111111111"
                );
                assert_eq!(
                    payload["config"]["_conversationExecutionIdentity"]["capabilities"],
                    json!(["external_runtime.local_cli.antigravity"])
                );
                assert!(
                    payload["config"]["_conversationExecutionIdentity"]["capabilityBinding"]
                        .is_null()
                );
            }
        }

        // 3. `continue` on a PRODUCED interrupted reply with externalRuntime
        //    still refuses with an explicit actionable 501 (not the opaque owner error).
        let produced_store = Arc::new(PersonalAttemptStore {
            settings: json!({
                "model": "gemini-3.5-pro",
                "externalRuntime": {"runtime": "acp", "subscription": "antigravity"},
                "projectPath": project_value.clone(),
            }),
            routing,
            turn: json!({
                "turnId": "turn-ext-2",
                "actor": "assistant",
                "kind": "reply",
                "status": "interrupted",
                "projection": {"content": "Already generated partial answer", "thinking": "", "toolRounds": []},
                "settlement": {"outcome": "interrupted", "cause": "server_restart"},
            }),
            fail_continue_no_checkpoint: false,
            writes: Mutex::default(),
        });
        let produced_routes = NativeRoutes::with_store(produced_store.clone())
            .with_data_dir(data_dir.path())
            .with_task_execution(Arc::new(ReadyExternalExecution));
        let (status, resp) = post_personal_attempt(
            &produced_routes,
            "conv-ext",
            "turn-ext-2",
            json!({
                "commandId": "cont-ext-produced",
                "operation": "continue",
                "expectedProjectionRevision": 6,
                "resumeAnchor": {},
                "config": {"model": "gemini-3.5-pro", "projectPath": project_value},
            }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{resp}");
        assert!(
            resp["detail"]
                .as_str()
                .unwrap_or("")
                .contains("cannot resume from a mid-turn checkpoint"),
            "{resp}"
        );
        assert!(produced_store.writes.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_turn_checkpoint_resume_stays_native_when_api_quota_exhausted_and_promotes_unproduced_failed_reply(
    ) {
        struct HealthRoutingAttemptStore {
            settings: Value,
            routing: Value,
            turn: Value,
            records: Mutex<std::collections::HashMap<(String, String), Value>>,
            writes: Mutex<Vec<(String, Map<String, Value>)>>,
        }

        impl crate::routes::ApiStoragePort for HealthRoutingAttemptStore {
            fn bound_tenant_id(&self) -> Option<u64> {
                Some(1)
            }

            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                match operation {
                    "conversation.get" => {
                        Ok(json!({"metadata": {"rev": 12, "settings": self.settings}}))
                    }
                    "model_routing.get" => Ok(self.routing.clone()),
                    "turn.get" => Ok(self.turn.clone()),
                    "record.get" => {
                        let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                        let key = payload["key"].as_str().unwrap_or("").to_owned();
                        Ok(self
                            .records
                            .lock()
                            .unwrap()
                            .get(&(ns.clone(), key.clone()))
                            .cloned()
                            .map(|value| json!({"namespace": ns, "key": key, "value": value, "version": 1}))
                            .unwrap_or(Value::Null))
                    }
                    other => panic!("unexpected query {other}"),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                assert_eq!(operation, "turn.attempt.create");
                self.writes
                    .lock()
                    .unwrap()
                    .push((command_id.unwrap().to_owned(), payload.clone()));
                Ok(json!({
                    "ok": true,
                    "_needsStart": false,
                    "conversationRevision": 13,
                    "attempt": {"attemptId": "att-resume", "taskId": "conversation-attempt:att-resume"},
                }))
            }
        }

        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();

        let routing_doc = json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 7,
            "creators": [
                {"creator_id": "google", "name": "Google"},
                {"creator_id": "opencode", "name": "OpenCode"}
            ],
            "models": [
                {
                    "creator_id": "google",
                    "model_id": "gemini-4-neon",
                    "display_name": "Gemini Neon",
                    "capabilities": ["text", "thinking"],
                    "context_window": 1048576,
                    "quality_rank": 90.0
                },
                {
                    "creator_id": "opencode",
                    "model_id": "big-pickle",
                    "display_name": "Big Pickle",
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "quality_rank": 50.0
                }
            ],
            "providers": [
                {"provider_id": "sub_credit_antigravity", "name": "Antigravity API", "scope": "owner"},
                {"provider_id": "local_cli:antigravity", "name": "Antigravity (CLI)", "scope": "public"},
                {"provider_id": "local_cli:opencode", "name": "OpenCode (CLI)", "scope": "public"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_credit", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_cli_ag", "provider_id": "local_cli:antigravity", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_cli_oc", "provider_id": "local_cli:opencode", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {
                    "connection_id": "conn_credit",
                    "provider_access_id": "pa_credit",
                    "protocol": "openai_chat",
                    "base_url": "https://generativelanguage.googleapis.com/v1beta/openai",
                    "enabled": true,
                    "priority": 100,
                    "extra_headers": {}
                },
                {
                    "connection_id": "conn_cli_ag",
                    "provider_access_id": "pa_cli_ag",
                    "protocol": "local_cli",
                    "base_url": "local-cli://antigravity",
                    "external_runtime": {"runtime": "acp", "subscription": "antigravity"},
                    "enabled": true,
                    "priority": 100,
                    "extra_headers": {}
                },
                {
                    "connection_id": "conn_cli_oc",
                    "provider_access_id": "pa_cli_oc",
                    "protocol": "local_cli",
                    "base_url": "local-cli://opencode",
                    "external_runtime": {"runtime": "opencode_acp", "subscription": "opencode"},
                    "enabled": true,
                    "priority": 100,
                    "extra_headers": {}
                }
            ],
            "credentials": [
                {
                    "credential_id": "cred_credit_ag",
                    "provider_access_id": "pa_credit",
                    "kind": "api_key",
                    "enabled": true,
                    "secret_reference": "sec-credit-ag",
                    "quota_policy": {},
                    "authorization": {
                        "connection_ids": ["conn_credit"],
                        "models": [{"creator_id": "google", "model_id": "gemini-4-neon"}]
                    }
                },
                {
                    "credential_id": "cred_cli_ag",
                    "provider_access_id": "pa_cli_ag",
                    "kind": "local_identity",
                    "enabled": true,
                    "secret_reference": "",
                    "quota_policy": {},
                    "authorization": {
                        "connection_ids": ["conn_cli_ag"],
                        "models": [{"creator_id": "google", "model_id": "gemini-4-neon"}]
                    }
                },
                {
                    "credential_id": "cred_cli_oc",
                    "provider_access_id": "pa_cli_oc",
                    "kind": "local_identity",
                    "enabled": true,
                    "secret_reference": "",
                    "quota_policy": {},
                    "authorization": {
                        "connection_ids": ["conn_cli_oc"],
                        "models": [{"creator_id": "opencode", "model_id": "big-pickle"}]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "off_credit_neon",
                    "provider_access_id": "pa_credit",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "google", "model_id": "gemini-4-neon"},
                    "capabilities": ["text", "thinking"],
                    "context_window": 1048576,
                    "enabled": true,
                    "stale": false,
                    "priority": 100
                },
                {
                    "offering_id": "off_cli_neon",
                    "provider_access_id": "pa_cli_ag",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "google", "model_id": "gemini-4-neon"},
                    "capabilities": ["text", "thinking"],
                    "context_window": 1048576,
                    "enabled": true,
                    "stale": false,
                    "priority": 100
                },
                {
                    "offering_id": "off_cli_pickle",
                    "provider_access_id": "pa_cli_oc",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "opencode", "model_id": "big-pickle"},
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 100
                }
            ],
            "deployments": [
                {
                    "deployment_id": "dep_credit_neon",
                    "offering_id": "off_credit_neon",
                    "connection_id": "conn_credit",
                    "wire_model_id": "models/gemini-4-neon",
                    "identity_confidence": "high",
                    "priority": 100,
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep_cli_neon",
                    "offering_id": "off_cli_neon",
                    "connection_id": "conn_cli_ag",
                    "wire_model_id": "gemini-4-neon-high",
                    "effort_wire_ids": {"xhigh": "gemini-4-neon-xhigh"},
                    "identity_confidence": "high",
                    "priority": 50,
                    "probe_status": "passed"
                },
                {
                    "deployment_id": "dep_cli_pickle",
                    "offering_id": "off_cli_pickle",
                    "connection_id": "conn_cli_oc",
                    "wire_model_id": "opencode/big-pickle",
                    "identity_confidence": "high",
                    "priority": 50,
                    "probe_status": "passed"
                }
            ],
            "subscription_accounts": [{
                "account_id": "oa_11111111111111111111111111111111",
                "alias": "",
                "credential_id": "",
                "expires_at": 9999999999.0,
                "is_default": true,
                "method": "local_cli",
                "provider": "antigravity",
                "secret_reference": "",
                "subject_fingerprint": "a".repeat(64),
            }],
            "revocation_history": []
        });
        tofu_model_routing::selection::CompiledAuthority::build(
            &routing_doc,
            false,
            &Default::default(),
            &[],
        )
        .expect("test routing_doc must compile");

        let now_ms = crate::routes::now_millis();
        let mut ledger = tofu_resource_fabric::supply::SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                "sub_credit_antigravity",
                "cred_credit_ag",
                "",
            ),
            "Your project has exceeded its monthly spending cap.",
            Some(now_ms + 86_400_000),
            now_ms,
        );
        let mut records = std::collections::HashMap::new();
        records.insert(
            (
                tofu_resource_fabric::supply::SUPPLY_HEALTH_NAMESPACE.to_owned(),
                tofu_resource_fabric::supply::SupplyHealthLedger::storage_key(
                    u64::try_from(crate::auth::PERSONAL_USER_ID).unwrap(),
                ),
            ),
            serde_json::to_value(&ledger).unwrap(),
        );

        // 1. Mid-turn checkpoint_resume on a dual-route model (`sub_credit_antigravity`
        //    quota-exhausted, `local_cli:antigravity` healthy) MUST NOT hijack into
        //    Antigravity CLI with a bogus 501; it stays native so `tofu-engine` runs
        //    0 ms failover to a healthy native model.
        let store = Arc::new(HealthRoutingAttemptStore {
            settings: json!({
                "model": "gemini-4-neon",
                "modelRef": {"creator_id": "google", "model_id": "gemini-4-neon"},
                "preferredProviderId": "",
                "externalRuntime": null,
                "thinkingDepth": "xhigh",
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
            }),
            routing: json!({"revision": 7, "document": routing_doc.clone()}),
            turn: json!({
                "turnId": "turn-mid-ckpt",
                "actor": "assistant",
                "kind": "reply",
                "status": "failed",
                "projection": {"content": "", "thinking": "", "toolRounds": [{"round": 1}]},
                "settlement": {"outcome": "failed", "cause": "ingested"},
            }),
            records: Mutex::new(records.clone()),
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone())
            .with_data_dir(data_dir.path())
            .with_task_execution(Arc::new(ReadyExternalExecution));

        let (status, resp) = post_personal_attempt(
            &routes,
            "mxxth1ow102our",
            "turn-mid-ckpt",
            json!({
                "commandId": "ckpt-resume-1",
                "operation": "checkpoint_resume",
                "expectedProjectionRevision": 12,
                "resumeAnchor": {"type": "tool_checkpoint", "keptToolRounds": 253},
                "config": {
                    "model": "gemini-4-neon",
                    "modelRef": {"creator_id": "google", "model_id": "gemini-4-neon"},
                    "preferredProviderId": "",
                    "thinkingDepth": "xhigh",
                    "projectPath": project_value.clone(),
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        {
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].1["operation"], "checkpoint_resume");
            assert!(
                writes[0].1["config"].get("externalRuntime").is_none(),
                "mid-turn resume must stay native, not hijack to local_cli: {:?}",
                writes[0].1["config"]
            );
            assert_eq!(writes[0].1["config"]["model"], "gemini-4-neon");
        }

        // Control check on the exact same store: turn-start `regenerate` DOES
        // auto-route to the healthy `local_cli:antigravity` when API credit is
        // exhausted, proving routing+health validation succeeded.
        let (regen_status, regen_resp) = post_personal_attempt(
            &routes,
            "mxxth1ow102our",
            "turn-mid-ckpt",
            json!({
                "commandId": "regen-control-1",
                "operation": "regenerate",
                "expectedProjectionRevision": 12,
                "config": {
                    "model": "gemini-4-neon",
                    "modelRef": {"creator_id": "google", "model_id": "gemini-4-neon"},
                    "preferredProviderId": "",
                    "thinkingDepth": "xhigh",
                    "projectPath": project_value.clone(),
                },
            }),
        )
        .await;
        assert_eq!(regen_status, StatusCode::OK, "{regen_resp}");
        {
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes.len(), 2);
            assert_eq!(
                writes[1].1["config"]["externalRuntime"],
                json!({"runtime": "acp", "subscription": "antigravity"})
            );
            assert_eq!(writes[1].1["config"]["model"], "gemini-4-neon-xhigh");
        }

        // 2. Unproduced `failed` reply with empty resumeAnchor promotes cleanly
        //    to turn-start `regenerate` on the healthy local_cli route instead
        //    of falsely claiming a mid-turn checkpoint exists.
        let failed_empty_store = Arc::new(HealthRoutingAttemptStore {
            settings: json!({
                "model": "gemini-4-neon",
                "modelRef": {"creator_id": "google", "model_id": "gemini-4-neon"},
                "preferredProviderId": "",
                "thinkingDepth": "xhigh",
                "projectPath": project_value.clone(),
            }),
            routing: json!({"revision": 7, "document": routing_doc.clone()}),
            turn: json!({
                "turnId": "turn-failed-empty",
                "actor": "assistant",
                "kind": "reply",
                "status": "failed",
                "projection": {"content": "", "thinking": "", "toolRounds": []},
                "settlement": {"outcome": "failed", "cause": "ingested", "usage": {"rounds": 0, "totalTokens": 0}},
            }),
            records: Mutex::new(records.clone()),
            writes: Mutex::default(),
        });
        let failed_empty_routes = NativeRoutes::with_store(failed_empty_store.clone())
            .with_data_dir(data_dir.path())
            .with_task_execution(Arc::new(ReadyExternalExecution));
        let (status, resp) = post_personal_attempt(
            &failed_empty_routes,
            "mxxth1ow102our",
            "turn-failed-empty",
            json!({
                "commandId": "cont-empty-failed-1",
                "operation": "continue",
                "expectedProjectionRevision": 12,
                "resumeAnchor": {},
                "config": {
                    "model": "gemini-4-neon",
                    "modelRef": {"creator_id": "google", "model_id": "gemini-4-neon"},
                    "thinkingDepth": "xhigh",
                    "projectPath": project_value.clone(),
                },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        {
            let writes = failed_empty_store.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].1["operation"], "regenerate");
            assert_eq!(
                writes[0].1["config"]["externalRuntime"],
                json!({"runtime": "acp", "subscription": "antigravity"})
            );
            assert_eq!(writes[0].1["config"]["model"], "gemini-4-neon-xhigh");
        }

        // 3. A genuinely `local_cli`-only model (zero native routes configured)
        //    on a mid-turn checkpoint still fails with the clear actionable 501.
        let cli_only_store = Arc::new(HealthRoutingAttemptStore {
            settings: json!({
                "model": "big-pickle",
                "modelRef": {"creator_id": "opencode", "model_id": "big-pickle"},
                "projectPath": project_value.clone(),
            }),
            routing: json!({"revision": 7, "document": routing_doc}),
            turn: json!({
                "turnId": "turn-mid-cli-only",
                "actor": "assistant",
                "kind": "reply",
                "status": "failed",
                "projection": {"content": "", "thinking": "", "toolRounds": [{"round": 1}]},
            }),
            records: Mutex::new(records),
            writes: Mutex::default(),
        });
        let cli_only_routes = NativeRoutes::with_store(cli_only_store.clone())
            .with_data_dir(data_dir.path())
            .with_task_execution(Arc::new(ReadyExternalExecution));
        let (status, resp) = post_personal_attempt(
            &cli_only_routes,
            "conv-cli-only",
            "turn-mid-cli-only",
            json!({
                "commandId": "ckpt-cli-only-1",
                "operation": "checkpoint_resume",
                "expectedProjectionRevision": 12,
                "resumeAnchor": {"type": "tool_checkpoint", "keptToolRounds": 1},
                "config": {
                    "model": "big-pickle",
                    "modelRef": {"creator_id": "opencode", "model_id": "big-pickle"},
                    "projectPath": project_value,
                },
            }),
        )
        .await;
        // OpenCode CLI binary may or may not exist on the host; when absent,
        // authorization rejects with 403, otherwise mid-turn check rejects with 501.
        assert!(
            matches!(status, StatusCode::NOT_IMPLEMENTED | StatusCode::FORBIDDEN),
            "cli-only model must not silently succeed on mid-turn checkpoint: {status} {resp}"
        );
        assert!(cli_only_store.writes.lock().unwrap().is_empty());
    }
}
