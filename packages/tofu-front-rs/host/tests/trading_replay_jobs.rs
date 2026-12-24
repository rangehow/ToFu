use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_api_contracts::generated_api_v1::GetTradingProviderMarketHistoryParams;
use tofu_contracts::trading_replay_read::{RUN_TABLE, STATUS_ONLY};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::{
    DurableJobAvailability, TaskExecutionFailure, TaskExecutionPort,
};
use tofu_front_host::routes::trading_asset_search::{AssetSearchFuture, TradingAssetSearchPort};
use tofu_front_host::routes::trading_provider_history::{
    ProviderHistoryError, ProviderHistoryFuture, TradingProviderHistoryPort,
};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_storage_client::contract::{trading_row_key, TRADING_GET};
use tofu_storage_client::trading_replay_job as replay_job;

const RUN: &str = "00000000-0000-0000-0000-000000000007";

#[derive(Default)]
struct Store {
    job: Mutex<Value>,
    report: Mutex<Value>,
}

impl ApiStoragePort for Store {
    fn bound_sqlite_owner(&self) -> Option<u64> {
        Some(7)
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == TRADING_GET {
            assert_eq!(payload["user_id"], 7);
            assert_eq!(payload[STATUS_ONLY], true);
            assert_eq!(
                payload["key"],
                trading_row_key(7, RUN_TABLE, &[json!(RUN)]).unwrap()
            );
            return Ok(self.report.lock().unwrap().clone());
        }
        assert_eq!(operation, "worker_job.get");
        assert_eq!(payload["task_id"], replay_job::task_id(7, RUN).unwrap());
        assert_eq!(payload["user_id"], 7);
        Ok(self.job.lock().unwrap().clone())
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        let mut job = self.job.lock().unwrap();
        assert_eq!(payload["user_id"], 7);
        assert!(command.is_some());
        match operation {
            "worker_job.enqueue" => {
                if !job.is_null() {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "The replay job is already accepted",
                        false,
                        None,
                        None,
                    ));
                }
                assert_eq!(payload["task_kind"], replay_job::kind());
                assert_eq!(payload["idempotency_key"], payload["task_id"]);
                *job = json!({
                    "userId":payload["user_id"],"tenantId":payload["tenant_id"],"taskId":payload["task_id"],
                    "taskKind":payload["task_kind"],"idempotencyKey":payload["idempotency_key"],"payload":payload["payload"],
                    "status":"queued","cancelRequestedAtMs":0,
                });
            }
            "worker_job.request_cancel" => {
                assert_eq!(payload["task_id"], job["taskId"]);
                job["status"] = json!("cancelled");
                job["cancelRequestedAtMs"] = json!(850);
            }
            _ => panic!("Unexpected operation {operation}"),
        }
        Ok(json!({"job":*job}))
    }
}

struct Worker;
impl TaskExecutionPort for Worker {
    fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
        panic!("trading uses the storage-owned worker queue")
    }
    fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
        panic!("trading cancellation is a durable job request")
    }
    fn trading_replay_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        assert_eq!(owner, 7);
        DurableJobAvailability::Available
    }
}

