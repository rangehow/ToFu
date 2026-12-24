//! Domain semantic-executor tests: logs plugins and project brain.

use super::*;

#[test]
fn daily_cost_cache_is_ordered_owner_scoped_durable_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();

    for (date, cost) in [("2026-08-13", 2.5), ("2026-08-12", 1.25)] {
        let command = request(
            "daily_cost.upsert",
            11,
            json!({
                "user_id": 11,
                "date": date,
                "cost": cost,
                "conversations": {"conv-1": {"cost": cost, "tokens": 10}},
                "computed_at": 1_000
            }),
            Some(&format!("daily-cost-{date}")),
        );
        assert_eq!(
            execute(&mut database, &command, 2_000).unwrap(),
            json!({"saved": true})
        );
        assert_eq!(
            execute(&mut database, &command, 9_000).unwrap(),
            json!({"saved": true})
        );
    }

    let month = request(
        "daily_cost.month",
        11,
        json!({"user_id": 11, "year": 2026, "month": 8}),
        None,
    );
    let rows = execute(&mut database, &month, 3_000).unwrap();
    assert_eq!(rows[0]["date"], "2026-08-12");
    assert_eq!(rows[1]["date"], "2026-08-13");
    assert_eq!(rows[1]["conversations"]["conv-1"]["cost"], 2.5);
    assert_eq!(
        execute(
            &mut database,
            &request("daily_cost.latest", 11, json!({"user_id": 11}), None),
            3_000,
        )
        .unwrap()["date"],
        "2026-08-13"
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "daily_cost.persisted_dates",
                11,
                json!({
                    "user_id": 11,
                    "dates": ["2026-08-11", "2026-08-13", "2026-08-13"]
                }),
                None,
            ),
            3_000,
        )
        .unwrap(),
        json!({"dates": ["2026-08-13"]})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "daily_cost.month",
                12,
                json!({"user_id": 12, "year": 2026, "month": 8}),
                None
            ),
            3_000,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &request("daily_cost.latest", 11, json!({"user_id": 12}), None),
            3_000,
        )
        .unwrap_err(),
        SemanticExecutionError::AuthorityScopeMismatch
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );
    drop(database);

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(execute(&mut reopened, &month, 4_000).unwrap(), rows);
    let delete_one = request(
        "daily_cost.delete",
        11,
        json!({"user_id": 11, "date": "2026-08-12"}),
        Some("daily-cost-delete-one"),
    );
    assert_eq!(
        execute(&mut reopened, &delete_one, 5_000).unwrap(),
        json!({"deleted": 1})
    );
    let delete_all = request(
        "daily_cost.delete",
        11,
        json!({"user_id": 11}),
        Some("daily-cost-delete-all"),
    );
    assert_eq!(
        execute(&mut reopened, &delete_all, 6_000).unwrap(),
        json!({"deleted": 1})
    );
    assert_eq!(
        execute(&mut reopened, &delete_all, 7_000).unwrap(),
        json!({"deleted": 1})
    );
    assert_eq!(
        execute(
            &mut reopened,
            &request("daily_cost.latest", 11, json!({"user_id": 11}), None),
            8_000,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        reopened.logical_outbox_status(7, 11).unwrap().last_sequence,
        4
    );
}

#[test]
fn log_aggregates_are_owner_scoped_durable_and_preserve_merge_semantics() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let flush = request(
        "log_aggregate.flush",
        11,
        json!({"rows": [{
            "fingerprint": "aaa.disk-full", "level": "error",
            "logger": "alpha", "template": "disk full",
            "sample": "s1", "count": 2,
            "first_seen": 1000, "last_seen": 5000
        }]}),
        Some("la-flush-1"),
    );
    assert_eq!(
        execute(&mut database, &flush, 2_000).unwrap(),
        json!({"flushed": 1, "swept": 0})
    );
    let query = request("log_aggregate.query", 11, json!({}), None);
    assert_eq!(
        execute(&mut database, &query, 3_000).unwrap(),
        json!({
            "items": [{
                "fingerprint": "aaa.disk-full", "level": "error",
                "logger": "alpha", "template": "disk full",
                "sample": "s1", "count": 2,
                "first_seen": 1000, "last_seen": 5000
            }],
            "total_rows": 1,
            "total_events": 2
        })
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "log_aggregate.flush",
                11,
                json!({"rows": [{
                    "fingerprint": "aaa.disk-full", "level": "fatal",
                    "logger": "changed", "template": "changed",
                    "sample": "s2", "count": 3,
                    "first_seen": 500, "last_seen": 6000
                }]}),
                Some("la-flush-2"),
            ),
            4_000,
        )
        .unwrap(),
        json!({"flushed": 1, "swept": 0})
    );
    let merged = execute(&mut database, &query, 5_000).unwrap();
    assert_eq!(merged["items"][0]["level"], "error");
    assert_eq!(merged["items"][0]["logger"], "alpha");
    assert_eq!(merged["items"][0]["template"], "disk full");
    assert_eq!(merged["items"][0]["sample"], "s2");
    assert_eq!(merged["items"][0]["count"], 5);
    assert_eq!(merged["items"][0]["first_seen"], 1000);
    assert_eq!(merged["items"][0]["last_seen"], 6000);
    assert_eq!(merged["total_events"], 5);
    assert_eq!(
        execute(
            &mut database,
            &request("log_aggregate.query", 12, json!({}), None),
            5_001,
        )
        .unwrap(),
        json!({"items": [], "total_rows": 0, "total_events": 0})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );
    drop(database);

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(execute(&mut reopened, &query, 6_000).unwrap(), merged);
}

