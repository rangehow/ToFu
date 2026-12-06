//! Project active jobs through the real front host and selected storage wire.

use super::knowledge_batch_upload::json_response;
use super::manual_compaction_sql::Sidecar;
use super::swarm_dispatch::{connect_authority, launch_server};
use super::*;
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
}
