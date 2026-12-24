//! Integration tests for Unified Resource Hub routes (`/api/v4/resources/hub*`):
//! - Aggregated snapshot projection (Home node, storage engine, Google Colab, presets, custom cloud drives)
//! - CRUD lifecycle for custom cloud drives & endpoints with Fernet-bound secret redaction
//! - Embedded-credential rejection & CAS expected_version conflict handling
//! - Live HTTP endpoint probing via ResourceEndpointProbe & local mount path probing
//! - Scope enforcement (`capabilities` vs `admin`) and multi-owner isolation

use http::header::CONTENT_TYPE;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::gdrive::{
    GdriveNetworkError, GdriveReply, GdriveRequest, GdriveTransport,
};
use tofu_front_host::routes::remote_access::RemoteAccessSupervisor;
use tofu_front_host::routes::resource_endpoint_probe::{
    ResourceEndpointNetworkError, ResourceEndpointProbe,
};
use tofu_front_host::routes::resources_hub::CloudDriveTransport;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::ProtectedHosts;

#[path = "support/strict_storage.rs"]
mod strict_storage;

#[derive(Default)]
struct HubMockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
    credentials: Mutex<Vec<Value>>,
    knowledge_docs: Mutex<Vec<Value>>,
    knowledge_by_digest: Mutex<BTreeMap<(i64, String), Value>>,
    unexpected_ops: Mutex<Vec<String>>,
}

impl Drop for HubMockStore {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let unexpected = self.unexpected_ops.lock().unwrap().clone();
        assert!(
            unexpected.is_empty(),
            "HubMockStore observed unexpected storage operations: {unexpected:?}"
        );
    }
}

impl ApiStoragePort for HubMockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        strict_storage::assert_query_operation(operation);
        match operation {
            "record.get" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let guard = self.records.lock().unwrap();
                match guard.get(&(ns.to_owned(), key.to_owned())) {
                    Some((v, ver)) => Ok(json!({ "value": v, "version": ver })),
                    None => Ok(Value::Null),
                }
            }
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(256) as usize;
                let guard = self.records.lock().unwrap();
                let mut rows = Vec::new();
                for ((rns, rkey), (val, ver)) in guard.iter() {
                    if rns == ns && rkey.starts_with(prefix) && rkey.as_str() > after {
                        rows.push(json!({ "key": rkey, "value": val, "version": ver }));
                        if rows.len() >= limit {
                            break;
                        }
                    }
                }
                Ok(Value::Array(rows))
            }
            "model_routing.get" => Ok(Value::Null),
            "credential.list" => {
                let owner_filter = payload
                    .get("owner_user_id")
                    .or_else(|| payload.get("user_id"))
                    .and_then(Value::as_i64);
                let rows: Vec<Value> = self
                    .credentials
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|row| {
                        owner_filter.is_none_or(|want| {
                            row.get("owner_user_id")
                                .or_else(|| row.get("user_id"))
                                .and_then(Value::as_i64)
                                .is_none_or(|got| got == want)
                        })
                    })
                    .cloned()
                    .collect();
                Ok(Value::Array(rows))
            }
            "knowledge.catalog" => Ok(json!({ "total": 0, "documents": [] })),
            "knowledge.document.find_digest" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let sha = payload.get("sha256").and_then(Value::as_str).unwrap_or("");
                let existing = self
                    .knowledge_by_digest
                    .lock()
                    .unwrap()
                    .get(&(owner, sha.to_owned()))
                    .cloned();
                Ok(existing.unwrap_or(Value::Null))
            }
            other => {
                self.unexpected_ops
                    .lock()
                    .unwrap()
                    .push(format!("query:{other}"));
                panic!("unexpected HubMockStore query operation: {other} payload={payload:?}")
            }
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        strict_storage::assert_command_operation(operation);
        match operation {
            "record.put" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut guard = self.records.lock().unwrap();
                let current = guard
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map_or(0, |(_, v)| *v);
                if current != expected {
                    return Err(RouteStorageError::new(
                        "version_conflict",
                        "Version conflict",
                        false,
                        None,
                        None,
                    ));
                }
                let next = current + 1;
                guard.insert((ns.to_owned(), key.to_owned()), (val, next));
                Ok(json!({ "version": next }))
            }
            "record.delete" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                let mut guard = self.records.lock().unwrap();
                guard.remove(&(ns.to_owned(), key.to_owned()));
                Ok(json!({ "deleted": true }))
            }
            "credential.create" => {
                let mut row = Value::Object(payload.clone());
                if let Some(id) = payload.get("credential_id").cloned() {
                    row["id"] = id;
                }
                row["revoked_at"] = Value::Null;
                self.credentials.lock().unwrap().push(row);
                Ok(json!({ "created": true }))
            }
            "knowledge.document.create" => {
                let owner = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let doc = payload
                    .get("document")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let sha = doc
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut by_digest = self.knowledge_by_digest.lock().unwrap();
                if let Some(existing) = by_digest.get(&(owner, sha.clone())) {
                    return Ok(json!({ "inserted": false, "document": existing.clone() }));
                }
                by_digest.insert((owner, sha), doc.clone());
                self.knowledge_docs.lock().unwrap().push(doc.clone());
                Ok(json!({ "inserted": true, "document": doc }))
            }
            other => {
                self.unexpected_ops
                    .lock()
                    .unwrap()
                    .push(format!("command:{other}"));
                panic!("unexpected HubMockStore command operation: {other} payload={payload:?}")
            }
        }
    }
}

struct FakeProbe(StatusCode);

impl ResourceEndpointProbe for FakeProbe {
    fn status<'a>(
        &'a self,
        _owner: u64,
        _url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<StatusCode, ResourceEndpointNetworkError>> + Send + 'a>>
    {
        let code = self.0;
        Box::pin(async move { Ok(code) })
    }
}

fn principal(owner: i64, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner}"),
        name: format!("owner-{owner}"),
        scopes: scopes
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: String::new(),
        tenant_id: None,
    }
}

async fn send_full(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    auth: &AuthContext,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut headers = HeaderMap::new();
    let bytes = match body {
        Some(v) => {
            headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
            bytes::Bytes::from(serde_json::to_vec(&v).unwrap())
        }
        None => bytes::Bytes::new(),
    };
    let resp = routes
        .handle(
            &method,
            path,
            query,
            &headers,
            bytes,
            Some(auth),
            "req-hub-test",
        )
        .await
        .expect("hub route must match");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, resp_headers, parsed)
}

async fn send(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    auth: &AuthContext,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, _headers, parsed) = send_full(routes, method, path, query, auth, body).await;
    (status, parsed)
}

fn assert_hub_problem(
    status: StatusCode,
    headers: &HeaderMap,
    body: &Value,
    expected_status: StatusCode,
    expected_code: &str,
) {
    assert_eq!(status, expected_status, "body={body}");
    assert_eq!(
        headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "application/problem+json",
        "expected RFC 7807 content-type, body={body}"
    );
    assert_eq!(body["status"], expected_status.as_u16(), "body={body}");
    assert_eq!(body["code"], expected_code, "body={body}");
    assert!(
        body["detail"].as_str().is_some_and(|s| !s.is_empty()),
        "expected non-empty problem detail, body={body}"
    );
    assert_eq!(body["requestId"], "req-hub-test", "body={body}");
}