fn log_aggregate_fault_command() -> Request {
    request(
        "log_aggregate.flush",
        11,
        json!({"rows": [{
            "fingerprint": "fault.aggregate", "level": "error",
            "logger": "fault", "template": "fault aggregate",
            "sample": "sample", "count": 2,
            "first_seen": 1000, "last_seen": 2000
        }]}),
        Some("log-aggregate-fault"),
    )
}

fn assert_log_aggregate_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replay["flushed"], 1);
    assert_eq!(replay["swept"], 0);
    let result = execute(
        &mut recovered,
        &request("log_aggregate.query", 11, json!({}), None),
        3_001,
    )
    .unwrap();
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    assert_eq!(result["items"][0]["fingerprint"], "fault.aggregate");
    assert!(matches!(result["items"][0]["count"].as_u64(), Some(2 | 4)));
    assert_eq!(result["total_rows"], 1);
    assert!(matches!(result["total_events"].as_u64(), Some(2 | 4)));
    let mut transaction = recovered.begin(7, 11).unwrap();
    let (start, end) = EntityKey::prefix_range(
        7,
        11,
        crate::generated_tofudb_ir::LOG_AGGREGATE_SWEEP_INDEX_NAMESPACE,
        b"",
    )
    .unwrap();
    assert_eq!(
        recovered
            .entity_scan(&mut transaction, &start, &end, 2)
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1 | 2
    ));
}

#[test]
fn every_log_aggregate_flush_fault_recovers_document_index_and_outbox_atomically() {
    let command = log_aggregate_fault_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_log_aggregate_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_log_aggregate_fault_replay_converges(vfs, &command);
    }
}

