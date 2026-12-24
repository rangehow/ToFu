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

const SETTINGS: &str = "/api/v4/server-config";
const CONFIG_EXPERIMENT: &str = "settings-native-cost";

#[test]
fn sqlite_cost_experiment_settings_survive_a_server_restart() {
    let root = scratch("sqlite-cost-experiment-settings");
    let sidecar = manual_compaction_sql::Sidecar::start(&root);
    let connection = json!({
        "backend":"sqlite","protocol":"storage.v1","host":"127.0.0.1",
        "port":sidecar.authority.port,"token":TOKEN,"ownerId":1,
    });
    verify_settings(root, connection);
}

#[test]
fn tofudb_cost_experiment_settings_survive_a_server_restart() {
    let root = scratch("tofudb-cost-experiment-settings");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_owner(Some(database), 1);
    let connection = json!({
        "host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1,
    });
    verify_settings(root, connection);
}

fn verify_settings(root: PathBuf, connection: Value) {
    let config_dir = root.join("data/config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_file = config_dir.join("server_config.json");
    let config_body = |enabled, treatment_percent| {
        json!({
            "enabled":enabled,
            "experiment_id":CONFIG_EXPERIMENT,
            "traffic_percent":100,
            "treatment_percent":treatment_percent,
            "min_sample_size":2,
            "started_at_ms":7,
            "sealed_at_ms":8,
        })
    };
    let seeded_draft = json!({
        "cost_experiment": config_body(false, 50),
        "model_limits":{"fixture-model":4096},
    });
    std::fs::write(&config_file, seeded_draft.to_string()).unwrap();
    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let send =
        |data: Value| request_with_body(server.address, "POST", SETTINGS, None, &data.to_string());
    let fetch = || get(server.address, SETTINGS);
    // Probe both previously unserved paths against the same real authored document.
    let draft_response = fetch();
    let start_response = send(json!({"cost_experiment":config_body(true, 50)}));
    assert!(
        draft_response.starts_with("HTTP/1.1 200 ") && start_response.starts_with("HTTP/1.1 200 "),
        "draft route: {draft_response}\nstart route: {start_response}"
    );
    let draft = &json_response(&draft_response, 200)["data"]["cost_experiment"];
    assert_eq!(draft["lifecycle"], "draft");
    let started = &json_response(&fetch(), 200)["data"]["cost_experiment"];
    assert_eq!(started["lifecycle"], "running");
    assert_eq!(started["enabled"], true);
    assert_eq!(started["experiment_id"], CONFIG_EXPERIMENT);
    assert!(started["started_at_ms"].as_i64().unwrap() > 8);
    assert_eq!(started["sealed_at_ms"], 0);
    assert_eq!(started["spec"]["specDigest"], started["spec_digest"]);
    assert_eq!(
        json_response(&start_response, 200)["data"]["needs_restart"],
        false
    );

    let before = std::fs::read(&config_file).unwrap();
    let refused = send(json!({
        "cost_experiment":config_body(true, 51),
        "hidden_models":["must-not-be-saved"],
    }));
    let problem = json_response(&refused, 400);
    assert!(problem["detail"]
        .as_str()
        .unwrap()
        .contains("immutable experiment fields"));
    assert_eq!(std::fs::read(&config_file).unwrap(), before);
    json_response(&send(json!({"cost_experiment":{"enabled":"true"}})), 400);
    assert_eq!(std::fs::read(&config_file).unwrap(), before);

    // Ordinary settings and the sealed transition serialize on one file.
    thread::scope(|scope| {
        let hidden = scope.spawn(|| send(json!({"hidden_models":["saved-concurrently"]})));
        let sealed = scope.spawn(|| send(json!({"cost_experiment":config_body(false, 50)})));
        json_response(&hidden.join().unwrap(), 200);
        json_response(&sealed.join().unwrap(), 200);
    });
    let stored: Value = serde_json::from_slice(&std::fs::read(&config_file).unwrap()).unwrap();
    assert_eq!(stored["model_limits"]["fixture-model"], 4096);
    assert_eq!(stored["hidden_models"], json!(["saved-concurrently"]));
    let sealed = &stored["cost_experiment"];
    assert_eq!(sealed["lifecycle"], "sealed");
    assert_eq!(sealed["started_at_ms"], started["started_at_ms"]);
    assert_eq!(sealed["spec_digest"], started["spec_digest"]);
    assert!(sealed["sealed_at_ms"].as_i64().unwrap() >= sealed["started_at_ms"].as_i64().unwrap());
    let no_change = json_response(
        &send(json!({"cost_experiment":config_body(false, 50)})),
        200,
    );
    assert_eq!(no_change["data"]["changes"], json!([]));
    let sealed_bytes = std::fs::read(&config_file).unwrap();
    let reopened = json_response(&send(json!({"cost_experiment":config_body(true, 50)})), 400);
    assert!(reopened["detail"]
        .as_str()
        .unwrap()
        .contains("sealed experiment IDs cannot be restarted"));
    assert_eq!(std::fs::read(&config_file).unwrap(), sealed_bytes);
    drop(server);

    let server = start_server_at_connection(root.clone(), connection.clone(), |_, _| {});
    let view = json_response(&get(server.address, SETTINGS), 200);
    assert_eq!(&view["data"]["cost_experiment"], sealed);
    let report = json_response(&get(server.address, REPORT), 200);
    assert_eq!(report["data"]["lifecycle"], "sealed");
    assert_eq!(report["data"]["experimentId"], CONFIG_EXPERIMENT);
    assert_eq!(report["data"]["specDigest"], sealed["spec_digest"]);
    assert_eq!(report["data"]["analysisStartedAt"], sealed["started_at_ms"]);
    assert_eq!(report["data"]["analysisSealedAt"], sealed["sealed_at_ms"]);
    drop(server);

    let server = start_server_at_connection(root, connection, |_, command| {
        command.env("TOFU_AUTH_MODE", "multi-user");
    });
    json_response(&get(server.address, SETTINGS), 401);
    json_response(
        &request_with_body(server.address, "POST", SETTINGS, None, "{}"),
        401,
    );
    assert_eq!(std::fs::read(config_file).unwrap(), sealed_bytes);
}

#[cfg(target_os = "linux")]
#[test]
fn http_settings_waits_for_the_shared_server_configuration_writer() {
    let root = scratch("http-config-lock");
    let database = Arc::new(Mutex::new(
        AuthorityDatabase::initialize(&root.join("authority")).unwrap(),
    ));
    let authority = authority_with_owner(Some(database), 1);
    let config_dir = root.join("data/config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = config_dir.join("server_config.json");
    let lock_path = config_dir.join("server_config.json.lock");
    std::fs::write(&config, "{}").unwrap();
    let lock = std::fs::File::create(&lock_path).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();

    let server = start_server_at_connection(
        root,
        json!({"host":"127.0.0.1","port":authority.port,"token":TOKEN,"ownerId":1,"tenantId":1}),
        |_, _| {},
    );
    let fd_path = format!("/proc/{}/fd", server.child.id());
    let (send, received) = mpsc::channel();
    let response = thread::scope(|scope| {
        scope.spawn(|| {
            let response = request_with_body(
                server.address,
                "POST",
                SETTINGS,
                None,
                r#"{"hidden_models":["saved-by-http"]}"#,
            );
            send.send(response).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let early = loop {
            if let Ok(response) = received.try_recv() {
                break Some(response);
            }
            if std::fs::read_dir(&fd_path)
                .into_iter()
                .flatten()
                .flatten()
                .any(|entry| std::fs::read_link(entry.path()).ok().as_ref() == Some(&lock_path))
            {
                break None;
            }
            if Instant::now() >= deadline {
                drop(lock);
                panic!("HTTP never reached the configuration writer lock");
            }
            thread::sleep(Duration::from_millis(10));
        };
        let pending = config_dir.join("fixture-pending.json");
        std::fs::write(
            &pending,
            r#"{"model_defaults":{"default_model":"concurrent-owner-write"}}"#,
        )
        .unwrap();
        std::fs::rename(pending, &config).unwrap();
        drop(lock);
        early.unwrap_or_else(|| received.recv().unwrap())
    });
    json_response(&response, 200);
    let saved: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert_eq!(
        saved["model_defaults"]["default_model"],
        "concurrent-owner-write"
    );
    assert_eq!(saved["hidden_models"], json!(["saved-by-http"]));
}
