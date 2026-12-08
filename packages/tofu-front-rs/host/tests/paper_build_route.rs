//! HTTP-level contract for `POST /api/v4/paper/builds` after the resident
//! execution port gained the Overleaf build method. The port is faked here:
//! the route must validate the binding, delegate, and return the retained
//! receipt without a 503 fallback.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderValue, CONTENT_TYPE};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::{
    LocalPaperBuildExecutionRequest, PaperBuildControl, PaperBuildExecutionRequest,
    TaskExecutionFailure, TaskExecutionPort,
};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_paper::overleaf_build::OverleafMcp;
use tofu_paper::paper_build::{
    run_overleaf_paper_build, OverleafPaperBuildRequest, PaperBuildStore,
};

struct Store {
    project_root: std::path::PathBuf,
    records: Mutex<HashMap<(String, String), (Value, i64)>>,
    lose_detach_receipt: AtomicBool,
}

impl ApiStoragePort for Store {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "conversation.get" {
            return Ok(json!({
                "metadata": {"settings": {"projectPath": self.project_root.to_string_lossy()}}
            }));
        }
        if operation == "record.get" {
            let namespace = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            return Ok(self
                .records
                .lock()
                .unwrap()
                .get(&(namespace.to_owned(), key.to_owned()))
                .map(|(value, version)| json!({"value": value, "version": version}))
                .unwrap_or(Value::Null));
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "record.put" {
            let namespace = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("");
            let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
            let expected = payload
                .get("expected_version")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let mut records = self.records.lock().unwrap();
            let current = records
                .get(&(namespace.to_owned(), key.to_owned()))
                .map(|(_, version)| *version)
                .unwrap_or(0);
            if current != expected {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "record version changed",
                    false,
                    None,
                    None,
                ));
            }
            let value = payload.get("value").cloned().unwrap_or(Value::Null);
            let version = current + 1;
            let lose_receipt =
                value["detached"] == true && self.lose_detach_receipt.swap(false, Ordering::AcqRel);
            records.insert((namespace.to_owned(), key.to_owned()), (value, version));
            if lose_receipt {
                return Err(RouteStorageError::new(
                    "database_unavailable",
                    "Fixture lost the write receipt",
                    true,
                    None,
                    None,
                ));
            }
            return Ok(json!({"version": version}));
        }
        Ok(Value::Null)
    }
}