#[test]
fn plugin_manifests_are_owner_scoped_durable_and_enforce_append_only_versions() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let manifest_v1 = json!({
        "namespace": "alpha.beta", "version": 1,
        "tables": [{
            "name": "items",
            "columns": [
                {"name": "id", "type": "string"},
                {"name": "note", "type": "string", "required": true},
            ],
            "primary_key": ["id"],
            "indexes": [{"name": "by_note", "columns": ["note"]}],
        }],
        "operations": [
            {"name": "fetch", "action": "get", "table": "items"},
            {"name": "store", "action": "put", "table": "items", "limit_max": 50},
        ],
    });
    let register_v1 = request(
        "plugin.register",
        11,
        json!({"manifest": manifest_v1.clone()}),
        Some("pg-reg-1"),
    );
    assert_eq!(
        execute(&mut database, &register_v1, 2_000).unwrap(),
        json!({"namespace": "alpha.beta", "version": 1})
    );
    let get = request(
        "plugin.manifest.get",
        11,
        json!({"namespace": "alpha.beta"}),
        None,
    );
    let stored = execute(&mut database, &get, 3_000).unwrap();
    assert_eq!(stored["namespace"], "alpha.beta");
    assert_eq!(stored["version"], 1);
    assert_eq!(stored["tables"][0]["columns"][0]["required"], false);
    assert_eq!(stored["tables"][0]["columns"][1]["required"], true);
    assert_eq!(stored["tables"][0]["indexes"][0]["unique"], false);
    assert_eq!(stored["operations"][0]["kind"], "query");
    assert_eq!(stored["operations"][0]["limit_max"], 100);
    assert_eq!(stored["operations"][1]["kind"], "command");
    assert_eq!(stored["operations"][1]["limit_max"], 50);
    // Identical re-register at the same version is a no-op.
    assert_eq!(
        execute(&mut database, &register_v1, 3_500).unwrap(),
        json!({"namespace": "alpha.beta", "version": 1})
    );
    // Same version with a different definition is rejected.
    let mut redefined = manifest_v1.clone();
    redefined["operations"][1]["limit_max"] = json!(51);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.register",
                11,
                json!({"manifest": redefined}),
                Some("pg-reg-2"),
            ),
            4_000,
        )
        .unwrap_err(),
        SemanticExecutionError::PluginStorageIncompatible
    );
    // A malformed manifest is rejected with the same typed error.
    let mut malformed = manifest_v1.clone();
    malformed["namespace"] = json!("AB");
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.register",
                11,
                json!({"manifest": malformed}),
                Some("pg-reg-3"),
            ),
            4_100,
        )
        .unwrap_err(),
        SemanticExecutionError::PluginStorageIncompatible
    );
    // A missing manifest validates as JSON null and is rejected likewise.
    assert_eq!(
        execute(
            &mut database,
            &request("plugin.register", 11, json!({}), Some("pg-reg-4")),
            4_200,
        )
        .unwrap_err(),
        SemanticExecutionError::PluginStorageIncompatible
    );
    // Append-only upgrade: new optional column, new table, new operation.
    let manifest_v2 = json!({
        "namespace": "alpha.beta", "version": 2,
        "tables": [
            {
                "name": "items",
                "columns": [
                    {"name": "id", "type": "string", "required": false},
                    {"name": "note", "type": "string", "required": true},
                    {"name": "extra", "type": "json"},
                ],
                "primary_key": ["id"],
                "indexes": [{"name": "by_note", "columns": ["note"], "unique": false}],
            },
            {
                "name": "logs",
                "columns": [{"name": "id", "type": "string"}],
                "primary_key": ["id"],
                "indexes": [],
            },
        ],
        "operations": [
            {"name": "fetch", "action": "get", "table": "items", "limit_max": 100},
            {"name": "store", "action": "put", "table": "items", "limit_max": 50},
            {"name": "listing", "action": "list", "table": "logs"},
        ],
    });
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.register",
                11,
                json!({"manifest": manifest_v2.clone()}),
                Some("pg-reg-5"),
            ),
            5_000,
        )
        .unwrap(),
        json!({"namespace": "alpha.beta", "version": 2})
    );
    assert_eq!(execute(&mut database, &get, 5_500).unwrap()["version"], 2);
    // A backwards version is rejected.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.register",
                11,
                json!({"manifest": manifest_v1.clone()}),
                Some("pg-reg-6"),
            ),
            6_000,
        )
        .unwrap_err(),
        SemanticExecutionError::PluginStorageIncompatible
    );
    // A v3 that requires a new column is rejected.
    let mut required_growth = manifest_v2.clone();
    required_growth["version"] = json!(3);
    required_growth["tables"][0]["columns"][2]["required"] = json!(true);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.register",
                11,
                json!({"manifest": required_growth}),
                Some("pg-reg-7"),
            ),
            6_500,
        )
        .unwrap_err(),
        SemanticExecutionError::PluginStorageIncompatible
    );
    // Manifests are owner-scoped: another owner sees a plain miss.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.manifest.get",
                12,
                json!({"namespace": "alpha.beta"}),
                None,
            ),
            7_000,
        )
        .unwrap(),
        Value::Null
    );
    // An unknown namespace is a miss.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "plugin.manifest.get",
                11,
                json!({"namespace": "unknown.space"}),
                None,
            ),
            7_100,
        )
        .unwrap(),
        Value::Null
    );
    // Legacy `_required_text` rejects empty, missing, and non-string
    // namespaces as database_protocol_error.
    for payload in [
        json!({"namespace": ""}),
        json!({}),
        json!({"namespace": 123}),
        json!({"namespace": "x".repeat(129)}),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &request("plugin.manifest.get", 11, payload, None),
                7_200,
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence(
                "plugin.manifest.get: invalid payload".to_owned()
            )
        );
    }
    // Only two distinct mutating commands committed: pg-reg-1 and pg-reg-5;
    // the identical re-register replayed the pg-reg-1 receipt.
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );
    drop(database);

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[93; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let persisted = execute(&mut reopened, &get, 8_000).unwrap();
    assert_eq!(persisted["version"], 2);
    assert_eq!(persisted["tables"].as_array().unwrap().len(), 2);
    assert_eq!(persisted["operations"].as_array().unwrap().len(), 3);
}

