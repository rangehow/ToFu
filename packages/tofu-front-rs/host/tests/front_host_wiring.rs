//! Comprehensive behavioral integration tests for W3 `tofu-front-host` route,
//! bridge, scheduler, PushHub, SQL Sidecar, and autopilot wiring.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{HeaderValue, CONTENT_TYPE};
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_browser::bridge::{BridgePort, BrowserBridge};
use tofu_browser::protocol::{ALL_CAPABILITIES, PROTOCOL_VERSION};
use tofu_contracts::generated_events_v1::ContractedPushFrame;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::push::client::{Outgoing, PushClient};
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::execution::{TaskExecutionFailure, TaskExecutionPort};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

fn principal(owner_id: i64, key_id: &str, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: key_id.to_owned(),
        name: format!("user-{owner_id}"),
        scopes: scopes
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_id),
        account_user_id: owner_id.to_string(),
        tenant_id: None,
    }
}

async fn dispatch_json(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<Value>,
    auth: Option<&AuthContext>,
) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    for (k, v) in extra_headers {
        headers.insert(
            http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    let bytes = if let Some(val) = body {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Bytes::from(val.to_string())
    } else {
        Bytes::new()
    };
    let resp = routes
        .handle(
            &method,
            path,
            query,
            &headers,
            bytes,
            auth,
            "w3-wiring-test",
        )
        .await
        .unwrap_or_else(|| panic!("route {method} {path} returned None"));
    let status = resp.status();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, parsed)
}

fn drain_push_frames(client: &PushClient) -> Vec<Value> {
    let mut out = Vec::new();
    while let Some(Outgoing::Text(text)) = client.try_next() {
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            out.push(val);
        }
    }
    out
}

#[derive(Default)]
struct WiringMockStore {
    conversations: Mutex<HashMap<(i64, String), Value>>,
    records: Mutex<HashMap<(String, String), (i64, Value)>>,
    tasks: Mutex<HashMap<(i64, String), Value>>,
    autopilot_markers: Mutex<HashMap<(i64, String), Value>>,
    queue_items: Mutex<HashMap<(i64, String), Vec<Value>>>,
    oauth_secrets: Mutex<Vec<Value>>,
    integration_rows: Mutex<HashMap<(i64, String, String), Value>>,
    commands: Mutex<Vec<(String, Map<String, Value>)>>,
    sql_sidecar_unsupported: Mutex<bool>,
    archive_summaries: Mutex<Vec<Value>>,
    rule_board_mutate_calls: Mutex<usize>,
}