#[derive(Default)]
struct FakeExecution {
    release_build: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
    started_local: Option<std::sync::mpsc::Sender<()>>,
}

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

    fn run_local_paper_build(
        &self,
        request: &LocalPaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        assert_eq!(request.owner_user_id, 7);
        assert_eq!(request.conversation_id, "conv-paper");
        assert_eq!(request.main_file, "main.tex");
        assert_eq!(request.engine, "auto");
        assert!(std::path::Path::new(&request.project_root)
            .join("main.tex")
            .is_file());
        if let Some(started) = &self.started_local {
            started.send(()).unwrap();
        }
        if let Some(release) = &self.release_build {
            release.lock().unwrap().recv().unwrap();
        }
        if control.cancelled() {
            assert!(control.finish(|| Ok::<_, ()>(Some(()))).unwrap().is_none());
            return Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "paper_build_cancelled",
                "Paper build cancelled",
                "Fixture cancelled",
            ));
        }
        Ok(json!({
            "receipt": {
                "schema_version": 1,
                "owner_user_id": 7,
                "document_id": "d".repeat(64),
                "build_id": "c".repeat(32),
                "target": "host",
                "status": "success",
                "main_file": "main.tex",
                "artifacts": [],
                "diagnostics": [],
            },
            "document_id": "d".repeat(64),
            "generation": 1,
            "published": true,
            "artifacts": ["document.pdf"],
        }))
    }

    fn run_paper_build(
        &self,
        request: &PaperBuildExecutionRequest,
        control: &PaperBuildControl,
    ) -> Result<Value, TaskExecutionFailure> {
        assert!(tofu_contracts::paper_build_viewer::valid_task_id(
            &control.task_id
        ));
        if let Some(release) = &self.release_build {
            release.lock().unwrap().recv().unwrap();
        }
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
        scopes: ["tasks"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>(),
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

async fn wait_task(routes: &NativeRoutes, task_id: &str) -> Value {
    let headers = HeaderMap::new();
    for _ in 0..200 {
        let response = routes
            .handle(
                &Method::GET,
                &format!("/api/v4/paper/builds/tasks/{task_id}"),
                None,
                &headers,
                Bytes::new(),
                Some(&principal()),
                "paper-status-test",
            )
            .await
            .expect("status route must be handled");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if matches!(
            body["data"]["status"].as_str(),
            Some("done" | "error" | "aborted")
        ) {
            return body["data"].clone();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("paper task {task_id} did not settle");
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

fn store_with_root(root: &std::path::Path) -> Arc<Store> {
    std::fs::write(root.join("main.tex"), "\\documentclass{article}").unwrap();
    Arc::new(Store {
        project_root: root.to_path_buf(),
        records: Mutex::new(HashMap::new()),
        lose_detach_receipt: AtomicBool::new(false),
    })
}

#[tokio::test]
async fn post_paper_builds_delegates_and_returns_the_retained_receipt() {
    let root = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(store_with_root(root.path()))
        .with_task_execution(Arc::new(FakeExecution::default()));
    let (status, body) = post(&routes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task_id = body["data"]["task_id"].as_str().unwrap();
    let task = wait_task(&routes, task_id).await;
    assert_eq!(task["published"], true, "{task}");
    assert_eq!(task["receipt"]["status"], "success", "{task}");
    assert_eq!(task["receipt"]["target"], "overleaf", "{task}");
}

#[tokio::test]
async fn post_paper_builds_fails_closed_without_the_execution_owner() {
    let root = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(store_with_root(root.path()));
    let (status, body) = post(&routes).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body.to_string().contains("paper_runtime_unavailable"),
        "{body}"
    );
}

#[tokio::test]
async fn post_paper_builds_rejects_local_without_owned_project() {
    let root = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(store_with_root(root.path()))
        .with_task_execution(Arc::new(FakeExecution::default()));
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
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn post_paper_builds_compiles_an_owned_local_project() {
    let root = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(store_with_root(root.path()))
        .with_task_execution(Arc::new(FakeExecution::default()));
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
                    "project_root": root.path().to_string_lossy(),
                    "main_file": "main.tex",
                })
                .to_string(),
            ),
            Some(&principal()),
            "paper-local-test",
        )
        .await
        .expect("route must be handled");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let task_id = body["data"]["task_id"].as_str().unwrap();
    let task = wait_task(&routes, task_id).await;
    assert_eq!(task["published"], true, "{task}");
    assert_eq!(task["receipt"]["target"], "host", "{task}");
}

async fn post_json(routes: &NativeRoutes, path: &str, body: Value) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let response = routes
        .handle(
            &Method::POST,
            path,
            None,
            &headers,
            Bytes::from(body.to_string()),
            Some(&principal()),
            "paper-task-test",
        )
        .await
        .expect("route must be handled");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn paper_tasks_detach_renew_and_recover_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let store = store_with_root(root.path());
    let (release, proceed) = std::sync::mpsc::channel();
    let execution = FakeExecution {
        release_build: Some(Mutex::new(proceed)),
        ..Default::default()
    };
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_task_execution(Arc::new(execution));
    let (status, body) = post(&routes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task_id = body["data"]["task_id"].as_str().unwrap().to_owned();
    let (status, renewed) = post_json(
        &routes,
        &format!("/api/v4/paper/builds/tasks/{task_id}/renew"),
        json!({"subscriber_id":"sub-paper"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    assert_eq!(renewed["data"]["renewed"], true);
    let expires = renewed["data"]["expires_at_ms"].clone();

    let (status, detached) = post_json(
        &routes,
        &format!("/api/v4/paper/builds/tasks/{task_id}/detach"),
        json!({"subscriber_id": "sub-paper"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detached}");
    assert_eq!(detached["data"]["detached"], true);

    let (status, renewed) = post_json(
        &routes,
        &format!("/api/v4/paper/builds/tasks/{task_id}/renew"),
        json!({"subscriber_id": "sub-paper"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    assert_eq!(renewed["data"]["renewed"], false);

    release.send(()).unwrap();
    let completed = wait_task(&routes, &task_id).await;
    assert_eq!(completed["detached"], true);
    assert_eq!(completed["expires_at_ms"], expires);

    let old = json!({
        "task_id": "pb-restart", "owner_user_id": 7, "conversation_id": "conv-paper",
        "subscriber_id": "sub-paper", "status": "running", "instance": "old-instance",
        "detached": false, "receipt": null, "document_id": null, "build_id": null,
        "error": null,
    });
    store
        .command(
            "record.put",
            &json!({
                "namespace": "paper.build.task.v1",
                "key": "7:pb-restart",
                "expected_version": 0,
                "value": old,
            })
            .as_object()
            .cloned()
            .unwrap(),
            None,
        )
        .unwrap();
    let status_response = routes
        .handle(
            &Method::GET,
            "/api/v4/paper/builds/tasks/pb-restart",
            None,
            &HeaderMap::new(),
            Bytes::new(),
            Some(&principal()),
            "paper-restart-test",
        )
        .await
        .unwrap();
    let bytes = status_response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["data"]["status"], "error");
    assert_eq!(body["data"]["error"], "interrupted by restart");
}

async fn exercise_owned_local_detach(lost_receipt: bool) {
    let root = tempfile::tempdir().unwrap();
    let (release, proceed) = std::sync::mpsc::channel();
    let (started, ready) = std::sync::mpsc::channel();
    let store = store_with_root(root.path());
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_task_execution(Arc::new(FakeExecution {
            release_build: Some(Mutex::new(proceed)),
            started_local: Some(started),
        }));
    let (status, body) = post_json(
        &routes,
        "/api/v4/paper/builds",
        json!({
            "source": "local", "conv_id": "conv-paper", "request_id": "req-local-detach",
            "subscriber_id": "owned", "project_root": root.path().to_string_lossy(),
            "main_file": "main.tex",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task_id = body["data"]["task_id"].as_str().unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();

    let detach_path = format!("/api/v4/paper/builds/tasks/{task_id}/detach");
    let renew_path = format!("/api/v4/paper/builds/tasks/{task_id}/renew");
    let (_, foreign) = post_json(&routes, &detach_path, json!({"subscriber_id":"foreign"})).await;
    assert_eq!(foreign["data"]["detached"], false);
    let (_, renewal) = post_json(&routes, &renew_path, json!({"subscriber_id":"owned"})).await;
    assert_eq!(renewal["data"]["renewed"], true);
    store
        .lose_detach_receipt
        .store(lost_receipt, Ordering::Release);
    let (status, detached) =
        post_json(&routes, &detach_path, json!({"subscriber_id":"owned"})).await;
    if lost_receipt {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{detached}");
    } else {
        assert_eq!(status, StatusCode::OK, "{detached}");
        assert_eq!(detached["data"]["detached"], true);
    }
    let (_, renewal) = post_json(&routes, &renew_path, json!({"subscriber_id":"owned"})).await;
    assert_eq!(renewal["data"]["renewed"], false);

    release.send(()).unwrap();
    let task = wait_task(&routes, task_id).await;
    assert_eq!(task["status"], "aborted", "{task}");
    assert!(task["receipt"].is_null(), "{task}");
}

#[tokio::test]
async fn local_detach_stops_only_the_owned_subscriber_and_fences_publication() {
    exercise_owned_local_detach(false).await;
}

#[tokio::test]
async fn local_detach_reconciles_a_lost_storage_receipt() {
    exercise_owned_local_detach(true).await;
}
