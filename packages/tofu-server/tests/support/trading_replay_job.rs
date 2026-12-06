//! A public replay job reaches the actual resident and optional native plugin.

use super::checkpoint_continue::wait_for_resident_ready;
use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;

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
    let storage = connect_authority(&root, &connection);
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
    let job_path = format!("/api/v4/trading/replay-jobs/{RUN}");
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
            std::fs::read_to_string(&log).unwrap()
        );
        thread::sleep(Duration::from_millis(25));
    }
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
}
