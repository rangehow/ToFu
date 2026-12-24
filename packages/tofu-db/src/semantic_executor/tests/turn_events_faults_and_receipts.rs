//! Domain semantic-executor tests: turn events faults and receipts.

use super::*;

fn seeded_event_record_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String) {
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    let attempt_id = "fault-event-attempt".to_owned();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        &database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: "fault-event-conversation".to_owned(),
            actor: "assistant".to_owned(),
            status: "pending".to_owned(),
            projection_json: serde_json::to_vec(&json!({
                "content": "before",
                "thinking": "",
                "largeStableEvidence": "x".repeat(128 * 1024),
            }))
            .unwrap(),
            projection_timestamp: None,
            settlement_json: b"{}".to_vec(),
            lane_id: "main".to_owned(),
            command_id: "fault-event-seed".to_owned(),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: "fault-event-turn".to_owned(),
            attempt_id: Some(attempt_id.clone()),
            created_at_ms: 1_000,
            committed_at_ms: 1_000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Fault event".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
            },
        },
    )
    .unwrap();
    database.commit(seed).unwrap();
    let mut bind = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::attempt_bind(
        &database,
        &mut bind,
        &attempt_id,
        "fault-event-task",
        "",
        1_200,
    )
    .unwrap();
    database.commit(bind).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, attempt_id)
}

fn event_record_fault_request(attempt_id: &str) -> Request {
    request(
        "turn.event.record",
        11,
        json!({
            "attempt_id": attempt_id,
            "task_id": "fault-event-task",
            "user_id": 11,
            "slim": true,
            "content": "after",
            "thinking": "running",
            "task_event": {
                "task_id": "fault-event-task", "sequence": 2,
                "event": {"type": "delta", "content": "after"},
                "preceding_events": [
                    {"task_id": "fault-event-task", "sequence": 0, "event": {"type": "delta", "content": "a"}},
                    {"task_id": "fault-event-task", "sequence": 1, "event": {"type": "delta", "content": "ft"}}
                ]
            },
            "now": 1_300
        }),
        Some("fault-event-record"),
    )
}

fn terminal_event_record_fault_request(attempt_id: &str) -> Request {
    request(
        "turn.event.record",
        11,
        json!({
            "attempt_id": attempt_id,
            "task_id": "fault-event-task",
            "user_id": 11,
            "terminal": true,
            "status": "completed",
            "slim": true,
            "content": "final",
            "thinking": "done",
            "settlement": {
                "outcome": "completed",
                "cause": "finished",
                "resumeOptions": []
            },
            "now": 1_400
        }),
        Some("fault-event-terminal"),
    )
}

fn recovered_event_record_state(
    vfs: std::sync::Arc<DeterministicVfs>,
    attempt_id: &str,
) -> (Value, Value, Value) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let turn = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "fault-event-conversation",
                "turn_id": "fault-event-turn",
                "user_id": 11
            }),
            None,
        ),
        2_000,
    )
    .unwrap();
    let attempt = execute(
        &mut recovered,
        &request(
            "turn.attempt.get",
            11,
            json!({"attempt_id": attempt_id, "user_id": 11}),
            None,
        ),
        2_001,
    )
    .unwrap();
    let replay = execute(
        &mut recovered,
        &request(
            "turn.events.list",
            11,
            json!({"attempt_id": attempt_id, "user_id": 11, "projection_mode": "patch"}),
            None,
        ),
        2_002,
    )
    .unwrap();
    (turn, attempt, replay)
}

