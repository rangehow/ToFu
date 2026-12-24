//! Domain semantic-executor tests: conversation and turn faults.

use super::*;

fn seeded_conversation_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    let create = request(
        "conversation.create",
        11,
        json!({"conv_id": "fault-update", "user_id": 11}),
        Some("fault-update-create"),
    );
    execute(&mut database, &create, 1_000).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_conversation_metadata_replay_converges(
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
        json!({"applied": true, "missing": false, "rev": 0})
    );
    let get = request(
        "conversation.get",
        11,
        json!({"conv_id": "fault-update", "user_id": 11}),
        None,
    );
    let document = execute(&mut recovered, &get, 3_001).unwrap();
    assert_eq!(document["metadata"]["title"], "after-fault");
    assert_eq!(document["metadata"]["updated_at"], 2_000);
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "conversation.activity_dates",
                11,
                json!({
                    "user_id": 11,
                    "updated_at_gte": 1_500,
                    "day_boundaries_ms": [0, 4_000]
                }),
                None,
            ),
            3_002,
        )
        .unwrap(),
        json!({"candidate_count": 1, "counts": [0]})
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_conversation_metadata_commit_fault_recovers_header_dirty_receipt_and_outbox() {
    let command = request(
        "conversation.metadata.update",
        11,
        json!({
            "conv_id": "fault-update",
            "user_id": 11,
            "updates": {"title": "after-fault", "updated_at": 2_000}
        }),
        Some("fault-metadata-update"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_conversation_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_conversation_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_conversation_metadata_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_conversation_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_conversation_metadata_replay_converges(vfs, &command);
    }
}

fn seeded_delete_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "fault-lifecycle", "user_id": 11}),
            Some("fault-lifecycle-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "fault-lifecycle",
                "user_id": 11,
                "command_id": "fault-lifecycle-append",
                "actor": "assistant",
                "projection": {"content": "z".repeat(20 * 1024)},
                "turn_id": "fault-lifecycle-turn"
            }),
            Some("fault-lifecycle-append"),
        ),
        2_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn seeded_restore_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = seeded_delete_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "conversation.delete",
            11,
            json!({"conv_id": "fault-lifecycle", "user_id": 11}),
            Some("fault-lifecycle-delete"),
        ),
        3_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_conversation_delete_replay_converges(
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
    let result = execute(&mut recovered, command, 4_000).unwrap();
    assert_eq!(result["deleted"], true);
    assert_eq!(result["recoverable"], true);
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "conversation.get",
                11,
                json!({"conv_id": "fault-lifecycle", "user_id": 11}),
                None,
            ),
            4_001,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request("conversation.count", 11, json!({"user_id": 11}), None),
            4_002,
        )
        .unwrap(),
        json!({"count": 0})
    );
    let pin_id = {
        let transaction = recovered.begin(7, 11).unwrap();
        crate::conversation_header::trash_pin_id(&transaction, "fault-lifecycle")
    };
    let mut trash = recovered
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::turn::list_values_until(
            &recovered,
            &mut trash,
            "fault-lifecycle",
            None,
            &mut || false
        )
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        3
    );
}

fn assert_conversation_restore_replay_converges(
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
        execute(&mut recovered, command, 5_000).unwrap(),
        json!({
            "restored": true,
            "conflict": false,
            "missing": false,
            "rev": 2,
            "turnCount": 1
        })
    );
    let conversation = execute(
        &mut recovered,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "fault-lifecycle", "user_id": 11}),
            None,
        ),
        5_001,
    )
    .unwrap();
    assert_eq!(conversation["metadata"]["rev"], 2);
    let turns = execute(
        &mut recovered,
        &request(
            "turn.list",
            11,
            json!({"conversation_id": "fault-lifecycle", "user_id": 11}),
            None,
        ),
        5_002,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 1);
    assert_eq!(turns[0]["currentAttemptId"], Value::Null);
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "conversation.activity_dates",
                11,
                json!({
                    "user_id": 11,
                    "updated_at_gte": 0,
                    "day_boundaries_ms": [0, 6_000]
                }),
                None,
            ),
            5_003,
        )
        .unwrap(),
        json!({"candidate_count": 1, "counts": [1]})
    );
    let pin_id = {
        let transaction = recovered.begin(7, 11).unwrap();
        crate::conversation_header::trash_pin_id(&transaction, "fault-lifecycle")
    };
    assert!(recovered
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .is_none());
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        4
    );
}