fn plugin_fault_command() -> Request {
    request(
        "plugin.register",
        11,
        json!({
            "manifest": {
                "namespace": "fault.plugin", "version": 1,
                "tables": [{
                    "name": "items",
                    "columns": [{"name": "id", "type": "string"}],
                    "primary_key": ["id"],
                    "indexes": [],
                }],
                "operations": [{"name": "fetch", "action": "get", "table": "items"}],
            },
        }),
        Some("plugin-fault"),
    )
}

fn assert_plugin_fault_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replay["namespace"], "fault.plugin");
    assert_eq!(replay["version"], 1);
    let stored = execute(
        &mut recovered,
        &request(
            "plugin.manifest.get",
            11,
            json!({"namespace": "fault.plugin"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(stored["namespace"], "fault.plugin");
    assert_eq!(stored["version"], 1);
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1 | 2
    ));
}

#[test]
fn every_plugin_register_fault_recovers_manifest_and_outbox_atomically() {
    let command = plugin_fault_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_plugin_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_plugin_fault_replay_converges(vfs, &command);
    }
}

fn seeded_log_aggregate_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "log_aggregate.flush",
            11,
            json!({"rows": [
                {
                    "fingerprint": "fault.aggregate", "level": "error",
                    "logger": "fault", "template": "fault aggregate",
                    "sample": "seed", "count": 1,
                    "first_seen": 1000, "last_seen": 1000
                },
                {
                    "fingerprint": "stale.aggregate", "level": "info",
                    "logger": "fault", "template": "stale aggregate",
                    "sample": "stale", "count": 3,
                    "first_seen": 500, "last_seen": 500
                }
            ]}),
            Some("log-aggregate-seed"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn log_aggregate_update_and_sweep_command() -> Request {
    request(
        "log_aggregate.flush",
        11,
        json!({
            "rows": [{
                "fingerprint": "fault.aggregate", "level": "fatal",
                "logger": "changed", "template": "changed",
                "sample": "updated", "count": 2,
                "first_seen": 100, "last_seen": 2000
            }],
            "cutoff_ms": 1500
        }),
        Some("log-aggregate-update-and-sweep"),
    )
}

fn assert_log_aggregate_update_and_sweep_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replay["flushed"], 1);
    assert!(matches!(replay["swept"].as_u64(), Some(0 | 1)));
    let result = execute(
        &mut recovered,
        &request("log_aggregate.query", 11, json!({}), None),
        3_001,
    )
    .unwrap();
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    assert_eq!(result["items"][0]["fingerprint"], "fault.aggregate");
    assert_eq!(result["items"][0]["level"], "error");
    assert_eq!(result["items"][0]["sample"], "updated");
    assert!(matches!(result["items"][0]["count"].as_u64(), Some(3 | 5)));
    assert_eq!(result["total_rows"], 1);
    assert!(matches!(result["total_events"].as_u64(), Some(3 | 5)));
    let mut transaction = recovered.begin(7, 11).unwrap();
    let (start, end) = EntityKey::prefix_range(
        7,
        11,
        crate::generated_tofudb_ir::LOG_AGGREGATE_SWEEP_INDEX_NAMESPACE,
        b"",
    )
    .unwrap();
    assert_eq!(
        recovered
            .entity_scan(&mut transaction, &start, &end, 2)
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2 | 3
    ));
}

#[test]
fn every_log_aggregate_update_and_sweep_fault_recovers_one_atomic_state() {
    let command = log_aggregate_update_and_sweep_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_log_aggregate_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_log_aggregate_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_log_aggregate_update_and_sweep_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_log_aggregate_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_log_aggregate_update_and_sweep_fault_replay_converges(vfs, &command);
    }
}