fn assert_event_record_recovers_atomic_prefix(
    vfs: std::sync::Arc<DeterministicVfs>,
    attempt_id: &str,
) {
    let (turn, attempt, replay) = recovered_event_record_state(vfs.clone(), attempt_id);
    let mut database =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    let rows = execute(
        &mut database,
        &request(
            "event.list",
            11,
            json!({"task_id": "fault-event-task", "after_sequence": -1, "limit": 10}),
            None,
        ),
        1_500,
    )
    .unwrap();
    match turn["projectionRevision"].as_u64().unwrap() {
        2 => {
            assert_eq!(turn["projection"]["content"], "before");
            assert_eq!(attempt["status"], "pending");
            assert_eq!(replay.as_array().unwrap().len(), 1);
            assert!(rows.as_array().unwrap().is_empty());
        }
        3 => {
            assert_eq!(turn["projection"]["content"], "after");
            assert_eq!(attempt["status"], "running");
            assert_eq!(replay.as_array().unwrap().len(), 2);
            assert_eq!(rows.as_array().unwrap().len(), 3);
            for (sequence, row) in rows.as_array().unwrap().iter().enumerate() {
                assert_eq!(row["sequence"], sequence as u64);
            }
        }
        revision => panic!("partial Turn event commit recovered at revision {revision}"),
    }
}

#[test]
fn every_turn_event_commit_fault_recovers_only_an_atomic_prefix() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, attempt_id) = seeded_event_record_fault_database(baseline_vfs.clone());
    let baseline_request = event_record_fault_request(&attempt_id);
    let admitted = admit_request(
        &baseline_request,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        },
        AuthenticatedScope {
            owner_id: 11,
            tenant_id: Some(7),
        },
        1_300,
    )
    .unwrap();
    let ir = compile_turn(admitted, 1_300).unwrap();
    let mut committed_notices = Vec::new();
    crate::transaction_ir::execute_transaction_ir_with_notices(
        &mut baseline,
        &ir,
        &mut committed_notices,
    )
    .unwrap();
    assert_eq!(committed_notices.len(), 1);
    assert_eq!(committed_notices[0].user_id, 11);
    assert_eq!(committed_notices[0].key, "fault-event-conversation");
    assert!(committed_notices[0].sequence > 0);
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, attempt_id) = seeded_event_record_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let mut notices = Vec::new();
        let result = crate::transaction_ir::execute_transaction_ir_with_notices(
            &mut database,
            &ir,
            &mut notices,
        );
        if result.is_err() {
            assert!(
                notices.is_empty(),
                "failed commit published a hint at {operation_number}"
            );
        } else {
            assert_eq!(notices, committed_notices);
        }
        drop(database);
        assert_event_record_recovers_atomic_prefix(vfs, &attempt_id);
    }
}

#[test]
fn oversized_initial_projection_patch_fold_survives_every_commit_fault() {
    let content = "large-checkpoint".repeat(90_000);
    let prepare = |vfs: std::sync::Arc<DeterministicVfs>| {
        let (mut database, attempt) = seeded_event_record_fault_database(vfs.clone());
        database
            .configure_logical_outbox(&[72; 32], 16 * 1024 * 1024, 4 * 1024 * 1024)
            .unwrap();
        let mut request = event_record_fault_request(&attempt);
        let mut payload: Value = serde_json::from_slice(&request.payload).unwrap();
        payload["content"] = json!(content);
        request.payload = serde_json::to_vec(&payload).unwrap();
        vfs.arm_fault(None).unwrap();
        (database, attempt, request)
    };
    let baseline_vfs = prepared_vfs();
    let (mut database, attempt, request) = prepare(baseline_vfs.clone());
    execute(&mut database, &request, 1_300).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(database);
    let expected = recovered_event_record_state(baseline_vfs, &attempt);
    assert_eq!(expected.0["projection"]["content"], content);
    for (index, operation) in trace.iter().enumerate() {
        let mut actions = vec![FaultAction::ErrorBefore(io::ErrorKind::Interrupted)];
        if operation == &Operation::Write {
            actions.push(FaultAction::ShortWrite(7));
        }
        for action in actions {
            let vfs = prepared_vfs();
            let (mut database, attempt, request) = prepare(vfs.clone());
            vfs.arm_fault(Some(FaultRule {
                operation_number: index as u64 + 1,
                action,
            }))
            .unwrap();
            let acknowledged = execute(&mut database, &request, 1_300).is_ok();
            drop(database);
            let recovered = recovered_event_record_state(vfs, &attempt);
            if recovered.0["projectionRevision"] == 2 {
                assert!(!acknowledged, "lost acknowledged checkpoint at {index}");
                assert_eq!(recovered.0["projection"]["content"], "before");
                assert_eq!(recovered.1["status"], "pending");
                assert_eq!(recovered.2.as_array().unwrap().len(), 1);
            } else {
                assert_eq!(recovered, expected, "partial checkpoint at {index}");
            }
        }
    }
}

