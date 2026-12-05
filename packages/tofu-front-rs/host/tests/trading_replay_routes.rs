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
use tofu_storage_client::contract::{
    trading_list_limit, trading_owner_prefix, trading_row_key, TRADING_GET, TRADING_LIST,
};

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

struct PortfolioStore {
    forged: bool,
}

impl ApiStoragePort for PortfolioStore {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        Some(7)
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(payload["user_id"], 7);
        if operation == TRADING_GET {
            let key = trading_row_key(
                7,
                "trading_user_config",
                &[json!(7), json!("available_cash")],
            )
            .unwrap();
            assert_eq!(payload["key"], key);
            return Ok(json!({"version":1,"document":{
                "key":key,"logical_table":"trading_user_config","owner_user_id":7,"schema_version":1,
                "row":{"key":"available_cash","user_id":7,"value":"503.25"},
            }}));
        }
        assert_eq!(operation, TRADING_LIST);
        let limit = trading_list_limit();
        let prefix = trading_owner_prefix(7, "trading_holdings").unwrap();
        assert_eq!(payload["key_prefix"], prefix);
        assert_eq!(
            payload["filters"],
            json!({"logical_table":"trading_holdings","owner_user_id":7})
        );
        assert_eq!(payload["limit"], limit);
        let mut rows: Vec<(String, Value)> = (1..=limit + 1).map(|id| {
            let key = trading_row_key(7, "trading_holdings", &[json!(id)]).unwrap();
            let date = if id == limit + 1 { "2024-12-31" } else { "2024-01-08" };
            let owner = if self.forged { 8 } else { 7 };
            let stored = json!({"version":1,"document":{
                "key":key,"logical_table":"trading_holdings","owner_user_id":owner,"schema_version":1,
                "row":{"id":id,"user_id":owner,"symbol":"600519","buy_price":15.0,"shares":2.5,"buy_date":date,
                    "note":"owner note","asset_name":"name","storage_metadata":"private"},
            }});
            (key, stored)
        }).collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let after = payload
            .get("after_key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(Value::Array(
            rows.into_iter()
                .filter(|(key, _)| key.as_str() > after)
                .take(limit)
                .map(|(_, row)| row)
                .collect(),
        ))
    }

    fn command(
        &self,
        _: &str,
        _: &Map<String, Value>,
        _: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        panic!("portfolio read attempted a write")
    }
}

#[tokio::test]
async fn trading_holdings_pages_current_owner_and_projects_book_data() {
    let routes = NativeRoutes::with_store(Arc::new(PortfolioStore { forged: false }));
    let path = "/api/v4/trading/holdings";
    let (status, body) = read(&routes, Method::GET, path, Some(&principal(7, true))).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["data"]["available_cash"], 503.25);
    let holdings = value["data"]["holdings"].as_array().unwrap();
    assert_eq!(holdings.len(), trading_list_limit() + 1);
    assert_eq!(
        holdings[0],
        json!({
            "id":(trading_list_limit() + 1).to_string(),"symbol":"600519","buy_price":15.0,"buy_date":"2024-12-31",
            "shares":2.5,"note":"owner note","asset_name":"name",
        })
    );
    let (status, body) = read(&routes, Method::HEAD, path, Some(&principal(7, true))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    let (status, _) = read(&routes, Method::GET, path, Some(&principal(8, true))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn trading_holdings_rejects_a_row_from_another_owner() {
    let routes = NativeRoutes::with_store(Arc::new(PortfolioStore { forged: true }));
    let (status, body) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/holdings",
        Some(&principal(7, true)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["code"], "trading_holdings_integrity");
    assert!(!String::from_utf8_lossy(&body).contains("owner note"));
}

struct UnavailablePortfolio {
    manifest: Value,
}

impl ApiStoragePort for UnavailablePortfolio {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(payload["user_id"], 7);
        if operation == tofu_storage_client::contract::TRADING_MANIFEST_GET {
            assert_eq!(payload["namespace"], "tofu.trading");
            return Ok(self.manifest.clone());
        }
        assert!(matches!(operation, TRADING_GET | TRADING_LIST));
        Err(RouteStorageError::new(
            "plugin_storage_incompatible",
            "Fixture unavailable",
            false,
            None,
            None,
        ))
    }

    fn command(
        &self,
        _: &str,
        _: &Map<String, Value>,
        _: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        panic!("public trading read cannot register the manifest")
    }
}

#[tokio::test]
async fn trading_reads_treat_only_a_verified_absent_manifest_as_empty() {
    let actor = principal(7, true);
    let path = "/api/v4/trading/holdings";
    let routes = NativeRoutes::with_store(Arc::new(UnavailablePortfolio {
        manifest: Value::Null,
    }));
    let (status, body) = read(&routes, Method::GET, path, Some(&actor)).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["data"], json!({"holdings":[],"available_cash":0}));
    let (status, _) = read(
        &routes,
        Method::GET,
        &format!("/api/v4/trading/replays/{RUN}"),
        Some(&actor),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let routes = NativeRoutes::with_store(Arc::new(UnavailablePortfolio {
        manifest: tofu_storage_client::contract::trading_storage_manifest().clone(),
    }));
    let (status, body) = read(&routes, Method::GET, path, Some(&actor)).await;
    assert!(!status.is_success());
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["code"], "storage_unavailable");
}