fn assert_daily_cost_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 3_000).unwrap(),
        json!({"saved": true})
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "daily_cost.month",
                11,
                json!({"user_id": 11, "year": 2026, "month": 9}),
                None,
            ),
            3_001,
        )
        .unwrap(),
        json!([{
            "date": "2026-09-04",
            "cost": 4.5,
            "conversations": {"fault-conversation": {"cost": 4.5}},
            "computed_at": 2_000
        }])
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_daily_cost_commit_fault_recovers_document_count_receipt_and_outbox_atomically() {
    let command = request(
        "daily_cost.upsert",
        11,
        json!({
            "user_id": 11,
            "date": "2026-09-04",
            "cost": 4.5,
            "conversations": {"fault-conversation": {"cost": 4.5}},
            "computed_at": 2_000
        }),
        Some("faulted-daily-cost"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_daily_cost_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_daily_cost_fault_replay_converges(vfs, &command);
    }
}

#[test]
fn project_brain_large_projection_and_event_are_complete_after_reopen_rebuild_and_restore() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[95; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let paths = (0..2501)
        .map(|n| format!("src/{n:04}/{}", "x".repeat(4080)))
        .collect::<Vec<_>>();
    let mut command = project_brain_fault_command();
    let mut payload: Value = serde_json::from_slice(&command.payload).unwrap();
    payload["work_item"]["changedPaths"] = json!(paths);
    command.payload = serde_json::to_vec(&payload).unwrap();
    drop(payload);
    let written = execute(&mut database, &command, 1000).unwrap();
    assert_eq!(
        written["projection"]["workItems"][0]["changedPaths"],
        json!(paths)
    );
    assert_eq!(execute(&mut database, &command, 1001).unwrap(), written);
    drop(written);
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let rebuilt = execute(
        &mut database,
        &request(
            "project_brain.rebuild",
            11,
            json!({"owner_user_id":11,"project_key":"/fault-project"}),
            Some("project-large-rebuild"),
        ),
        1002,
    )
    .unwrap();
    assert_eq!(rebuilt["replayedEvents"], 1);
    assert_eq!(
        rebuilt["projection"]["workItems"][0]["changedPaths"],
        json!(paths)
    );
    let read = execute(
        &mut database,
        &request(
            "project_brain.get",
            11,
            json!({"owner_user_id":11,"project_key":"/fault-project"}),
            None,
        ),
        1003,
    )
    .unwrap();
    assert_eq!(read["workItems"][0]["changedPaths"], json!(paths));
    let foreign = execute(
        &mut database,
        &request(
            "project_brain.get",
            12,
            json!({"owner_user_id":12,"project_key":"/fault-project"}),
            None,
        ),
        1006,
    )
    .unwrap();
    assert!(foreign["workItems"].as_array().unwrap().is_empty());
    eprintln!(
        "project_payload_demand: {} path bytes, complete replay/reopen",
        paths.iter().map(String::len).sum::<usize>()
    );
}

fn project_brain_fault_command() -> Request {
    let task_id = "project-brain-fault-task";
    let digest = format!("{:x}", sha2::Sha256::digest(task_id.as_bytes()));
    request(
        "project_brain.work.start",
        11,
        json!({
            "owner_user_id": 11,
            "project_key": "/fault-project",
            "work_item": {
                "id": format!("pw_{}", &digest[..24]),
                "taskId": task_id,
                "conversationId": "fault-conversation",
                "title": "Atomic Project Brain transition",
                "trigger": "file_write",
                "status": "active",
                "changedPaths": [],
                "artifacts": [],
                "resultSummary": "",
                "startedAt": 1,
                "finishedAt": null,
                "_titlePriority": 100,
                "_titleRefined": false
            },
            "timestamp": 1
        }),
        Some("project-brain-fault-command"),
    )
}

fn assert_project_brain_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replayed["event"]["kind"], "work_started");
    let projection = execute(
        &mut recovered,
        &request(
            "project_brain.get",
            11,
            json!({"owner_user_id": 11, "project_key": "/fault-project"}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(projection["headSequence"], 1);
    assert_eq!(projection["workItems"].as_array().unwrap().len(), 1);
    let active = execute(
        &mut recovered,
        &request(
            "project_brain.active.list",
            11,
            json!({"owner_user_id": 11}),
            None,
        ),
        3_002,
    )
    .unwrap();
    assert_eq!(active["projects"].as_array().unwrap().len(), 1);
    assert_eq!(active["projects"][0]["projectKey"], "/fault-project");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_project_brain_commit_fault_recovers_projection_stream_receipt_and_outbox_atomically() {
    let command = project_brain_fault_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_project_brain_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_project_brain_fault_replay_converges(vfs, &command);
    }
}

#[test]
fn project_brain_work_lifecycle_is_owner_scoped_durable_and_receipted() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[95; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let task_id = "project-brain-task-1";
    let digest = format!("{:x}", sha2::Sha256::digest(task_id.as_bytes()));
    let work_id = format!("pw_{}", &digest[..24]);
    let start = request(
        "project_brain.work.start",
        11,
        json!({
            "owner_user_id": 11,
            "project_key": "/workspace/project/",
            "work_item": {
                "id": work_id,
                "taskId": task_id,
                "conversationId": "conversation-1",
                "title": "Initial title",
                "trigger": "file_write",
                "status": "active",
                "changedPaths": [],
                "artifacts": [],
                "resultSummary": "",
                "startedAt": 1,
                "finishedAt": null,
                "_titlePriority": 100,
                "_titleRefined": false
            },
            "timestamp": 1
        }),
        Some("project-brain-start-1"),
    );
    let started = execute(&mut database, &start, 1_000).unwrap();
    assert_eq!(started["event"]["kind"], "work_started");
    assert_eq!(started["projection"]["projectKey"], "/workspace/project");
    assert_eq!(execute(&mut database, &start, 9_000).unwrap(), started);

    let refine = request(
        "project_brain.work.refine",
        11,
        json!({
            "owner_user_id": 11, "project_key": "/workspace/project",
            "work_id": work_id, "title": "Refined title",
            "title_priority": 200, "timestamp": 2
        }),
        Some("project-brain-refine-1"),
    );
    assert_eq!(
        execute(&mut database, &refine, 2_000).unwrap()["event"]["kind"],
        "work_title_refined"
    );
    let change = request(
        "project_brain.work.change",
        11,
        json!({
            "owner_user_id": 11, "project_key": "/workspace/project",
            "work_id": work_id,
            "changed_paths": ["src/lib.rs", "src/lib.rs"],
            "artifacts": [{"id": "artifact-1", "title": "Patch", "format": "diff", "path": "change.diff"}],
            "timestamp": 3
        }),
        Some("project-brain-change-1"),
    );
    execute(&mut database, &change, 3_000).unwrap();
    let finish = request(
        "project_brain.work.finish",
        11,
        json!({
            "owner_user_id": 11, "project_key": "/workspace/project",
            "work_id": work_id, "status": "completed",
            "result_summary": "Implemented", "timestamp": 4
        }),
        Some("project-brain-finish-1"),
    );
    let finished = execute(&mut database, &finish, 4_000).unwrap();
    assert_eq!(
        finished["projection"]["workItems"][0]["status"],
        "completed"
    );
    assert_eq!(
        finished["projection"]["workItems"][0]["title"],
        "Refined title"
    );
    assert_eq!(
        finished["projection"]["workItems"][0]["changedPaths"],
        json!(["src/lib.rs"])
    );
    assert!(finished["projection"]["workItems"][0]
        .get("_titlePriority")
        .is_none());
    assert_eq!(
        finished["projection"]["narratives"][0]["kind"],
        "work_result"
    );
    let narrative = request(
        "project_brain.narrative.add",
        11,
        json!({
            "owner_user_id": 11, "project_key": "/workspace/project",
            "kind": "decision", "text": "Keep the immutable stream",
            "conversation_id": "conversation-1", "timestamp": 5
        }),
        Some("project-brain-narrative-1"),
    );
    execute(&mut database, &narrative, 5_000).unwrap();
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        5
    );
    let prepare = request(
        "project_brain.cursor.prepare",
        11,
        json!({
            "owner_user_id": 11, "project_key": "/workspace/project",
            "conversation_id": "feed-consumer", "timestamp": 6
        }),
        Some("project-brain-prepare-1"),
    );
    assert_eq!(
        execute(&mut database, &prepare, 6_000).unwrap()["initialized"],
        true
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        6
    );
    let prepared_again = execute(
        &mut database,
        &request(
            "project_brain.cursor.prepare",
            11,
            serde_json::from_slice(&prepare.payload).unwrap(),
            Some("project-brain-prepare-2"),
        ),
        6_001,
    )
    .unwrap();
    assert_eq!(prepared_again["initialized"], false);
    assert_eq!(prepared_again["entries"], json!([]));
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        6
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "project_brain.get",
                12,
                json!({"owner_user_id": 12, "project_key": "/workspace/project"}),
                None,
            ),
            6_000,
        )
        .unwrap()["headSequence"],
        0
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "project_brain.get",
                11,
                json!({"owner_user_id": 12, "project_key": "/workspace/project"}),
                None,
            ),
            6_000,
        )
        .unwrap_err(),
        SemanticExecutionError::AuthorityScopeMismatch
    );
    drop(database);

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let projection = execute(
        &mut reopened,
        &request(
            "project_brain.get",
            11,
            json!({"owner_user_id": 11, "project_key": "/workspace/project"}),
            None,
        ),
        7_000,
    )
    .unwrap();
    assert_eq!(projection["headSequence"], 6);
    assert_eq!(
        projection["narratives"][1]["text"],
        "Keep the immutable stream"
    );
}