#[test]
fn every_terminal_turn_event_fault_retires_projection_head_atomically() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, attempt_id) = seeded_event_record_fault_database(baseline_vfs.clone());
    execute(
        &mut baseline,
        &event_record_fault_request(&attempt_id),
        1_300,
    )
    .unwrap();
    let baseline_request = terminal_event_record_fault_request(&attempt_id);
    let admitted = admit_request(
        &baseline_request,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        },
        AuthenticatedScope {
            owner_id: 11,
            tenant_id: Some(7),
        },
        1_400,
    )
    .unwrap();
    let ir = compile_turn(admitted, 1_400).unwrap();
    crate::transaction_ir::execute_transaction_ir(&mut baseline, &ir).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, attempt_id) = seeded_event_record_fault_database(vfs.clone());
        execute(
            &mut database,
            &event_record_fault_request(&attempt_id),
            1_300,
        )
        .unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &terminal_event_record_fault_request(&attempt_id),
            1_400,
        );
        drop(database);
        let (turn, attempt, replay) = recovered_event_record_state(vfs, &attempt_id);
        match turn["projectionRevision"].as_u64().unwrap() {
            3 => {
                assert_eq!(turn["projection"]["content"], "after");
                assert_eq!(turn["status"], "running");
                assert_eq!(attempt["status"], "running");
                assert_eq!(replay.as_array().unwrap().len(), 2);
            }
            4 => {
                assert_eq!(turn["projection"]["content"], "final");
                assert_eq!(turn["status"], "completed");
                assert_eq!(attempt["status"], "completed");
                assert_eq!(replay.as_array().unwrap().len(), 3);
            }
            revision => panic!("partial terminal Turn event recovered at revision {revision}"),
        }
    }
}

fn seeded_turn_retention_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String) {
    let (mut database, attempt_id) = seeded_event_record_fault_database(vfs.clone());
    execute(
        &mut database,
        &event_record_fault_request(&attempt_id),
        1_300,
    )
    .unwrap();
    execute(
        &mut database,
        &terminal_event_record_fault_request(&attempt_id),
        1_400,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, attempt_id)
}

fn sync_prune_fault_request() -> Request {
    request(
        "turn.sync.prune",
        11,
        json!({"user_id": 11, "created_before_ms": 2_000, "max_rows": 20_000}),
        Some("fault-sync-prune"),
    )
}

fn event_prune_fault_request() -> Request {
    request(
        "turn.events.prune",
        11,
        json!({
            "user_id": 11,
            "settled_before_ms": 2_000,
            "max_attempts": 16,
            "max_rows": 200_000
        }),
        Some("fault-attempt-event-prune"),
    )
}

fn reopen_retention_fault_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    recovered
}

fn assert_retention_fault_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    attempt_id: &str,
) {
    let mut recovered = reopen_retention_fault_database(vfs);
    let sync_before_replay = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "fault-event-conversation",
                "user_id": 11,
                "after": 0,
                "limit": 100
            }),
            None,
        ),
        1_498,
    )
    .unwrap();
    let sync_count = sync_before_replay["events"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);
    assert!(matches!(sync_count, 0 | 4));
    let events_before_replay = execute(
        &mut recovered,
        &request(
            "turn.events.list",
            11,
            json!({"attempt_id": attempt_id, "user_id": 11, "projection_mode": "patch"}),
            None,
        ),
        1_499,
    )
    .unwrap();
    assert!(matches!(
        events_before_replay.as_array().unwrap().len(),
        0 | 3
    ));
    execute(&mut recovered, &sync_prune_fault_request(), 1_500).unwrap();
    execute(&mut recovered, &event_prune_fault_request(), 1_501).unwrap();
    let replay = execute(
        &mut recovered,
        &request(
            "turn.events.list",
            11,
            json!({"attempt_id": attempt_id, "user_id": 11, "projection_mode": "patch"}),
            None,
        ),
        1_502,
    )
    .unwrap();
    assert_eq!(replay, json!([]));
    let turn = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "fault-event-conversation",
                "turn_id": "fault-event-turn",
                "user_id": 11
            }),
            None,
        ),
        1_503,
    )
    .unwrap();
    assert_eq!(turn["projection"]["content"], "final");
}