#[tokio::test]
async fn resource_hub_crud_probe_redaction_and_owner_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let mount_tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(&data_dir)
        .with_resource_endpoint_probe(Arc::new(FakeProbe(StatusCode::OK)));

    let admin_a = principal(1, &["capabilities", "admin"]);
    let reader_a = principal(1, &["capabilities"]);
    let admin_b = principal(2, &["capabilities", "admin"]);

    // 1. Initial hub snapshot includes Home node, storage engine, Google Colab & presets.
    let (status, body) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub",
        None,
        &reader_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = &body["data"];
    assert_eq!(data["schema"], "tofu.resource-hub/v1");
    assert_eq!(data["can_manage"], false);
    assert!(data["presets"].as_array().unwrap().len() >= 6);
    let items = data["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["id"] == "colab:managed"));
    assert!(items.iter().any(|i| i["id"] == "storage:home-engine"));

    // 2. Non-admin cannot create custom items (RFC 7807 403).
    let (status, headers, body) = send_full(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &reader_a,
        Some(json!({ "category": "storage", "subtype": "webdav", "name": "Blocked" })),
    )
    .await;
    assert_hub_problem(
        status,
        &headers,
        &body,
        StatusCode::FORBIDDEN,
        "permission_denied",
    );

    // 3. Rejects embedded credentials in URL (RFC 7807 400).
    let (status, headers, body) = send_full(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &admin_a,
        Some(json!({
            "category": "storage",
            "subtype": "webdav",
            "name": "Bad Cred URL",
            "endpoint": "https://alice:hunter2@dav.example.com/files"
        })),
    )
    .await;
    assert_hub_problem(
        status,
        &headers,
        &body,
        StatusCode::BAD_REQUEST,
        "bad_request",
    );

    // 4. Create WebDAV cloud drive with sealed secret — plaintext never echoed.
    let (status, created) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &admin_a,
        Some(json!({
            "id": "dav-work",
            "category": "storage",
            "subtype": "webdav",
            "name": "Nutstore Work Drive",
            "provider": "WebDAV",
            "endpoint": "https://dav.example.com/work",
            "access_mode": "read_write",
            "linked_subscription": "Team Cloud",
            "secret": "super-secret-app-password",
            "tags": ["cloud", "work"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let serialized = serde_json::to_string(&created).unwrap();
    assert!(!serialized.contains("super-secret-app-password"));
    assert_eq!(created["data"]["item"]["has_secret"], true);
    assert_eq!(created["data"]["item"]["version"], 1);

    // 5. Probe HTTP endpoint via ResourceEndpointProbe -> status becomes online + http_status 200.
    let (status, probed) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/dav-work/probe",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(probed["data"]["probe"]["status"], "online");
    assert_eq!(probed["data"]["probe"]["http_status"], 200);
    assert_eq!(probed["data"]["item"]["version"], 2);

    // 6. Local mount drive probe verifies real mounted directory outside protected dirs.
    let mount_dir = mount_tmp.path().join("gdrive-mount");
    std::fs::create_dir_all(&mount_dir).unwrap();
    let (status, _) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &admin_a,
        Some(json!({
            "id": "gdrive-local",
            "category": "storage",
            "subtype": "google_drive",
            "name": "Google Drive (Gemini One)",
            "provider": "Google One",
            "mount_path": mount_dir.to_string_lossy(),
            "linked_subscription": "Gemini AI Pro"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, mount_probe) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/gdrive-local/probe",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mount_probe["data"]["probe"]["status"], "online");

    // 7. Hub summary counts both cloud drives & category filter works.
    let (status, filtered) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub",
        Some("category=storage&q=gemini"),
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["data"]["summary"]["highlights"]["cloud_drives"], 2);
    let matched = filtered["data"]["items"].as_array().unwrap();
    assert!(matched.iter().any(|m| m["id"] == "custom:gdrive-local"));
    assert!(matched.iter().any(|m| m["id"] == "gdrive:managed"));

    // 8. Owner B cannot see, probe, patch, or delete Owner A's custom resources (404 isolation).
    let (status, b_list) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items",
        None,
        &admin_b,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(b_list["data"]["items"].as_array().unwrap().len(), 0);
    let (status, headers, body) = send_full(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_b,
        None,
    )
    .await;
    assert_hub_problem(status, &headers, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, headers, body) = send_full(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/dav-work/probe",
        None,
        &admin_b,
        None,
    )
    .await;
    assert_hub_problem(status, &headers, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, headers, body) = send_full(
        &routes,
        Method::PATCH,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_b,
        Some(json!({ "name": "Hijacked", "expected_version": 2 })),
    )
    .await;
    assert_hub_problem(status, &headers, &body, StatusCode::NOT_FOUND, "not_found");
    let (status, headers, body) = send_full(
        &routes,
        Method::DELETE,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_b,
        None,
    )
    .await;
    assert_hub_problem(status, &headers, &body, StatusCode::NOT_FOUND, "not_found");

    // 9. CAS conflict on stale expected_version, then valid PATCH -> GET read-back -> DELETE -> GET read-back.
    let (status, headers, body) = send_full(
        &routes,
        Method::PATCH,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_a,
        Some(json!({ "name": "Stale Update", "expected_version": 1 })),
    )
    .await;
    assert_hub_problem(status, &headers, &body, StatusCode::CONFLICT, "conflict");

    let (status, patched) = send(
        &routes,
        Method::PATCH,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_a,
        Some(json!({ "name": "Nutstore Updated", "expected_version": 2, "clear_secret": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched["data"]["item"]["name"], "Nutstore Updated");
    assert_eq!(patched["data"]["item"]["has_secret"], false);

    let (status, fetched_after_patch) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched_after_patch["data"]["item"]["id"], "custom:dav-work");
    assert_eq!(
        fetched_after_patch["data"]["item"]["name"],
        "Nutstore Updated"
    );
    assert_eq!(fetched_after_patch["data"]["item"]["has_secret"], false);
    assert_eq!(fetched_after_patch["data"]["item"]["version"], 3);

    let (status, list_after_patch) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patched_row = list_after_patch["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "custom:dav-work")
        .expect("custom:dav-work must exist after PATCH");
    assert_eq!(patched_row["name"], "Nutstore Updated");
    assert_eq!(patched_row["has_secret"], false);
    assert_eq!(patched_row["version"], 3);

    let (status, deleted) = send(
        &routes,
        Method::DELETE,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["data"]["deleted"], true);

    let (status, headers, body) = send_full(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_hub_problem(status, &headers, &body, StatusCode::NOT_FOUND, "not_found");

    let (status, list_after_del) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items",
        None,
        &admin_a,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !list_after_del["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == "custom:dav-work"),
        "custom:dav-work must be gone after DELETE"
    );
}

#[derive(Default)]
struct FakeColabTransport {
    created_runtimes: std::sync::Mutex<Vec<Value>>,
}

impl tofu_front_host::routes::colab::ColabTransport for FakeColabTransport {
    fn send<'a>(
        &'a self,
        _owner: u64,
        request: tofu_front_host::routes::colab::ColabRequest,
        _bearer: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        tofu_front_host::routes::colab::ColabReply,
                        tofu_front_host::routes::colab::ColabNetworkError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let path = request.url.path().to_owned();
            let body = if path == "/token" {
                json!({
                    "access_token": "colab-access-token",
                    "refresh_token": "colab-refresh-token",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                    "scope": "https://www.googleapis.com/auth/colaboratory"
                })
            } else if path == "/v1beta/runtimes" {
                match request.body {
                    tofu_front_host::routes::colab::ColabBody::Empty => {
                        let runtimes = self.created_runtimes.lock().unwrap().clone();
                        json!({ "runtimes": runtimes })
                    }
                    tofu_front_host::routes::colab::ColabBody::Json(_)
                    | tofu_front_host::routes::colab::ColabBody::Form(_)
                    | tofu_front_host::routes::colab::ColabBody::Delete => {
                        let runtime = json!({
                            "name": "runtimes/gpu-t4-direct",
                            "runtimeSpec": {
                                "variant": "VARIANT_GPU",
                                "accelerator": "T4",
                                "shape": "SHAPE_STANDARD"
                            },
                            "version": "v1"
                        });
                        self.created_runtimes.lock().unwrap().push(runtime.clone());
                        json!({
                            "done": true,
                            "response": runtime
                        })
                    }
                }
            } else if path.starts_with("/v1beta/runtimes/") {
                return Ok(tofu_front_host::routes::colab::ColabReply {
                    status: StatusCode::NOT_FOUND,
                    body: json!({}),
                });
            } else if path == "/v1beta/runtimespecs" {
                json!({
                    "runtimeSpecs": [
                        {
                            "eligible": true,
                            "key": { "variant": "VARIANT_CPU", "accelerator": "NONE", "shape": "SHAPE_STANDARD" }
                        },
                        {
                            "eligible": true,
                            "key": { "variant": "VARIANT_GPU", "accelerator": "T4", "shape": "SHAPE_STANDARD" }
                        }
                    ]
                })
            } else {
                json!({})
            };
            Ok(tofu_front_host::routes::colab::ColabReply {
                status: StatusCode::OK,
                body,
            })
        })
    }
}

#[tokio::test]
async fn colab_gui_config_and_direct_allocate_work_without_cli_or_approval() {
    let store = Arc::new(HubMockStore::default());
    let tmp = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path().to_path_buf())
        .with_colab_transport(Arc::new(FakeColabTransport::default()));
    let admin = principal(1, &["capabilities", "admin"]);

    // 1. Unconfigured GET returns suggested_redirect_uri for GUI setup form.
    let (status, initial) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/colab",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["data"]["configured"], false);
    assert!(initial["data"]["suggested_redirect_uri"]
        .as_str()
        .unwrap()
        .ends_with("/api/v4/resources/colab/oauth/callback"));

    // 2. Save Google Cloud Console Web JSON via GUI endpoint (PUT /api/v4/resources/colab/config).
    let (status, saved) = send(
        &routes,
        Method::PUT,
        "/api/v4/resources/colab/config",
        None,
        &admin,
        Some(json!({
            "google_json": json!({
                "web": {
                    "client_id": "1234567890-colab.apps.googleusercontent.com",
                    "client_secret": "GOCSPX-ultra-secret-value",
                    "redirect_uris": ["http://localhost:8000/api/v4/resources/colab/oauth/callback"]
                }
            }).to_string()
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["data"]["configured"], true);
    assert!(!serde_json::to_string(&saved)
        .unwrap()
        .contains("GOCSPX-ultra-secret-value"));
    assert!(tmp.path().join("config").join("colab-oauth.json").is_file());

    // 3. Complete OAuth flow and then trigger 1-click direct GPU allocation without approval modal.
    let (status, auth) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/colab/oauth/authorize",
        None,
        &admin,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let url = url::Url::parse(auth["data"]["authorization_url"].as_str().unwrap()).unwrap();
    let state = url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let cb_resp = routes
        .handle(
            &Method::GET,
            "/api/v4/resources/colab/oauth/callback",
            Some(&format!("state={state}&code=mock-code")),
            &HeaderMap::new(),
            bytes::Bytes::new(),
            Some(&admin),
            "cb-1",
        )
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), StatusCode::SEE_OTHER);

    let (status, alloc) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/colab/allocate",
        None,
        &admin,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alloc["data"]["state"], "ready");
    assert_eq!(
        alloc["data"]["runtime"]["runtimeSpec"]["variant"],
        "VARIANT_GPU"
    );
    assert_eq!(alloc["data"]["runtime"]["runtimeSpec"]["accelerator"], "T4");
    let alloc_id = alloc["data"]["allocation_id"].as_str().unwrap().to_owned();
    assert!(alloc_id.starts_with("rch-"));

    // 4. Subsequent GET /api/v4/resources/colab includes active_allocations!
    let (status, after) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/colab",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["data"]["connected"], true);
    let active = after["data"]["active_allocations"].as_array().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["id"], alloc_id);
}

struct FakeGdriveTransport;

impl GdriveTransport for FakeGdriveTransport {
    fn send<'a>(
        &'a self,
        _owner: u64,
        request: GdriveRequest,
        _bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<GdriveReply, GdriveNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            let reply = if request.url.contains("oauth2.googleapis.com/token") {
                GdriveReply {
                    status: StatusCode::OK,
                    bytes: serde_json::to_vec(&json!({
                        "access_token": "ya29.mock-drive-access",
                        "refresh_token": "1//mock-drive-refresh",
                        "expires_in": 3600,
                        "token_type": "Bearer",
                        "scope": "https://www.googleapis.com/auth/drive"
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("/drive/v3/about") {
                GdriveReply {
                    status: StatusCode::OK,
                    bytes: serde_json::to_vec(&json!({
                        "user": {
                            "displayName": "Alice Researcher",
                            "emailAddress": "alice@example.edu"
                        },
                        "storageQuota": {
                            "usage": "10737418240",
                            "limit": "107374182400"
                        }
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("/drive/v3/files/doc-1/export") {
                GdriveReply {
                    status: StatusCode::OK,
                    bytes: b"# Lab Notes\nExperiment succeeded.".to_vec(),
                }
            } else if request.url.contains("/drive/v3/files/doc-1?") {
                GdriveReply {
                    status: StatusCode::OK,
                    bytes: serde_json::to_vec(&json!({
                        "id": "doc-1",
                        "name": "Lab Notes",
                        "mimeType": "application/vnd.google-apps.document",
                        "modifiedTime": "2026-12-09T02:00:00Z"
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("/drive/v3/files?") {
                GdriveReply {
                    status: StatusCode::OK,
                    bytes: serde_json::to_vec(&json!({
                        "files": [
                            {
                                "id": "folder-1",
                                "name": "Papers",
                                "mimeType": "application/vnd.google-apps.folder"
                            },
                            {
                                "id": "doc-1",
                                "name": "Lab Notes",
                                "mimeType": "application/vnd.google-apps.document"
                            }
                        ]
                    }))
                    .unwrap(),
                }
            } else {
                GdriveReply {
                    status: StatusCode::NOT_FOUND,
                    bytes: b"{}".to_vec(),
                }
            };
            Ok(reply)
        })
    }
}

#[tokio::test]
async fn gdrive_oauth_reuse_colab_browse_preview_and_hub_projection() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("config");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    // Seed an existing Colab OAuth file to verify 1-click reuse.
    std::fs::write(
        cfg_dir.join("colab-oauth.json"),
        serde_json::to_vec(&json!({
            "client_id": "9999-shared.apps.googleusercontent.com",
            "client_secret": "GOCSPX-shared-secret",
            "redirect_uri": "http://localhost:15000/api/v4/resources/colab/oauth/callback"
        }))
        .unwrap(),
    )
    .unwrap();

    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path().to_path_buf())
        .with_gdrive_transport(Arc::new(FakeGdriveTransport));
    let admin = principal(1, &["capabilities", "admin"]);

    // 1. Initial status automatically shares the existing Colab Google OAuth client.
    let (status, initial) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["data"]["configured"], true);
    assert_eq!(initial["data"]["shared_google_client"], true);
    assert_eq!(initial["data"]["colab_config_available"], true);

    // 2. Reuse Colab OAuth credentials with zero secret echo.
    let (status, saved) = send(
        &routes,
        Method::PUT,
        "/api/v4/resources/gdrive/config",
        None,
        &admin,
        Some(json!({ "reuse_colab": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["data"]["configured"], true);
    assert!(!serde_json::to_string(&saved)
        .unwrap()
        .contains("GOCSPX-shared-secret"));

    // 3. Complete PKCE OAuth authorization flow.
    let (status, auth) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/gdrive/oauth/authorize",
        None,
        &admin,
        Some(json!({ "access_scope": "read_write" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let auth_url = url::Url::parse(auth["data"]["authorization_url"].as_str().unwrap()).unwrap();
    let state = auth_url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let cb = routes
        .handle(
            &Method::GET,
            "/api/v4/resources/gdrive/oauth/callback",
            Some(&format!("state={state}&code=mock-drive-code")),
            &HeaderMap::new(),
            bytes::Bytes::new(),
            Some(&admin),
            "gd-cb-1",
        )
        .await
        .unwrap();
    assert_eq!(cb.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        cb.headers().get("location").unwrap().to_str().unwrap(),
        "/#/devices/gdrive"
    );

    // 4. Connected status surfaces email and quota; files list and Doc export preview work.
    let (status, conn) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(conn["data"]["connected"], true);
    assert_eq!(conn["data"]["account_email"], "alice@example.edu");
    assert_eq!(conn["data"]["storage_usage_bytes"], 10_737_418_240u64);
    assert_eq!(conn["data"]["storage_limit_bytes"], 107_374_182_400u64);

    let (status, listed) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/gdrive/files",
        Some("folder_id=root"),
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["data"]["files"].as_array().unwrap().len(), 2);

    let (status, preview) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/gdrive/files/read",
        None,
        &admin,
        Some(json!({ "file_id": "doc-1", "max_bytes": 32768 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["data"]["binary"], false);
    assert!(preview["data"]["content"]
        .as_str()
        .unwrap()
        .contains("Experiment succeeded"));

    // 5. Resource Hub projects connected Google Drive card and highlight.
    let (status, hub) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        hub["data"]["summary"]["highlights"]["gdrive_connected"],
        true
    );
    let drive_card = hub["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "gdrive:managed")
        .expect("gdrive:managed card");
    assert_eq!(drive_card["status"], "online");
    assert_eq!(drive_card["action"]["kind"], "open_gdrive");

    // 6. Disconnect cleanly revokes local grant.
    let (status, disc) = send(
        &routes,
        Method::DELETE,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(disc["data"]["connected"], false);
}

#[tokio::test]
async fn remote_access_custom_url_protected_hosts_and_mobile_qr_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(HubMockStore::default());
    let protected = ProtectedHosts::default();
    let supervisor = Arc::new(RemoteAccessSupervisor::new(15000, protected.clone()));
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path().to_path_buf())
        .with_remote_access_supervisor(supervisor);
    let admin = principal(1, &["capabilities", "admin"]);

    // 1. Start with custom public URL -> registers ProtectedHosts immediately.
    let (status, started) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/remote-access/start",
        None,
        &admin,
        Some(json!({
            "provider": "custom_url",
            "custom_public_url": "https://tofu-campus.example.com/"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(started["data"]["runtime"]["state"], "running");
    assert_eq!(
        started["data"]["runtime"]["public_url"],
        "https://tofu-campus.example.com"
    );
    assert!(protected.request_is_tunneled(&HeaderMap::new(), "tofu-campus.example.com"));

    // 2. Mint 1-scan mobile login QR -> persists credential & emits PNG data URIs.
    let (status, qr) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/remote-access/mobile-link",
        None,
        &admin,
        Some(json!({ "label": "My iPhone", "ttl_days": 30 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let login_url = qr["data"]["login_url"].as_str().unwrap();
    assert!(login_url.starts_with("https://tofu-campus.example.com/?token=tofu_admin_"));
    assert!(qr["data"]["login_qr"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));
    assert!(qr["data"]["app_deep_link"]
        .as_str()
        .unwrap()
        .starts_with("tofu://connect?"));
    assert!(qr["data"]["app_qr"]
        .as_str()
        .unwrap()
        .starts_with("data:image/png;base64,"));

    // 3. Status lists the issued mobile credential, exposes non-secret owner auth state,
    //    and Hub shows live Remote Access card.
    let (status, st) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/remote-access",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(st["data"]["mobile_tokens"].as_array().unwrap().len(), 1);
    assert_eq!(
        st["data"]["mobile_tokens"][0]["name"],
        "Mobile / Remote Access · My iPhone"
    );
    assert_eq!(st["data"]["owner_password_configured"], false);
    assert!(st["data"]["owner_email"].is_null());
    assert!(st["data"].get("password_hash").is_none());

    // After configuring owner credentials, remote-access status exposes owner_email (never password_hash).
    let (cred_status, cred_resp) = send(
        &routes,
        Method::POST,
        "/api/v4/auth/owner-credentials",
        None,
        &admin,
        Some(json!({
            "email": "Owner@Campus.Edu",
            "password": "campus-secret-password"
        })),
    )
    .await;
    assert_eq!(cred_status, StatusCode::OK);
    assert_eq!(cred_resp["data"]["owner_email"], "owner@campus.edu");
    assert_eq!(cred_resp["data"]["owner_password_configured"], true);
    assert!(cred_resp["data"].get("password_hash").is_none());

    let (status_after, st_after) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/remote-access",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status_after, StatusCode::OK);
    assert_eq!(st_after["data"]["owner_email"], "owner@campus.edu");
    assert_eq!(st_after["data"]["owner_password_configured"], true);
    assert_eq!(st_after["data"]["owner_password_invalid"], false);
    assert!(!serde_json::to_string(&st_after)
        .unwrap()
        .contains("pbkdf2$"));

    let (status, hub) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        hub["data"]["summary"]["highlights"]["remote_access_active"],
        true
    );
    let remote_card = hub["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "network:remote-access")
        .expect("network:remote-access card");
    assert_eq!(remote_card["status"], "online");
    assert_eq!(remote_card["action"]["kind"], "open_remote_access");

    // 4. Stopping the tunnel clears ProtectedHosts.
    let (status, stopped) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/remote-access/stop",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stopped["data"]["runtime"]["state"], "stopped");
    assert!(!protected.request_is_tunneled(&HeaderMap::new(), "tofu-campus.example.com"));
}

struct FakeCloudDriveTransport;

impl CloudDriveTransport for FakeCloudDriveTransport {
    fn send<'a>(
        &'a self,
        _owner: u64,
        request: tofu_resource_fabric::cloud_drive::HttpRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<tofu_resource_fabric::cloud_drive::HttpReply, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let reply = if request.url.contains("pan.baidu.com/api/quota") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0, "total": 5_497_558_138_880u64, "used": 1_099_511_627_776u64
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("method=uinfo") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0, "baidu_name": "Rangehow", "vip_type": 2
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("method=list") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0,
                        "list": [
                            {"fs_id": 5001, "path": "/科研资料", "server_filename": "科研资料", "isdir": 1, "size": 0},
                            {"fs_id": 5002, "path": "/plan.md", "server_filename": "plan.md", "isdir": 0, "size": 25}
                        ]
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("method=filemetas") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "errno": 0,
                        "list": [{"fs_id": 5002, "dlink": "https://d.pcs.baidu.com/file/5002"}]
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("d.pcs.baidu.com/file/5002") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: b"# Baidu Plan\nReady to go!".to_vec(),
                }
            } else if request.url.contains("method=create") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({ "errno": 0, "fs_id": 5099 })).unwrap(),
                }
            } else if request
                .url
                .contains("drive-pc.quark.cn/1/clouddrive/member")
            {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "status": 200, "code": 0,
                        "data": {
                            "use_capacity": 214_748_364_800u64,
                            "total_capacity": 6_597_069_766_656u64,
                            "member_type": "SVIP"
                        }
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("pan.quark.cn/account/info") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({ "data": { "nickname": "夸克主力" } }))
                        .unwrap(),
                }
            } else if request
                .url
                .contains("drive-pc.quark.cn/1/clouddrive/file/sort")
            {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "status": 200, "code": 0,
                        "data": { "list": [{"fid": "q99", "file_name": "笔记.md", "dir": false, "size": 12}] }
                    }))
                    .unwrap(),
                }
            } else if request
                .url
                .contains("drive-pc.quark.cn/1/clouddrive/file/download")
            {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: serde_json::to_vec(&json!({
                        "status": 200, "code": 0,
                        "data": [{"fid": "q99", "download_url": "https://dl.quark.cn/q99"}]
                    }))
                    .unwrap(),
                }
            } else if request.url.contains("dl.quark.cn/q99") {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 200,
                    headers: vec![],
                    body: b"Quark notes!".to_vec(),
                }
            } else {
                tofu_resource_fabric::cloud_drive::HttpReply {
                    status: 404,
                    headers: vec![],
                    body: vec![],
                }
            };
            Ok(reply)
        })
    }
}

#[tokio::test]
async fn domestic_baidu_and_quark_cloud_drives_probe_browse_read_write_and_discover() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path().to_path_buf())
        .with_cloud_drive_transport(Arc::new(FakeCloudDriveTransport));
    let admin = principal(1, &["capabilities", "admin"]);

    // 1. Register Baidu Netdisk (RW) and Quark Drive (RO)
    let (st, created_baidu) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &admin,
        Some(json!({
            "id": "baidu-main",
            "category": "storage",
            "subtype": "baidu_pan",
            "name": "百度网盘 · 主力",
            "provider": "百度网盘",
            "endpoint": "baidu://netdisk",
            "access_mode": "read_write",
            "secret": "baidu_secret_access_token_xyz"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(!serde_json::to_string(&created_baidu)
        .unwrap()
        .contains("baidu_secret_access_token_xyz"));
    assert_eq!(
        created_baidu["data"]["item"]["action"]["kind"],
        "browse_drive"
    );

    let (st, _) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &admin,
        Some(json!({
            "id": "quark-ro",
            "category": "storage",
            "subtype": "quark_pan",
            "name": "夸克网盘 · 资料库",
            "provider": "夸克云盘",
            "endpoint": "quark://drive",
            "access_mode": "read_only",
            "secret": "Cookie: __pus=test_quark_cookie"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // 2. Batch probe-all verifies BOTH domestic drives concurrently and populates live quotas!
    let (st, batch) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/probe-all",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(batch["data"]["probed"], 2);
    assert_eq!(batch["data"]["online"], 2);

    // 3. Hub snapshot reflects domestic_drives=2, knowledge category bucket, and storage quota bars
    let (st, hub) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hub["data"]["summary"]["highlights"]["domestic_drives"], 2);
    assert!(hub["data"]["summary"]["by_category"]["knowledge"].is_object());
    let baidu_card = hub["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "custom:baidu-main")
        .unwrap();
    assert_eq!(baidu_card["last_probe"]["account_label"], "Rangehow · SVIP");
    assert_eq!(
        baidu_card["last_probe"]["storage_total_bytes"],
        5_497_558_138_880u64
    );

    // 4. Native Baidu list, read, and mkdir
    let (st, listed) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/baidu-main/files",
        Some("path=/"),
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["data"]["driver"], "baidu_pan");
    assert_eq!(listed["data"]["files"].as_array().unwrap().len(), 2);

    let (st, read_res) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/baidu-main/files/read",
        None,
        &admin,
        Some(json!({ "path": "/plan.md", "file_id": "5002" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(read_res["data"]["content"], "# Baidu Plan\nReady to go!");

    let (st, mkdir_res) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/baidu-main/files/write",
        None,
        &admin,
        Some(json!({ "action": "mkdir", "path": "/2026科研" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(mkdir_res["data"]["ok"], true);

    // 5. Native Quark browse & read + RO write refusal
    let (st, qlist) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/quark-ro/files",
        Some("path=/"),
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(qlist["data"]["driver"], "quark_pan");
    assert_eq!(qlist["data"]["files"][0]["name"], "笔记.md");

    let (st, qread) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/quark-ro/files/read",
        None,
        &admin,
        Some(json!({ "path": "/笔记.md", "file_id": "q99" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(qread["data"]["content"], "Quark notes!");

    let (st, headers, body) = send_full(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/quark-ro/files/write",
        None,
        &admin,
        Some(json!({ "action": "mkdir", "path": "/forbidden" })),
    )
    .await;
    assert_hub_problem(
        st,
        &headers,
        &body,
        StatusCode::FORBIDDEN,
        "permission_denied",
    );

    // 6. Local resource discovery endpoint returns valid candidates array
    let (st, disc) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/discover",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(disc["data"]["candidates"].is_array());
}

static TENANT_MOUNTS_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn set_path(key: &'static str, value: &std::path::Path) -> Self {
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(val) => std::env::set_var(self.key, val),
            None => std::env::remove_var(self.key),
        }
    }
}

#[cfg(unix)]
struct ModeRestoreGuard {
    path: std::path::PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for ModeRestoreGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
    }
}

async fn register_local_mount(
    routes: &NativeRoutes,
    auth: &AuthContext,
    id: &str,
    mount_path: &std::path::Path,
) {
    let (status, body) = send(
        routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        auth,
        Some(json!({
            "id": id,
            "category": "storage",
            "subtype": "local_folder",
            "name": format!("Mount {id}"),
            "mount_path": mount_path.to_string_lossy(),
            "access_mode": "read_write"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "register {id}: body={body}");
}

#[cfg(unix)]
#[tokio::test]
async fn local_mount_blocks_symlink_escape_on_nonexistent_targets_single_and_multitenant() {
    use std::os::unix::fs::symlink;

    let _env_lock = TENANT_MOUNTS_ENV_LOCK.lock().await;
    let base = tempfile::tempdir().unwrap();
    let data_dir = base.path().join("data");
    let logs_dir = base.path().join("logs");
    let outside = base.path().join("outside");
    let single_mount = base.path().join("single-mount");
    let tenant_root = base.path().join("tenants");
    let tenant_mount = tenant_root.join("acme").join("u7").join("drive");
    for dir in [&data_dir, &logs_dir, &outside, &single_mount, &tenant_mount] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    symlink(&outside, single_mount.join("escape_link")).unwrap();
    symlink(&outside, tenant_mount.join("escape_link")).unwrap();
    symlink(
        outside.join("dangling-target.txt"),
        single_mount.join("dangling.txt"),
    )
    .unwrap();
    symlink(
        outside.join("secret.txt"),
        single_mount.join("secret-link.txt"),
    )
    .unwrap();
    symlink(
        outside.join("secret.txt"),
        tenant_mount.join("secret-link.txt"),
    )
    .unwrap();

    let _env_guard = EnvVarGuard::set_path("TOFU_TENANT_MOUNTS_ROOT", &tenant_root);
    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);

    let single_admin = principal(1, &["capabilities", "admin"]);
    let mut tenant_admin = principal(7, &["capabilities", "admin"]);
    tenant_admin.tenant_id = Some("acme".to_owned());

    register_local_mount(&routes, &single_admin, "single", &single_mount).await;
    register_local_mount(&routes, &tenant_admin, "tenant", &tenant_mount).await;

    for (label, auth, item_id) in [
        ("single", &single_admin, "single"),
        ("tenant", &tenant_admin, "tenant"),
    ] {
        // write through symlink to nonexistent file
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/write"),
            None,
            auth,
            Some(json!({
                "action": "write",
                "path": "/escape_link/new.txt",
                "content": "pwned"
            })),
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "{label} write via symlink must fail with 400/403, got {st} body={body}"
        );
        assert!(
            !outside.join("new.txt").exists(),
            "{label} created file outside"
        );

        // write through symlink with nested nonexistent parent dirs
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/write"),
            None,
            auth,
            Some(json!({
                "action": "write",
                "path": "/escape_link/nested/deep/new.txt",
                "content": "pwned"
            })),
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "{label} nested write via symlink must fail with 400/403, got {st} body={body}"
        );
        assert!(
            !outside.join("nested").exists(),
            "{label} created nested dir outside"
        );

        // mkdir through symlink
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/write"),
            None,
            auth,
            Some(json!({
                "action": "mkdir",
                "path": "/escape_link/sub/dir"
            })),
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "{label} mkdir via symlink must fail with 400/403, got {st} body={body}"
        );
        assert!(!outside.join("sub").exists(), "{label} created dir outside");

        // list through symlink
        let (st, body) = send(
            &routes,
            Method::GET,
            &format!("/api/v4/resources/hub/items/{item_id}/files"),
            Some("path=/escape_link"),
            auth,
            None,
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "{label} list via symlink must fail with 400/403, got {st} body={body}"
        );

        // read via symlink
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/read"),
            None,
            auth,
            Some(json!({ "path": "/secret-link.txt" })),
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "{label} read via symlink must fail with 400/403, got {st} body={body}"
        );

        // Legitimate write, mkdir, read, and list still succeed inside mount
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/write"),
            None,
            auth,
            Some(json!({ "action": "mkdir", "path": "/safe/sub" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{label} safe mkdir failed: {body}");

        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/write"),
            None,
            auth,
            Some(json!({ "action": "write", "path": "/safe/sub/ok.txt", "content": "hello-safe" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{label} safe write failed: {body}");

        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/read"),
            None,
            auth,
            Some(json!({ "path": "/safe/sub/ok.txt" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{label} safe read failed: {body}");
        assert_eq!(body["data"]["content"], "hello-safe");

        // Overwriting with shorter content truncates the file cleanly.
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/write"),
            None,
            auth,
            Some(json!({ "action": "write", "path": "/safe/sub/ok.txt", "content": "hi" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{label} safe overwrite failed: {body}");
        let (st, body) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{item_id}/files/read"),
            None,
            auth,
            Some(json!({ "path": "/safe/sub/ok.txt" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{label} safe re-read failed: {body}");
        assert_eq!(body["data"]["content"], "hi");

        // Listing root skips symlinks instead of following them outside.
        let (st, body) = send(
            &routes,
            Method::GET,
            &format!("/api/v4/resources/hub/items/{item_id}/files"),
            Some("path=/"),
            auth,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{label} root list failed: {body}");
        let listed_names: BTreeSet<&str> = body["data"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(listed_names.contains("safe"), "listed={listed_names:?}");
        assert!(!listed_names.contains("escape_link"));
        assert!(!listed_names.contains("secret-link.txt"));
    }

    // Writing directly to a dangling symlink must also be rejected and create nothing outside.
    let (st, body) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/single/files/write",
        None,
        &single_admin,
        Some(json!({
            "action": "write",
            "path": "/dangling.txt",
            "content": "pwned"
        })),
    )
    .await;
    assert!(
        st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
        "dangling symlink write must fail with 400/403, got {st} body={body}"
    );
    assert!(!outside.join("dangling-target.txt").exists());

    // mkdir directly on an existing symlink must also fail with 400/403.
    let (st, body) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/single/files/write",
        None,
        &single_admin,
        Some(json!({ "action": "mkdir", "path": "/escape_link" })),
    )
    .await;
    assert!(
        st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
        "mkdir on symlink must fail with 400/403, got {st} body={body}"
    );
}

fn seed_local_mount(store: &HubMockStore, owner: i64, id: &str, mount_path: &std::path::Path) {
    use tofu_resource_fabric::hub::{
        CustomResourceRecord, HubAccessMode, HubCategory, HUB_ITEMS_NAMESPACE,
    };
    let record = CustomResourceRecord {
        id: id.to_owned(),
        category: HubCategory::Storage,
        subtype: "local_folder".to_owned(),
        name: format!("Seeded {id}"),
        provider: None,
        endpoint: None,
        mount_path: Some(mount_path.to_string_lossy().into_owned()),
        region: None,
        access_mode: Some(HubAccessMode::ReadWrite),
        linked_subscription: None,
        tags: Vec::new(),
        notes: None,
        enabled: true,
        credential_id: None,
        sealed_secret: None,
        last_probe: None,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
    };
    let key = CustomResourceRecord::storage_key(owner, id);
    let value = serde_json::to_value(&record).unwrap();
    store
        .records
        .lock()
        .unwrap()
        .insert((HUB_ITEMS_NAMESPACE.to_owned(), key), (value, 1));
}

fn normalized_forbidden_probe(probe: &Value) -> Value {
    assert!(
        probe.get("probed_at_ms").and_then(Value::as_i64).is_some(),
        "expected probed_at_ms in probe={probe}"
    );
    let mut normalized = probe.as_object().expect("probe must be object").clone();
    normalized.remove("probed_at_ms");
    Value::Object(normalized)
}

#[tokio::test]
async fn local_mount_rejects_config_data_log_dirs_and_fails_closed() {
    let base = tempfile::tempdir().unwrap();
    let data_dir = base.path().join("data");
    let config_dir = data_dir.join("config");
    let config_sub = config_dir.join("nested");
    let data_sub = data_dir.join("nested");
    let data_missing = data_dir.join("does-not-exist");
    let logs_dir = base.path().join("custom-logs");
    let logs_sub = logs_dir.join("nested");
    let uploads_dir = base.path().join("custom-uploads");
    let uploads_sub = uploads_dir.join("nested");
    let uploads_missing = uploads_dir.join("does-not-exist");
    let ok_mount = base.path().join("ok-mount");
    let ok_unmounted = ok_mount.join("not-mounted-yet");
    for dir in [&config_sub, &data_sub, &logs_sub, &uploads_sub, &ok_mount] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir)
        .with_uploads_dir(&uploads_dir);
    let admin = principal(1, &["capabilities", "admin"]);

    // Allowed regular file inside an allowed directory still reports degraded.
    let ok_file = ok_mount.join("placeholder.txt");
    std::fs::write(&ok_file, "file").unwrap();
    register_local_mount(&routes, &admin, "ok-file", &ok_file).await;
    let (st, file_probe) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/ok-file/probe",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "allowed file probe: {file_probe}");
    assert_eq!(file_probe["data"]["probe"]["status"], "degraded");
    register_local_mount(&routes, &admin, "ok", &ok_mount).await;
    let (st, body) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/ok/files",
        Some("path=/"),
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "ok mount failed: {body}");

    // Unmounted directory inside an allowed parent is permitted on create and reports offline.
    register_local_mount(&routes, &admin, "ok-absent", &ok_unmounted).await;
    let (st, absent_probe) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/ok-absent/probe",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "absent allowed probe: {absent_probe}");
    assert_eq!(absent_probe["data"]["probe"]["status"], "offline");

    let mut forbidden_cases: Vec<(&str, std::path::PathBuf)> = vec![
        ("cfg", config_dir.clone()),
        ("cfg-sub", config_sub.clone()),
        ("data", data_dir.clone()),
        ("data-sub", data_sub.clone()),
        ("data-missing", data_missing),
        ("logs", logs_dir.clone()),
        ("logs-sub", logs_sub.clone()),
        ("uploads", uploads_dir.clone()),
        ("uploads-sub", uploads_sub.clone()),
        ("uploads-missing", uploads_missing),
        ("parent", base.path().to_path_buf()),
    ];
    #[cfg(unix)]
    {
        let uploads_link = ok_mount.join("uploads-link");
        std::os::unix::fs::symlink(&uploads_dir, &uploads_link).unwrap();
        forbidden_cases.push(("uploads-link", uploads_link));
    }

    for (id, forbidden_path) in &forbidden_cases {
        // POST rejects forbidden mount_path with 403 and persists nothing.
        let (st, headers, body) = send_full(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &admin,
            Some(json!({
                "id": id,
                "category": "storage",
                "subtype": "local_folder",
                "name": format!("Blocked {id}"),
                "mount_path": forbidden_path.to_string_lossy(),
                "access_mode": "read_write"
            })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );

        let (get_st, _) = send(
            &routes,
            Method::GET,
            &format!("/api/v4/resources/hub/items/{id}"),
            None,
            &admin,
            None,
        )
        .await;
        assert_eq!(get_st, StatusCode::NOT_FOUND, "{id} must not be persisted");

        // PATCH rejects updating an existing allowed item to a forbidden mount_path.
        let (st, headers, body) = send_full(
            &routes,
            Method::PATCH,
            "/api/v4/resources/hub/items/ok",
            None,
            &admin,
            Some(json!({ "mount_path": forbidden_path.to_string_lossy() })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );

        // Pre-existing seeded records remain blocked on files list & write.
        seed_local_mount(&store, 1, id, forbidden_path);
        let (st, headers, body) = send_full(
            &routes,
            Method::GET,
            &format!("/api/v4/resources/hub/items/{id}/files"),
            Some("path=/"),
            &admin,
            None,
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );

        let (st, headers, body) = send_full(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{id}/files/write"),
            None,
            &admin,
            Some(json!({ "action": "write", "path": "/x.txt", "content": "x" })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );
    }

    // Existing item mount_path remained intact after rejected PATCH attempts, and can be cleared.
    let (st, ok_item) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/hub/items/ok",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        ok_item["data"]["item"]["mount_path"],
        ok_mount.to_string_lossy().as_ref()
    );
    let (st, cleared) = send(
        &routes,
        Method::PATCH,
        "/api/v4/resources/hub/items/ok",
        None,
        &admin,
        Some(json!({ "mount_path": "" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "clearing mount_path failed: {cleared}");
    assert!(cleared["data"]["item"].get("mount_path").is_none());

    // Legitimate fixture where config_dir, logs_dir, and uploads_dir do not exist yet still allows sibling mounts.
    let fresh_data = base.path().join("fresh-data");
    std::fs::create_dir_all(&fresh_data).unwrap();
    let fresh_routes = NativeRoutes::with_store(Arc::new(HubMockStore::default()))
        .with_data_dir(&fresh_data)
        .with_logs_dir(base.path().join("absent-logs"))
        .with_uploads_dir(base.path().join("absent-uploads"));
    register_local_mount(&fresh_routes, &admin, "ok-fresh", &ok_mount).await;
    let (st, body) = send(
        &fresh_routes,
        Method::GET,
        "/api/v4/resources/hub/items/ok-fresh/files",
        Some("path=/"),
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "fresh sibling mount failed: {body}");

    // Fail-closed when config_dir cannot be safely resolved (dangling symlink).
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.path().join("missing-cfg"), fresh_data.join("config"))
            .unwrap();
        let (st, headers, body) = send_full(
            &fresh_routes,
            Method::GET,
            "/api/v4/resources/hub/items/ok-fresh/files",
            Some("path=/"),
            &admin,
            None,
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );
        let (st, headers, body) = send_full(
            &fresh_routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &admin,
            Some(json!({
                "id": "ok-fresh-2",
                "category": "storage",
                "subtype": "local_folder",
                "name": "Fail Closed",
                "mount_path": ok_mount.to_string_lossy()
            })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );
    }

    // Default logs_dir and uploads_dir (siblings of data_dir) are rejected when not overridden.
    let default_data = base.path().join("default-data");
    let default_logs = base.path().join("logs");
    let default_uploads = base.path().join("uploads");
    for dir in [&default_data, &default_logs, &default_uploads] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let default_store = Arc::new(HubMockStore::default());
    let default_routes =
        NativeRoutes::with_store(default_store.clone()).with_data_dir(&default_data);
    for (id, default_dir) in [
        ("def-logs", &default_logs),
        ("def-uploads", &default_uploads),
    ] {
        let (st, headers, body) = send_full(
            &default_routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &admin,
            Some(json!({
                "id": id,
                "category": "storage",
                "subtype": "local_folder",
                "name": id,
                "mount_path": default_dir.to_string_lossy()
            })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );
        seed_local_mount(&default_store, 1, id, default_dir);
        let (st, headers, body) = send_full(
            &default_routes,
            Method::GET,
            &format!("/api/v4/resources/hub/items/{id}/files"),
            Some("path=/"),
            &admin,
            None,
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );
    }
}

#[tokio::test]
async fn local_mount_multitenant_rejects_outside_root_on_create_update_and_probe() {
    let _env_lock = TENANT_MOUNTS_ENV_LOCK.lock().await;
    let base = tempfile::tempdir().unwrap();
    let data_dir = base.path().join("data");
    let logs_dir = base.path().join("logs");
    let uploads_dir = base.path().join("uploads");
    let outside = base.path().join("outside");
    let outside_dir = outside.join("secret-dir");
    let outside_file = outside.join("secret.txt");
    let outside_missing = outside.join("missing");
    let tenant_root = base.path().join("tenants");
    let tenant_home = tenant_root.join("acme").join("u7");
    let tenant_drive = tenant_home.join("drive");
    let tenant_future = tenant_home.join("future-drive");
    let other_owner_drive = tenant_root.join("acme").join("u8").join("drive");
    let other_tenant_drive = tenant_root.join("beta").join("u7").join("drive");
    for dir in [
        &data_dir,
        &logs_dir,
        &uploads_dir,
        &outside_dir,
        &tenant_drive,
        &other_owner_drive,
        &other_tenant_drive,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(&outside_file, "classified").unwrap();
    std::fs::write(data_dir.join("db.sqlite"), "internal").unwrap();

    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir)
        .with_uploads_dir(&uploads_dir);
    let mut tenant_admin = principal(7, &["capabilities", "admin"]);
    tenant_admin.tenant_id = Some("acme".to_owned());

    // Without TOFU_TENANT_MOUNTS_ROOT, even tenant_drive is rejected on POST and probe.
    {
        let _unset = EnvVarGuard::remove("TOFU_TENANT_MOUNTS_ROOT");
        let (st, headers, body) = send_full(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &tenant_admin,
            Some(json!({
                "id": "no-root",
                "category": "storage",
                "subtype": "local_folder",
                "name": "No Root",
                "mount_path": tenant_drive.to_string_lossy()
            })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden_multitenant",
        );

        seed_local_mount(&store, 7, "no-root-seeded", &tenant_drive);
        let (st, probed) = send(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items/no-root-seeded/probe",
            None,
            &tenant_admin,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "unset-root probe: {probed}");
        let norm = normalized_forbidden_probe(&probed["data"]["probe"]);
        assert_eq!(norm["status"], "attention");
        assert!(norm.get("storage_used_bytes").is_none_or(Value::is_null));
        assert!(norm.get("storage_total_bytes").is_none_or(Value::is_null));
    }

    let _env_guard = EnvVarGuard::set_path("TOFU_TENANT_MOUNTS_ROOT", &tenant_root);

    // Allowed existing and absent-leaf paths inside <root>/<tenant>/u<owner> succeed.
    register_local_mount(&routes, &tenant_admin, "t-ok", &tenant_drive).await;
    let (st, ok_probe) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/t-ok/probe",
        None,
        &tenant_admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "tenant ok probe: {ok_probe}");
    assert_eq!(ok_probe["data"]["probe"]["status"], "online");

    register_local_mount(&routes, &tenant_admin, "t-future", &tenant_future).await;
    let (st, future_probe) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/t-future/probe",
        None,
        &tenant_admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "tenant future probe: {future_probe}");
    assert_eq!(future_probe["data"]["probe"]["status"], "offline");

    let mut rejected_cases: Vec<(&str, std::path::PathBuf)> = vec![
        ("out-dir", outside_dir),
        ("out-file", outside_file.clone()),
        ("out-file-child", outside_file.join("child")),
        ("out-missing", outside_missing),
        ("other-owner", other_owner_drive),
        ("other-tenant", other_tenant_drive),
        ("tenant-parent", tenant_root.join("acme")),
        ("data-exists", data_dir.join("db.sqlite")),
        ("data-missing", data_dir.join("missing")),
        ("uploads-dir", uploads_dir.clone()),
    ];
    #[cfg(unix)]
    {
        let escape_link = tenant_home.join("escape");
        let dangling_link = tenant_home.join("dangling");
        std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
        std::os::unix::fs::symlink(outside.join("nope"), &dangling_link).unwrap();
        rejected_cases.push(("escape-link", escape_link));
        rejected_cases.push(("dangling-link", dangling_link));
    }

    let mut expected_problem_detail: Option<String> = None;
    let mut expected_probe: Option<Value> = None;
    for (id, forbidden_path) in &rejected_cases {
        let (st, headers, body) = send_full(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &tenant_admin,
            Some(json!({
                "id": id,
                "category": "storage",
                "subtype": "local_folder",
                "name": id,
                "mount_path": forbidden_path.to_string_lossy()
            })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden_multitenant",
        );
        let detail = body["detail"].as_str().unwrap().to_owned();
        if let Some(ref want) = expected_problem_detail {
            assert_eq!(
                &detail, want,
                "POST detail oracle leak for {id}: got {detail:?} vs {want:?}"
            );
        } else {
            expected_problem_detail = Some(detail);
        }

        let (st, headers, body) = send_full(
            &routes,
            Method::PATCH,
            "/api/v4/resources/hub/items/t-ok",
            None,
            &tenant_admin,
            Some(json!({ "mount_path": forbidden_path.to_string_lossy() })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden_multitenant",
        );
        assert_eq!(
            body["detail"].as_str(),
            expected_problem_detail.as_deref(),
            "PATCH detail oracle leak for {id}"
        );

        // Pre-existing seeded records return an identical generic non-oracle probe snapshot.
        seed_local_mount(&store, 7, id, forbidden_path);
        let (st, probed) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{id}/probe"),
            None,
            &tenant_admin,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "probe {id}: {probed}");
        let norm = normalized_forbidden_probe(&probed["data"]["probe"]);
        assert_eq!(norm["status"], "attention", "probe {id}: {norm}");
        assert!(norm.get("storage_used_bytes").is_none_or(Value::is_null));
        assert!(norm.get("storage_total_bytes").is_none_or(Value::is_null));
        assert!(norm.get("latency_ms").is_none_or(Value::is_null));
        assert!(norm.get("http_status").is_none_or(Value::is_null));
        if let Some(ref want) = expected_probe {
            assert_eq!(&norm, want, "probe oracle leak for {id}: {norm} vs {want}");
        } else {
            expected_probe = Some(norm);
        }
    }
}

#[tokio::test]
async fn local_mount_probe_is_non_oracle_for_protected_dirs_and_leaks_no_disk_bytes() {
    let base = tempfile::tempdir().unwrap();
    let data_dir = base.path().join("data");
    let config_dir = data_dir.join("config");
    let logs_dir = base.path().join("logs");
    let uploads_dir = base.path().join("ext-uploads");
    let ok_dir = base.path().join("allowed");
    let data_existing_dir = data_dir.join("present");
    let data_existing_file = data_dir.join("secret.db");
    let data_missing = data_dir.join("absent");
    let uploads_existing = uploads_dir.join("files");
    let uploads_missing = uploads_dir.join("absent");
    for dir in [
        &config_dir,
        &logs_dir,
        &uploads_existing,
        &ok_dir,
        &data_existing_dir,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(&data_existing_file, "secret-payload").unwrap();

    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir)
        .with_uploads_dir(&uploads_dir);
    let admin = principal(1, &["capabilities", "admin"]);

    // Allowed mount still reports online (and disk totals on Unix via fstatvfs).
    register_local_mount(&routes, &admin, "ok-mount", &ok_dir).await;
    let (st, ok_probe) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/ok-mount/probe",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "ok probe: {ok_probe}");
    assert_eq!(ok_probe["data"]["probe"]["status"], "online");
    #[cfg(unix)]
    assert!(
        ok_probe["data"]["probe"]["storage_total_bytes"]
            .as_u64()
            .is_some(),
        "expected storage_total_bytes for allowed mount: {ok_probe}"
    );

    let mut forbidden_cases: Vec<(&str, std::path::PathBuf)> = vec![
        ("data-dir", data_existing_dir.clone()),
        ("data-file", data_existing_file.clone()),
        ("data-file-child", data_existing_file.join("nested")),
        ("data-missing", data_missing.clone()),
        ("cfg-dir", config_dir.clone()),
        ("logs-dir", logs_dir.clone()),
        ("uploads-exists", uploads_existing),
        ("uploads-missing", uploads_missing),
    ];
    #[cfg(unix)]
    {
        let link_to_data = ok_dir.join("to-data");
        let dangling_to_data = ok_dir.join("dangling-to-data");
        std::os::unix::fs::symlink(&data_existing_dir, &link_to_data).unwrap();
        std::os::unix::fs::symlink(&data_missing, &dangling_to_data).unwrap();
        forbidden_cases.push(("link-to-data", link_to_data));
        forbidden_cases.push(("dangling-to-data", dangling_to_data));
    }

    let mut expected_post_detail: Option<String> = None;
    let mut expected_probe: Option<Value> = None;
    for (id, forbidden_path) in &forbidden_cases {
        let (st, headers, body) = send_full(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &admin,
            Some(json!({
                "id": id,
                "category": "storage",
                "subtype": "local_folder",
                "name": id,
                "mount_path": forbidden_path.to_string_lossy()
            })),
        )
        .await;
        assert_hub_problem(
            st,
            &headers,
            &body,
            StatusCode::FORBIDDEN,
            "mount_forbidden",
        );
        let detail = body["detail"].as_str().unwrap().to_owned();
        if let Some(ref want) = expected_post_detail {
            assert_eq!(
                &detail, want,
                "POST detail oracle leak for {id}: got {detail:?} vs {want:?}"
            );
        } else {
            expected_post_detail = Some(detail);
        }

        seed_local_mount(&store, 1, id, forbidden_path);
        let (st, probed) = send(
            &routes,
            Method::POST,
            &format!("/api/v4/resources/hub/items/{id}/probe"),
            None,
            &admin,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "probe {id}: {probed}");
        let norm = normalized_forbidden_probe(&probed["data"]["probe"]);
        assert_eq!(norm["status"], "attention", "probe {id}: {norm}");
        let detail = norm["detail"].as_str().unwrap_or("");
        assert!(!detail.is_empty(), "expected generic detail: {norm}");
        assert!(
            !detail.contains(&forbidden_path.to_string_lossy().into_owned()),
            "probe detail must not echo forbidden path: {norm}"
        );
        assert!(norm.get("storage_used_bytes").is_none_or(Value::is_null));
        assert!(norm.get("storage_total_bytes").is_none_or(Value::is_null));
        assert!(norm.get("latency_ms").is_none_or(Value::is_null));
        assert!(norm.get("http_status").is_none_or(Value::is_null));
        assert!(norm.get("account_label").is_none_or(Value::is_null));
        assert!(norm.get("remote_drive_id").is_none_or(Value::is_null));
        if let Some(ref want) = expected_probe {
            assert_eq!(&norm, want, "probe oracle leak for {id}: {norm} vs {want}");
        } else {
            expected_probe = Some(norm);
        }
    }

    // Batch probe-all returns the exact same generic non-oracle snapshot for every forbidden item.
    let (st, batch) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/probe-all",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "probe-all: {batch}");
    assert_eq!(batch["data"]["online"], 1);
    assert_eq!(batch["data"]["attention"], forbidden_cases.len());
    assert_eq!(batch["data"]["offline"], 0);
    let results = batch["data"]["results"].as_array().unwrap();
    for entry in results {
        let id = entry["id"].as_str().unwrap();
        if id == "ok-mount" {
            assert_eq!(entry["probe"]["status"], "online");
        } else {
            let norm = normalized_forbidden_probe(&entry["probe"]);
            assert_eq!(
                Some(&norm),
                expected_probe.as_ref(),
                "probe-all oracle leak for {id}: {norm}"
            );
        }
    }
}

#[tokio::test]
async fn local_mount_read_is_bounded_on_large_sparse_file() {
    use std::io::Write;

    let base = tempfile::tempdir().unwrap();
    let data_dir = base.path().join("data");
    let logs_dir = base.path().join("logs");
    let mount_dir = base.path().join("mount");
    for dir in [&data_dir, &logs_dir, &mount_dir] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let sparse_len: u64 = 24 * 1024 * 1024;
    let sparse_path = mount_dir.join("large.log");
    let mut file = std::fs::File::create(&sparse_path).unwrap();
    let prefix = "A".repeat(16 * 1024);
    file.write_all(prefix.as_bytes()).unwrap();
    file.set_len(sparse_len).unwrap();
    drop(file);

    let routes = NativeRoutes::with_store(Arc::new(HubMockStore::default()))
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let admin = principal(1, &["capabilities", "admin"]);
    register_local_mount(&routes, &admin, "mnt", &mount_dir).await;

    let max_bytes: usize = 4096;
    let (st, body) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/mnt/files/read",
        None,
        &admin,
        Some(json!({ "path": "/large.log", "max_bytes": max_bytes })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body={body}");
    assert_eq!(body["data"]["truncated"], true);
    assert_eq!(body["data"]["binary"], false);
    assert_eq!(body["data"]["size_bytes"], sparse_len);
    assert_eq!(body["data"]["file"]["size_bytes"], sparse_len);
    let content = body["data"]["content"].as_str().unwrap();
    assert_eq!(content.len(), max_bytes);
    assert_eq!(content, &prefix[..max_bytes]);
}

#[tokio::test]
async fn local_mount_import_knowledge_checks_format_symlinks_and_upload_ceiling() {
    use std::io::Write;

    let base = tempfile::tempdir().unwrap();
    let data_dir = base.path().join("data");
    let logs_dir = base.path().join("logs");
    let mount_dir = base.path().join("mount");
    let outside = base.path().join("outside");
    for dir in [&data_dir, &logs_dir, &mount_dir, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_logs_dir(&logs_dir);
    let admin = principal(1, &["capabilities", "admin"]);
    register_local_mount(&routes, &admin, "kb", &mount_dir).await;

    let ceiling = routes.max_mutation_body_bytes(&Method::POST, "/api/v4/knowledge/documents");

    // Valid small markdown file.
    std::fs::write(
        mount_dir.join("note.md"),
        "# Research Note\nConfinement works properly.\n",
    )
    .unwrap();

    // Unsupported binary file: make unreadable on Unix (non-root) to prove it is never opened/read.
    let bin_path = mount_dir.join("video.bin");
    {
        let mut f = std::fs::File::create(&bin_path).unwrap();
        f.write_all(&[0x00, 0x01, 0x02, 0x03]).unwrap();
        f.set_len((ceiling as u64) + 1024).unwrap();
    }
    #[cfg(unix)]
    let _bin_mode_guard = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        ModeRestoreGuard {
            path: bin_path.clone(),
            mode: 0o644,
        }
    };

    // Supported extension exceeding the existing HTTP/knowledge upload ceiling.
    let huge_md_path = mount_dir.join("oversized.md");
    {
        let mut f = std::fs::File::create(&huge_md_path).unwrap();
        f.write_all(b"# Oversized\n").unwrap();
        f.set_len((ceiling as u64) + 1).unwrap();
    }

    // Outside file referenced by symlinks.
    std::fs::write(outside.join("secret.md"), "# Secret\nDo not index.\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.md"), mount_dir.join("link.md")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.md"), mount_dir.join("link.bin")).unwrap();
        std::os::unix::fs::symlink(&outside, mount_dir.join("link_dir")).unwrap();
    }

    // 1. Single-file symlink targets are rejected (even with unsupported extension).
    #[cfg(unix)]
    for target in ["/link.md", "/link.bin", "/link_dir/secret.md", "/link_dir"] {
        let (st, body) = send(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items/kb/files/import-knowledge",
            None,
            &admin,
            Some(json!({ "path": target })),
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "symlink import {target} must fail with 400/403, got {st} body={body}"
        );
    }

    // 2. Single-file unsupported binary is skipped as unsupported without opening/reading it.
    let (st, body) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/kb/files/import-knowledge",
        None,
        &admin,
        Some(json!({ "path": "/video.bin" })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "unsupported binary single import: {body}"
    );
    assert_eq!(body["data"]["imported_count"], 0);
    assert_eq!(body["data"]["error_count"], 1);
    assert_eq!(
        body["data"]["errors"][0]["error"],
        "This document format has no native parser"
    );

    // 3. Single-file oversized markdown is rejected with 413 without loading unbounded bytes.
    let (st, headers, body) = send_full(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/kb/files/import-knowledge",
        None,
        &admin,
        Some(json!({ "path": "/oversized.md" })),
    )
    .await;
    assert_hub_problem(
        st,
        &headers,
        &body,
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
    );

    // 4. Folder import indexes only note.md, skips binary.bin & oversized.md without reading, skips symlinks.
    let (st, body) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items/kb/files/import-knowledge",
        None,
        &admin,
        Some(json!({ "path": "/" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "folder import: {body}");
    assert_eq!(body["data"]["imported_count"], 1, "body={body}");
    let indexed = body["data"]["indexed"].as_array().unwrap();
    assert_eq!(indexed.len(), 1);
    assert_eq!(indexed[0]["name"], "note.md");
    let errors = body["data"]["errors"].as_array().unwrap();
    let err_map: BTreeMap<&str, &str> = errors
        .iter()
        .filter_map(|e| Some((e["name"].as_str()?, e["error"].as_str()?)))
        .collect();
    assert_eq!(
        err_map.get("video.bin").copied(),
        Some("This document format has no native parser"),
        "errors={errors:?}"
    );
    assert!(
        err_map
            .get("oversized.md")
            .is_some_and(|msg| msg.contains("exceeds")),
        "errors={errors:?}"
    );
    assert!(
        !err_map.contains_key("link.md"),
        "symlink should be skipped"
    );
    assert_eq!(store.knowledge_docs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn colab_config_and_callback_errors_are_owner_bound_and_actionable() {
    let tmp = tempfile::tempdir().unwrap();
    let routes = NativeRoutes::with_store(Arc::new(HubMockStore::default()))
        .with_data_dir(tmp.path().to_owned())
        .with_colab_transport(Arc::new(FakeColabTransport::default()));
    let admin = principal(1, &["admin"]);
    let config = "/api/v4/resources/colab/config";
    let callback = "/api/v4/resources/colab/oauth/callback";
    let authorize = "/api/v4/resources/colab/oauth/authorize";
    let (_, status) = send(&routes, Method::GET, config, None, &admin, None).await;
    assert_eq!(status["data"]["builtin_available"], false);
    assert_eq!(status["data"]["mode"], "custom_byo");
    let expected = status["data"]["suggested_redirect_uri"].clone();
    for (input, reason) in [
        (json!({"google_json":"{bad"}), "INVALID_JSON"),
        (
            json!({"web":{"client_secret":"secret"}}),
            "MISSING_CLIENT_ID",
        ),
        (
            json!({"installed":{"client_id":"cid"}}),
            "MISSING_CLIENT_SECRET",
        ),
        (
            json!({"client_id":"id","client_secret":"secret","project_id":"../bad"}),
            "INVALID_PROJECT_ID",
        ),
    ] {
        let (code, body) = send(&routes, Method::PUT, config, None, &admin, Some(input)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "INVALID_CLIENT_CONFIG");
        assert_eq!(body["reason"], reason);
    }
    let (code,body)=send(&routes,Method::PUT,config,None,&admin,Some(json!({
        "installed":{"client_id":"cid","client_secret":"c-secret","project_id":"user-project","redirect_uris":["http://localhost"]}
    }))).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["project_id"], "user-project");
    assert_eq!(body["data"]["client_type"], "installed");
    for (provider, expected_code) in [
        ("access_denied", "ACCESS_DENIED_TEST_USER"),
        ("redirect_uri_mismatch", "REDIRECT_URI_MISMATCH"),
        ("deleted_client", "INVALID_CLIENT_CONFIG"),
    ] {
        let (_, start) = send(
            &routes,
            Method::POST,
            authorize,
            None,
            &admin,
            Some(json!({"mode":"custom_byo","popup":true})),
        )
        .await;
        let url = url::Url::parse(start["data"]["authorization_url"].as_str().unwrap()).unwrap();
        let args: std::collections::BTreeMap<_, _> = url.query_pairs().collect();
        assert!(args["scope"].contains("service.management"));
        let state = &args["state"];
        let _ = send_full(
            &routes,
            Method::GET,
            callback,
            Some("state=bogus&error=access_denied"),
            &admin,
            None,
        )
        .await;
        let (_, pending) = send(&routes, Method::GET, config, None, &admin, None).await;
        assert_eq!(pending["data"]["pending"], true);
        let (code, headers, _) = send_full(
            &routes,
            Method::GET,
            callback,
            Some(&format!(
                "state={state}&error={provider}&error_description=private-detail"
            )),
            &admin,
            None,
        )
        .await;
        assert_eq!(code, StatusCode::SEE_OTHER);
        assert_eq!(
            headers[http::header::LOCATION],
            format!(
                "/#/devices/colab/complete/{}",
                start["data"]["flow_id"].as_str().unwrap()
            )
        );
        let (_, status) = send(&routes, Method::GET, config, None, &admin, None).await;
        let flow = &status["data"];
        assert_eq!(flow["pending"], false);
        assert_eq!(flow["flow_id"], start["data"]["flow_id"]);
        assert_eq!(flow["oauth_error"]["code"], expected_code);
        if provider == "redirect_uri_mismatch" {
            assert_eq!(flow["oauth_error"]["expected_redirect_uri"], expected);
        }
        if provider == "deleted_client" {
            assert_eq!(flow["oauth_error"]["reason"], "CLIENT_REVOKED");
        }
        for sensitive in ["private-detail", "c-secret", state.as_ref()] {
            assert!(!flow.to_string().contains(sensitive));
        }
        let (_, other) = send(
            &routes,
            Method::GET,
            config,
            None,
            &principal(2, &["admin"]),
            None,
        )
        .await;
        assert!(other["data"]["flow_id"].is_null());
    }
}

#[tokio::test]
async fn shared_resource_credentials_crud_reuse_rotation_and_delete_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path().to_owned());
    let admin = principal(1, &["admin", "capabilities"]);
    let other_owner = principal(2, &["admin", "capabilities"]);

    // 1. Create a reusable shared credential for S3/OSS.
    let (code, created) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/credentials",
        None,
        &admin,
        Some(json!({
            "name": "Aliyun OSS Main",
            "provider_family": "s3_oss",
            "secret": "LTAI5tKeyId1234:SuperSecretKeyV1",
            "notes": "Primary research buckets"
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{created}");
    assert!(!created.to_string().contains("SuperSecretKeyV1"));
    let cred_id = created["data"]["credential"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        created["data"]["credential"]["account_hint"],
        "LTAI5tKeyId1234"
    );

    // 2. Register two separate S3/OSS buckets reusing the same credential_id (zero secret re-entry).
    for (id, name, bucket) in [
        (
            "oss-datasets",
            "OSS Datasets",
            "https://datasets.oss-cn-hangzhou.aliyuncs.com",
        ),
        (
            "oss-backups",
            "OSS Backups",
            "https://backups.oss-cn-hangzhou.aliyuncs.com",
        ),
    ] {
        let (st, item_res) = send(
            &routes,
            Method::POST,
            "/api/v4/resources/hub/items",
            None,
            &admin,
            Some(json!({
                "id": id,
                "category": "storage",
                "subtype": "s3_oss",
                "name": name,
                "endpoint": bucket,
                "credential_id": cred_id
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{item_res}");
        assert_eq!(item_res["data"]["item"]["has_secret"], true);
        assert_eq!(item_res["data"]["item"]["credential_id"], cred_id);
        assert_eq!(
            item_res["data"]["item"]["credential_name"],
            "Aliyun OSS Main"
        );
    }

    // 3. Creating a WebDAV item with save_credential_name automatically saves a reusable shared credential.
    let (st, dav_res) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &admin,
        Some(json!({
            "id": "nas-papers",
            "category": "storage",
            "subtype": "webdav",
            "name": "NAS Papers",
            "endpoint": "https://nas.local:5006/papers",
            "secret": "researcher:nas-secret-1",
            "save_credential_name": "Lab NAS Account"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{dav_res}");
    assert!(!dav_res.to_string().contains("nas-secret-1"));
    assert_eq!(
        dav_res["data"]["item"]["credential_name"],
        "Lab NAS Account"
    );
    let nas_cred_id = dav_res["data"]["item"]["credential_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 4. Hub snapshot and /api/v4/resources/credentials project both shared credentials with linked resources.
    let (st, creds_list) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/credentials",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{creds_list}");
    let creds = creds_list["data"]["credentials"].as_array().unwrap();
    let oss_cred = creds.iter().find(|c| c["id"] == cred_id).unwrap();
    let linked_names: Vec<&str> = oss_cred["linked_resource_names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(linked_names, vec!["OSS Backups", "OSS Datasets"]);

    // Cross-owner isolation: owner 2 cannot read or reference owner 1's shared credentials.
    let (st, other_list) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/credentials",
        None,
        &other_owner,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(other_list["data"]["credentials"]
        .as_array()
        .unwrap()
        .is_empty());

    // 5. Rotating the shared credential once updates its secret cleanly without leaking plaintext.
    let (st, rotated) = send(
        &routes,
        Method::PATCH,
        &format!("/api/v4/resources/credentials/{cred_id}"),
        None,
        &admin,
        Some(json!({
            "name": "Aliyun OSS Main (Rotated)",
            "secret": "LTAI5tKeyId9999:SuperSecretKeyV2",
            "expected_version": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{rotated}");
    assert!(!rotated.to_string().contains("SuperSecretKeyV2"));
    assert_eq!(
        rotated["data"]["credential"]["account_hint"],
        "LTAI5tKeyId9999"
    );

    // 6. Deleting an in-use shared credential is refused with 409 unless force=true.
    let (st, conflict) = send(
        &routes,
        Method::DELETE,
        &format!("/api/v4/resources/credentials/{cred_id}"),
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["code"], "credential_in_use");

    let (st, forced) = send(
        &routes,
        Method::DELETE,
        &format!("/api/v4/resources/credentials/{cred_id}"),
        Some("force=true"),
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{forced}");
    assert_eq!(forced["data"]["deleted"], true);

    // Clean up second credential (after force unlink)
    let (st, _) = send(
        &routes,
        Method::DELETE,
        &format!("/api/v4/resources/credentials/{nas_cred_id}"),
        Some("force=true"),
        &admin,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

struct UnifiedGoogleFakeTransport;

impl tofu_front_host::routes::colab::ColabTransport for UnifiedGoogleFakeTransport {
    fn send<'a>(
        &'a self,
        _owner: u64,
        request: tofu_front_host::routes::colab::ColabRequest,
        _bearer: Option<&'a str>,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        tofu_front_host::routes::colab::ColabReply,
                        tofu_front_host::routes::colab::ColabNetworkError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let path = request.url.path().to_owned();
            let body = if path == "/token" {
                json!({
                    "access_token": "unified-google-access",
                    "refresh_token": "unified-google-refresh",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                    "scope": "https://www.googleapis.com/auth/colaboratory https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/userinfo.email"
                })
            } else if path == "/v1beta/runtimes" {
                json!({
                    "runtimes": [{
                        "name": "runtimes/tofu-live",
                        "runtimeSpec": {
                            "variant": "VARIANT_GPU",
                            "accelerator": "A100",
                            "shape": "SHAPE_STANDARD"
                        },
                        "version": "v1"
                    }]
                })
            } else {
                json!({ "runtimeSpecs": [] })
            };
            Ok(tofu_front_host::routes::colab::ColabReply {
                status: StatusCode::OK,
                body,
            })
        })
    }
}

impl GdriveTransport for UnifiedGoogleFakeTransport {
    fn send<'a>(
        &'a self,
        _owner: u64,
        request: GdriveRequest,
        _bearer: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<GdriveReply, GdriveNetworkError>> + Send + 'a>> {
        Box::pin(async move {
            let bytes = if request.url.contains("oauth2.googleapis.com/token") {
                serde_json::to_vec(&json!({
                    "access_token": "unified-google-access",
                    "refresh_token": "unified-google-refresh",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                    "scope": "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/colaboratory https://www.googleapis.com/auth/userinfo.email"
                }))
                .unwrap()
            } else {
                serde_json::to_vec(&json!({
                    "user": {
                        "emailAddress": "researcher@example.edu",
                        "displayName": "Researcher"
                    },
                    "storageQuota": {
                        "usage": "1048576",
                        "limit": "10737418240"
                    }
                }))
                .unwrap()
            };
            Ok(GdriveReply {
                status: StatusCode::OK,
                bytes,
            })
        })
    }
}

#[tokio::test]
async fn unified_google_oauth_shares_client_callback_and_grant_across_colab_and_drive_and_prunes_stale_allocations(
) {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(HubMockStore::default());
    let transport = Arc::new(UnifiedGoogleFakeTransport);
    let routes = NativeRoutes::with_store(
        Arc::clone(&store) as Arc<dyn tofu_front_host::routes::ApiStoragePort>
    )
    .with_data_dir(tmp.path().to_owned())
    .with_colab_transport(transport.clone())
    .with_gdrive_transport(transport);
    let admin = principal(1, &["admin", "capabilities"]);

    // 1. Configure Google OAuth ONCE via Colab.
    let (code, cfg_res) = send(
        &routes,
        Method::PUT,
        "/api/v4/resources/colab/config",
        None,
        &admin,
        Some(json!({
            "client_id": "shared-google-client.apps.googleusercontent.com",
            "client_secret": "GOCSPX-shared-secret"
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{cfg_res}");

    // 2. Google Drive IMMEDIATELY sees configured=true using the exact same client & callback URI.
    let (code, gd_before) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{gd_before}");
    assert_eq!(gd_before["data"]["configured"], true);
    assert_eq!(gd_before["data"]["shared_google_client"], true);
    assert_eq!(gd_before["data"]["client_source"], "shared");
    assert!(gd_before["data"]["redirect_uri"]
        .as_str()
        .unwrap()
        .ends_with("/api/v4/resources/colab/oauth/callback"));

    // 3. Authorize ONCE from Colab with include_drive=true -> BOTH Colab & Drive connect!
    let (code, start) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/colab/oauth/authorize",
        None,
        &admin,
        Some(json!({ "mode": "custom_byo", "popup": true, "include_drive": true })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{start}");
    let auth_url = url::Url::parse(start["data"]["authorization_url"].as_str().unwrap()).unwrap();
    let params: BTreeMap<_, _> = auth_url.query_pairs().into_owned().collect();
    assert_eq!(params["include_granted_scopes"], "true");
    assert!(params["scope"].contains("https://www.googleapis.com/auth/colaboratory"));
    assert!(params["scope"].contains("https://www.googleapis.com/auth/drive"));

    let (cb_code, _, _) = send_full(
        &routes,
        Method::GET,
        "/api/v4/resources/colab/oauth/callback",
        Some(&format!("state={}&code=auth-code-123", params["state"])),
        &admin,
        None,
    )
    .await;
    assert_eq!(cb_code, StatusCode::SEE_OTHER);

    let (code, colab_cfg) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/colab/config",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(colab_cfg["data"]["connected"], true);
    assert_eq!(colab_cfg["data"]["gdrive_connected"], true);
    assert_eq!(colab_cfg["data"]["account_email"], "researcher@example.edu");
    let grant_id = colab_cfg["data"]["flow_id"].as_str().unwrap().to_owned();

    let (code, gd_after) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{gd_after}");
    assert_eq!(gd_after["data"]["connected"], true);
    assert_eq!(gd_after["data"]["colab_connected"], true);
    assert_eq!(gd_after["data"]["account_email"], "researcher@example.edu");

    // 4. Seed stale & duplicate local Ready allocations -> GET /api/v4/resources/colab reconciles & prunes them!
    use tofu_resource_fabric::changes::{
        change_key, ChangeIntent, ChangeRecord, ColabAllocation, ColabOutcome, Settlement,
        NAMESPACE as CHANGES_NAMESPACE,
    };
    use tofu_resource_fabric::colab::{Runtime, RuntimeRequirement, RuntimeSpec};
    let spec = RuntimeSpec {
        variant: "VARIANT_GPU".into(),
        accelerator: "A100".into(),
        shape: "SHAPE_STANDARD".into(),
    };
    for (alloc_id, rt_name) in [
        ("rch-dead1111111111111111111111111111", "runtimes/tofu-dead"),
        ("rch-dead2222222222222222222222222222", "runtimes/tofu-dead"),
        ("rch-live1111111111111111111111111111", "runtimes/tofu-live"),
        ("rch-live2222222222222222222222222222", "runtimes/tofu-live"),
    ] {
        let rec = ChangeRecord {
            owner: 1,
            id: alloc_id.into(),
            base_revision: 0,
            conversation_id: None,
            intent: ChangeIntent::PrepareColab {
                requirements: RuntimeRequirement::default(),
            },
            workspace_move_review: None,
            paired_workspace_review: None,
            workspace_execution_review: None,
            named_service_request: None,
            settlement: Settlement::Colab {
                allocation: ColabAllocation::Ready {
                    grant_id: grant_id.clone(),
                    runtime: Runtime {
                        name: rt_name.into(),
                        runtime_spec: spec.clone(),
                        version: "v1".into(),
                    },
                    outcome: ColabOutcome::Reused,
                    approver: Some("owner:1".into()),
                },
            },
        };
        store.records.lock().unwrap().insert(
            (CHANGES_NAMESPACE.to_owned(), change_key(1, alloc_id)),
            (serde_json::to_value(rec).unwrap(), 1),
        );
    }

    let (code, inv) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/colab",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{inv}");
    let active = inv["data"]["active_allocations"].as_array().unwrap();
    assert_eq!(
        active.len(),
        1,
        "stale dead and duplicate ready allocations must be pruned: {active:?}"
    );
    assert_eq!(active[0]["runtime"]["name"], "runtimes/tofu-live");

    // 5. Cross-callback delegation: Drive authorizes using Colab's already-registered callback URI!
    let _ = send(
        &routes,
        Method::DELETE,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    let (code, gd_start) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/gdrive/oauth/authorize",
        None,
        &admin,
        Some(json!({ "access_scope": "read_write", "include_colab": true })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{gd_start}");
    let gd_url = url::Url::parse(gd_start["data"]["authorization_url"].as_str().unwrap()).unwrap();
    let gd_params: BTreeMap<_, _> = gd_url.query_pairs().into_owned().collect();
    assert!(gd_params["redirect_uri"].ends_with("/api/v4/resources/colab/oauth/callback"));
    let (cb_code, cb_headers, _) = send_full(
        &routes,
        Method::GET,
        "/api/v4/resources/colab/oauth/callback",
        Some(&format!("state={}&code=drive-code-456", gd_params["state"])),
        &admin,
        None,
    )
    .await;
    assert_eq!(cb_code, StatusCode::SEE_OTHER);
    assert_eq!(cb_headers[http::header::LOCATION], "/#/devices/gdrive");

    let (code, gd_reconnected) = send(
        &routes,
        Method::GET,
        "/api/v4/resources/gdrive",
        None,
        &admin,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(gd_reconnected["data"]["connected"], true);
}