#[test]
fn conversation_search_cursor_fence_is_a_client_payload_fault() {
    let error = crate::semantic_executor::validation_fence("invalid conversation search cursor");
    let mapped = map_storage_error(error);
    assert_eq!(mapped, SemanticExecutionError::SearchCursorInvalidPayload);
    assert_eq!(mapped.code(), "database_invalid_payload");
    assert!(!mapped.retryable());
    let other = map_storage_error(crate::semantic_executor::validation_fence(
        "attempt event exceeds the conversation-sync document bound",
    ));
    assert_eq!(other.code(), "database_protocol_error");
}

/// An engine failure no classification recognizes (a poisoned lock, a
/// panicked worker, an invariant the engine checks) does not pass on a
/// retry, so it answers a non-retryable `database_internal` naming its
/// cause. As a retryable `database_unavailable`, clients retried it for as
/// long as the authority kept answering.
#[test]
fn an_unclassified_engine_error_is_a_non_retryable_internal_error_naming_its_cause() {
    for error in [
        io::Error::other("entity overlay lock is poisoned"),
        io::Error::other("WAL barrier worker panicked"),
        io::Error::new(io::ErrorKind::UnexpectedEof, "failed to fill whole buffer"),
    ] {
        let cause = error.to_string();
        let mapped = map_storage_error(error);
        assert_eq!(mapped.code(), "database_internal", "{cause}");
        assert!(!mapped.retryable(), "{cause}");
        assert!(
            format!("{mapped:?}").contains(&cause),
            "{mapped:?} must name {cause}"
        );
    }
}