#[test]
fn every_turn_retention_commit_fault_recovers_and_replay_converges() {
    for prune_request in [sync_prune_fault_request(), event_prune_fault_request()] {
        let baseline_vfs = prepared_vfs();
        let (mut baseline, _) = seeded_turn_retention_fault_database(baseline_vfs.clone());
        if prune_request.operation == "turn.events.prune" {
            execute(&mut baseline, &sync_prune_fault_request(), 1_499).unwrap();
            baseline_vfs.arm_fault(None).unwrap();
        }
        execute(&mut baseline, &prune_request, 1_500).unwrap();
        let trace = baseline_vfs.trace().unwrap();
        drop(baseline);

        for operation_number in 1..=trace.len() as u64 {
            let vfs = prepared_vfs();
            let (mut database, attempt_id) = seeded_turn_retention_fault_database(vfs.clone());
            if prune_request.operation == "turn.events.prune" {
                execute(&mut database, &sync_prune_fault_request(), 1_499).unwrap();
                vfs.arm_fault(None).unwrap();
            }
            vfs.arm_fault(Some(FaultRule {
                operation_number,
                action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
            }))
            .unwrap();
            let _ = execute(&mut database, &prune_request, 1_500);
            drop(database);
            assert_retention_fault_replay_converges(vfs, &attempt_id);
        }
        for (index, operation) in trace.iter().enumerate() {
            if operation != &Operation::Write {
                continue;
            }
            let vfs = prepared_vfs();
            let (mut database, attempt_id) = seeded_turn_retention_fault_database(vfs.clone());
            if prune_request.operation == "turn.events.prune" {
                execute(&mut database, &sync_prune_fault_request(), 1_499).unwrap();
                vfs.arm_fault(None).unwrap();
            }
            vfs.arm_fault(Some(FaultRule {
                operation_number: index as u64 + 1,
                action: FaultAction::ShortWrite(7),
            }))
            .unwrap();
            let _ = execute(&mut database, &prune_request, 1_500);
            drop(database);
            assert_retention_fault_replay_converges(vfs, &attempt_id);
        }
    }
}

fn seeded_turn_recovery_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String) {
    let (mut database, attempt_id) = seeded_event_record_fault_database(vfs.clone());
    execute(
        &mut database,
        &event_record_fault_request(&attempt_id),
        1_300,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, attempt_id)
}

fn turn_recovery_fault_request() -> Request {
    request(
        "turn.recover",
        11,
        json!({"user_id": 11, "max_rows": 8, "max_bytes": 2_000_000}),
        Some("fault-turn-recover"),
    )
}

fn assert_turn_recovery_recovers_atomic_prefix(
    vfs: std::sync::Arc<DeterministicVfs>,
    attempt_id: &str,
) {
    let (turn, attempt, replay) = recovered_event_record_state(vfs, attempt_id);
    match turn["projectionRevision"].as_u64().unwrap() {
        3 => {
            assert_eq!(turn["status"], "running");
            assert_eq!(attempt["status"], "running");
            assert_eq!(replay.as_array().unwrap().len(), 2);
        }
        4 => {
            assert_eq!(turn["status"], "interrupted");
            assert_eq!(attempt["status"], "interrupted");
            assert_eq!(turn["settlement"]["cause"], "server_restart");
            assert_eq!(replay.as_array().unwrap().len(), 3);
            assert_eq!(replay[2]["payload"]["settlement"], turn["settlement"]);
        }
        revision => panic!("partial Turn recovery commit recovered at revision {revision}"),
    }
}

