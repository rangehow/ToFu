//! Regression tests for W2B Group 1 (workspace escape & data_dir containment)
//! and Group 2 (turn submit, queue, steer, coordinator fence, allowlists,
//! external runtime display names, and PATCH turn authority preservation).

use super::*;
use bytes::Bytes;
use http_body_util::BodyExt;
use std::sync::{Arc, Mutex};

struct RecordingStore {
    tenant: Option<u64>,
    sqlite_owner: Option<u64>,
    existing_conv: bool,
    settings: Value,
    coordinator_binding: Option<Value>,
    active_jobs: Value,
    writes: Mutex<Vec<(String, String, Map<String, Value>)>>,
}

impl crate::routes::ApiStoragePort for RecordingStore {
    fn bound_tenant_id(&self) -> Option<u64> {
        self.tenant
    }

    fn bound_sqlite_owner(&self) -> Option<u64> {
        self.sqlite_owner
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "conversation.get" => {
                if !self.existing_conv && payload["conv_id"] == "brand-new-queued" {
                    return Ok(Value::Null);
                }
                Ok(json!({"metadata": {"rev": 9, "title": "Conv", "settings": self.settings}}))
            }
            "record.get" => Ok(self.coordinator_binding.clone().unwrap_or(Value::Null)),
            "worker_job.active.list" => Ok(self.active_jobs.clone()),
            "model_routing.get" => Ok(Value::Null),
            other => Err(RouteStorageError::new(
                "unexpected",
                format!("unexpected query {other}"),
                false,
                None,
                None,
            )),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.writes.lock().unwrap().push((
            operation.to_owned(),
            command_id.unwrap_or("").to_owned(),
            payload.clone(),
        ));
        match operation {
            "conversation.create" => Ok(json!({"ok": true})),
            "queue.enqueue" => Ok(json!({
                "queueId": payload["queue_id"],
                "position": 1,
                "kind": "real",
                "priority": payload["priority"],
                "timestamp": 123,
                "text": payload["message"]["content"],
                "userId": payload["user_id"],
                "deduped": false,
            })),
            "turn.steer.commit" => Ok(json!({
                "ok": true,
                "conversationRevision": 10,
                "injectionId": payload["command_id"],
                "blockId": format!("injection:user-steer:{}", payload["command_id"].as_str().unwrap_or("")),
            })),
            "turn.create_pair" => Ok(json!({
                "ok": true,
                "conversationRevision": 10,
                "attempt": {"attemptId": "att-1", "taskId": "conversation-attempt:att-1"}
            })),
            other => Err(RouteStorageError::new(
                "unexpected",
                format!("unexpected command {other}"),
                false,
                None,
                None,
            )),
        }
    }
}

fn test_principal(owner: i64, tenant: Option<&str>, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: "k-w2b".into(),
        name: "w2b-test".into(),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: format!("user-{owner}"),
        tenant_id: tenant.map(str::to_owned),
    }
}