/// Failures a retry can outlive stay the retryable `database_unavailable`:
/// the authority's latch (its recycle reopens it), filesystem errors, a WAL
/// write or sync failure the barrier latched (a receipt resolves the
/// commit), closed or cancelled components and an index still opening.
#[test]
fn failures_a_retry_can_outlive_stay_retryable_database_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let plain = directory.path().join("plain");
    std::fs::write(&plain, b"x").unwrap();
    let annotated = crate::vfs::RealVfs
        .metadata(&plain.join("child.blk"))
        .unwrap_err();
    let barrier = crate::wal::WalBarrierShared::buffered_for_test(1024);
    barrier.inject_background_error_for_test(io::Error::from_raw_os_error(libc::EIO));
    let latched_flush = barrier
        .barrier_error()
        .expect("the injected failure is latched");
    for error in [
        crate::engine::reopen_required(
            io::ErrorKind::Other,
            "tofu-db authority outcome is uncertain; close and reopen the engine".to_owned(),
        ),
        io::Error::from_raw_os_error(libc::EIO),
        annotated,
        latched_flush,
        io::Error::new(io::ErrorKind::Interrupted, "search open cancelled"),
        io::Error::new(
            io::ErrorKind::NotConnected,
            "search index is opening in background",
        ),
        io::Error::new(io::ErrorKind::BrokenPipe, "embedded runtime is closed"),
    ] {
        let cause = error.to_string();
        let mapped = map_storage_error(error);
        assert_eq!(
            mapped,
            SemanticExecutionError::StorageUnavailable,
            "{cause}"
        );
        assert!(mapped.retryable(), "{cause}");
    }
}

#[test]
fn project_brain_payload_limit_maps_to_the_legacy_non_retryable_error() {
    let error = io::Error::new(
        io::ErrorKind::OutOfMemory,
        "storage_payload_too_large: Project active-work limit reached",
    );
    assert_eq!(
        map_storage_error(error),
        SemanticExecutionError::PayloadTooLarge
    );
    assert!(!SemanticExecutionError::PayloadTooLarge.retryable());
}

#[test]
fn project_brain_recovery_snapshot_is_a_pure_bounded_maintenance_read() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();

    let response = execute(
        &mut database,
        &request(
            "project_brain.recovery.snapshot",
            11,
            json!({}),
            Some("project-brain-recovery-snapshot"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(response, json!({"projects": [], "capped": false}));
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        0
    );
}

#[test]
fn native_project_brain_authority_is_born_cutover_complete() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();

    let status = request("project_brain.cutover.status", 11, json!({}), None);
    assert_eq!(
        execute(&mut database, &status, 2_000).unwrap(),
        json!({"complete": true})
    );
    let cutover = request(
        "project_brain.cutover",
        11,
        json!({}),
        Some("project-brain-cutover-v1"),
    );
    let expected = json!({
        "ok": true,
        "alreadyComplete": true,
        "projects": 0
    });
    assert_eq!(execute(&mut database, &cutover, 2_001).unwrap(), expected);
    assert_eq!(execute(&mut database, &cutover, 2_002).unwrap(), expected);
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        1
    );
}