#[test]
fn turn_recovery_is_bounded_and_every_commit_fault_is_atomic() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, attempt_id) = seeded_turn_recovery_fault_database(baseline_vfs.clone());
    let command = turn_recovery_fault_request();
    assert_eq!(
        execute(&mut baseline, &command, 1_400).unwrap(),
        json!({"recovered": 1, "remaining": 0})
    );
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_turn_recovery_recovers_atomic_prefix(baseline_vfs, &attempt_id);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, attempt_id) = seeded_turn_recovery_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_400);
        drop(database);
        assert_turn_recovery_recovers_atomic_prefix(vfs, &attempt_id);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, attempt_id) = seeded_turn_recovery_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_400);
        drop(database);
        assert_turn_recovery_recovers_atomic_prefix(vfs, &attempt_id);
    }
}

fn turn_pair_fault_request() -> Request {
    request(
        "turn.create_pair",
        11,
        json!({
            "conversation_id": "fault-turn-pair",
            "user_id": 11,
            "command_id": "fault-turn-pair-command",
            "input_projection": {"content": "durable pair"},
            "config": {"model": "fault-model"},
            "queue_binding": {"queueId": "fault-turn-pair-queue", "kind": "real"},
            "conversation_defaults": {"allowCreate": true},
            "now": 1_000
        }),
        Some("fault-turn-pair-receipt"),
    )
}

#[test]
fn replayed_turn_pair_does_not_publish_a_new_commit_notice() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let request = turn_pair_fault_request();
    let admitted = admit_request(
        &request,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        },
        AuthenticatedScope {
            owner_id: 11,
            tenant_id: Some(7),
        },
        1_000,
    )
    .unwrap();
    let ir = compile_turn(admitted, 1_000).unwrap();
    let mut notices = Vec::new();
    crate::transaction_ir::execute_transaction_ir_with_notices(&mut database, &ir, &mut notices)
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].key, "fault-turn-pair");
    notices.clear();
    crate::transaction_ir::execute_transaction_ir_with_notices(&mut database, &ir, &mut notices)
        .unwrap();
    assert!(notices.is_empty());
}

fn assert_turn_pair_fault_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    let turns = execute(
        &mut recovered,
        &request(
            "turn.list",
            11,
            json!({"conversation_id": "fault-turn-pair", "user_id": 11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let queue = execute(
        &mut recovered,
        &request(
            "queue.list",
            11,
            json!({"conv_id": "fault-turn-pair", "user_id": 11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let revision = execute(
        &mut recovered,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id": "fault-turn-pair", "user_id": 11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    match turns.as_array().unwrap().len() {
        0 => {
            assert_eq!(queue, json!([]));
            assert_eq!(revision, 0);
        }
        2 => {
            assert_eq!(queue.as_array().unwrap().len(), 1);
            assert_eq!(revision, 1);
            assert_eq!(turns[1]["parentTurnId"], turns[0]["turnId"]);
            assert_eq!(queue[0]["inputTurnId"], turns[0]["turnId"]);
            assert_eq!(queue[0]["outputTurnId"], turns[1]["turnId"]);
            assert_eq!(queue[0]["attemptId"], turns[1]["currentAttemptId"]);
        }
        count => panic!("partial Turn pair recovered with {count} Turns"),
    }
}

#[test]
fn every_turn_create_pair_commit_fault_recovers_one_atomic_prefix() {
    let baseline_vfs = prepared_vfs();
    let mut baseline = simulated_database(baseline_vfs.clone());
    execute(&mut baseline, &turn_pair_fault_request(), 1_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_turn_pair_fault_recovers_atomic_prefix(baseline_vfs);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = simulated_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &turn_pair_fault_request(), 1_000);
        drop(database);
        assert_turn_pair_fault_recovers_atomic_prefix(vfs);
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
        let _ = execute(&mut database, &turn_pair_fault_request(), 1_000);
        drop(database);
        assert_turn_pair_fault_recovers_atomic_prefix(vfs);
    }
}

fn seeded_turn_queue_fault_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(&mut database, &turn_pair_fault_request(), 1_000).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn turn_queue_transition_fault_request(operation: &str) -> Request {
    request(
        operation,
        11,
        json!({
            "conversation_id": "fault-turn-pair",
            "queue_id": "fault-turn-pair-queue",
            "user_id": 11
        }),
        Some(if operation == "turn.queue.activate" {
            "fault-turn-queue-activate"
        } else {
            "fault-turn-queue-cancel"
        }),
    )
}

fn recovered_turn_queue_state(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (Value, Value, Value, Value, Value) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let turns = execute(
        &mut recovered,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"fault-turn-pair", "user_id":11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let queue = execute(
        &mut recovered,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"fault-turn-pair", "user_id":11}),
            None,
        ),
        2_001,
    )
    .unwrap();
    let revision = execute(
        &mut recovered,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id":"fault-turn-pair", "user_id":11}),
            None,
        ),
        2_002,
    )
    .unwrap();
    let attempt = turns
        .as_array()
        .and_then(|turns| turns.last())
        .and_then(|turn| turn.get("currentAttemptId"))
        .and_then(Value::as_str)
        .map(|attempt_id| {
            execute(
                &mut recovered,
                &request(
                    "turn.attempt.get",
                    11,
                    json!({"attempt_id":attempt_id, "user_id":11}),
                    None,
                ),
                2_003,
            )
            .unwrap()
        })
        .unwrap_or(Value::Null);
    let changes = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":"fault-turn-pair", "user_id":11, "after":0}),
            None,
        ),
        2_004,
    )
    .unwrap();
    (turns, queue, revision, attempt, changes)
}

fn assert_turn_queue_activate_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
    let (turns, queue, revision, attempt, changes) = recovered_turn_queue_state(vfs);
    assert_eq!(turns.as_array().unwrap().len(), 2);
    match revision.as_u64().unwrap() {
        1 => {
            assert_eq!(queue.as_array().unwrap().len(), 1);
            assert!(attempt["queueBinding"].is_object());
            assert_eq!(changes["events"].as_array().unwrap().len(), 1);
        }
        2 => {
            assert_eq!(queue, json!([]));
            assert_eq!(attempt["queueBinding"], Value::Null);
            assert_eq!(changes["events"].as_array().unwrap().len(), 2);
            assert_eq!(
                changes["events"][1]["payload"]["removedQueueIds"],
                json!(["fault-turn-pair-queue"])
            );
        }
        revision => panic!("partial queue activation recovered at revision {revision}"),
    }
}

