//! Admit an owner's exact retained plan through atomic Turn birth.
use super::turn_submit::{
    attended_tenant, meaningful, ordinary_project_chat, protected, without_project_roots,
    AdmissionError,
};
use super::*;
use crate::routes::projects::{coordinator_turn_scope, project_error_response};
use crate::routes::{require_principal, sha256_hex};
use tofu_conversation_sync::command_policy::{
    plan_execute_plan_turn_args, prepare_execute_plan_config, validate_execute_plan_request,
    validate_execute_plan_source, ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
};
use tofu_core_utils::turn_contracts::plan_execution_document;

pub(super) async fn execute(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
    request_started_at_ms: i64,
    conversation: &str,
    turn_id: &str,
) -> Response<BoxBody> {
    let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    let principal = match require_principal(principal, method, path, request_id) {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let bad_request = |message| v4_bad_request(method, message, path, request_id);
    let stale = |message| {
        v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "stale_projection",
            message,
            path,
            request_id,
        )
    };
    let unsupported = || {
        v4_problem_with_code(
            method,
            StatusCode::NOT_IMPLEMENTED,
            "execution_operation_unsupported",
            "This Plan requires its declared execution owner",
            path,
            request_id,
        )
    };
    let request = match parse_json_body(body, headers, false, false, None) {
        Ok(request) => request,
        Err(error) => return bad_request(&error),
    };
    let request = match validate_execute_plan_request(&request) {
        Ok(request) => request,
        Err((_, detail)) => return bad_request(&detail),
    };
    let Some(revision) = request["expectedProjectionRevision"]
        .as_i64()
        .filter(|revision| *revision >= 0)
    else {
        return bad_request("expectedProjectionRevision must be a non-negative integer");
    };
    let Some(command) = request["commandId"].as_str() else {
        return bad_request("Invalid commandId");
    };
    if command.trim().is_empty() || command.chars().count() > 256 {
        return bad_request("Invalid commandId");
    }
    let tenant = match attended_tenant(routes, principal, owner) {
        Ok(tenant) => tenant,
        Err(error) => return error.response(method, path, request_id),
    };
    let document = match load_conversation_meta(routes, owner, conversation, false).await {
        Ok(Some(document)) => document,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let source = match routes
        .query(
            "turn.get",
            Map::from_iter([
                ("conversation_id".into(), json!(conversation)),
                ("user_id".into(), json!(owner)),
                ("turn_id".into(), json!(turn_id)),
            ]),
        )
        .await
    {
        Ok(Value::Object(source)) => source,
        Ok(_) => return v4_not_found(method, "Turn not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(plan_id) = request["planId"].as_str() else {
        return bad_request("Invalid planId");
    };
    let selected = match validate_execute_plan_source(&source, revision, plan_id) {
        Ok(selected) => selected,
        Err((kind, detail)) if kind == "conflict:stale_projection" => return stale(&detail),
        Err((_, detail)) => return bad_request(&detail),
    };
    let Some(handoff) = plan_execution_document(&json!({
        "planId":plan_id, "planText":selected["planText"], "sourceTurnId":turn_id,
        "sourceProjectionRevision":revision, "contextMode":request["contextMode"],
    })) else {
        return bad_request("The source Turn has an invalid proposed plan");
    };
    let metadata = document.get("metadata").and_then(Value::as_object);
    let settings = document
        .get("settings")
        .or_else(|| metadata.and_then(|metadata| metadata.get("settings")))
        .and_then(Value::as_object)
        .map(prepare_execute_plan_config);
    let Some(request_config) = request["config"].as_object() else {
        return bad_request("Invalid plan config");
    };
    let config = prepare_execute_plan_config(request_config);
    if [&config]
        .into_iter()
        .chain(settings.as_ref())
        .any(|settings| {
            protected(conversation, &without_project_roots(settings))
                || settings.get("externalRuntime").is_some_and(meaningful)
        })
        || metadata.is_some_and(|metadata| {
            protected(conversation, &without_project_roots(metadata))
                || metadata.get("externalRuntime").is_some_and(meaningful)
        })
    {
        return unsupported();
    }
    let project_ordinary =
        ordinary_project_chat(conversation, &[Some(&config), settings.as_ref(), metadata]);
    if project_ordinary {
        let project = settings
            .as_ref()
            .and_then(|settings| settings.get("projectPath"))
            .and_then(Value::as_str)
            .filter(|project| !project.is_empty())
            .or_else(|| {
                config
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .filter(|project| !project.is_empty())
            });
        if let Some(project) = project {
            match coordinator_turn_scope(routes, owner, project, conversation).await {
                Ok(Some(_)) => return unsupported(),
                Ok(None) => {}
                Err(error) => return project_error_response(method, path, request_id, error),
            }
        }
    }
    let mut config = match super::turn_submit::ordinary_config_async(
        routes,
        principal,
        owner,
        conversation,
        tenant.as_deref(),
        &config,
        settings.as_ref(),
        None,
    )
    .await
    {
        Ok(config) => prepare_execute_plan_config(&config),
        Err(error) => return error.response(method, path, request_id),
    };
    config.insert(
        ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY.into(),
        json!(request_started_at_ms),
    );
    let planned = plan_execute_plan_turn_args(
        &source,
        command,
        turn_id,
        &handoff,
        request_started_at_ms as f64 / 1000.0,
    );
    let Some(mut payload) = planned["kwargs"].as_object().cloned() else {
        return v4_internal_error(
            method,
            "Plan execution payload is unavailable",
            path,
            request_id,
        );
    };
    payload.extend(Map::from_iter([
        ("conversation_id".into(), json!(conversation)),
        ("user_id".into(), json!(owner)),
        (
            "expected_parent_projection_revision".into(),
            json!(revision),
        ),
        ("require_lane_idle".into(), json!(true)),
        ("reject_if_human_queued".into(), json!(true)),
        ("dispatch_worker".into(), json!(true)),
        (
            "dispatch_principal".into(),
            config["_conversationExecutionIdentity"]["principal"].clone(),
        ),
        ("config".into(), Value::Object(config)),
    ]));
    let tenant_scope = tenant.as_deref().unwrap_or("");
    let receipt = format!(
        "conversation-plan-execute:{}",
        sha256_hex(format!("{tenant_scope}\n{owner}\n{conversation}\n{command}").as_bytes())
    );
    match routes
        .command("turn.create_pair", payload, Some(receipt))
        .await
    {
        Ok(Value::Object(mut result)) => {
            let aborted = result.get("aborted") == Some(&Value::Bool(true));
            if !aborted {
                if result["submittedTurn"]["projection"]["planExecution"] != handoff {
                    return stale("The command ID already identifies a different Turn");
                }
                if result["attempt"]["taskId"]
                    .as_str()
                    .is_none_or(str::is_empty)
                {
                    return AdmissionError::Unavailable.response(method, path, request_id);
                }
            }
            if aborted && !result.contains_key("conversationRevision") {
                let revision = metadata
                    .and_then(|metadata| metadata.get("rev"))
                    .cloned()
                    .unwrap_or(json!(0));
                result.insert("conversationRevision".into(), revision);
            }
            result.remove("_needsStart");
            result.insert("conversationId".into(), json!(conversation));
            v4_json_response(method, StatusCode::OK, &Value::Object(result), request_id)
        }
        Ok(_) => AdmissionError::Unavailable.response(method, path, request_id),
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_lane_advanced" | "turn_parent_invalid"
            ) =>
        {
            stale("The proposed plan changed or is no longer the lane tail")
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_in_progress" | "turn_superseded_by_human"
            ) =>
        {
            v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                &error.code,
                "The lane changed before Plan admission",
                path,
                request_id,
            )
        }
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};
    use tofu_core_utils::turn_contracts::proposed_plan_id;

    struct Store {
        settings: Value,
        plan_text: String,
        tenant: u64,
        coordinator_binding: Option<Value>,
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
                "turn.get" => {
                    let plan_id = proposed_plan_id(&self.plan_text);
                    Ok(json!({
                        "turnId": payload["turn_id"],
                        "laneId": "main",
                        "actor": "planner",
                        "status": "completed",
                        "projectionRevision": 3,
                        "projection": {
                            "proposedPlan": {
                                "planId": plan_id,
                                "text": self.plan_text,
                            }
                        }
                    }))
                }
                "record.get" => Ok(self.coordinator_binding.clone().unwrap_or(Value::Null)),
                other => panic!("unexpected query {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            assert_eq!(operation, "turn.create_pair");
            self.writes
                .lock()
                .unwrap()
                .push((command_id.unwrap().to_owned(), payload.clone()));
            Ok(json!({
                "ok": true,
                "_needsStart": false,
                "conversationRevision": 13,
                "submittedTurn": {"projection": payload["input_projection"].clone()},
                "attempt": {"attemptId": "att-plan", "taskId": "conversation-attempt:att-plan"},
            }))
        }
    }

    async fn post_execute_plan(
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
                &format!("/api/v4/conversations/{conv_id}/turns/{turn_id}/plan/execute"),
                None,
                &headers,
                Bytes::from(body.to_string()),
                None,
                Some(&principal),
                "test",
            )
            .await
            .expect("plan execute route must be claimed");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn ordinary_project_chat_executes_proposed_plan_with_workspace() {
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();
        let plan_text = "1. Refactor module\n2. Run tests";
        let plan_id = proposed_plan_id(plan_text);

        let store = Arc::new(Store {
            settings: json!({
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
                "planMode": true,
            }),
            plan_text: plan_text.to_owned(),
            tenant: 37,
            coordinator_binding: None,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

        let body = json!({
            "commandId": "exec-plan-1",
            "expectedProjectionRevision": 3,
            "planId": plan_id,
            "contextMode": "current",
            "config": {
                "model": "mock-model",
                "projectPath": project_value.clone(),
                "projectPaths": [project_value.clone()],
                "readOnlyPaths": [],
            },
        });
        let (status, resp) = post_execute_plan(
            &routes,
            "project-chat",
            "turn-plan-1",
            &["chat", "conversations"],
            body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["data"]["conversationId"], "project-chat");
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        let cfg = &writes[0].1["config"];
        assert_eq!(cfg["projectPath"], project_value);
        assert_eq!(cfg["workspace"], project_value);
        assert_eq!(cfg["planMode"], false);
    }

    #[tokio::test]
    async fn plan_execute_refuses_coordinator_specialized_roles_and_external_runtime() {
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().canonicalize().unwrap();
        let project_value = json!(project.to_string_lossy().into_owned());
        let data_dir = tempfile::tempdir().unwrap();
        let plan_text = "1. Ship fix";
        let plan_id = proposed_plan_id(plan_text);

        // Specialized role in settings -> 501
        let store_role = Arc::new(Store {
            settings: json!({
                "projectPath": project_value.clone(),
                "workerBinding": {"id": "worker-1"},
            }),
            plan_text: plan_text.to_owned(),
            tenant: 37,
            coordinator_binding: None,
            writes: Mutex::default(),
        });
        let routes_role =
            NativeRoutes::with_store(store_role.clone()).with_data_dir(data_dir.path());
        let body = json!({
            "commandId": "exec-deny-1",
            "expectedProjectionRevision": 3,
            "planId": plan_id.clone(),
            "contextMode": "current",
            "config": {"model": "mock-model", "projectPath": project_value.clone()},
        });
        let (status, _) = post_execute_plan(
            &routes_role,
            "project-chat",
            "turn-plan-1",
            &["chat"],
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        // Coordinator prefix and externalRuntime -> 501
        let store_plain = Arc::new(Store {
            settings: json!({"projectPath": project_value.clone()}),
            plan_text: plan_text.to_owned(),
            tenant: 37,
            coordinator_binding: None,
            writes: Mutex::default(),
        });
        let routes_plain =
            NativeRoutes::with_store(store_plain.clone()).with_data_dir(data_dir.path());
        let (status, _) = post_execute_plan(
            &routes_plain,
            "coordinator-1",
            "turn-plan-1",
            &["chat", "conversations"],
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

        let mut ext_body = body;
        ext_body["config"]["externalRuntime"] =
            json!({"runtime": "acp", "subscription": "antigravity"});
        let (status, _) = post_execute_plan(
            &routes_plain,
            "project-chat",
            "turn-plan-1",
            &["chat"],
            ext_body,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(store_plain.writes.lock().unwrap().is_empty());
    }
}