async fn post_turn(
    routes: &NativeRoutes,
    conv_id: &str,
    principal: &AuthContext,
    body: Value,
) -> (StatusCode, Value) {
    let headers = [(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    )]
    .into_iter()
    .collect();
    let resp = routes
        .handle_with_peer(
            &Method::POST,
            &format!("/api/v4/conversations/{conv_id}/turns"),
            None,
            &headers,
            Bytes::from(body.to_string()),
            None,
            Some(principal),
            "req-w2b",
        )
        .await
        .expect("turn submit must be claimed");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn caller_cannot_create_dirs_inside_data_dir_or_escape_via_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(data_dir.join("secrets")).unwrap();
    let store = Arc::new(RecordingStore {
        tenant: Some(37),
        sqlite_owner: None,
        existing_conv: true,
        settings: json!({}),
        coordinator_binding: None,
        active_jobs: json!([]),
        writes: Mutex::default(),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
    let p = test_principal(7, Some("37"), &["chat", "conversations"]);

    // 1. Nonexistent path lexically under data_dir must NOT be mkdir'd and must fail 400.
    let rogue_dir = data_dir.join("pwned-by-caller");
    let body = json!({
        "commandId": "cmd-mkdir-1",
        "message": {"text": "hi"},
        "config": {"model": "mock-model", "projectPath": rogue_dir.to_string_lossy()}
    });
    let (status, _) = post_turn(&routes, "conv-1", &p, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        !rogue_dir.exists(),
        "must never mkdir caller-supplied data_dir path"
    );

    // 2. Existing directory inside data_dir (other than conversation's own managed dir) fails 400.
    let existing_inside = data_dir.join("secrets");
    let body2 = json!({
        "commandId": "cmd-inside-1",
        "message": {"text": "hi"},
        "config": {"model": "mock-model", "projectPath": existing_inside.to_string_lossy()}
    });
    let (status2, _) = post_turn(&routes, "conv-1", &p, body2).await;
    assert_eq!(status2, StatusCode::BAD_REQUEST);

    // 3. External symlink pointing inside data_dir fails 400.
    #[cfg(unix)]
    {
        let link_path = tmp.path().join("sneaky-link");
        std::os::unix::fs::symlink(&existing_inside, &link_path).unwrap();
        let body3 = json!({
            "commandId": "cmd-symlink-1",
            "message": {"text": "hi"},
            "config": {"model": "mock-model", "projectPath": link_path.to_string_lossy()}
        });
        let (status3, _) = post_turn(&routes, "conv-1", &p, body3).await;
        assert_eq!(status3, StatusCode::BAD_REQUEST);
    }

    // 4. Legitimate external directory outside data_dir succeeds and canonicalizes.
    let external = tmp.path().join("real-project");
    std::fs::create_dir_all(&external).unwrap();
    let body4 = json!({
        "commandId": "cmd-ext-1",
        "message": {"text": "hi"},
        "config": {
            "model": "mock-model",
            "projectPath": external.to_string_lossy(),
            "disableModelFallback": true,
            "mcpEnabled": true,
            "imageGenEnabled": false,
            "defaultThinkingDepth": "high",
            "desktopEnabled": true
        }
    });
    let (status4, _) = post_turn(&routes, "conv-1", &p, body4).await;
    assert_eq!(status4, StatusCode::OK);
    let writes = store.writes.lock().unwrap();
    let (_, _, payload) = writes.last().unwrap();
    assert_eq!(payload["config"]["disableModelFallback"], json!(true));
    assert_eq!(payload["config"]["mcpEnabled"], json!(true));
    assert_eq!(payload["config"]["imageGenEnabled"], json!(false));
    assert_eq!(payload["config"]["defaultThinkingDepth"], json!("high"));
    // desktopEnabled must NOT be overridable by caller config!
    assert!(
        payload["config"].get("desktopEnabled").is_none(),
        "caller must never override desktopEnabled"
    );
}

#[tokio::test]
async fn steer_rejects_non_steerable_rich_fields_and_queue_supports_allow_create_without_raw_item()
{
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(RecordingStore {
        tenant: Some(37),
        sqlite_owner: None,
        existing_conv: false,
        settings: json!({}),
        coordinator_binding: None,
        active_jobs: json!([{
            "userId": 7,
            "conversationId": "conv-live",
            "taskId": "conversation-attempt:att-1",
            "attemptId": "att-1"
        }]),
        writes: Mutex::default(),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
    let p = test_principal(7, Some("37"), &["chat", "conversations"]);

    // Steer with document attachment must return 400 (never silently drop attachments).
    let steer_with_attachment = json!({
        "commandId": "steer-att-1",
        "injectMode": "steer",
        "message": {
            "text": "look at doc",
            "attachments": [{"kind": "document", "attachmentId": "att_doc_1"}]
        },
        "config": {"model": "mock-model"}
    });
    let (st, _) = post_turn(&routes, "conv-live", &p, steer_with_attachment).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Steer with planMode=true must return 400.
    let steer_plan = json!({
        "commandId": "steer-plan-1",
        "injectMode": "steer",
        "message": {"text": "plan this"},
        "config": {"model": "mock-model", "planMode": true}
    });
    let (st_plan, _) = post_turn(&routes, "conv-live", &p, steer_plan).await;
    assert_eq!(st_plan, StatusCode::BAD_REQUEST);

    // Queue with allowCreate=true creates conversation first and omits raw unstripped `item`.
    let queue_new = json!({
        "commandId": "q-new-1",
        "injectMode": "queue",
        "message": {"text": "queued first turn"},
        "conversation": {"allowCreate": true, "title": "Queued Conv"},
        "config": {"model": "mock-model"}
    });
    let (st_q, resp_q) = post_turn(&routes, "brand-new-queued", &p, queue_new).await;
    assert_eq!(st_q, StatusCode::OK, "{resp_q}");
    assert_eq!(resp_q["data"]["queued"], json!(true));
    assert!(
        resp_q["data"].get("item").is_none(),
        "raw unstripped storage row `item` must not leak in queue response"
    );
    let writes = store.writes.lock().unwrap();
    assert_eq!(writes[0].0, "conversation.create");
    assert_eq!(writes[1].0, "queue.enqueue");
}

#[tokio::test]
async fn coordinator_binding_cannot_be_bypassed_by_omitting_conversations_scope_or_changing_lane() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("bound-proj");
    std::fs::create_dir_all(&project).unwrap();
    let canonical_proj = project
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let store = Arc::new(RecordingStore {
        tenant: Some(37),
        sqlite_owner: None,
        existing_conv: true,
        settings: json!({"projectPath": canonical_proj}),
        coordinator_binding: Some(json!({
            "version": 1,
            "value": {
                "user_id": 7,
                "availability": "available",
                "conversationId": "non-prefixed-lead",
                "projectPath": canonical_proj,
            }
        })),
        active_jobs: json!([]),
        writes: Mutex::default(),
    });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());

    // Chat-only token without `conversations` scope must NOT bypass coordinator scope.
    let chat_only = test_principal(7, Some("37"), &["chat"]);
    let body = json!({
        "commandId": "coord-bypass-1",
        "message": {"text": "hi"},
        "config": {"model": "mock-model", "projectPath": canonical_proj}
    });
    let (status, _) = post_turn(&routes, "non-prefixed-lead", &chat_only, body).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

    // Non-main laneId with `conversations` scope must also be refused for a bound coordinator.
    let full = test_principal(7, Some("37"), &["chat", "conversations"]);
    let branch_body = json!({
        "commandId": "coord-bypass-2",
        "laneId": "branch-1",
        "message": {"text": "hi"},
        "config": {"model": "mock-model", "projectPath": canonical_proj}
    });
    let (status2, _) = post_turn(&routes, "non-prefixed-lead", &full, branch_body).await;
    assert_eq!(status2, StatusCode::NOT_IMPLEMENTED);
}

#[test]
fn external_runtime_display_names_cover_all_nine_cli_runtimes() {
    let pairs = [
        ("acp", "antigravity"),
        ("opencode_acp", "opencode"),
        ("codex_app_server", "codex"),
        ("claude_code", "claude"),
        ("command_code_acp", "command_code"),
        ("qwen_acp", "qwen"),
        ("kiro_acp", "kiro"),
        ("copilot_acp", "copilot"),
        ("gemini_acp", "gemini"),
    ];
    for (driver, sub) in pairs {
        let action = external_runtime_action_for(sub).expect("action");
        let name =
            external_runtime_display_name(action, &json!({"runtime": driver, "subscription": sub}));
        assert_ne!(name, "External CLI", "missing spec for {sub}");
        if sub != "antigravity" {
            assert!(
                !name.contains("Antigravity"),
                "{sub} must not be mislabeled as Antigravity (got {name})"
            );
        }
    }
}
