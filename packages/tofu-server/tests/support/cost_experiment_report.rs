//! The composed report scans owner-visible durable experiment outcomes on both engines.

use super::knowledge_batch_upload::json_response;
use super::*;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const REPORT: &str = "/api/v4/cost-experiments/report";
const EXPERIMENT: &str = "fixture-sealed-cost";
const SCAN: &str = "task_results.cost_experiment_scan";
const OWNED: &str = "owned-cost-conversation";
const FOREIGN: &str = "foreign-cost-conversation";

#[test]
fn sqlite_reports_a_custom_cost_experiment_from_durable_outcomes() {
    let root = scratch("sqlite-cost-experiment");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
        "port":sidecar.authority.port,"token":TOKEN,"ownerId":1,
    });
    verify(
        root.clone(),
        connection,
        &sidecar.authority.seen,
        |_, operation, payload, id| sidecar.seed(operation, payload, id),
    );
    let client = tofu_front_host::storage_auth::open_storage_client(
        &root.join("storage-connection.json"),
        1,
    )
    .unwrap();
    let foreign_query = json!({
        "user_id":2,"completed_at_gte":0,"experiment_id":EXPERIMENT,
        "limit":1,"scan_limit":1,"after_key":"",
    });
    assert_eq!(
        client
            .query(SCAN, foreign_query.as_object(), None, None)
            .unwrap_err()
            .code,
        "database_forbidden"
    );
}

#[test]
fn tofudb_reports_a_custom_cost_experiment_from_durable_outcomes() {
    let root = scratch("tofudb-cost-experiment");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let owner = authority_with_owner(Some(database.clone()), 1);
    let foreign = authority_with_owner(Some(database), 2);
    let client = |port, owner| {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            port,
            TOKEN.as_bytes(),
            owner,
            Some(1),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    };
    let clients = [client(owner.port, 1), client(foreign.port, 2)];
    let connection = json!({
        "host":"127.0.0.1","port":owner.port,"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    verify(
        root,
        connection,
        &owner.seen,
        |owner, operation, payload, id| {
            clients[owner as usize - 1]
                .command(operation, payload.as_object(), Some(id), None)
                .unwrap()
        },
    );
}

fn verify(
    root: PathBuf,
    connection: Value,
    seen: &Mutex<Vec<(String, Value)>>,
    mut seed: impl FnMut(u64, &str, Value, &str) -> Value,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // The configured lifecycle starts before a one-day lookback. Its original
    // start overrides that rolling window for the sealed cohort.
    let started_at = now - 2 * 86_400_000;
    let sealed_at = now - 1_000;
    let settings = json!({"cost_experiment":{
        "enabled":false,"lifecycle":"sealed","experiment_id":EXPERIMENT,
        "traffic_percent":100,"treatment_percent":50,"min_sample_size":2,
        "started_at_ms":started_at,"sealed_at_ms":sealed_at,
    }});
    let config = root.join("data/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("server_config.json"), settings.to_string()).unwrap();
    for (owner, conversation) in [(1, OWNED), (2, FOREIGN)] {
        seed(
            owner,
            "conversation.create",
            json!({
                "user_id":owner,"conv_id":conversation
            }),
            conversation,
        );
    }
    let mut emit = |owner, conv, id: &str, experiment, status, arm, completed_at, cost| {
        let outcome = json!({
            "experimentId":experiment,"status":status,"arm":arm,
            "completedAt":completed_at,"taskId":id,
            "metrics":{"costUsd":cost},"latencyMs":100,
            "quality":{"oraclePassed":true,"terminalWithoutError":true},
        });
        let row = seed(
            owner,
            "task_results.checkpoint",
            json!({
                "key":id,"expected_version":0,
                "value":{
                    "user_id":owner,"task_id":id,"conv_id":conv,"status":"completed",
                    "created_at":completed_at - 10,"completed_at":completed_at,"metadata":{"costExperiment":outcome},
                }
            }),
            id,
        );
        assert_eq!(row["version"], 1);
    };
    for i in 0..256 {
        emit(
            1,
            OWNED,
            &format!("ahead-{i:03}"),
            EXPERIMENT,
            "excluded",
            "control",
            started_at + 20,
            0.0,
        );
    }
    emit(
        1,
        OWNED,
        "z-owned",
        EXPERIMENT,
        "assigned",
        "control",
        started_at + 50,
        0.125,
    );
    emit(
        1,
        OWNED,
        "z-too-early",
        EXPERIMENT,
        "assigned",
        "control",
        started_at - 1,
        90.0,
    );
    emit(
        1,
        OWNED,
        "z-other-experiment",
        "other-cost",
        "assigned",
        "control",
        started_at + 50,
        90.0,
    );
    emit(
        2,
        FOREIGN,
        "z-foreign",
        EXPERIMENT,
        "assigned",
        "optimized",
        started_at + 50,
        99.0,
    );

    let server = start_server_at_connection(root.clone(), connection, |_, _| {});
    json_response(&get(server.address, &format!("{REPORT}?days=0")), 400);
    let response = json_response(&get(server.address, &format!("{REPORT}?days=1")), 200);
    let report = &response["data"];
    assert_eq!(report["contractVersion"], "tofu.experiment-report/v1");
    assert_eq!(report["experimentId"], EXPERIMENT);
    assert_eq!(report["windowDays"], 1);
    assert_eq!(report["lifecycle"], "sealed");
    assert_eq!(report["analysisStartedAt"], started_at);
    assert_eq!(report["analysisSealedAt"], sealed_at);
    assert_eq!(report["maximumAssignmentUnits"], 8);
    assert_eq!(
        report["funnel"]["outcomesByStatus"],
        json!({"assigned":1,"excluded":256})
    );
    assert_eq!(report["observedAssignmentUnits"], 1);
    assert_eq!(report["arms"]["control"]["totalCostUsd"], 0.125);
    assert_eq!(report["arms"]["optimized"]["totalCostUsd"], 0.0);
    assert_eq!(report["rowCap"], 5000);
    assert_eq!(report["source"], "task_results");
    assert_eq!(report["truncated"], false);
    assert_eq!(report["decision"]["promotionEligible"], false);
    let trace = seen.lock().unwrap();
    let calls: Vec<_> = trace
        .iter()
        .filter(|(op, _)| op == SCAN)
        .map(|(_, p)| p)
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0]["after_key"], "");
    assert_eq!(calls[1]["after_key"], "ahead-255");
    assert!(calls
        .iter()
        .all(|call| call["user_id"] == 1 && call["experiment_id"] == EXPERIMENT));
}