fn assert_conversation_purge_replay_converges(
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
        execute(&mut recovered, command, 5_000).unwrap(),
        json!({"purged": true})
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "conversation.restore",
                11,
                json!({"conv_id": "fault-lifecycle", "user_id": 11}),
                Some("fault-purge-restore")
            ),
            5_001,
        )
        .unwrap(),
        json!({"restored": false, "conflict": false, "missing": true})
    );
    let pin_id = {
        let transaction = recovered.begin(7, 11).unwrap();
        crate::conversation_header::trash_pin_id(&transaction, "fault-lifecycle")
    };
    assert!(recovered
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .is_none());
    let mut claims = recovered.begin_with_identity_claim_scopes(7, 11).unwrap();
    for (namespace, identity) in [
        (
            crate::generated_tofudb_ir::CONVERSATION_ID_CLAIM_NAMESPACE,
            "fault-lifecycle",
        ),
        (
            crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
            "fault-lifecycle-turn",
        ),
    ] {
        let key = EntityKey::new(7, u64::MAX, namespace, identity.as_bytes()).unwrap();
        assert!(recovered.entity_get(&mut claims, &key).unwrap().is_none());
    }
}

#[test]
fn every_conversation_delete_commit_fault_recovers_one_atomic_lifecycle_state() {
    let command = request(
        "conversation.delete",
        11,
        json!({"conv_id": "fault-lifecycle", "user_id": 11}),
        Some("fault-lifecycle-delete"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_delete_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 3_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_delete_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_conversation_delete_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_delete_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_conversation_delete_replay_converges(vfs, &command);
    }
}

#[test]
fn every_conversation_restore_commit_fault_recovers_one_inert_active_graph() {
    let command = request(
        "conversation.restore",
        11,
        json!({"conv_id": "fault-lifecycle", "user_id": 11}),
        Some("fault-lifecycle-restore"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_restore_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 4_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_restore_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_conversation_restore_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_restore_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_conversation_restore_replay_converges(vfs, &command);
    }
}

#[test]
fn every_conversation_purge_commit_fault_recovers_one_absent_identity_graph() {
    let command = request(
        "conversation.purge",
        11,
        json!({"conv_id": "fault-lifecycle", "user_id": 11}),
        Some("fault-lifecycle-purge"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_restore_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 4_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_restore_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_conversation_purge_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_restore_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_conversation_purge_replay_converges(vfs, &command);
    }
}

fn clone_fault_request() -> Request {
    request(
        "conversation.clone",
        11,
        json!({
            "conv_id": "fault-clone-source",
            "destination_conv_id": "fault-clone-destination",
            "user_id": 11,
            "title": "Fault clone"
        }),
        Some("fault-clone-command"),
    )
}

fn seeded_clone_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "fault-clone-source",
                "user_id": 11,
                "settings": {"activeTaskId": "must-not-clone"}
            }),
            Some("fault-clone-source-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "fault-clone-source",
                "user_id": 11,
                "command_id": "fault-clone-source-turn-command",
                "actor": "assistant",
                "projection": {
                    "content": "z".repeat(20 * 1024),
                    "timestamp": 200,
                    "toolRounds": [{"taskId": "fault-source-task", "status": "done"}]
                },
                "turn_id": "fault-clone-source-turn"
            }),
            Some("fault-clone-source-turn"),
        ),
        2_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "compaction_archive.create",
            11,
            json!({
                "archive_id": "fault-clone-archive",
                "conversation_id": "fault-clone-source",
                "user_id": 11,
                "messages": [{"role": "assistant", "content": "archive".repeat(10 * 1024)}],
                "summary": "fault summary",
                "task_id": "fault-source-task",
                "msgs_before": 1,
                "created_at_ms": 2_500
            }),
            Some("fault-clone-archive-create"),
        ),
        2_500,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_conversation_clone_replay_converges(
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
    assert!(execute(&mut recovered, command, 3_000).unwrap()["cloned"]
        .as_bool()
        .unwrap());
    let source = execute(
        &mut recovered,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "fault-clone-source", "user_id": 11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    let destination = execute(
        &mut recovered,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "fault-clone-destination", "user_id": 11}),
            None,
        ),
        3_002,
    )
    .unwrap();
    assert_eq!(source["messages"][0]["_turnId"], "fault-clone-source-turn");
    assert_ne!(
        destination["messages"][0]["_turnId"],
        "fault-clone-source-turn"
    );
    assert_eq!(destination["messages"][0]["content"], "z".repeat(20 * 1024));
    assert!(destination["messages"][0]["_attemptId"].is_null());
    assert_eq!(
        destination["metadata"]["settings"],
        json!({"clonedFrom": "fault-clone-source"})
    );
    let count = request("conversation.count", 11, json!({"user_id": 11}), None);
    assert_eq!(execute(&mut recovered, &count, 3_003).unwrap()["count"], 2);
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "conversation.activity_dates",
                11,
                json!({
                    "user_id": 11,
                    "updated_at_gte": 0,
                    "day_boundaries_ms": [0, 250, 4_000]
                }),
                None,
            ),
            3_004,
        )
        .unwrap(),
        json!({"candidate_count": 2, "counts": [2, 0]})
    );
    let source_archives = execute(
        &mut recovered,
        &request(
            "compaction_archive.list",
            11,
            json!({"conversation_id": "fault-clone-source", "user_id": 11}),
            None,
        ),
        3_004,
    )
    .unwrap();
    let destination_archives = execute(
        &mut recovered,
        &request(
            "compaction_archive.list",
            11,
            json!({"conversation_id": "fault-clone-destination", "user_id": 11}),
            None,
        ),
        3_005,
    )
    .unwrap();
    assert_eq!(source_archives["archives"].as_array().unwrap().len(), 1);
    assert_eq!(
        destination_archives["archives"].as_array().unwrap().len(),
        1
    );
    assert_ne!(
        source_archives["archives"][0]["id"],
        destination_archives["archives"][0]["id"]
    );
    assert_ne!(
        source_archives["archives"][0]["taskId"],
        destination_archives["archives"][0]["taskId"]
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        4
    );
}