fn principal(owner: i64) -> AuthContext {
    AuthContext {
        key_id: "trading-fixture".into(),
        name: "trading-fixture".into(),
        scopes: BTreeSet::from(["tasks".into(), "agents:trading".into()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: None,
    }
}

async fn request(
    routes: &NativeRoutes,
    method: Method,
    path: &str,
    owner: i64,
    body: &Value,
) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    let response = routes
        .handle(
            &method,
            path,
            None,
            &headers,
            Bytes::from(body.to_string()),
            Some(&principal(owner)),
            "trading-job-fixture",
        )
        .await
        .expect("native trading job route");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_replay_job_accepts_an_owner_scenario_once_and_keeps_its_cancel_receipt() {
    let store = Arc::new(Store::default());
    let unavailable = NativeRoutes::with_store(store.clone());
    let routes = NativeRoutes::with_store(store.clone()).with_task_execution(Arc::new(Worker));
    let input = json!({"run_id":RUN,"config":{"start_date":"2024-01-05","end_date":"2024-01-09"},"archive_symbols":["600519"]});
    assert!(routes.claims_mutation(&Method::POST, "/api/v4/trading/replays"));
    assert_eq!(
        request(
            &unavailable,
            Method::POST,
            "/api/v4/trading/replays",
            7,
            &input
        )
        .await
        .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(store.job.lock().unwrap().is_null());

    let (status, accepted) =
        request(&routes, Method::POST, "/api/v4/trading/replays", 7, &input).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        accepted["data"],
        json!({"run_id":RUN,"status":"queued","cancel_requested":false})
    );
    let (status, replay) = request(
        &unavailable,
        Method::POST,
        "/api/v4/trading/replays",
        7,
        &input,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay["data"], accepted["data"]);
    let mut different = input;
    different["archive_symbols"] = json!(["510300"]);
    assert_eq!(
        request(
            &routes,
            Method::POST,
            "/api/v4/trading/replays",
            7,
            &different
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    let path = format!("/api/v4/trading/replay-jobs/{RUN}");
    assert_eq!(
        request(&routes, Method::GET, &path, 8, &Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let cancel = format!("{path}/cancel");
    assert!(routes.claims_mutation(&Method::POST, &cancel));
    let (status, stopped) = request(&routes, Method::POST, &cancel, 7, &Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        stopped["data"],
        json!({"run_id":RUN,"status":"cancelled","cancel_requested":true})
    );
    let (_, fetched) = request(&routes, Method::GET, &path, 7, &Value::Null).await;
    assert_eq!(fetched["data"]["report_available"], false);
    let owned_report = json!({
        "version":2, "document":{
            "key":trading_row_key(7, RUN_TABLE, &[json!(RUN)]).unwrap(),
            "owner_user_id":7, "logical_table":RUN_TABLE, "schema_version":1,
            "row":{"run_id":RUN,"state":{"status":"cancelled"}},
        }
    });
    *store.report.lock().unwrap() = owned_report.clone();
    let (status, available) = request(&routes, Method::GET, &path, 7, &Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(available["data"]["report_available"], true);
    let mut corrupt = owned_report;
    corrupt["document"]["row"]["run_id"] = "other".into();
    *store.report.lock().unwrap() = corrupt;
    let (status, invalid) = request(&routes, Method::GET, &path, 7, &Value::Null).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(invalid["code"], "trading_replay_job_integrity");
}

#[derive(Default)]
struct Quotes {
    requests: Mutex<Vec<GetTradingProviderMarketHistoryParams>>,
    both_fetching: Option<tokio::sync::Barrier>,
}

impl TradingAssetSearchPort for Quotes {
    fn search<'a>(&'a self, owner: u64, term: &'a str) -> AssetSearchFuture<'a> {
        Box::pin(async move {
            assert_eq!(owner, 7);
            let results = if term == "000001" {
                // A Shenzhen security shares the numeric code of a Shanghai index.
                json!([{"code":term,"market":"SZ","name":"Listed equity","type":"股票"}])
            } else {
                json!([{"code":term,"market":"SH","name":"Listed equity","type":"股票"}])
            };
            Ok(
                serde_json::from_value(json!({"results":results,"unavailable_sources":[]}))
                    .unwrap(),
            )
        })
    }
}

impl TradingProviderHistoryPort for Quotes {
    fn history(
        &self,
        owner: u64,
        request: GetTradingProviderMarketHistoryParams,
    ) -> ProviderHistoryFuture<'_> {
        Box::pin(async move {
            assert_eq!(owner, 7);
            assert_eq!(request.start_date, "2024-01-05");
            assert_eq!(request.end_date, "2024-01-09");
            let position = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request.clone());
                requests.len()
            };
            let open = if let Some(barrier) = &self.both_fetching {
                barrier.wait().await;
                100 + position
            } else {
                100
            };
            if request.code == "000000" {
                return Err(ProviderHistoryError::Unavailable);
            }
            Ok(serde_json::from_value(json!({
                "code":request.code,"market":request.market,"source":"eastmoney","price_basis":"unadjusted_close",
                "history":[{"date":"2024-01-05","nav":101,"open":open,"acc_nav":null,"change_pct":null}],
            })).unwrap())
        })
    }
}

#[tokio::test]
async fn a_provider_replay_accepts_one_snapshot_and_does_not_redownload_it_on_retry() {
    let store = Arc::new(Store::default());
    let quotes = Arc::new(Quotes::default());
    let routes = NativeRoutes::with_store(store.clone())
        .with_task_execution(Arc::new(Worker))
        .with_trading_provider_history(quotes.clone())
        .with_trading_asset_search(quotes.clone());
    let path = "/api/v4/trading/replays";
    let mut input = json!({
        "run_id":RUN,"config":{"start_date":"2024-01-05","end_date":"2024-01-09"},
        "provider_assets":[{"market":"SH","code":"000000"}],
    });
    assert_eq!(
        request(&routes, Method::POST, path, 7, &input).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(store.job.lock().unwrap().is_null());
    input["provider_assets"][0]["code"] = json!("000001");
    let (invalid, report) = request(&routes, Method::POST, path, 7, &input).await;
    assert_eq!(invalid, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(report["code"], "trading_provider_instrument_unsupported");
    assert!(store.job.lock().unwrap().is_null());
    input["provider_assets"][0]["code"] = json!("600000");
    let (status, first) = request(&routes, Method::POST, path, 7, &input).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let saved = store.job.lock().unwrap().clone();
    assert_eq!(
        saved["payload"]["provider_assets"],
        input["provider_assets"]
    );
    assert_eq!(
        saved["payload"]["scenario"]["bars"],
        json!([
            {"symbol":"SH.600000","date":"2024-01-05","open":100,"close":101},
        ])
    );
    assert_eq!(
        saved["payload"]["scenario"]["listed_asset_types"],
        json!({"SH.600000":"stock"})
    );
    assert!(saved["payload"]["scenario"]
        .get("provider_assets")
        .is_none());
    let (replay_status, replay) = request(&routes, Method::POST, path, 7, &input).await;
    assert_eq!(replay_status, status);
    assert_eq!(replay["data"], first["data"]);
    input["provider_assets"][0]["market"] = json!("SZ");
    assert_eq!(
        request(&routes, Method::POST, path, 7, &input).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(quotes.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn concurrent_provider_snapshots_reuse_the_one_accepted_job() {
    let store = Arc::new(Store::default());
    let quotes = Arc::new(Quotes {
        both_fetching: Some(tokio::sync::Barrier::new(2)),
        ..Quotes::default()
    });
    let routes = NativeRoutes::with_store(store.clone())
        .with_task_execution(Arc::new(Worker))
        .with_trading_provider_history(quotes.clone())
        .with_trading_asset_search(quotes.clone());
    let path = "/api/v4/trading/replays";
    let input = json!({
        "run_id":RUN,"config":{"start_date":"2024-01-05","end_date":"2024-01-09"},
        "provider_assets":[{"market":"SH","code":"600000"}],
    });
    let (first, second) = tokio::join!(
        request(&routes, Method::POST, path, 7, &input),
        request(&routes, Method::POST, path, 7, &input)
    );
    assert_eq!(first.0, StatusCode::ACCEPTED, "{first:?}");
    assert_eq!(second.0, first.0, "{second:?}");
    assert_eq!(first.1["data"], second.1["data"]);
    let record = store.job.lock().unwrap();
    let opening = &record["payload"]["scenario"]["bars"][0]["open"];
    assert!([json!(101), json!(102)].contains(opening), "{record}");
    assert_eq!(quotes.requests.lock().unwrap().len(), 2);
}
