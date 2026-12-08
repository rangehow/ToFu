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
use tofu_front_host::routes::resource_endpoint_probe::{
    ResourceEndpointNetworkError, ResourceEndpointProbe,
};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

#[derive(Default)]
struct HubMockStore {
    records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
}

impl ApiStoragePort for HubMockStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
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
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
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
            _ => Ok(json!({})),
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

async fn send(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    query: Option<&str>,
    auth: &AuthContext,
    body: Option<Value>,
) -> (StatusCode, Value) {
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
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, parsed)
}

#[tokio::test]
async fn resource_hub_crud_probe_redaction_and_owner_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(HubMockStore::default());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path().to_path_buf())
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

    // 2. Non-admin cannot create custom items.
    let (status, _) = send(
        &routes,
        Method::POST,
        "/api/v4/resources/hub/items",
        None,
        &reader_a,
        Some(json!({ "category": "storage", "subtype": "webdav", "name": "Blocked" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 3. Rejects embedded credentials in URL.
    let (status, _) = send(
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
    assert_eq!(status, StatusCode::BAD_REQUEST);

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

    // 6. Local mount drive probe verifies real mounted directory.
    let mount_dir = tmp.path().join("gdrive-mount");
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
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["id"], "custom:gdrive-local");

    // 8. Owner B cannot see or mutate Owner A's custom resources.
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
    let (status, _) = send(
        &routes,
        Method::DELETE,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_b,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 9. CAS conflict on stale expected_version, then valid PATCH & DELETE.
    let (status, _) = send(
        &routes,
        Method::PATCH,
        "/api/v4/resources/hub/items/dav-work",
        None,
        &admin_a,
        Some(json!({ "name": "Stale Update", "expected_version": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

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
}