impl ApiStoragePort for WiringMockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "conversation.get" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(owner, cid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "record.get" => {
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                Ok(match self.records.lock().unwrap().get(&(ns, key)) {
                    Some((ver, val)) => json!({"version": ver, "value": val}),
                    None => Value::Null,
                })
            }
            "record.list" => {
                let ns = payload["namespace"].as_str().unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let rows: Vec<Value> = self
                    .records
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((r_ns, r_key), _)| r_ns == ns && r_key.starts_with(prefix))
                    .map(|((_, r_key), (ver, val))| {
                        json!({"key": r_key, "version": ver, "value": val})
                    })
                    .collect();
                Ok(Value::Array(rows))
            }
            "scheduler.task.get" => {
                let tid = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .tasks
                    .lock()
                    .unwrap()
                    .get(&(owner, tid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "worker_job.active.list" => Ok(json!([])),
            "queue.list" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Array(
                    self.queue_items
                        .lock()
                        .unwrap()
                        .get(&(owner, cid.to_owned()))
                        .cloned()
                        .unwrap_or_default(),
                ))
            }
            "queue.autopilot.get" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .autopilot_markers
                    .lock()
                    .unwrap()
                    .get(&(owner, cid.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "model_routing.secret.list" => {
                Ok(Value::Array(self.oauth_secrets.lock().unwrap().clone()))
            }
            "turn.compaction.load_slice" => {
                if *self.sql_sidecar_unsupported.lock().unwrap() {
                    return Err(RouteStorageError::new(
                        "database_unsupported",
                        "turn.compaction.load_slice is unsupported on SQL Sidecar",
                        false,
                        None,
                        None,
                    ));
                }
                Ok(json!({
                    "episodes": [],
                    "eras": [],
                    "rule_board": {},
                    "rule_board_revision": 0,
                }))
            }
            "compaction_archive.list" => {
                Ok(Value::Array(self.archive_summaries.lock().unwrap().clone()))
            }
            "integration.workspace.get" => {
                let root = payload["project_root"].as_str().unwrap_or("").to_owned();
                let tid = payload["task_id"].as_str().unwrap_or("").to_owned();
                Ok(self
                    .integration_rows
                    .lock()
                    .unwrap()
                    .get(&(owner, root, tid))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.list" => Ok(json!([])),
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.commands
            .lock()
            .unwrap()
            .push((operation.to_owned(), payload.clone()));
        let owner = payload
            .get("user_id")
            .or_else(|| payload.get("owner_user_id"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        match operation {
            "conversation.settings.update" | "conversation.metadata.update" => {
                let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                let exists = self
                    .conversations
                    .lock()
                    .unwrap()
                    .contains_key(&(owner, cid.to_owned()));
                if exists {
                    Ok(json!({ "applied": true, "missing": false }))
                } else {
                    Ok(json!({ "applied": false, "missing": true }))
                }
            }
            "queue.autopilot.arm" => {
                let cid = payload["conv_id"].as_str().unwrap_or("").to_owned();
                let qid = payload["queue_id"].as_str().unwrap_or("").to_owned();
                let config = payload.get("config").cloned().unwrap_or_else(|| json!({}));
                let mut markers = self.autopilot_markers.lock().unwrap();
                if let Some(existing) = markers.get(&(owner, cid.clone())) {
                    return Ok(json!({
                        "armed": false,
                        "queueId": existing["queueId"],
                        "config": existing["config"],
                        "createdAt": existing["createdAt"],
                    }));
                }
                let marker = json!({
                    "queueId": qid,
                    "userId": owner,
                    "config": config,
                    "createdAt": 1_700_000_000_000i64,
                });
                markers.insert((owner, cid), marker.clone());
                Ok(json!({
                    "armed": true,
                    "queueId": marker["queueId"],
                    "config": marker["config"],
                    "createdAt": marker["createdAt"],
                }))
            }
            "queue.autopilot.clear" => {
                let cid = payload["conv_id"].as_str().unwrap_or("").to_owned();
                let removed = self
                    .autopilot_markers
                    .lock()
                    .unwrap()
                    .remove(&(owner, cid))
                    .is_some();
                Ok(json!({ "cleared": removed }))
            }
            "queue.kind.clear" => {
                let cid = payload["conv_id"].as_str().unwrap_or("").to_owned();
                let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
                let mut queues = self.queue_items.lock().unwrap();
                let list = queues.entry((owner, cid)).or_default();
                let before = list.len();
                list.retain(|row| row.get("kind").and_then(Value::as_str) != Some(kind));
                let cleared = before - list.len();
                Ok(json!({ "cleared": cleared }))
            }
            "record.put" => {
                let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                let key = payload["key"].as_str().unwrap_or("").to_owned();
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut recs = self.records.lock().unwrap();
                let next_ver = recs
                    .get(&(ns.clone(), key.clone()))
                    .map_or(1, |(v, _)| v + 1);
                recs.insert((ns, key), (next_ver, val));
                Ok(json!({ "ok": true, "version": next_ver }))
            }
            "turn.rule_board.mutate" => {
                *self.rule_board_mutate_calls.lock().unwrap() += 1;
                if *self.sql_sidecar_unsupported.lock().unwrap() {
                    return Err(RouteStorageError::new(
                        "database_unsupported",
                        "turn.rule_board.mutate is unsupported on SQL Sidecar",
                        false,
                        None,
                        None,
                    ));
                }
                Ok(json!({ "ok": true }))
            }
            "integration.workspace.discard" => {
                let root = payload["project_root"].as_str().unwrap_or("").to_owned();
                let tid = payload["task_id"].as_str().unwrap_or("").to_owned();
                if let Some(row) = self
                    .integration_rows
                    .lock()
                    .unwrap()
                    .get_mut(&(owner, root, tid))
                {
                    row["state"] = json!("discarded");
                }
                Ok(json!({ "ok": true }))
            }
            "scheduler.task.record_result" | "scheduler.task.update" => Ok(json!({ "ok": true })),
            _ => Ok(json!({ "ok": true })),
        }
    }
}

struct MockWriteApprovalPort {
    calls: Mutex<Vec<(i64, String, String)>>,
    mode: Mutex<&'static str>,
}

impl TaskExecutionPort for MockWriteApprovalPort {
    fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
        unreachable!()
    }

    fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
        unreachable!()
    }

    fn answer_human_guidance(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        self.calls
            .lock()
            .unwrap()
            .push((owner, guidance_id.to_owned(), response.to_owned()));
        match *self.mode.lock().unwrap() {
            "ok" => {
                let parsed: Value = serde_json::from_str(response).unwrap_or(Value::Null);
                Ok(json!({
                    "resolved": true,
                    "approvalId": guidance_id,
                    "approved": parsed["approved"],
                }))
            }
            "not_found" => Err(TaskExecutionFailure::new(
                StatusCode::NOT_FOUND,
                "approval_not_found",
                "Not Found",
                "Approval not found or expired",
            )),
            _ => Err(TaskExecutionFailure::new(
                StatusCode::CONFLICT,
                "approval_already_resolved",
                "Conflict",
                "Approval was already settled",
            )),
        }
    }

    fn update_project_integration_refs(
        &self,
        _owner: i64,
        _project: &std::path::Path,
        _action: tofu_project::git_lanes_engine::IntegrationRefAction,
    ) -> Result<Value, TaskExecutionFailure> {
        Ok(json!({ "ok": true, "promoted": true }))
    }
}

// ── 1. Write-approval forwarding ─────────────────────────────────────────────

#[tokio::test]
async fn write_approval_forwards_to_task_execution_port_and_maps_outcomes() {
    let store = Arc::new(WiringMockStore::default());
    let auth = principal(7, "k1", &["admin", "chat"]);

    // Without task execution port -> honest 404.
    let routes_no_port = NativeRoutes::with_store(store.clone());
    let (status, _) = dispatch_json(
        &routes_no_port,
        Method::POST,
        "/api/v4/project/write-approval",
        None,
        &[],
        Some(json!({ "approvalId": "ap-1", "approved": true })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // With task execution port attached -> forwards structured payload and maps 200 / 404 / 409 / 400.
    let port = Arc::new(MockWriteApprovalPort {
        calls: Mutex::new(Vec::new()),
        mode: Mutex::new("ok"),
    });
    let routes = NativeRoutes::with_store(store).with_task_execution(port.clone());

    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/write-approval",
        None,
        &[],
        Some(json!({ "approvalId": "ap-42", "approved": true })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unexpected response: {body}");
    assert_eq!(body["data"]["resolved"], true);
    assert_eq!(body["data"]["approvalId"], "ap-42");
    assert_eq!(body["data"]["approved"], true);
    {
        let calls = port.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, 7);
        assert_eq!(calls[0].1, "ap-42");
        let forwarded: Value = serde_json::from_str(&calls[0].2).unwrap();
        assert_eq!(forwarded["kind"], "write_approval");
        assert_eq!(forwarded["approved"], true);
    }

    // Invalid `approved` type -> 400.
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/write-approval",
        None,
        &[],
        Some(json!({ "approvalId": "ap-42", "approved": "yes" })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Port returns 404 -> 404 RFC 7807.
    *port.mode.lock().unwrap() = "not_found";
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/write-approval",
        None,
        &[],
        Some(json!({ "approvalId": "ap-expired", "approved": false })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "approval_not_found");

    // Port returns 409 -> 409 RFC 7807.
    *port.mode.lock().unwrap() = "conflict";
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/write-approval",
        None,
        &[],
        Some(json!({ "approvalId": "ap-done", "approved": true })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "approval_already_resolved");
}

// ── 2. Gitignore suggestions/accept/dismiss + project/status?conv_id=... ─────

#[tokio::test]
async fn gitignore_probe_accept_dismiss_owner_isolation_and_project_status_metrics() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("proj");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    std::fs::create_dir_all(repo.join(".tofu")).unwrap();
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(repo.join("docs/guide.md"), "# Guide\n").unwrap();
    std::fs::write(
        repo.join(".tofu/modifications.journal"),
        "{\"op\":\"write\",\"path\":\"src/main.rs\"}\n{\"op\":\"write\",\"path\":\"docs/guide.md\"}\n",
    )
    .unwrap();
    std::fs::write(repo.join(".gitignore"), "already_ignored_dir/\n").unwrap();

    // Create 3 large (>1000 entries) top-level non-source directories.
    for dir_name in ["already_ignored_dir", "huge_artifacts", "dismiss_me_dir"] {
        let d = repo.join(dir_name);
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..1005 {
            std::fs::write(d.join(format!("f_{i}.dat")), b"x").unwrap();
        }
    }

    let store = Arc::new(WiringMockStore::default());
    let repo_str = repo.to_string_lossy().into_owned();
    store.conversations.lock().unwrap().insert(
        (1, "conv-proj-1".to_owned()),
        json!({
            "metadata": {
                "id": "conv-proj-1",
                "settings": { "projectPath": repo_str }
            }
        }),
    );

    let routes = NativeRoutes::with_store(store);
    let owner1 = principal(1, "k1", &["admin", "chat"]);
    let owner2 = principal(2, "k2", &["admin", "chat"]);

    let q = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("projectPath", &repo_str)
        .finish();

    // 1. GET /gitignore/suggestions probes real large dirs and respects existing .gitignore!
    let (status, body) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/project/gitignore/suggestions",
        Some(&q),
        &[],
        None,
        Some(&owner1),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let suggested_dirs: Vec<String> = body["data"]["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["dir"].as_str().map(str::to_owned))
        .collect();
    assert!(
        suggested_dirs.contains(&"huge_artifacts".to_owned()),
        "expected huge_artifacts in {suggested_dirs:?}"
    );
    assert!(
        suggested_dirs.contains(&"dismiss_me_dir".to_owned()),
        "expected dismiss_me_dir in {suggested_dirs:?}"
    );
    assert!(
        !suggested_dirs.contains(&"already_ignored_dir".to_owned()),
        "already-gitignored dir must not be suggested: {suggested_dirs:?}"
    );

    // 2. POST /gitignore/accept appends accepted entry to .gitignore and rejects unknown entries!
    let (status, accept_body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/gitignore/accept",
        None,
        &[],
        Some(json!({
            "projectPath": repo_str,
            "dirs": ["huge_artifacts", "not_suggested_dir"]
        })),
        Some(&owner1),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accept_body}");
    assert_eq!(accept_body["data"]["added"], json!(["huge_artifacts"]));
    assert_eq!(accept_body["data"]["skipped_existing"], json!([]));
    assert_eq!(accept_body["data"]["unknown"], json!(["not_suggested_dir"]));
    let gi_contents = std::fs::read_to_string(repo.join(".gitignore")).unwrap();
    assert!(
        gi_contents.contains("huge_artifacts/"),
        ".gitignore must contain accepted entry: {gi_contents}"
    );

    // 3. POST /gitignore/dismiss hides entry for owner1, while owner2 still sees it (owner-scoped!).
    let (status, dismiss_body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/gitignore/dismiss",
        None,
        &[],
        Some(json!({
            "projectPath": repo_str,
            "dirs": ["dismiss_me_dir"]
        })),
        Some(&owner1),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dismiss_body}");
    assert_eq!(dismiss_body["data"]["removed"], json!(["dismiss_me_dir"]));

    let (_, after_owner1) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/project/gitignore/suggestions",
        Some(&q),
        &[],
        None,
        Some(&owner1),
    )
    .await;
    let dirs1: Vec<String> = after_owner1["data"]["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["dir"].as_str().map(str::to_owned))
        .collect();
    assert!(
        dirs1.is_empty(),
        "owner1 accepted + dismissed all suggestions, got {dirs1:?}"
    );

    let (_, after_owner2) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/project/gitignore/suggestions",
        Some(&q),
        &[],
        None,
        Some(&owner2),
    )
    .await;
    let dirs2: Vec<String> = after_owner2["data"]["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["dir"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        dirs2,
        vec!["dismiss_me_dir".to_owned()],
        "owner2 must still see un-ignored dismiss_me_dir while huge_artifacts is now in .gitignore"
    );

    // 4. GET /api/v4/project/status?conv_id=... computes real bounded project metrics!
    let (status, status_body) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/project/status",
        Some("conv_id=conv-proj-1"),
        &[],
        None,
        Some(&owner1),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{status_body}");
    let data = &status_body["data"];
    assert_eq!(data["path"], repo_str);
    assert!(data["fileCount"].as_u64().unwrap() >= 2, "got {data}");
    assert!(data["dirCount"].as_u64().unwrap() >= 2, "got {data}");
    assert!(data["totalSize"].as_u64().unwrap() > 0, "got {data}");
    assert_eq!(data["languages"]["Rust"], 1);
    assert_eq!(data["languages"]["Markdown"], 1);
    assert!(data["scannedAt"].as_f64().unwrap() > 0.0);
    assert_eq!(data["modificationsCount"], 2);
}

// ── 3 & 9. Browser adapters/status telemetry + auth-sources/{domain}/login ───

#[tokio::test]
async fn browser_adapters_status_and_auth_sources_login_with_live_bridge() {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = data_dir.join("config");
    let packs_dir = config_dir.join("site_packs");
    std::fs::create_dir_all(&packs_dir).unwrap();
    // Seed a deterministic user site pack so adapters count/available_count are independent of checkout packs.
    std::fs::write(
        packs_dir.join("demo_pack.json"),
        serde_json::to_vec(&json!({
            "id": "demo_pack",
            "name": "Demo Pack",
            "version": 1,
            "domains": ["example.com"],
            "auth": {
                "project": true,
                "login_url": "https://example.com/signin",
                "fields": [
                    { "name": "session_id", "importance": "required" }
                ]
            },
            "operations": [
                {
                    "name": "read_page",
                    "description": "Read page",
                    "access": "read",
                    "steps": [{ "do": "navigate", "url": "https://example.com" }]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let bridge = BrowserBridge::new(config_dir.clone());
    let store = Arc::new(WiringMockStore::default());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(&data_dir)
        .with_project_root(tmp.path())
        .with_browser_bridge(Arc::clone(&bridge) as Arc<dyn BridgePort>);

    let owner = principal(91, "owner-91", &["admin", "chat"]);
    let bridge_auth = principal(91, "bridge-91", &["agents:bridge"]);
    let bad_scope_auth = principal(91, "no-bridge-91", &["chat"]);

    // 1. Disconnected: auth-sources/login returns 503 unavailable and records lastFallback.
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        None,
        &[],
        Some(json!({ "timeout": 30 })),
        Some(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "unavailable");

    // 2. Unauthorized poll records lockedOutClients; protocol v1 poll records incompatibleClients!
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/browser/poll",
        None,
        &[],
        Some(json!({ "clientId": "locked-ext", "profile": "p", "protocolVersion": 2, "capabilities": ["tabs"], "results": [] })),
        Some(&bad_scope_auth),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/browser/poll",
        None,
        &[],
        Some(json!({ "clientId": "old-ext", "profile": "p", "protocolVersion": 1, "capabilities": ["tabs"], "results": [] })),
        Some(&bridge_auth),
    )
    .await;
    assert_eq!(status, StatusCode::UPGRADE_REQUIRED);

    let (status, br_status) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/browser/status",
        None,
        &[],
        None,
        Some(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(br_status["data"]["connected"], false);
    assert!(
        br_status["data"]["lockedOutClients"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["client_id"] == "locked-ext"),
        "expected locked-ext in lockedOutClients: {}",
        br_status["data"]
    );
    assert!(
        br_status["data"]["incompatibleClients"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["client_id"] == "old-ext"),
        "expected old-ext in incompatibleClients: {}",
        br_status["data"]
    );
    assert_eq!(br_status["data"]["lastFallback"]["host"], "example.com");

    // 3. Connect a live extension client via real `BrowserBridge` that answers `cookie_presence`.
    let bridge_worker = Arc::clone(&bridge);
    let stop_worker = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_worker);
    let worker = std::thread::spawn(move || {
        let mut pending_results: Vec<Value> = Vec::new();
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            let poll_body = json!({
                "clientId": "ext-live-91",
                "profile": "default",
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": ALL_CAPABILITIES,
                "chromeMajor": 131,
                "extVersion": "2.4.0",
                "results": pending_results,
            });
            pending_results = Vec::new();
            match bridge_worker.poll(91, &poll_body) {
                Ok(resp) => {
                    if let Some(cmds) = resp["commands"].as_array() {
                        for cmd in cmds {
                            if let Some(id) = cmd["id"].as_str() {
                                pending_results.push(json!({
                                    "id": id,
                                    "result": [
                                        { "domain": "example.com", "name": "session_id" }
                                    ],
                                    "error": Value::Null,
                                }));
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Wait for client registration.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if bridge.select_device(91, Some("ext-live-91")).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(bridge.select_device(91, Some("ext-live-91")).is_ok());

    // 4. GET /api/v4/browser/adapters?clientId=ext-live-91 succeeds with real `available_count` > 0!
    let (status, adapters) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/browser/adapters",
        Some("clientId=ext-live-91"),
        &[],
        None,
        Some(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{adapters}");
    let count = adapters["data"]["count"].as_u64().unwrap();
    let avail = adapters["data"]["available_count"].as_u64().unwrap();
    assert!(
        count >= 1 && avail >= 1,
        "expected available adapters: {adapters}"
    );
    let demo = adapters["data"]["adapters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "demo_pack")
        .expect("demo_pack adapter present");
    assert_eq!(demo["health"]["healthy"], true);
    assert_eq!(demo["health"]["client_id"], "ext-live-91");

    // Wrong clientId still returns 400.
    let (status, _) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/browser/adapters",
        Some("clientId=not-connected"),
        &[],
        None,
        Some(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 5. POST /api/v4/auth-sources/example.com/login drives live `cookie_presence` and succeeds!
    let (status, login_resp) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/auth-sources/example.com/login",
        None,
        &[],
        Some(json!({ "timeout": 30, "clientId": "ext-live-91" })),
        Some(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{login_resp}");
    assert_eq!(login_resp["data"]["ok"], true);
    assert_eq!(login_resp["data"]["live_session"], true);
    assert_eq!(login_resp["data"]["status"], "authenticated");
    assert_eq!(login_resp["data"]["client_id"], "ext-live-91");
    assert_eq!(login_resp["data"]["matched"], json!(["session_id"]));

    // 6. GET /api/v4/browser/status reports live connected telemetry, totalCommands >= 1, leases!
    let (status, live_status) = dispatch_json(
        &routes,
        Method::GET,
        "/api/v4/browser/status",
        None,
        &[],
        None,
        Some(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{live_status}");
    assert_eq!(live_status["data"]["connected"], true);
    assert!(live_status["data"]["totalCommands"].as_u64().unwrap() >= 1);
    assert_eq!(live_status["data"]["leases"].as_array().unwrap().len(), 1);
    assert_eq!(live_status["data"]["leases"][0]["client_id"], "ext-live-91");

    stop_worker.store(true, std::sync::atomic::Ordering::Relaxed);
    bridge.close();
    let _ = worker.join();
}

// ── 5. Scheduler manual command/shell trigger ────────────────────────────────

#[tokio::test]
async fn scheduler_manual_trigger_executes_command_and_shell_tasks_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(WiringMockStore::default());
    store.tasks.lock().unwrap().insert(
        (5, "cmd-ok".to_owned()),
        json!({
            "id": "cmd-ok",
            "user_id": 5,
            "task_type": "command",
            "command": "printf 'hello-from-command'",
            "project_path": tmp.path().to_string_lossy(),
            "execution_count": 2,
        }),
    );
    store.tasks.lock().unwrap().insert(
        (5, "shell-bad".to_owned()),
        json!({
            "id": "shell-bad",
            "user_id": 5,
            "task_type": "shell",
            "command": "sudo reboot",
        }),
    );

    let routes = NativeRoutes::with_store(store.clone()).with_project_root(tmp.path());
    let admin = principal(5, "adm", &["admin"]);
    let non_admin = principal(5, "usr", &["chat"]);

    // Non-admin -> 403.
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/scheduler/tasks/cmd-ok/trigger",
        None,
        &[],
        None,
        Some(&non_admin),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Safe command task -> 200 OK with real stdout + durable result & metadata commands!
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/scheduler/tasks/cmd-ok/trigger",
        None,
        &[],
        None,
        Some(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["ok"], true);
    assert_eq!(body["data"]["status"], "ok");
    assert_eq!(body["data"]["output"], "hello-from-command");
    assert!(body["data"]["execution_task_id"]
        .as_str()
        .unwrap()
        .starts_with("sched-cmd-manual:cmd-ok:"));
    {
        let cmds = store.commands.lock().unwrap();
        assert!(cmds
            .iter()
            .any(|(op, p)| op == "scheduler.task.record_result"
                && p["task_id"] == "cmd-ok"
                && p["success"] == true));
        assert!(cmds.iter().any(|(op, p)| op == "scheduler.task.update"
            && p["task_id"] == "cmd-ok"
            && p["execution_count"] == 3));
    }

    // Dangerous shell command -> refused 400.
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/scheduler/tasks/shell-bad/trigger",
        None,
        &[],
        None,
        Some(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

// ── 6. PushHub emitters matching ContractedPushFrame ─────────────────────────

#[tokio::test]
async fn push_hub_emits_contracted_notify_oauth_and_project_frames() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("push_proj");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();

    let store = Arc::new(WiringMockStore::default());
    let owner_id = 33i64;
    let norm_proj = repo_str.trim_end_matches('/').to_owned();
    store.conversations.lock().unwrap().insert(
        (owner_id, "conv-push-1".to_owned()),
        json!({
            "metadata": {
                "id": "conv-push-1",
                "title": "Old",
                "settings": { "projectPath": norm_proj }
            }
        }),
    );
    store
        .oauth_secrets
        .lock()
        .unwrap()
        .push(json!({ "provider": "codex", "secret_reference": "oauth_token:codex" }));
    // Seed an active coordination binding + open coordinator report head for mark-read -> project_brain_changed + kind.
    let bind_key = format!("{owner_id}:{}", tofu_bytes_util::sha256_hex_str(&norm_proj));
    store.records.lock().unwrap().insert(
        ("project.coordination.binding.v1".into(), bind_key),
        (
            1,
            json!({
                "user_id": owner_id,
                "projectPath": norm_proj,
                "conversationId": "conv-push-1",
            }),
        ),
    );
    let head_key = format!(
        "{owner_id}:{}",
        tofu_bytes_util::sha256_hex_str(&serde_json::to_string(&norm_proj).unwrap())
    );
    store.records.lock().unwrap().insert(
        ("project.coordinator.reports.v1".into(), head_key),
        (
            1,
            json!({
                "scope": {
                    "owner": owner_id,
                    "projectPath": norm_proj,
                    "coordinatorId": "conv-push-1",
                    "bindingRevision": 1,
                },
                "latest": {
                    "turnId": "turn-9",
                    "ordinal": 4,
                    "kind": "progress",
                },
                "readOrdinal": 1,
            }),
        ),
    );
    store.integration_rows.lock().unwrap().insert(
        (owner_id, norm_proj.clone(), "work-1".to_owned()),
        json!({
            "user_id": owner_id,
            "project_root": norm_proj,
            "task_id": "work-1",
            "workspace_path": repo_str,
            "state": "running",
        }),
    );

    let hub = Arc::new(PushHub::new());
    let client = Arc::new(PushClient::new(
        owner_id.to_string(),
        "req-push".into(),
        256,
    ));
    let sid = hub.register(Arc::clone(&client), hub.generation()).unwrap();
    hub.subscribe(sid, "notify", "*");
    hub.subscribe(sid, "oauth", "*");
    hub.subscribe(sid, "project", "*");

    let port = Arc::new(MockWriteApprovalPort {
        calls: Mutex::new(Vec::new()),
        mode: Mutex::new("ok"),
    });
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path().join("data"))
        .with_push_hub(Arc::clone(&hub))
        .with_task_execution(port);

    let auth_a = principal(owner_id, "actor-a", &["admin", "chat"]);
    let auth_b = principal(owner_id, "actor-b", &["admin", "chat"]);

    // A. `notify` -> `conversation.invalidated`
    let (status, _) = dispatch_json(
        &routes,
        Method::PATCH,
        "/api/v4/conversations/conv-push-1/title",
        None,
        &[],
        Some(json!({ "title": "Renamed" })),
        Some(&auth_a),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let frames = drain_push_frames(&client);
    let inv = frames
        .iter()
        .find(|f| f["type"] == "conversation.invalidated")
        .unwrap_or_else(|| panic!("missing conversation.invalidated in {frames:?}"));
    assert_eq!(inv["channel"], "notify");
    let parsed: ContractedPushFrame = serde_json::from_value(inv.clone()).unwrap();
    assert!(matches!(
        parsed,
        ContractedPushFrame::ConversationInvalidated(_)
    ));

    // B. `oauth` -> `codex.reset_offer.updated`
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/oauth/reset-offer/consume",
        None,
        &[],
        Some(json!({})),
        Some(&auth_a),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let frames = drain_push_frames(&client);
    let reset = frames
        .iter()
        .find(|f| f["type"] == "codex.reset_offer.updated")
        .unwrap_or_else(|| panic!("missing codex.reset_offer.updated in {frames:?}"));
    assert_eq!(reset["channel"], "oauth");
    assert_eq!(reset["taskId"], "codex-reset");
    let parsed: ContractedPushFrame = serde_json::from_value(reset.clone()).unwrap();
    assert!(matches!(
        parsed,
        ContractedPushFrame::CodexResetOfferUpdated(_)
    ));

    // C. `project` -> `path_overlap` (two distinct actors writing the same file!)
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/set",
        None,
        &[],
        Some(json!({ "path": repo_str })),
        Some(&auth_a),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/write",
        None,
        &[("x-tofu-conversation-id", "conv-lane-1")],
        Some(json!({ "path": "shared.txt", "content": "from actor a" })),
        Some(&auth_a),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/write",
        None,
        &[("x-tofu-conversation-id", "conv-lane-2")],
        Some(json!({ "path": "shared.txt", "content": "from actor b" })),
        Some(&auth_b),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let frames = drain_push_frames(&client);
    let overlap = frames
        .iter()
        .find(|f| f["type"] == "path_overlap")
        .unwrap_or_else(|| panic!("missing path_overlap in {frames:?}"));
    assert_eq!(overlap["channel"], "project");
    assert_eq!(overlap["paths"], json!(["shared.txt"]));
    let parsed: ContractedPushFrame = serde_json::from_value(overlap.clone()).unwrap();
    assert!(matches!(parsed, ContractedPushFrame::PathOverlap(_)));

    // D. `project` -> `integration` (integration ref update / promote)
    let (status, _) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/integration/promote",
        None,
        &[],
        Some(json!({ "path": repo_str })),
        Some(&auth_a),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let frames = drain_push_frames(&client);
    let integ = frames
        .iter()
        .find(|f| f["type"] == "integration")
        .unwrap_or_else(|| panic!("missing integration frame in {frames:?}"));
    assert_eq!(integ["channel"], "project");
    let parsed: ContractedPushFrame = serde_json::from_value(integ.clone()).unwrap();
    assert!(matches!(parsed, ContractedPushFrame::Integration(_)));

    // E. `project` -> coordinator report mark-read emits contracted `type: "project_brain_changed"` AND preserves `kind`!
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/coordination/reports/read",
        None,
        &[],
        Some(json!({
            "path": repo_str,
            "conversationId": "conv-push-1",
            "bindingRevision": 1,
            "turnId": "turn-9",
        })),
        Some(&auth_a),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let frames = drain_push_frames(&client);
    let brain = frames
        .iter()
        .find(|f| f["type"] == "project_brain_changed")
        .unwrap_or_else(|| panic!("missing project_brain_changed in {frames:?}"));
    assert_eq!(brain["kind"], "coordinator_report");
    let parsed: ContractedPushFrame = serde_json::from_value(brain.clone()).unwrap();
    assert!(matches!(
        parsed,
        ContractedPushFrame::ProjectBrainChanged(_)
    ));
}

// ── 7. projects/memory.rs SQL Sidecar `database_unsupported` handling ────────

#[tokio::test]
async fn project_memory_handles_sql_sidecar_database_unsupported_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("sql_mem_proj");
    std::fs::create_dir_all(&proj).unwrap();
    let proj_str = proj.to_string_lossy().into_owned();

    let store = Arc::new(WiringMockStore::default());
    *store.sql_sidecar_unsupported.lock().unwrap() = true;
    store.conversations.lock().unwrap().insert(
        (42, "coord-sql-1".to_owned()),
        json!({
            "metadata": {
                "id": "coord-sql-1",
                "settings": { "projectPath": proj_str }
            }
        }),
    );
    store.records.lock().unwrap().insert(
        (
            "project.coordination.binding.v1".into(),
            format!("42:{}", tofu_bytes_util::sha256_hex_str(&proj_str)),
        ),
        (
            1,
            json!({
                "user_id": 42,
                "projectPath": proj_str,
                "conversationId": "coord-sql-1",
            }),
        ),
    );
    store.archive_summaries.lock().unwrap().push(json!({
        "id": "arch-1",
        "summary": "SQL Sidecar fallback compaction archive summary with sufficient length."
    }));

    let routes = NativeRoutes::with_store(store.clone());
    let auth = principal(42, "k42", &["projects", "conversations"]);

    // 1. Rule mutation succeeds (200 OK) with honest `ruleBoardMirror.status == "unsupported"`.
    let (status, body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory",
        None,
        &[],
        Some(json!({
            "path": proj_str,
            "action": "rule",
            "op": "set",
            "key": "sql.rule",
            "value": "Degrade gracefully on SQL Sidecar"
        })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["ruleBoardMirror"]["status"], "unsupported");
    assert_eq!(
        body["data"]["ruleBoardMirror"]["code"],
        "database_unsupported"
    );

    // 2. Memory sync falls back cleanly to compaction_archive.list and reports degraded metadata.
    let (status, sync_body) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/project/memory/sync",
        None,
        &[],
        Some(json!({ "path": proj_str })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sync_body}");
    assert_eq!(
        sync_body["data"]["storageSync"]["code"],
        "database_unsupported"
    );
    assert_eq!(
        sync_body["data"]["storageSync"]["mode"],
        "fallback_compaction_archive"
    );
    assert!(
        !sync_body["data"]["report"]["created_ids"]
            .as_array()
            .unwrap()
            .is_empty(),
        "fallback compaction archive must crystallize into project memory"
    );
}

// ── 8. Chat autopilot arm / disarm durable queue wiring ──────────────────────

#[tokio::test]
async fn chat_autopilot_arm_and_disarm_update_durable_queue_markers_and_continuations() {
    let store = Arc::new(WiringMockStore::default());
    let owner_id = 17i64;
    store.conversations.lock().unwrap().insert(
        (owner_id, "conv-ap-1".to_owned()),
        json!({ "metadata": { "id": "conv-ap-1", "settings": {} } }),
    );
    let routes = NativeRoutes::with_store(store.clone());
    let auth = principal(owner_id, "k17", &["admin", "chat"]);

    // 1. Arm creates durable autopilot marker and reports truthful fields.
    let (status, arm1) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/chat/autopilot/arm",
        None,
        &[],
        Some(json!({ "convId": "conv-ap-1" })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{arm1}");
    assert_eq!(arm1["data"]["armed"], true);
    assert_eq!(arm1["data"]["markerAdded"], true);
    assert_eq!(arm1["data"]["continuationQueued"], true);
    assert_eq!(arm1["data"]["deferred"], false);
    assert_eq!(arm1["data"]["settingPersisted"], true);
    let qid = arm1["data"]["queueId"].as_str().unwrap().to_owned();
    assert!(qid.starts_with("ap_"));

    // 2. Re-arming when marker already exists preserves queueId and sets markerAdded=false.
    let (status, arm2) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/chat/autopilot/arm",
        None,
        &[],
        Some(json!({ "convId": "conv-ap-1" })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{arm2}");
    assert_eq!(arm2["data"]["markerAdded"], false);
    assert_eq!(arm2["data"]["continuationQueued"], true);
    assert_eq!(arm2["data"]["queueId"], qid);

    // 3. Seed 2 queued autopilot continuations + 1 real user message; disarm clears ONLY autopilot!
    store.queue_items.lock().unwrap().insert(
        (owner_id, "conv-ap-1".to_owned()),
        vec![
            json!({ "id": "q-ap-1", "kind": "autopilot" }),
            json!({ "id": "q-ap-2", "kind": "autopilot" }),
            json!({ "id": "q-real-1", "kind": "real" }),
        ],
    );
    let (status, disarm) = dispatch_json(
        &routes,
        Method::POST,
        "/api/v4/chat/autopilot/disarm",
        None,
        &[],
        Some(json!({ "convId": "conv-ap-1" })),
        Some(&auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{disarm}");
    assert_eq!(disarm["data"]["disarmed"], true);
    assert_eq!(disarm["data"]["markerCleared"], true);
    assert_eq!(disarm["data"]["queuedContinuationsCleared"], 2);
    assert_eq!(disarm["data"]["settingPersisted"], true);
    assert_eq!(disarm["data"]["modeEnabled"], false);
    // Verify real user queue item was untouched while autopilot marker was removed.
    assert!(!store
        .autopilot_markers
        .lock()
        .unwrap()
        .contains_key(&(owner_id, "conv-ap-1".to_owned())));
    let remaining = store
        .queue_items
        .lock()
        .unwrap()
        .get(&(owner_id, "conv-ap-1".to_owned()))
        .cloned()
        .unwrap_or_default();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["id"], "q-real-1");
}