#[test]
fn every_conversation_clone_commit_fault_recovers_one_inert_snapshot() {
    let command = clone_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_clone_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 3_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_clone_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_conversation_clone_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_clone_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_conversation_clone_replay_converges(vfs, &command);
    }
}

fn archive_fault_request() -> Request {
    request(
        "compaction_archive.create",
        11,
        json!({
            "archive_id": "fault-archive",
            "conversation_id": "fault-archive-conversation",
            "user_id": 11,
            "messages": [{"role": "assistant", "content": "blob".repeat(20 * 1024)}],
            "summary": "durable summary",
            "receipt": {"status": "completed"},
            "task_id": "fault-archive-task",
            "msgs_before": 1,
            "created_at_ms": 2_000
        }),
        Some("fault-archive-create"),
    )
}

fn seeded_archive_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "fault-archive-conversation", "user_id": 11}),
            Some("fault-archive-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_archive_create_replay_converges(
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
        json!({"created": true, "archiveId": "fault-archive"})
    );
    let loaded = execute(
        &mut recovered,
        &request(
            "compaction_archive.get",
            11,
            json!({
                "conversation_id": "fault-archive-conversation",
                "archive_id": "fault-archive",
                "user_id": 11
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(loaded["archive"]["summary"], "durable summary");
    assert_eq!(loaded["archive"]["resultStatus"], "completed");
    assert_eq!(loaded["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

fn seeded_committed_archive_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = seeded_archive_database(vfs.clone());
    execute(&mut database, &archive_fault_request(), 2_000).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn archive_summary_fault_request() -> Request {
    request(
        "compaction_archive.update_summary",
        11,
        json!({
            "archive_id": "fault-archive",
            "user_id": 11,
            "summary": "replacement summary",
            "tokens_after": 123,
            "msgs_after": 4,
            "receipt": {"status": "completed", "strategy": "fault-proof"}
        }),
        Some("fault-archive-summary-update"),
    )
}

fn assert_archive_summary_replay_converges(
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
        json!({"updated": true})
    );
    let loaded = execute(
            &mut recovered,
            &request(
                "compaction_archive.get",
                11,
                json!({"conversation_id": "fault-archive-conversation", "archive_id": "fault-archive", "user_id": 11}),
                None,
            ),
            3_001,
        ).unwrap();
    assert_eq!(loaded["archive"]["summary"], "replacement summary");
    assert_eq!(loaded["archive"]["tokensAfter"], 123);
    assert_eq!(loaded["archive"]["msgsAfter"], 4);
    assert_eq!(loaded["archive"]["resultStrategy"], "fault-proof");
    assert_eq!(loaded["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        3
    );
}

fn archive_delete_fault_request() -> Request {
    request(
        "compaction_archive.delete_conversation",
        11,
        json!({"conversation_id": "fault-archive-conversation", "user_id": 11}),
        Some("fault-archive-delete"),
    )
}

fn assert_archive_delete_replay_converges(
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
        json!({"deleted": 1})
    );
    let listed = execute(
        &mut recovered,
        &request(
            "compaction_archive.list",
            11,
            json!({"conversation_id": "fault-archive-conversation", "user_id": 11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(listed, json!({"archives": []}));
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        3
    );
}

fn exercise_archive_fault_matrix(
    command: &Request,
    assert_replay: fn(std::sync::Arc<DeterministicVfs>, &Request),
) {
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_committed_archive_database(baseline_vfs.clone());
    execute(&mut baseline, command, 3_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_committed_archive_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, command, 3_000);
        drop(database);
        assert_replay(vfs, command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_committed_archive_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, command, 3_000);
        drop(database);
        assert_replay(vfs, command);
    }
}

#[test]
fn every_compaction_archive_create_fault_recovers_one_complete_history_record() {
    let command = archive_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_archive_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_archive_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_archive_create_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_archive_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_archive_create_replay_converges(vfs, &command);
    }
}

#[test]
fn every_compaction_archive_summary_fault_recovers_old_or_new_complete_metadata() {
    let command = archive_summary_fault_request();
    exercise_archive_fault_matrix(&command, assert_archive_summary_replay_converges);
}

#[test]
fn every_compaction_archive_delete_fault_recovers_one_complete_collection_state() {
    let command = archive_delete_fault_request();
    exercise_archive_fault_matrix(&command, assert_archive_delete_replay_converges);
}

fn seeded_trash_prune_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    for (conversation_id, deleted_at_ms) in [("fault-prune-a", 2_000), ("fault-prune-b", 3_000)] {
        execute(
            &mut database,
            &request(
                "conversation.create",
                11,
                json!({"conv_id": conversation_id, "user_id": 11}),
                Some(&format!("fault-create-{conversation_id}")),
            ),
            1_000,
        )
        .unwrap();
        execute(
            &mut database,
            &request(
                "conversation.delete",
                11,
                json!({"conv_id": conversation_id, "user_id": 11}),
                Some(&format!("fault-delete-{conversation_id}")),
            ),
            deleted_at_ms,
        )
        .unwrap();
    }
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_trash_prune_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 5_000).unwrap();
    execute(&mut recovered, command, 5_001).unwrap();
    for conversation_id in ["fault-prune-a", "fault-prune-b"] {
        assert_eq!(
            execute(
                &mut recovered,
                &request(
                    "conversation.restore",
                    11,
                    json!({"conv_id": conversation_id, "user_id": 11}),
                    Some(&format!("fault-restore-{conversation_id}"))
                ),
                5_002,
            )
            .unwrap(),
            json!({"restored": false, "conflict": false, "missing": true})
        );
    }
}

#[test]
fn every_trash_prune_commit_fault_converges_without_a_partial_conversation_purge() {
    let command = request(
        "conversation.trash.prune",
        11,
        json!({"deleted_before_ms": 4_000, "max_conversations": 1}),
        Some("fault-trash-prune"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_trash_prune_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 4_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_trash_prune_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_trash_prune_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_trash_prune_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_trash_prune_replay_converges(vfs, &command);
    }
}

fn assert_settled_turn_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replay["turn"]["turnId"], "fault-turn");
    assert_eq!(replay["turn"]["ordinal"], 0);
    assert_eq!(replay["conversationRevision"], 1);
    assert_eq!(
        replay["turn"]["projection"]["content"]
            .as_str()
            .unwrap()
            .len(),
        20_000
    );
    let turns = request(
        "turn.list",
        11,
        json!({"conversation_id": "fault-turn-conversation", "user_id": 11}),
        None,
    );
    let rows = execute(&mut recovered, &turns, 3_001).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0], replay["turn"]);
    let delta = request(
        "turn.list_delta",
        11,
        json!({
            "conversation_id": "fault-turn-conversation",
            "user_id": 11,
            "since_ms": 0
        }),
        None,
    );
    let delta = execute(&mut recovered, &delta, 3_001).unwrap();
    assert_eq!(delta["turns"], json!([replay["turn"]]));
    assert_eq!(delta["deletedTurnIds"], json!([]));
    let conversation = request(
        "conversation.get",
        11,
        json!({"conv_id": "fault-turn-conversation", "user_id": 11}),
        None,
    );
    let document = execute(&mut recovered, &conversation, 3_002).unwrap();
    assert_eq!(document["metadata"]["msg_count"], 1);
    assert_eq!(document["metadata"]["rev"], 1);
    assert_eq!(document["messages"][0]["_turnId"], "fault-turn");
    let activity = execute(
        &mut recovered,
        &request(
            "conversation.activity_dates",
            11,
            json!({
                "user_id": 11,
                "updated_at_gte": 0,
                "day_boundaries_ms": [0, 4_000]
            }),
            None,
        ),
        3_003,
    )
    .unwrap();
    assert_eq!(activity, json!({"candidate_count": 1, "counts": [1]}));
    let mut claim_scope = recovered.begin_with_identity_claim_scopes(7, 12).unwrap();
    let turn_claim = EntityKey::new(
        7,
        u64::MAX,
        crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
        b"fault-turn",
    )
    .unwrap();
    assert_eq!(
        recovered.entity_get(&mut claim_scope, &turn_claim).unwrap(),
        Some(11_u64.to_be_bytes().to_vec())
    );
    let attempt_id = replay["attempt"]["attemptId"].as_str().unwrap();
    let attempt_claim = EntityKey::new(
        7,
        u64::MAX,
        crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE,
        attempt_id.as_bytes(),
    )
    .unwrap();
    assert_eq!(
        recovered
            .entity_get(&mut claim_scope, &attempt_claim)
            .unwrap(),
        Some(crate::turn::encode_attempt_locator(11, "fault-turn-conversation").unwrap())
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
fn every_settled_turn_commit_fault_recovers_one_complete_transcript_prefix() {
    let command = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "fault-turn-conversation",
            "user_id": 11,
            "command_id": "fault-turn-ingest",
            "actor": "assistant",
            "projection": {"content": "x".repeat(20_000)},
            "turn_id": "fault-turn",
            "conversation_defaults": {
                "allowCreate": true,
                "title": "Fault Turn",
                "settings": {"model": "fault-model"}
            }
        }),
        Some("fault-turn-receipt"),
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
        assert_settled_turn_replay_converges(vfs, &command);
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
        assert_settled_turn_replay_converges(vfs, &command);
    }
}

