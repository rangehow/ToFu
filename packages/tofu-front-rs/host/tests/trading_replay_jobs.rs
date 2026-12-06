use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_contracts::trading_replay_read::{RUN_TABLE, STATUS_ONLY};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::{
    DurableJobAvailability, TaskExecutionFailure, TaskExecutionPort,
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
                assert!(job.is_null());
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
