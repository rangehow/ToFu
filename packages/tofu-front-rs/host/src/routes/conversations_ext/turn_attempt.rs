//! Admit an ordinary human reply Attempt with its durable worker job.

use tofu_conversation_sync::command_policy::{
    validate_create_attempt_request, ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
};

use tofu_contracts::document_attachments::submitted_document_ids;
use tofu_contracts::image_attachments::submitted_image_ids;
use tofu_contracts::video_attachments::submitted_video_ids;

use super::turn_references::owned_references;
use super::turn_submit::{
    attended_tenant, coordinator_session_role, coordinator_workspace_matches_for_role, meaningful,
    ordinary_config, ordinary_project_chat, protected_except_plan, valid_reply_quotes,
    AdmissionError,
};
use super::*;
use crate::routes::projects::{coordinator_turn_scope, project_error_response};
use crate::routes::{raw_json_response, sha256_hex, v4_json_response, v4_problem_with_code};
use tofu_contracts::coordinator_report::ATTEMPT_SCOPE as COORDINATOR_REPORT_SCOPE;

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
    }) || ["externalRuntime", "_explicitToolSchemas"]
        .iter()
        .any(|key| config.get(*key).is_some_and(meaningful))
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
    let protected_selection = [Some(config), settings, Some(metadata)]
        .into_iter()
        .flatten()
        .any(|source| protected_except_plan(conversation_id, source));
    let project_ordinary =
        ordinary_project_chat(conversation_id, &[Some(config), settings, Some(metadata)]);
    let coordinator_required = protected_selection && !project_ordinary;
    // A declared-owner Turn needs its own binding. An ordinary project chat
    // needs one only when this conversation is that project's bound lead.
    let coordinator = if (coordinator_required || project_ordinary)
        && principal.has_scope("conversations")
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

        // Explicit tool schemas and externalRuntime stay refused with 501.
        let mut with_schemas = base.clone();
        with_schemas["config"]["_explicitToolSchemas"] = json!([{"name": "bash"}]);
        let (status, _) =
            post_attempt(&routes, "project-chat", "turn-1", &["chat"], with_schemas).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        let mut with_ext = base;
        with_ext["config"]["externalRuntime"] =
            json!({"runtime": "acp", "subscription": "antigravity"});
        let (status, _) =
            post_attempt(&routes, "project-chat", "turn-1", &["chat"], with_ext).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        assert!(store.writes.lock().unwrap().is_empty());
    }
}