fn seeded_turn_delete_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    let append = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "fault-delete-conversation",
            "user_id": 11,
            "command_id": "fault-delete-append",
            "actor": "human",
            "projection": {"content": "delete me"},
            "turn_id": "fault-delete-turn",
            "conversation_defaults": {
                "allowCreate": true,
                "title": "Fault Delete",
                "settings": {}
            }
        }),
        Some("fault-delete-append"),
    );
    execute(&mut database, &append, 1_000).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_turn_delete_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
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
                "conversation_id": "fault-delete-conversation",
                "user_id": 11,
                "turn_id": "fault-delete-turn"
            }),
            None,
        ),
        3_000,
    )
    .unwrap();
    let conversation = execute(
        &mut recovered,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "fault-delete-conversation", "user_id": 11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    let delta = execute(
        &mut recovered,
        &request(
            "turn.list_delta",
            11,
            json!({
                "conversation_id": "fault-delete-conversation",
                "user_id": 11,
                "since_ms": 0
            }),
            None,
        ),
        3_002,
    )
    .unwrap();
    let snapshot = execute(
        &mut recovered,
        &request(
            "turn.sync.snapshot",
            11,
            json!({
                "conversation_id": "fault-delete-conversation",
                "user_id": 11,
                "turn_limit": 1
            }),
            None,
        ),
        3_003,
    )
    .unwrap();
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    let activity = execute(
        &mut recovered,
        &request(
            "conversation.activity_dates",
            11,
            json!({
                "user_id": 11,
                "updated_at_gte": 0,
                "day_boundaries_ms": [0, 4_000]
            }),
            None,
        ),
        3_004,
    )
    .unwrap();
    if turn.is_null() {
        assert_eq!(conversation["metadata"]["rev"], 2);
        assert_eq!(conversation["metadata"]["msg_count"], 0);
        assert_eq!(conversation["messages"], json!([]));
        assert_eq!(delta["turns"], json!([]));
        assert_eq!(delta["deletedTurnIds"], json!(["fault-delete-turn"]));
        assert_eq!(snapshot["syncSequence"], 2);
        assert_eq!(snapshot["turnWindow"]["totalTurns"], 0);
        assert_eq!(outbox_sequence, 2);
        assert_eq!(activity, json!({"candidate_count": 1, "counts": [0]}));
    } else {
        assert_eq!(turn["turnId"], "fault-delete-turn");
        assert_eq!(conversation["metadata"]["rev"], 1);
        assert_eq!(conversation["metadata"]["msg_count"], 1);
        assert_eq!(conversation["messages"].as_array().unwrap().len(), 1);
        assert_eq!(delta["turns"].as_array().unwrap().len(), 1);
        assert_eq!(delta["deletedTurnIds"], json!([]));
        assert_eq!(snapshot["syncSequence"], 1);
        assert_eq!(snapshot["turnWindow"]["totalTurns"], 1);
        assert_eq!(outbox_sequence, 1);
        assert_eq!(activity, json!({"candidate_count": 1, "counts": [1]}));
    }
}

#[test]
fn every_turn_delete_commit_fault_recovers_one_complete_state_prefix() {
    let delete = request(
        "turn.delete",
        11,
        json!({
            "conversation_id": "fault-delete-conversation",
            "user_id": 11,
            "turn_ids": ["fault-delete-turn"]
        }),
        Some("fault-delete-command"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_turn_delete_database(baseline_vfs.clone());
    execute(&mut baseline, &delete, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_turn_delete_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &delete, 2_000);
        drop(database);
        assert_turn_delete_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_turn_delete_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &delete, 2_000);
        drop(database);
        assert_turn_delete_recovers_atomic_prefix(vfs);
    }
}
