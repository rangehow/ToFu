use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_storage_client::contract::{
    trading_list_limit, trading_owner_prefix, trading_row_key, TRADING_BATCH, TRADING_GET,
    TRADING_LIST, TRADING_MANIFEST_GET, TRADING_PUT,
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
                let flag = tofu_contracts::trading_replay_read::STATUS_ONLY;
                if table == "trading_replay_runs" {
                    assert_eq!(payload[flag], true);
                } else {
                    assert!(!payload.contains_key(flag));
                }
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
        let table = payload["filters"]["logical_table"].as_str().unwrap();
        assert!(matches!(table, "trading_holdings" | "trading_transactions"));
        let prefix = trading_owner_prefix(7, table).unwrap();
        assert_eq!(payload["key_prefix"], prefix);
        assert_eq!(payload["filters"]["owner_user_id"], 7);
        assert_eq!(payload["limit"], limit);
        let mut rows: Vec<(String, Value)> = (1..=limit + 1).map(|id| {
            let key = trading_row_key(7, table, &[json!(id)]).unwrap();
            let date = if id == limit + 1 { "2024-12-31" } else { "2024-01-08" };
            let owner = if self.forged { 8 } else { 7 };
            let row = if table == "trading_holdings" {
                json!({"id":id,"user_id":owner,"symbol":"600519","buy_price":15.0,"shares":2.5,"buy_date":date,
                    "note":"owner note","asset_name":"name","storage_metadata":"private"})
            } else {
                json!({"id":id,"user_id":owner,"symbol":"600519","price":15.0,"shares":2.5,"tx_date":date,
                    "amount":37.5,"type":"buy","created_at": id * 2,"note":"recorded","asset_name":"name"})
            };
            let stored = json!({"version":1,"document":{
                "key":key,"logical_table":table,"owner_user_id":owner,"schema_version":1,"row":row,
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
            "id":(trading_list_limit() + 1).to_string(),"version":"1","symbol":"600519","buy_price":15.0,"buy_date":"2024-12-31",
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
    assert_eq!(
        value["data"],
        json!({"holdings":[],"available_cash":0,"cash_version":"0"})
    );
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

#[derive(Default)]
struct CashStore {
    registered: bool,
    version: u64,
    row: Value,
    receipts: HashMap<String, (Map<String, Value>, Value)>,
}

#[derive(Default)]
struct CashFixture(Mutex<CashStore>);

impl ApiStoragePort for CashFixture {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        Some(7)
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(payload["user_id"], 7);
        let store = self.0.lock().unwrap();
        if operation == TRADING_MANIFEST_GET {
            return Ok(if store.registered {
                tofu_storage_client::contract::trading_storage_manifest().clone()
            } else {
                Value::Null
            });
        }
        assert_eq!(operation, TRADING_GET);
        if !store.registered {
            return Err(cash_test_error("plugin_storage_incompatible"));
        }
        if store.version == 0 {
            return Ok(Value::Null);
        }
        assert_eq!(store.row["key"], payload["key"]);
        Ok(json!({"document":store.row,"version":store.version}))
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(payload["user_id"], 7);
        let mut store = self.0.lock().unwrap();
        if operation == "plugin.register" {
            assert_eq!(
                &payload["manifest"],
                tofu_storage_client::contract::trading_storage_manifest()
            );
            store.registered = true;
            return Ok(json!({"namespace":"tofu.trading","version":1}));
        }
        assert_eq!(operation, TRADING_PUT);
        if !store.registered {
            return Err(cash_test_error("plugin_storage_incompatible"));
        }
        let id = id.unwrap();
        if let Some((accepted, receipt)) = store.receipts.get(id) {
            assert_eq!(accepted, payload);
            return Ok(receipt.clone());
        }
        if payload["expected_version"].as_u64() != Some(store.version) {
            return Err(cash_test_error("database_conflict"));
        }
        store.row = payload["document"].clone();
        store.version += 1;
        let receipt = json!({"key":store.row["key"],"version":store.version});
        store
            .receipts
            .insert(id.to_owned(), (payload.clone(), receipt.clone()));
        Ok(receipt)
    }
}

fn cash_test_error(code: &str) -> RouteStorageError {
    RouteStorageError::new(code, "Cash fixture", false, None, None)
}

async fn post_cash(routes: &NativeRoutes, actor: &AuthContext, body: Value) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/trading/cash",
            None,
            &headers,
            Bytes::from(body.to_string()),
            Some(actor),
            "trading-cash-fixture",
        )
        .await
        .expect("native cash update");
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn trading_cash_updates_are_scoped_and_accepted_retries_keep_the_newer_balance() {
    let store = Arc::new(CashFixture::default());
    let routes = NativeRoutes::with_store(store.clone());
    let actor = principal(7, true);
    let path = "/api/v4/trading/cash";
    assert!(routes.claims_mutation(&Method::POST, path));

    let (status, empty) = read(&routes, Method::GET, path, Some(&actor)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&empty).unwrap()["data"],
        json!({"cash":0,"version":"0"})
    );
    assert!(!store.0.lock().unwrap().registered);

    let initial = json!({"amount":"125.75","expected_version":"0"});
    let (status, receipt) = post_cash(&routes, &actor, initial.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(receipt["data"], json!({"cash":125.75,"version":"1"}));

    let (status, updated) = post_cash(
        &routes,
        &actor,
        json!({"amount":251.25,"expected_version":"1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["data"], json!({"cash":251.25,"version":"2"}));

    let (status, replayed) = post_cash(&routes, &actor, initial.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed["data"], receipt["data"]);
    assert_eq!(
        post_cash(&routes, &actor, json!({"amount":1,"expected_version":"0"}))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post_cash(
            &routes,
            &actor,
            json!({"amount":"NaN","expected_version":"2"})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_cash(&routes, &principal(8, true), initial).await.0,
        StatusCode::FORBIDDEN
    );

    let (status, latest) = read(&routes, Method::GET, path, Some(&actor)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&latest).unwrap()["data"],
        updated["data"]
    );
    assert_eq!(store.0.lock().unwrap().receipts.len(), 2);
}

#[tokio::test]
async fn trading_transactions_preserve_the_latest_window_and_owner_scope() {
    let routes = NativeRoutes::with_store(Arc::new(PortfolioStore { forged: false }));
    let path = "/api/v4/trading/transactions";
    let actor = principal(7, true);
    let (status, body) = read(&routes, Method::GET, path, Some(&actor)).await;
    assert_eq!(status, StatusCode::OK);
    let data: Value = serde_json::from_slice(&body).unwrap();
    let transactions = data["data"]["transactions"].as_array().unwrap();
    assert_eq!(transactions.len(), 200);
    let newest = trading_list_limit() + 1;
    assert_eq!(
        transactions[0],
        json!({
            "id":newest.to_string(), "symbol":"600519","asset_name":"name","type":"buy","price":15.0,
            "shares":2.5,"amount":37.5,"note":"recorded","tx_date":"2024-12-31","created_at":newest*2,
        })
    );
    assert_eq!(transactions[199]["created_at"], (newest - 199) * 2);
    let (status, _) = read(&routes, Method::GET, path, Some(&principal(8, true))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let forged = NativeRoutes::with_store(Arc::new(PortfolioStore { forged: true }));
    let (status, response) = read(&forged, Method::GET, path, Some(&actor)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(!String::from_utf8_lossy(&response).contains("recorded"));
}

#[derive(Default)]
struct HoldingWrites {
    rows: Mutex<BTreeMap<String, Value>>,
    batches: AtomicUsize,
    lose_response: AtomicBool,
}

impl ApiStoragePort for HoldingWrites {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        Some(7)
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(payload["user_id"], 7);
        let rows = self.rows.lock().unwrap();
        if operation == TRADING_GET {
            return Ok(rows
                .get(payload["key"].as_str().unwrap())
                .cloned()
                .unwrap_or(Value::Null));
        }
        assert_eq!(operation, TRADING_LIST);
        let prefix = payload["key_prefix"].as_str().unwrap();
        Ok(Value::Array(
            rows.iter()
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(_, receipt)| receipt.clone())
                .collect(),
        ))
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        key: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        assert_eq!(operation, TRADING_BATCH);
        assert_eq!(payload["user_id"], 7);
        assert!(key.is_some_and(|key| key.starts_with("http:")));
        let mutations = payload["mutations"].as_array().unwrap();
        let tables = mutations
            .iter()
            .map(|mutation| {
                if mutation["action"] == "delete" {
                    assert!(mutation["key"]
                        .as_str()
                        .unwrap()
                        .starts_with("row|trading_holdings|"));
                    "delete_holding"
                } else {
                    mutation["document"]["logical_table"].as_str().unwrap()
                }
            })
            .collect::<Vec<_>>();
        assert!(matches!(
            tables.as_slice(),
            [
                "trading_holdings",
                "trading_transactions",
                "trading_holding_add_receipts"
            ] | ["trading_holdings", "trading_holding_change_receipts"]
                | [
                    "delete_holding",
                    "trading_transactions",
                    "trading_holding_change_receipts"
                ]
        ));
        let mut rows = self.rows.lock().unwrap();
        for mutation in mutations {
            let document = &mutation["document"];
            let id = if mutation["action"] == "delete" {
                mutation["key"].as_str().unwrap()
            } else {
                assert_eq!(document["owner_user_id"], 7);
                document["key"].as_str().unwrap()
            };
            let version = rows
                .get(id)
                .map_or(0, |row| row["version"].as_u64().unwrap());
            if mutation["expected_version"] != version {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "Fixture version conflict",
                    false,
                    None,
                    None,
                ));
            }
        }
        let mut results = Vec::new();
        for mutation in mutations {
            if mutation["action"] == "delete" {
                let key = mutation["key"].as_str().unwrap();
                assert!(rows.remove(key).is_some());
                results.push(json!({"key": key, "deleted": true}));
            } else {
                let document = &mutation["document"];
                let key = document["key"].as_str().unwrap();
                let version = mutation["expected_version"].as_u64().unwrap() + 1;
                rows.insert(key.into(), json!({"document":document,"version":version}));
                results.push(json!({"key": key, "version": version}));
            }
        }
        self.batches.fetch_add(1, Ordering::Relaxed);
        if self.lose_response.swap(false, Ordering::Relaxed) {
            // The write was applied. Recover the result through the owned receipt.
            Err(RouteStorageError::new(
                "database_unavailable",
                "Fixture lost the response",
                true,
                None,
                None,
            ))
        } else {
            Ok(json!({"results": results}))
        }
    }
}

async fn add_holding_fixture(
    routes: &NativeRoutes,
    actor: &AuthContext,
    body: &Value,
) -> (StatusCode, Value) {
    write_holding_fixture(
        routes,
        actor,
        Method::POST,
        "/api/v4/trading/holdings",
        "holding-fixture",
        body,
    )
    .await
}

async fn write_holding_fixture(
    routes: &NativeRoutes,
    actor: &AuthContext,
    method: Method,
    path: &str,
    key: &'static str,
    body: &Value,
) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    headers.insert("idempotency-key", http::HeaderValue::from_static(key));
    let response = routes
        .handle(
            &method,
            path.split('?').next().unwrap(),
            path.split_once('?').map(|(_, query)| query),
            &headers,
            Bytes::from(body.to_string()),
            Some(actor),
            "trading-holding-fixture",
        )
        .await
        .expect("native holding write");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn trading_holding_add_recovers_a_committed_receipt_and_records_one_purchase() {
    let store = Arc::new(HoldingWrites::default());
    store.lose_response.store(true, Ordering::Relaxed);
    let routes = NativeRoutes::with_store(store.clone());
    assert!(routes.claims_mutation(&Method::POST, "/api/v4/trading/holdings"));
    let actor = principal(7, true);
    let input = json!({"symbol":" 600519 ","asset_name":"Own asset","shares":1,"buy_price":2.675,"buy_date":"2024-01-09","note":"purchase"});
    let (status, accepted) = add_holding_fixture(&routes, &actor, &input).await;
    assert_eq!(status, StatusCode::OK);
    let (status, retry) = add_holding_fixture(&routes, &actor, &input).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retry["data"], accepted["data"]);
    let changed = json!({"symbol":"600519","buy_price":50});
    assert_eq!(
        add_holding_fixture(&routes, &actor, &changed).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        add_holding_fixture(&routes, &principal(8, true), &input)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(store.batches.load(Ordering::Relaxed), 1);
    assert!(store.rows.lock().unwrap().values().any(|receipt| {
        receipt["document"]["logical_table"] == "trading_holding_add_receipts"
            && receipt["document"]["row"]["input_digest"]
                == "a108a2df756250a19fb58a228f0b6777540cf9fab9d955379e162ce86a697b33"
    }));

    let (_, holdings) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/holdings",
        Some(&actor),
    )
    .await;
    let holdings: Value = serde_json::from_slice(&holdings).unwrap();
    assert_eq!(
        holdings["data"]["holdings"][0]["id"],
        accepted["data"]["holding_id"]
    );
    assert_eq!(holdings["data"]["holdings"][0]["symbol"], "600519");
    let (_, journal) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/transactions",
        Some(&actor),
    )
    .await;
    let journal: Value = serde_json::from_slice(&journal).unwrap();
    assert_eq!(journal["data"]["transactions"].as_array().unwrap().len(), 1);
    assert_eq!(journal["data"]["transactions"][0]["amount"], 2.67);
    assert_eq!(journal["data"]["transactions"][0]["type"], "buy");
}

#[tokio::test]
async fn trading_holding_edits_are_versioned_and_never_rewrite_the_purchase() {
    let store = Arc::new(HoldingWrites::default());
    let routes = NativeRoutes::with_store(store.clone());
    let actor = principal(7, true);
    let first = json!({"symbol":"FUND","asset_name":"Original","shares":1,"buy_price":4,"buy_date":"2024-01-08","note":"original"});
    let (status, accepted) = add_holding_fixture(&routes, &actor, &first).await;
    assert_eq!(status, StatusCode::OK);
    let id = accepted["data"]["holding_id"].as_str().unwrap();
    let path = format!("/api/v4/trading/holdings/{id}");
    assert!(routes.claims_mutation(&Method::PUT, &path));

    let edit = json!({"shares":2,"buy_price":12,"buy_date":"2024-01-12","note":"first edit","expected_version":"1"});
    let later = json!({"shares":3,"buy_price":13,"buy_date":"2024-01-13","note":"later edit","expected_version":"2"});
    for (key, input) in [
        ("first-edit", &edit),
        ("later-edit", &later),
        ("first-edit", &edit),
    ] {
        let (status, response) =
            write_holding_fixture(&routes, &actor, Method::PUT, &path, key, input).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["data"]["holding_id"], id);
    }
    let (status, _) =
        write_holding_fixture(&routes, &actor, Method::PUT, &path, "stale-edit", &edit).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let changed = json!({"shares":10,"expected_version":"3"});
    let (status, _) =
        write_holding_fixture(&routes, &actor, Method::PUT, &path, "first-edit", &changed).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = write_holding_fixture(
        &routes,
        &actor,
        Method::PUT,
        "/api/v4/trading/holdings/1",
        "missing-edit",
        &edit,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(store.batches.load(Ordering::Relaxed), 3);

    let (_, body) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/holdings",
        Some(&actor),
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    let row = &body["data"]["holdings"][0];
    assert_eq!(row["version"], "3");
    assert_eq!(row["shares"], 3.0);
    assert_eq!(row["asset_name"], "Original");
    assert_eq!(row["note"], "later edit");
    let (_, body) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/transactions",
        Some(&actor),
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    let journal = body["data"]["transactions"].as_array().unwrap();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["amount"], 4.0);
    assert_eq!(journal[0]["note"], "original");
}

#[tokio::test]
async fn trading_holding_removal_fences_stale_versions_and_preserves_exactly_one_sale() {
    let store = Arc::new(HoldingWrites::default());
    let routes = NativeRoutes::with_store(store.clone());
    let actor = principal(7, true);
    let purchase = json!({
        "symbol":"FUND","asset_name":"Original","shares":2,
        "buy_price":12.5,"buy_date":"2024-01-08","note":"original"
    });
    let (status, body) = add_holding_fixture(&routes, &actor, &purchase).await;
    assert_eq!(status, StatusCode::OK);
    let id = body["data"]["holding_id"].as_str().unwrap();
    let path = format!("/api/v4/trading/holdings/{id}");
    assert!(routes.claims_mutation(&Method::DELETE, &path));
    let stale = format!("{path}?expected_version=2");
    assert_eq!(
        write_holding_fixture(
            &routes,
            &actor,
            Method::DELETE,
            &stale,
            "stale-remove",
            &Value::Null
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let duplicate_query = format!("{path}?expected_version=1&expected_version=2");
    assert_eq!(
        write_holding_fixture(
            &routes,
            &actor,
            Method::DELETE,
            &duplicate_query,
            "invalid-remove",
            &Value::Null
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    store.lose_response.store(true, Ordering::Relaxed);
    let requested = format!("{path}?expected_version=1");
    for _ in 0..2 {
        let (status, result) = write_holding_fixture(
            &routes,
            &actor,
            Method::DELETE,
            &requested,
            "exact-remove",
            &Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["data"]["holding_id"], id);
    }
    let (status, _) = write_holding_fixture(
        &routes,
        &actor,
        Method::DELETE,
        &requested,
        "new-remove",
        &Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(store.batches.load(Ordering::Relaxed), 2);
    let (_, body) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/holdings",
        Some(&actor),
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["data"]["holdings"], json!([]));
    let (_, body) = read(
        &routes,
        Method::GET,
        "/api/v4/trading/transactions",
        Some(&actor),
    )
    .await;
    let body: Value = serde_json::from_slice(&body).unwrap();
    let journal = body["data"]["transactions"].as_array().unwrap();
    assert_eq!(journal.len(), 2);
    let sale = journal.iter().find(|row| row["type"] == "sell").unwrap();
    assert_eq!(sale["amount"], 25.0);
    assert_eq!(sale["symbol"], "FUND");
    assert_eq!(sale["tx_date"].as_str().unwrap().len(), 10);
}
