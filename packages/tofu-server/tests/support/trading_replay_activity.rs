//! Project active jobs through the real front host and selected storage wire.

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
use tofu_contracts::trading_replay_read::RUN_TABLE;
use tofu_storage_client::contract::{trading_row_key, trading_storage_manifest, TRADING_PUT};
use tofu_storage_client::trading_replay_job as replay_job;

const ROUTE: &str = "/api/v4/trading/replay-jobs";

#[test]
fn sqlite_lists_compact_active_trading_jobs() {
    execute(false);
}

#[test]
#[ignore = "requires a source-matched standalone TOFUDB_CERTIFICATION_BIN"]
fn tofudb_lists_compact_active_trading_jobs() {
    execute(true);
}

fn execute(native: bool) {
    let root = scratch("native-trading-replay-activity");
    let sidecar = (!native).then(|| Sidecar::start(&root));
    let authority = native.then(|| start_native_authority(&root, false));
    let port = match &sidecar {
        Some(sidecar) => sidecar.authority.port,
        None => authority.as_ref().unwrap().address.port(),
    };
    let mut connection = json!({"host":"127.0.0.1","port":port,"token":TOKEN,"ownerId":1});
    let tenant = if native {
        connection["tenantId"] = json!(1);
        "1"
    } else {
        connection["backend"] = json!("sqlite");
        connection["protocol"] = json!("storage.v1");
        ""
    };
    let store = connect_authority(&root, &connection);
    let api = launch_server(&root, &connection, true);
    assert_eq!(
        json_response(&get(api.address, ROUTE), 200)["data"]["jobs"],
        json!([])
    );

    let enqueue = |task: &str, kind: &str, payload: Value| {
        store
            .command(
                "worker_job.enqueue",
                json!({
                    "user_id":store.owner_id(),"tenant_id":tenant,"task_id":task,
                    "task_kind":kind,"payload":payload,"idempotency_key":task,
                    "now_ms":1720000000000_u64,
                })
                .as_object(),
                Some(&format!("active-replay-seed:{task}")),
                None,
            )
            .unwrap()
    };
    enqueue(
        "unrelated-work",
        "fixture.unrelated",
        json!({"conversationId":"unrelated"}),
    );
    let mut snapshots = Vec::new();
    for id in [
        "00000000-0000-0000-0000-000000000811",
        "00000000-0000-0000-0000-000000000812",
    ] {
        let payload = replay_job::payload(
            json!({"run_id":id,"config":{},"decisions":"synthetic retained scenario"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .1;
        let task = replay_job::task_id(store.owner_id(), id).unwrap();
        let receipt = enqueue(&task, replay_job::kind(), payload);
        snapshots.push((receipt["job"]["createdAtMs"].as_i64().unwrap(), id));
    }
    let stopped_run = snapshots[0].1;
    snapshots.sort_unstable_by(|left, right| right.cmp(left));

    let response = json_response(&get(api.address, ROUTE), 200);
    let jobs = response["data"]["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), snapshots.len());
    for (entry, (created, run)) in jobs.iter().zip(snapshots) {
        assert_eq!(
            *entry,
            json!({"run_id":run,"status":"queued","created_at_ms":created})
        );
    }

    let status_path = format!("{ROUTE}/{stopped_run}");
    let response = request_with_body(
        api.address,
        "POST",
        &format!("{status_path}/cancel"),
        None,
        "{}",
    );
    assert_eq!(json_response(&response, 200)["data"]["status"], "cancelled");
    assert_eq!(
        json_response(&get(api.address, &status_path), 200)["data"]["report_available"],
        false
    );
    store
        .command(
            "plugin.register",
            json!({"manifest":trading_storage_manifest()}).as_object(),
            Some("replay-activity-manifest"),
            None,
        )
        .unwrap();
    let key = trading_row_key(store.owner_id(), RUN_TABLE, &[json!(stopped_run)]).unwrap();
    for (version, status) in ["running", "cancelled"].into_iter().enumerate() {
        store
            .command(
                TRADING_PUT,
                json!({"expected_version":version,"document":{
                    "key":key,"logical_table":RUN_TABLE,"owner_user_id":store.owner_id(),
                    "schema_version":1,"source":"native-trading",
                    "row":{"run_id":stopped_run,"state":{"status":status,"checkpoint":null}},
                }})
                .as_object(),
                Some(&format!("replay-status-{status}")),
                None,
            )
            .unwrap();
    }
    assert_eq!(
        json_response(&get(api.address, &status_path), 200)["data"]["report_available"],
        true
    );
    let performance = format!("/api/v4/trading/replays/{stopped_run}/performance");
    assert_eq!(
        json_response(&get(api.address, &performance), 200)["data"]["equity_curve"],
        json!([])
    );
}
