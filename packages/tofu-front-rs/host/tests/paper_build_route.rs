//! HTTP-level contract for `POST /api/v4/paper/builds` after the resident
//! execution port gained the Overleaf build method. The port is faked here:
//! the route must validate the binding, delegate, and return the retained
//! receipt without a 503 fallback.

use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::Bytes;
use http::header::{HeaderValue, CONTENT_TYPE};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::{
    PaperBuildExecutionRequest, TaskExecutionFailure, TaskExecutionPort,
};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_paper::overleaf_build::OverleafMcp;
use tofu_paper::paper_build::{
    run_overleaf_paper_build, OverleafPaperBuildRequest, PaperBuildStore,
};

struct Store;

impl ApiStoragePort for Store {
    fn query(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }
}

struct FakeExecution;

struct MockMcp;

impl OverleafMcp for MockMcp {
    fn call(&self, tool: &str, payload: &Value) -> Result<Value, String> {
        let project = payload["project_id"].as_str().unwrap_or_default();
        let request = payload["request_id"].as_str().unwrap_or_default();
        if tool.ends_with("paper_build_bundle") {
            let sha = format!("{:x}", Sha256::digest(b"pdf"));
            return Ok(json!({
                "schema_version": 1,
                "owner_user_id": 7,
                "project_id": project,
                "request_id": request,
                "lease_token": "e".repeat(64),
                "remote_build_id": request,
                "compile_status": "success",
                "version_verified": false,
                "source_digest": null,
                "expires_in_seconds": 120,
                "main_file": "main.tex",
                "artifacts": [{"name": "document.pdf", "sha256": sha, "size_bytes": 3}],
            }));
        }
        if tool.ends_with("paper_read_artifact") {
            return Ok(json!({
                "schema_version": 1,
                "owner_user_id": 7,
                "project_id": project,
                "request_id": request,
                "artifact": "document.pdf",
                "offset": 0,
                "data": "cGRm",
                "eof": true,
            }));
        }
        if tool.ends_with("paper_release_build") {
            return Ok(json!({"released": true}));
        }
        Err(format!("unexpected tool {tool}"))
    }
}

struct RetainingStore;

impl PaperBuildStore for RetainingStore {
    fn command(&self, operation: &str, payload: &Value) -> Result<Value, String> {
        match operation {
            "paper.document.register" => Ok(json!({"document_id": "d".repeat(64)})),
            "paper.document.request" => Ok(json!({"generation": 1})),
            "paper.artifact.prepare" => Ok(json!({"next_sequence": 0})),
            "paper.artifact.append" => Ok(json!({"next_sequence": 1})),
            "paper.artifact.seal" => Ok(json!({"sealed": true})),
            "paper.document.finish" => Ok(json!({
                "current": true,
                "published": payload.get("proof").is_some(),
            })),
            "paper.document.abandon" => Ok(json!({"abandoned": true})),
            other => Err(format!("unexpected operation {other}")),
        }
    }
}

impl TaskExecutionPort for FakeExecution {
    fn start_task(&self, _owner: i64, _body: &Value) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_unavailable",
            "Execution unavailable",
            "fixture",
        ))
    }

    fn abort_task(&self, _owner: i64, _task: &str) -> Result<Value, TaskExecutionFailure> {
        Err(TaskExecutionFailure::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_unavailable",
            "Execution unavailable",
            "fixture",
        ))
    }

    fn run_paper_build(
        &self,
        request: &PaperBuildExecutionRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        let build = OverleafPaperBuildRequest {
            owner_user_id: request.owner_user_id as u64,
            conversation_id: request.conversation_id.clone(),
            project_id: request.project_id.clone(),
            mcp_server: request.mcp_server.clone(),
            main_file: request.main_file.clone(),
            label: request.main_file.clone(),
            build_id: "b".repeat(32),
            now_ms: 1_800_000_000_000,
        };
        run_overleaf_paper_build(&MockMcp, &RetainingStore, &build).map_err(|error| {
            TaskExecutionFailure::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "paper_build_failed",
                "Paper build failed",
                error.message.clone(),
            )
        })
    }
}

fn principal() -> AuthContext {
    AuthContext {
        key_id: "fixture".into(),
        name: "fixture".into(),
        scopes: ["tasks"].into_iter().map(str::to_owned).collect::<BTreeSet<_>>(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: "7".into(),
        tenant_id: None,
    }
}

fn body() -> Bytes {
    Bytes::from(
        json!({
            "source": "overleaf",
            "conv_id": "conv-paper",
            "request_id": "req-paper",
            "subscriber_id": "sub-paper",
            "project_id": "0123456789abcdef01234567",
            "mcp_server": "overleaf",
            "main_file": "main.tex",
        })
        .to_string(),
    )
}

async fn post(routes: &NativeRoutes) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/builds",
            None,
            &headers,
            body(),
            Some(&principal()),
            "paper-route-test",
        )
        .await
        .expect("route must be handled");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn post_paper_builds_delegates_and_returns_the_retained_receipt() {
    let routes = NativeRoutes::with_store(Arc::new(Store))
        .with_task_execution(Arc::new(FakeExecution));
    let (status, body) = post(&routes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["published"], true, "{body}");
    assert_eq!(body["data"]["task_id"], "b".repeat(32));
    assert_eq!(body["data"]["receipt"]["status"], "success");
    assert_eq!(body["data"]["receipt"]["target"], "overleaf");
}

#[tokio::test]
async fn post_paper_builds_fails_closed_without_the_execution_owner() {
    let routes = NativeRoutes::with_store(Arc::new(Store));
    let (status, body) = post(&routes).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body.to_string().contains("paper_runtime_unavailable"),
        "{body}"
    );
}

#[tokio::test]
async fn post_paper_builds_rejects_local_source_before_delegation() {
    let routes = NativeRoutes::with_store(Arc::new(Store)).with_task_execution(Arc::new(
        FakeExecution,
    ));
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/builds",
            None,
            &headers,
            Bytes::from(
                json!({
                    "source": "local",
                    "conv_id": "conv-paper",
                    "request_id": "req-paper",
                    "subscriber_id": "sub-paper",
                })
                .to_string(),
            ),
            Some(&principal()),
            "paper-route-test",
        )
        .await
        .expect("route must be handled");
    assert_eq!(response.status(), StatusCode::CONFLICT);
}
