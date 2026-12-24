//! A public replay job reaches the actual resident and optional native plugin.

use super::checkpoint_continue::wait_for_resident_ready;
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use tofu_api_contracts::generated_api_v1::GetTradingProviderMarketHistoryParams;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::execution::{
    DurableJobAvailability, TaskExecutionFailure, TaskExecutionPort,
};
use tofu_front_host::routes::trading_asset_search::{AssetSearchFuture, TradingAssetSearchPort};
use tofu_front_host::routes::trading_provider_history::{
    ProviderHistoryError, ProviderHistoryFuture, TradingProviderHistoryPort,
};
use tofu_front_host::routes::NativeRoutes;

const PROVIDER_RUN: &str = "00000000-0000-0000-0000-000000000705";
const SAVED_PRICE_RUN: &str = "00000000-0000-0000-0000-000000000706";
const RUN: &str = "00000000-0000-0000-0000-000000000701";

#[test]
#[ignore = "requires a source-matched standalone TOFU_TRADING_CERTIFICATION_BIN"]
fn sqlite_api_runs_a_native_trading_replay() {
    execute(false);
}

#[test]
#[ignore = "requires source-matched standalone TOFU_TRADING_CERTIFICATION_BIN and TOFUDB_CERTIFICATION_BIN"]
fn tofudb_api_runs_a_native_trading_replay() {
    execute(true);
}