fn assert_turn_queue_cancel_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
    let (turns, queue, revision, attempt, changes) = recovered_turn_queue_state(vfs);
    match revision.as_u64().unwrap() {
        1 => {
            assert_eq!(turns.as_array().unwrap().len(), 2);
            assert_eq!(queue.as_array().unwrap().len(), 1);
            assert!(attempt["queueBinding"].is_object());
            assert_eq!(changes["events"].as_array().unwrap().len(), 1);
        }
        2 => {
            assert_eq!(turns, json!([]));
            assert_eq!(queue, json!([]));
            assert_eq!(attempt, Value::Null);
            assert_eq!(changes["events"].as_array().unwrap().len(), 2);
            assert_eq!(
                changes["events"][1]["payload"]["removedQueueIds"],
                json!(["fault-turn-pair-queue"])
            );
        }
        revision => panic!("partial queue cancellation recovered at revision {revision}"),
    }
}

fn certify_turn_queue_transition_faults(
    operation: &str,
    assert_recovered: fn(std::sync::Arc<DeterministicVfs>),
) {
    let command = turn_queue_transition_fault_request(operation);
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_turn_queue_fault_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 1_100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_recovered(baseline_vfs);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_turn_queue_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_100);
        drop(database);
        assert_recovered(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_turn_queue_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_100);
        drop(database);
        assert_recovered(vfs);
    }
}

#[test]
fn every_turn_queue_activate_commit_fault_recovers_one_atomic_prefix() {
    certify_turn_queue_transition_faults(
        "turn.queue.activate",
        assert_turn_queue_activate_recovers_atomic_prefix,
    );
}

#[test]
fn every_turn_queue_cancel_commit_fault_recovers_one_atomic_prefix() {
    certify_turn_queue_transition_faults(
        "turn.queue.cancel",
        assert_turn_queue_cancel_recovers_atomic_prefix,
    );
}