fn assert_recent_project_batch_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 3_000).unwrap(),
        json!({"touched": 2})
    );
    let rows = execute(
        &mut recovered,
        &request("project.recent.list", 11, json!({"user_id": 11}), None),
        3_001,
    )
    .unwrap();
    assert_eq!(
        rows,
        json!([
            {"path": "/fault-a", "count": 1, "last_used": 2000},
            {"path": "/fault-b", "count": 1, "last_used": 2000}
        ])
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_recent_project_batch_commit_fault_recovers_one_atomic_prefix() {
    let command = request(
        "project.recent.touch_many",
        11,
        json!({
            "user_id": 11,
            "project_paths": ["/fault-b", "/fault-a"],
            "last_used": 2_000
        }),
        Some("faulted-recent-project-batch"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_recent_project_batch_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_recent_project_batch_replay_converges(vfs, &command);
    }
}

#[test]
fn recent_project_demand_exceeds_former_owner_and_batch_quotas_and_reopens() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let paths = (0..1101)
        .map(|i| format!("/demand/{i:04}"))
        .collect::<Vec<_>>();
    let mut supplied = paths.clone();
    supplied.extend(paths[..100].iter().cloned());
    let command = request(
        "project.recent.touch_many",
        11,
        json!({"user_id":11,"project_paths":supplied,"last_used":400}),
        Some("recent-demand"),
    );
    assert_eq!(
        execute(&mut database, &command, 2000).unwrap(),
        json!({"touched":1101})
    );
    assert_eq!(
        execute(&mut database, &command, 2001).unwrap(),
        json!({"touched":1101})
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let listed = execute(
        &mut reopened,
        &request("project.recent.list", 11, json!({"user_id":11}), None),
        2002,
    )
    .unwrap();
    let rows = listed.as_array().unwrap();
    assert_eq!(rows.len(), 1101);
    for (path, row) in paths.iter().zip(rows) {
        assert_eq!(row["path"], *path);
        assert_eq!(row["count"], 1);
    }
    assert_eq!(
        execute(
            &mut reopened,
            &request("project.recent.list", 12, json!({"user_id":12}), None),
            2003
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut reopened,
            &request(
                "project.recent.clear",
                11,
                json!({"user_id":11}),
                Some("clear-demand")
            ),
            2004
        )
        .unwrap(),
        json!({"deleted":1101})
    );
    let mut tx = reopened.begin_with_identity_claim_scopes(7, 11).unwrap();
    let count_key = crate::entity::EntityKey::new(
        7,
        11,
        crate::generated_tofudb_ir::RECENT_PROJECT_COUNT_NAMESPACE,
        b"count",
    )
    .unwrap();
    reopened
        .entity_put(&mut tx, count_key, (u64::MAX - 1).to_le_bytes().to_vec())
        .unwrap();
    reopened.commit(tx).unwrap();
    assert!(execute(
        &mut reopened,
        &request("project.recent.list", 11, json!({"user_id":11}), None),
        2005
    )
    .is_err());
}

#[test]
fn conversation_metadata_title_guard_preserves_an_intervening_rename() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let owner = 11;
    let conversation = "title-guard";
    let create = request(
        "conversation.create",
        owner,
        json!({"conv_id": conversation, "user_id": owner, "title": "Initial", "updated_at": 5}),
        Some("title-guard-create"),
    );
    execute(&mut database, &create, 1_000).unwrap();
    let rename = |id, updates| {
        request(
            "conversation.metadata.update",
            owner,
            json!({"conv_id": conversation, "user_id": owner, "updates": updates}),
            Some(id),
        )
    };
    let read = request(
        "conversation.get",
        owner,
        json!({"conv_id": conversation, "user_id": owner}),
        None,
    );
    let first = rename(
        "first-title",
        json!({"title":"First result","expected_title":"Initial"}),
    );
    assert_eq!(
        execute(&mut database, &first, 2_000).unwrap()["applied"],
        true
    );
    let manual = rename("manual-title", json!({"title":"Manual name"}));
    assert_eq!(
        execute(&mut database, &manual, 3_000).unwrap()["applied"],
        true
    );
    let before = execute(&mut database, &read, 4_000).unwrap()["metadata"].clone();
    assert_eq!(before["title"], "Manual name");
    let stale = rename(
        "stale-title",
        json!({
            "title": "Stale result", "expected_title": "First result", "updated_at": 6
        }),
    );
    let conflict = json!({"applied":false,"missing":false,"conflict":true,"rev":before["rev"]});
    assert_eq!(execute(&mut database, &stale, 5_000).unwrap(), conflict);
    assert_eq!(execute(&mut database, &stale, 6_000).unwrap(), conflict);
    assert_eq!(
        execute(&mut database, &read, 7_000).unwrap()["metadata"],
        before
    );
}