fn execute(native_storage: bool) {
    let trading = PathBuf::from(
        std::env::var_os("TOFU_TRADING_CERTIFICATION_BIN")
            .expect("absolute path to the standalone tofu-trading executable"),
    );
    assert!(trading.is_absolute() && trading.is_file());
    let root = scratch("native-trading-job");
    let install = root.join("installed-plugins");
    std::fs::create_dir(&install).unwrap();
    std::os::unix::fs::symlink(trading, install.join("tofu-trading")).unwrap();
    let plugin_path = std::env::join_paths(
        std::iter::once(install).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();

    let sidecar = (!native_storage).then(|| Sidecar::start(&root));
    let authority = native_storage.then(|| start_native_authority(&root, false));
    let storage_port = match &sidecar {
        Some(sidecar) => sidecar.authority.port,
        None => authority.as_ref().unwrap().address.port(),
    };
    let mut connection = json!({"host":"127.0.0.1","port":storage_port,"token":TOKEN,"ownerId":1});
    if native_storage {
        connection["tenantId"] = json!(1);
    } else {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
    }
    let storage = Arc::new(connect_authority(&root, &connection));
    std::fs::write(root.join("resident-storage.json"), connection.to_string()).unwrap();
    let api = launch_server(&root, &connection, true);
    let submission = json!({
        "run_id":RUN,"config":{
            "start_date":"2024-01-05","end_date":"2024-01-08","initial_capital":1000.0,
            "max_positions":2,"max_position_pct":30.0,"min_confidence":50.0,"step_days":1,
            "risk":{"mode":"fixed","stop_loss_pct":99.0,"take_profit_pct":999.0}
        },
        "zero_cost":true,
        "bars":[
            {"symbol":"600519","date":"2024-01-05","open":10.0,"close":10.0},
            {"symbol":"600519","date":"2024-01-08","open":15.0,"close":17.0}
        ],
        "decisions":{"2024-01-05":[
            {"symbol":"600519","confidence":90.0,"reason":"scripted fixture","intent":{"action":"buy","amount":300.0}}
        ]}
    });
    let post = || {
        request_with_body(
            api.address,
            "POST",
            "/api/v4/trading/replays",
            None,
            &submission.to_string(),
        )
    };
    let refusal = json_response(&post(), 503);
    assert_eq!(refusal["code"], "trading_replay_worker_unavailable");

    let state = root.join("data/execution-service.json");
    let log = root.join("trading-resident.log");
    let mut resident = RunningServer {
        child: Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "checkpoint_continue::resident_child",
                "--nocapture",
            ])
            .env("TOFU_CHECKPOINT_FIXTURE", &root)
            .env("TOFU_TEST_GUIDANCE_STATE", &state)
            .env("TOFU_FIXTURE_WORKER_ID", "trading-resident-fixture")
            .env_remove("TOFU_CHECKPOINT_MOCK")
            .env("PATH", plugin_path)
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
        address: api.address,
        data_dir: root.clone(),
        stderr: Arc::new(Mutex::new(String::new())),
    };
    wait_for_resident_ready(&mut resident, &state, &log);
    let accepted = json_response(&post(), 202);
    assert_eq!(accepted["data"]["run_id"], RUN);
    wait_for_replay(&api, RUN, &log);
    let receipt = json_response(
        &get(
            api.address,
            &format!("/api/v4/trading/replays/{RUN}/days/2024-01-08"),
        ),
        200,
    );
    assert_eq!(receipt["data"]["report"]["cash"], 1040.0);
    assert_eq!(receipt["data"]["report"]["closed_trades"], 1);
    assert_eq!(
        receipt["data"]["report"]["executions"][0]["outcome"]["shares"],
        20.0
    );
    let performance = json_response(
        &get(
            api.address,
            &format!("/api/v4/trading/replays/{RUN}/performance"),
        ),
        200,
    );
    assert_eq!(performance["data"]["total_return_pct"], 4.0);
    assert_eq!(performance["data"]["closed_trades"], 1);
    assert_eq!(
        performance["data"]["equity_curve"],
        json!([
            {"date":"2024-01-05","cash":1000.0,"equity":1000.0},
            {"date":"2024-01-08","cash":1040.0,"equity":1040.0},
        ])
    );
    assert_eq!(json_response(&post(), 202)["data"]["status"], "complete");
    let task = tofu_storage_client::trading_replay_job::task_id(storage.owner_id(), RUN).unwrap();
    let row = storage
        .query(
            "worker_job.get",
            json!({"task_id":task}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(row["status"], "succeeded");
    assert_eq!(row["attempt"], 1);
    verify_provider_snapshot(&storage, &api, &log, submission);
}

fn wait_for_replay(api: &RunningServer, run: &str, log: &Path) {
    let job_path = format!("/api/v4/trading/replay-jobs/{run}");
    let deadline = Instant::now() + FIXTURE_STARTUP_TIMEOUT;
    loop {
        let job = json_response(&get(api.address, &job_path), 200);
        if job["data"]["status"] == "complete" {
            break;
        }
        assert!(
            matches!(job["data"]["status"].as_str(), Some("queued" | "running"))
                && Instant::now() < deadline,
            "replay job did not settle: {job}\n{}",
            std::fs::read_to_string(log).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

struct AvailableProviderReplay;

impl TaskExecutionPort for AvailableProviderReplay {
    fn start_task(&self, _: i64, _: &Value) -> Result<Value, TaskExecutionFailure> {
        panic!("Replay starts through the durable authority")
    }
    fn abort_task(&self, _: i64, _: &str) -> Result<Value, TaskExecutionFailure> {
        panic!("Replay aborts through the durable authority")
    }
    fn trading_replay_worker_availability(&self, owner: i64) -> DurableJobAvailability {
        assert_eq!(owner, 1);
        DurableJobAvailability::Available
    }
}

#[derive(Default)]
struct FixtureHistory(Mutex<std::collections::BTreeMap<String, usize>>);

impl TradingAssetSearchPort for FixtureHistory {
    fn search<'a>(&'a self, owner: u64, term: &'a str) -> AssetSearchFuture<'a> {
        Box::pin(async move {
            assert_eq!(owner, 1);
            let market = match term {
                "600519" => "SH",
                "159915" => "SZ",
                _ => panic!("Unexpected fixture code {term}"),
            };
            Ok(serde_json::from_value(json!({
                "results":[{"code":term,"market":market,"name":"Fixture security","type":"股票"}],
                "unavailable_sources":[]
            }))
            .unwrap())
        })
    }
}

impl TradingProviderHistoryPort for FixtureHistory {
    fn history(
        &self,
        owner: u64,
        request: GetTradingProviderMarketHistoryParams,
    ) -> ProviderHistoryFuture<'_> {
        Box::pin(async move {
            assert_eq!(owner, 1);
            assert_eq!(request.start_date, "2024-01-05");
            assert_eq!(request.end_date, "2024-01-08");
            let mut seen = self.0.lock().unwrap();
            let count = seen.entry(request.code.clone()).or_default();
            *count += 1;
            if request.code == "159915" && *count == 1 {
                return Err(ProviderHistoryError::Unavailable);
            }
            Ok(serde_json::from_value(json!({
                "code":request.code,"market":request.market,"source":"eastmoney","price_basis":"unadjusted_close",
                "history":[
                    {"date":"2024-01-05","nav":10.0,"open":10.0,"acc_nav":null,"change_pct":null},
                    {"date":"2024-01-08","nav":17.0,"open":15.0,"acc_nav":null,"change_pct":null}
                ]
            }))
            .unwrap())
        })
    }
}

fn verify_provider_snapshot(
    storage: &Arc<tofu_storage_client::StorageV2Client>,
    api: &RunningServer,
    log: &Path,
    mut submission: Value,
) {
    let provider = Arc::new(FixtureHistory::default());
    // The only injected dependency is the outbound quote source and the
    // already-verified worker probe. The resulting job uses the real authority.
    let routes = NativeRoutes::with_storage_client(Arc::clone(storage))
        .with_trading_provider_history(provider.clone())
        .with_trading_asset_search(provider.clone())
        .with_task_execution(Arc::new(AvailableProviderReplay));
    let principal = AuthContext {
        key_id: "market-replay-fixture".into(),
        name: "market-replay-fixture".into(),
        scopes: ["tasks".into(), "agents:trading".into()].into(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: "1".into(),
        tenant_id: None,
    };
    submission.as_object_mut().unwrap().remove("bars");
    submission["zero_cost"] = json!(false);
    submission["run_id"] = json!(PROVIDER_RUN);
    submission["provider_assets"] = json!([{"market":"SH","code":"600519"}]);
    submission["decisions"]["2024-01-05"][0]["symbol"] = json!("SH.600519");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let submit = || {
        runtime.block_on(async {
            let response = routes
                .handle(
                    &Method::POST,
                    "/api/v4/trading/replays",
                    None,
                    &headers,
                    Bytes::from(submission.to_string()),
                    Some(&principal),
                    "provider-replay-fixture",
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&body).unwrap()
        })
    };
    assert_eq!(submit()["data"]["run_id"], PROVIDER_RUN);
    wait_for_replay(api, PROVIDER_RUN, log);
    assert_eq!(submit()["data"]["status"], "complete");
    assert_eq!(provider.0.lock().unwrap()["600519"], 1);
    let receipt = json_response(
        &get(
            api.address,
            &format!("/api/v4/trading/replays/{PROVIDER_RUN}/days/2024-01-08"),
        ),
        200,
    );
    let buy_fee = 5.0 + 300.0 * 0.00001;
    let gross_exit = (300.0 - buy_fee) / 15.0 * 17.0;
    let sell_fee = 5.0 + gross_exit * (0.0005 + 0.00001);
    let report = &receipt["data"]["report"];
    assert!(
        (report["cash"].as_f64().unwrap() - (700.0 + gross_exit - sell_fee)).abs() < 1e-8,
        "{report}"
    );
    assert!(
        (report["total_fees"].as_f64().unwrap() - (buy_fee + sell_fee)).abs() < 1e-8,
        "{report}"
    );
    let task =
        tofu_storage_client::trading_replay_job::task_id(storage.owner_id(), PROVIDER_RUN).unwrap();
    let saved = storage
        .query(
            "worker_job.get",
            json!({"task_id":task}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        saved["payload"]["provider_assets"],
        submission["provider_assets"]
    );
    assert_eq!(
        saved["payload"]["scenario"]["bars"][1],
        json!({
            "symbol":"SH.600519","date":"2024-01-08","open":15.0,"close":17.0,
        })
    );

    let plan = json!({
        "snapshot_id":SAVED_PRICE_RUN,
        "start_date":"2024-01-05","end_date":"2024-01-08",
        "assets":[{"market":"SH","code":"600519"},{"market":"SZ","code":"159915"}],
    });
    let dispatch = |method: Method, path: &str, body: &Value, actor: &AuthContext, status| {
        runtime.block_on(async {
            let response = routes
                .handle(
                    &method,
                    path,
                    None,
                    &headers,
                    Bytes::from(body.to_string()),
                    Some(actor),
                    "price-snapshot-fixture",
                )
                .await
                .unwrap();
            let actual = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let document = serde_json::from_slice::<Value>(&body).unwrap();
            assert_eq!(actual, status, "{method} {path} returned {document}");
            document
        })
    };
    const ACQUIRE: &str = "/api/v4/trading/sim/fetch-data";
    let progress = format!("/api/v4/trading/sim/fetch-progress/{SAVED_PRICE_RUN}");
    let mut scope_denied = principal.clone();
    scope_denied.scopes.remove("agents:trading");
    dispatch(
        Method::POST,
        ACQUIRE,
        &plan,
        &scope_denied,
        StatusCode::FORBIDDEN,
    );
    dispatch(
        Method::GET,
        &progress,
        &Value::Null,
        &principal,
        StatusCode::NOT_FOUND,
    );
    assert_eq!(
        dispatch(
            Method::POST,
            ACQUIRE,
            &plan,
            &principal,
            StatusCode::SERVICE_UNAVAILABLE
        )["code"],
        "trading_provider_unavailable"
    );
    let partial = json_response(&get(api.address, &progress), 200);
    assert_eq!(partial["data"]["status"], "pending");
    assert_eq!(
        partial["data"]["assets"],
        json!([
            {"symbol":"SH.600519","bar_count":2}, {"symbol":"SZ.159915","bar_count":null},
        ])
    );

    let mut scenario = submission.clone();
    scenario.as_object_mut().unwrap().remove("provider_assets");
    scenario["run_id"] = json!(SAVED_PRICE_RUN);
    scenario["price_snapshot_id"] = json!(SAVED_PRICE_RUN);
    let replay = "/api/v4/trading/replays";
    assert_eq!(
        dispatch(
            Method::POST,
            replay,
            &scenario,
            &principal,
            StatusCode::CONFLICT
        )["code"],
        "trading_price_snapshot_pending"
    );
    let mut changed = plan.clone();
    changed["start_date"] = json!("2024-01-04");
    assert_eq!(
        dispatch(
            Method::POST,
            ACQUIRE,
            &changed,
            &principal,
            StatusCode::CONFLICT
        )["code"],
        "trading_price_snapshot_inputs_changed"
    );

    let ready = dispatch(Method::POST, ACQUIRE, &plan, &principal, StatusCode::OK);
    assert_eq!(ready["data"]["status"], "ready");
    assert_eq!(ready["data"]["assets"][1]["bar_count"], 2);
    assert_eq!(
        dispatch(Method::POST, ACQUIRE, &plan, &principal, StatusCode::OK)["data"],
        ready["data"]
    );
    let mut wrong_dates = scenario.clone();
    wrong_dates["config"]["start_date"] = changed["start_date"].clone();
    assert_eq!(
        dispatch(
            Method::POST,
            replay,
            &wrong_dates,
            &principal,
            StatusCode::UNPROCESSABLE_ENTITY
        )["code"],
        "trading_price_snapshot_dates_mismatch"
    );
    dispatch(
        Method::POST,
        replay,
        &scenario,
        &principal,
        StatusCode::ACCEPTED,
    );
    wait_for_replay(api, SAVED_PRICE_RUN, log);
    assert_eq!(
        dispatch(
            Method::POST,
            replay,
            &scenario,
            &principal,
            StatusCode::ACCEPTED
        )["data"]["status"],
        "complete"
    );
    assert_eq!(
        *provider.0.lock().unwrap(),
        [("159915".to_owned(), 2), ("600519".to_owned(), 2)].into()
    );

    let report_path = format!("/api/v4/trading/replays/{SAVED_PRICE_RUN}/days/2024-01-08");
    let acquired = json_response(&get(api.address, &report_path), 200);
    assert_eq!(acquired["data"]["report"]["cash"], report["cash"]);
}