#[test]
fn passive_background_receipts_never_lease_and_do_not_block_work() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"passive-conv","user_id":11}),
            Some("passive-create"),
        ),
        1_000,
    )
    .unwrap();
    for (id, kind, priority, message) in [
        (
            "legacy-result",
            "workflow_step",
            50,
            json!({"text":"old result","_backgroundCommand":"bg_old"}),
        ),
        (
            "new-result",
            "background_receipt",
            80,
            json!({"text":"new result","_backgroundCommand":"bg_new"}),
        ),
        ("real-work", "workflow_step", 50, json!({"text":"do work"})),
    ] {
        execute(
            &mut database,
            &request(
                "queue.enqueue",
                11,
                json!({"conv_id":"passive-conv","user_id":11,
                       "queue_id":id,"kind":kind,"priority":priority,
                       "message":message,"config":{},"created_at_ms":2}),
                Some(&format!("passive-enqueue-{id}")),
            ),
            1_001,
        )
        .unwrap();
    }
    let dequeue = |command_id: &str| {
        request(
            "queue.dequeue",
            11,
            json!({"conv_id":"passive-conv","user_id":11,
                   "now_ms":3,"lease_ms":100}),
            Some(command_id),
        )
    };
    let work = execute(&mut database, &dequeue("passive-dequeue-work"), 1_002).unwrap();
    assert_eq!(work["queueId"], "real-work");
    execute(
        &mut database,
        &request(
            "queue.finalize",
            11,
            json!({"conv_id":"passive-conv","user_id":11,
                   "queue_id":"real-work"}),
            Some("passive-finish-work"),
        ),
        1_003,
    )
    .unwrap();
    assert!(
        execute(&mut database, &dequeue("passive-dequeue-empty"), 1_004)
            .unwrap()
            .is_null()
    );
    let listed = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"passive-conv","user_id":11}),
            None,
        ),
        1_005,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    let cancelled = execute(
        &mut database,
        &request(
            "turn.queue.cancel",
            11,
            json!({"conversation_id":"passive-conv","user_id":11,
                   "queue_id":"new-result"}),
            Some("passive-cancel"),
        ),
        1_006,
    )
    .unwrap();
    assert_eq!(cancelled["cancelled"], true);
    assert!(cancelled["inputTurn"].is_null());
    let remaining = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"passive-conv","user_id":11}),
            None,
        ),
        1_007,
    )
    .unwrap();
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["queueId"], "legacy-result");

    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"passive-only-conv","user_id":11}),
            Some("passive-only-create"),
        ),
        1_008,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "queue.enqueue",
            11,
            json!({"conv_id":"passive-only-conv","user_id":11,
                   "queue_id":"passive-only-result","kind":"background_receipt",
                   "priority":80,"message":{"text":"done",
                   "_backgroundCommand":"bg_only"},"config":{},
                   "created_at_ms":2}),
            Some("passive-only-enqueue"),
        ),
        1_009,
    )
    .unwrap();
    let orphaned = execute(
        &mut database,
        &request("queue.conversations.list_all", 11, json!({}), None),
        1_010,
    )
    .unwrap();
    assert!(!orphaned
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["convId"] == "passive-only-conv"));
}

#[test]
fn receipt_preview_and_pending_reads_preserve_demand_beyond_former_response_cap() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"large-receipt-conv","user_id":11}),
            Some("large-receipt-create"),
        ),
        1_000,
    )
    .unwrap();
    let output = "x".repeat(100_000);
    for index in 0..90 {
        let id = format!("large-receipt-{index}");
        execute(
            &mut database,
            &request(
                "queue.enqueue",
                11,
                json!({"conv_id":"large-receipt-conv","user_id":11,
                       "queue_id":id,"kind":"background_receipt","priority":80,
                       "message":{"text":output,"_backgroundCommand":id},
                       "config":{},"created_at_ms":index}),
                Some(&format!("large-receipt-enqueue-{index}")),
            ),
            1_001,
        )
        .unwrap();
    }
    let list = |mode: &str| {
        request(
            "queue.list",
            11,
            json!({"conv_id":"large-receipt-conv","user_id":11,"mode":mode}),
            None,
        )
    };
    let full = execute(&mut database, &list("full"), 1_002).unwrap();
    assert_eq!(full.as_array().unwrap().len(), 90);
    let preview = execute(&mut database, &list("preview"), 1_003).unwrap();
    assert_eq!(preview.as_array().unwrap().len(), 90);
    assert!(preview[0].get("payload").is_none());
    let pending = execute(&mut database, &list("background_pending"), 1_004).unwrap();
    assert_eq!(pending.as_array().unwrap().len(), 90);
    for index in 0..90 {
        assert_eq!(pending[index]["payload"]["text"], output);
        assert_eq!(full[index]["payload"]["text"], output);
        assert_eq!(pending[index]["queueId"], format!("large-receipt-{index}"));
        assert_eq!(pending[index]["queueId"], full[index]["queueId"]);
    }
}

