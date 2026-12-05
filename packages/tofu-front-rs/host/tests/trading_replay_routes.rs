use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_storage_client::contract::{trading_row_key, TRADING_GET};

const RUN: &str = "00000000-0000-0000-0000-000000000007";
const DAY: &str = "2024-01-08";
const REQUEST: &str = "00000000-0000-0000-0000-000000000008";

#[derive(Default)]
struct ReplayStore {
    reads: AtomicUsize,
}

impl ApiStoragePort for ReplayStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(operation, TRADING_GET);
        self.reads.fetch_add(1, Ordering::Relaxed);
        for (table, primary, row) in [
            (
                "trading_replay_runs",
                vec![json!(RUN)],
                json!({
                    "run_id":RUN,
                    "state":{"status":"complete","input":"private-fingerprint","checkpoint":"private-state"},
                }),
            ),
            (
                "trading_replay_steps",
                vec![json!(RUN), json!(DAY)],
                json!({
                    "run_id":RUN,"date":DAY,"receipt":json!({
                        "request_id":REQUEST,"date":DAY,"status":"complete","report":{"date":DAY,"equity":940.0},
                    }).to_string(),
                }),
            ),
        ] {
            let key = trading_row_key(7, table, &primary).unwrap();
            if payload["key"] == key {
                return Ok(json!({"version": 1, "document": {
                    "key":key,"logical_table":table,"owner_user_id":7,"schema_version":1,"row":row,
                }}));
            }
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        _: &str,
        _: &Map<String, Value>,
        _: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        panic!("trading read attempted a write")
    }
}

fn principal(owner: i64, capability: bool) -> AuthContext {
    let mut scopes = BTreeSet::from(["tasks".to_owned()]);
    if capability {
        scopes.insert("agents:trading".to_owned());
    }
    AuthContext {
        key_id: "trading-fixture".into(),
        name: "trading-fixture".into(),
        scopes,
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: None,
    }
}

async fn read(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    principal: Option<&AuthContext>,
) -> (StatusCode, Bytes) {
    let response = routes
        .handle(
            &method,
            path,
            None,
            &HeaderMap::new(),
            Bytes::new(),
            principal,
            "trading-read-fixture",
        )
        .await
        .expect("native trading route");
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

#[tokio::test]
async fn owned_route_projects_replay_and_one_accepted_day() {
    let store = Arc::new(ReplayStore::default());
    let routes = NativeRoutes::with_store(store);
    let owner = principal(7, true);
    let path = format!("/api/v4/trading/replays/{RUN}");
    let (status, body) = read(&routes, Method::GET, &path, Some(&owner)).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["data"], json!({"run_id":RUN,"status":"complete"}));
    let day = format!("{path}/days/{DAY}");
    let (status, body) = read(&routes, Method::GET, &day, Some(&owner)).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["data"]["report"]["equity"], 940.0);
    assert_eq!(value["data"]["request_id"], REQUEST);
    let (status, body) = read(&routes, Method::HEAD, &day, Some(&owner)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
}

#[tokio::test]
async fn trading_scope_and_date_validation_run_before_storage() {
    let store = Arc::new(ReplayStore::default());
    let routes = NativeRoutes::with_store(store.clone());
    let path = format!("/api/v4/trading/replays/{RUN}");
    let (status, _) = read(&routes, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = read(&routes, Method::GET, &path, Some(&principal(7, false))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = read(
        &routes,
        Method::GET,
        &format!("{path}/days/2024-02-31"),
        Some(&principal(7, true)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(store.reads.load(Ordering::Relaxed), 0);
    let (status, _) = read(&routes, Method::GET, &path, Some(&principal(8, true))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(store.reads.load(Ordering::Relaxed), 1);
}