#[test]
fn turn_event_ack_removes_exact_passive_receipt_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"receipt-event-conv","user_id":11}),
            Some("receipt-event-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({"conversation_id":"receipt-event-conv","user_id":11,
                   "command_id":"receipt-event-seed","actor":"assistant",
                   "kind":"reply","status":"completed",
                   "projection":{"content":"","thinking":"","segments":[]},
                   "settlement":{"outcome":"completed","cause":"seed",
                                 "resumeOptions":[]},
                   "turn_id":"receipt-event-turn","created_at":1_100}),
            Some("receipt-event-seed-command"),
        ),
        1_100,
    )
    .unwrap();
    let created = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({"conversation_id":"receipt-event-conv","user_id":11,
                   "turn_id":"receipt-event-turn","command_id":"receipt-attempt",
                   "operation":"regenerate","target_actor":"assistant",
                   "target_kind":"reply","expected_projection_revision":1,
                   "config":{}}),
            Some("receipt-attempt-command"),
        ),
        1_150,
    )
    .unwrap();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id,"task_id":"receipt-task","user_id":11}),
            Some("receipt-bind"),
        ),
        1_200,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "queue.enqueue",
            11,
            json!({"conv_id":"receipt-event-conv","user_id":11,
                   "queue_id":"receipt-row","kind":"background_receipt",
                   "priority":80,"message":{"text":"done",
                   "_backgroundCommand":"bg_receipt"},"config":{},
                   "created_at_ms":1_210}),
            Some("receipt-enqueue"),
        ),
        1_210,
    )
    .unwrap();
    let receipt_projection = json!({
        "content":"noted", "thinking":"", "segments":[],
        "_bgCommandInjects":[{"blockId":"injection:background-command:receipt",
            "round":1,"count":1,
            "previews":[{"queueId":"receipt-row",
                         "commandId":"bg_receipt","text":"done"}]}]
    });
    let record = |command_id: &str| {
        request(
            "turn.event.record",
            11,
            json!({"attempt_id":attempt_id,"user_id":11,
                   "task_id":"receipt-task","projection":receipt_projection.clone(),
                   "event_type":"background_command_inject",
                   "background_command_ack":{
                       "block_id":"injection:background-command:receipt",
                       "deliveries":[{"queue_id":"receipt-row",
                                      "command_id":command_id}]},
                   "now":1_300}),
            Some(&format!("receipt-record-{command_id}")),
        )
    };
    assert!(execute(&mut database, &record("wrong-command"), 1_300).is_err());
    let before = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"receipt-event-conv","user_id":11}),
            None,
        ),
        1_301,
    )
    .unwrap();
    assert_eq!(before.as_array().unwrap().len(), 1);
    let applied = execute(&mut database, &record("bg_receipt"), 1_302).unwrap();
    assert_eq!(applied["applied"], true);
    let after = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"receipt-event-conv","user_id":11}),
            None,
        ),
        1_303,
    )
    .unwrap();
    assert!(after.as_array().unwrap().is_empty());
    let events = execute(
        &mut database,
        &request(
            "turn.events.list",
            11,
            json!({"attempt_id":attempt_id,"user_id":11}),
            None,
        ),
        1_304,
    )
    .unwrap();
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .any(|event| event["payload"]["removedQueueIds"] == json!(["receipt-row"])));
}
