//! Domain semantic-executor tests: tenants billing and queues.

use super::*;

fn seeded_guarded_task_result_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs);
    let create = request(
        "conversation.create",
        11,
        json!({
            "conv_id": "guarded-fault-conversation",
            "user_id": 11,
            "title": "Guarded",
            "settings": {"unrelated": "preserved"},
            "created_at": 500,
            "updated_at": 500,
        }),
        Some("seed-guarded-conversation"),
    );
    execute(&mut database, &create, 500).unwrap();
    database
}

fn guarded_task_result_command() -> Request {
    request(
        "task_results.checkpoint",
        11,
        json!({
            "key": "guarded-fault-task",
            "value": {
                "user_id": 11,
                "task_id": "guarded-fault-task",
                "conv_id": "guarded-fault-conversation",
                "status": "running",
                "cache_prefix_hwm": 19,
                "last_turn_cache_read": 3_400,
                "content": "x".repeat(20_000),
            },
            "expected_version": 0,
            "guard_contract": TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
            "require_parent": true,
            "cache_settings_contract": TASK_RESULT_CACHE_SETTINGS_CONTRACT,
        }),
        Some("faulted-guarded-task-result"),
    )
}

fn assert_guarded_task_result_replay_converges(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let result = execute(&mut recovered, &guarded_task_result_command(), 3_000).unwrap();
    assert_eq!(result["owned"], true);
    assert_eq!(result["version"], 1);
    assert_eq!(result["cache_settings_committed"], true);
    assert_eq!(result["cache_prefix_hwm"], 19);
    assert_eq!(result["last_turn_cache_read"], 3_400);
    let get = request(
        "conversation.get",
        11,
        json!({
            "conv_id": "guarded-fault-conversation",
            "user_id": 11,
            "derive_messages": false,
        }),
        None,
    );
    let parent = execute(&mut recovered, &get, 3_001).unwrap();
    assert_eq!(parent["metadata"]["settings"]["cachePrefixHWM"], 19);
    assert_eq!(parent["metadata"]["settings"]["lastTurnCacheRead"], 3_400);
    assert_eq!(parent["metadata"]["settings"]["unrelated"], "preserved");
}

fn cache_baseline_checkpoint(task_id: &str, value: Value) -> Request {
    let mut document = json!({
        "user_id": 11,
        "task_id": task_id,
        "conv_id": "guarded-fault-conversation",
        "status": "done",
    });
    document
        .as_object_mut()
        .unwrap()
        .extend(value.as_object().unwrap().clone());
    let contract = document
        .get("last_turn_cache_read")
        .map(|_| TASK_RESULT_CACHE_SETTINGS_CONTRACT);
    request(
        "task_results.checkpoint",
        11,
        json!({
            "key": task_id,
            "value": document,
            "expected_version": 0,
            "guard_contract": TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
            "require_parent": true,
            "cache_settings_contract": contract,
        }),
        Some(task_id),
    )
}

#[test]
fn cache_baseline_follows_every_written_last_read() {
    let mut database = seeded_guarded_task_result_database(prepared_vfs());
    let baseline = json!({"v": 1, "model": "m", "region": {"tools": "0123456789abcdef"}});
    let first = cache_baseline_checkpoint(
        "baseline-first",
        json!({"last_turn_cache_read": 270_000, "cache_baseline": baseline}),
    );
    let result = execute(&mut database, &first, 2_000).unwrap();
    assert_eq!(result["cache_baseline"], baseline);
    let get = request(
        "conversation.get",
        11,
        json!({"conv_id": "guarded-fault-conversation", "user_id": 11,
                   "derive_messages": false}),
        None,
    );
    let parent = execute(&mut database, &get, 2_001).unwrap();
    assert_eq!(parent["metadata"]["settings"]["cacheBaseline"], baseline);

    let without = cache_baseline_checkpoint("baseline-second", json!({"last_turn_cache_read": 0}));
    let result = execute(&mut database, &without, 2_002).unwrap();
    assert!(result.get("cache_baseline").is_none());
    let parent = execute(&mut database, &get, 2_003).unwrap();
    assert!(parent["metadata"]["settings"]
        .get("cacheBaseline")
        .is_none());
    assert_eq!(parent["metadata"]["settings"]["lastTurnCacheRead"], 0);

    let alone = cache_baseline_checkpoint("baseline-alone", json!({"cache_baseline": {"v": 1}}));
    assert!(execute(&mut database, &alone, 2_004).is_err());
    let oversized = cache_baseline_checkpoint(
        "baseline-oversized",
        json!({"last_turn_cache_read": 1,
                   "cache_baseline": {"pad": "x".repeat(MAX_TASK_RESULT_CACHE_BASELINE_BYTES)}}),
    );
    assert!(execute(&mut database, &oversized, 2_005).is_err());
}

#[test]
fn every_guarded_task_result_fault_keeps_parent_facts_and_checkpoint_atomic() {
    let command = guarded_task_result_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_guarded_task_result_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_guarded_task_result_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_guarded_task_result_replay_converges(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_guarded_task_result_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_guarded_task_result_replay_converges(vfs);
    }
}

fn seeded_task_result_abort_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs);
    let checkpoint = request(
        "task_results.checkpoint",
        11,
        json!({
            "key": "fault-task-abort",
            "value": {
                "user_id": 11,
                "task_id": "fault-task-abort",
                "conv_id": "fault-conversation",
                "status": "running",
                "content": "x".repeat(20_000),
            },
            "expected_version": 0,
        }),
        Some("seed-task-result-abort"),
    );
    execute(&mut database, &checkpoint, 1_000).unwrap();
    database
}

fn assert_task_result_abort_replay_converges(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let requested = request(
        "task_results.abort_requested",
        11,
        json!({"task_id": "fault-task-abort", "user_id": 11}),
        None,
    );
    let before = execute(&mut recovered, &requested, 3_000).unwrap()["requested"]
        .as_bool()
        .unwrap();
    let abort = request(
        "task_results.abort",
        11,
        json!({"task_id": "fault-task-abort", "user_id": 11, "source": "fault"}),
        Some("fault-task-result-abort"),
    );
    let replay = execute(&mut recovered, &abort, 3_001).unwrap();
    assert_eq!(replay["signaled"], true);
    assert_eq!(replay["changed"], !before);
    assert_eq!(
        execute(&mut recovered, &requested, 3_002).unwrap()["requested"],
        true
    );
    let summary = request(
        "task_results.summary_list",
        11,
        json!({"user_id": 11, "conv_id": "fault-conversation"}),
        None,
    );
    let listed = execute(&mut recovered, &summary, 3_003).unwrap();
    assert_eq!(listed["records"][0]["version"], 2);
}

#[test]
fn every_task_result_abort_fault_recovers_header_and_summary_together() {
    let command = request(
        "task_results.abort",
        11,
        json!({"task_id": "fault-task-abort", "user_id": 11, "source": "fault"}),
        Some("fault-task-result-abort"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_task_result_abort_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_task_result_abort_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_task_result_abort_replay_converges(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_task_result_abort_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_task_result_abort_replay_converges(vfs);
    }
}

fn assert_task_result_recovery_replay_converges(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let recover = request(
        "task_results.recover_running",
        11,
        json!({"interrupted_reason": "server_restart", "max_rows": 32,
                   "scan_limit": 10_000}),
        Some("fault-task-result-recover"),
    );
    execute(&mut recovered, &recover, 3_000).unwrap();
    let replay = request(
        "task_results.replay_get",
        11,
        json!({"key": "fault-task-abort", "user_id": 11}),
        None,
    );
    let value = execute(&mut recovered, &replay, 3_001).unwrap();
    assert_eq!(value["status"], "interrupted");
    assert_eq!(value["version"], 2);
    let second = execute(&mut recovered, &recover, 3_002).unwrap();
    assert_eq!(second["recovered"], json!([]));
}

#[test]
fn every_task_result_recovery_fault_recovers_header_summary_and_live_index_together() {
    let command = request(
        "task_results.recover_running",
        11,
        json!({"interrupted_reason": "server_restart", "max_rows": 32,
                   "scan_limit": 10_000}),
        Some("fault-task-result-recover"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_task_result_abort_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_task_result_abort_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_task_result_recovery_replay_converges(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_task_result_abort_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_task_result_recovery_replay_converges(vfs);
    }
}

fn assert_indexed_event_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert!(replay["inserted"] == true || replay["inserted"] == false);
    let bounds = request("event.bounds", 11, json!({"task_id": "fault-event"}), None);
    assert_eq!(
        execute(&mut recovered, &bounds, 3_001).unwrap(),
        json!({"retained_count": 1, "base_cursor": 19, "next_cursor": 20})
    );
    let list = request(
        "event.list",
        11,
        json!({"task_id": "fault-event", "types": ["delta"]}),
        None,
    );
    let rows = execute(&mut recovered, &list, 3_002).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["sequence"], 19);
    assert_eq!(
        rows[0]["event"],
        json!({"type": "delta", "text": "durable",
                "v": crate::generated_tofudb_ir::EVENT_FORMAT_VERSION})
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
fn every_indexed_event_commit_fault_recovers_one_atomic_natural_key() {
    let command = request(
        "event.append",
        11,
        json!({"task_id": "fault-event", "sequence": 19, "event": {"type": "delta", "text": "durable"}}),
        Some("faulted-indexed-event"),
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
        assert_indexed_event_replay_converges(vfs, &command);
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
        assert_indexed_event_replay_converges(vfs, &command);
    }
}

fn seeded_retention_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    for (sequence, event, timestamp) in [
        (10, json!({"type": "delta", "text": "expired"}), 1_000),
        (
            20,
            json!({"type": "messages_snapshot", "kind": "request"}),
            1_000,
        ),
        (30, json!({"type": "delta", "text": "retained"}), 2_000),
    ] {
        let append = request(
            "event.append",
            11,
            json!({"task_id": "fault-prune", "sequence": sequence, "event": event}),
            Some(&format!("fault-prune-seed-{sequence}")),
        );
        execute(&mut database, &append, timestamp).unwrap();
    }
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_event_prune_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert!(replay["deleted"] == 0 || replay["deleted"] == 1);
    let bounds = request("event.bounds", 11, json!({"task_id": "fault-prune"}), None);
    assert_eq!(
        execute(&mut recovered, &bounds, 3_001).unwrap(),
        json!({"retained_count": 2, "base_cursor": 20, "next_cursor": 31})
    );
    let physical = crate::stream::StreamKey::new(7, 11, "task_event", b"fault-prune").unwrap();
    assert_eq!(
        recovered
            .stream_read(7, 11, &physical, 1, 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        recovered
            .stream_read(7, 11, &physical, 2, 1)
            .unwrap()
            .events[0]
            .sequence,
        2
    );
    let deltas = request(
        "event.list",
        11,
        json!({"task_id": "fault-prune", "types": ["delta"]}),
        None,
    );
    let rows = execute(&mut recovered, &deltas, 3_002).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["sequence"], 30);
    let summary = request(
        "event.inspector_summary",
        11,
        json!({"task_ids": ["fault-prune"]}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &summary, 3_003).unwrap()["records"][0]["request_count"],
        1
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
fn every_event_prune_commit_fault_recovers_all_indexes_atomically() {
    let command = request(
        "event.prune",
        11,
        json!({
            "created_before_ms": 1_500,
            "retention_class": "streaming",
            "limit": 100
        }),
        Some("faulted-event-prune"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_retention_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_500).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_retention_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_500);
        drop(database);
        assert_event_prune_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_retention_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_500);
        drop(database);
        assert_event_prune_replay_converges(vfs, &command);
    }
}

fn assert_event_batch_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, command, 3_000).unwrap();
    assert!(replay["inserted"] == 0 || replay["inserted"] == 3);
    assert!(replay["deduplicated"] == 0 || replay["deduplicated"] == 3);
    assert_ne!(replay["inserted"], replay["deduplicated"]);
    for (task_id, count, base, next) in [("fault-batch-a", 2, 4, 10), ("fault-batch-b", 1, 7, 8)] {
        let bounds = request("event.bounds", 11, json!({"task_id": task_id}), None);
        assert_eq!(
            execute(&mut recovered, &bounds, 3_001).unwrap(),
            json!({"retained_count": count, "base_cursor": base, "next_cursor": next})
        );
    }
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_event_batch_commit_fault_recovers_all_streams_atomically() {
    let command = request(
        "event.append_batch",
        11,
        json!({"events": [
            {"task_id": "fault-batch-a", "sequence": 4, "event": {"value": "first"}},
            {"task_id": "fault-batch-b", "sequence": 7, "event": {"value": "second"}},
            {"task_id": "fault-batch-a", "sequence": 9, "event": {"value": "third"}}
        ]}),
        Some("faulted-event-batch"),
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
        assert_event_batch_replay_converges(vfs, &command);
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
        assert_event_batch_replay_converges(vfs, &command);
    }
}

fn tenant_user_fault_command() -> Request {
    request(
        "tenant.user.create",
        1,
        json!({
            "user_id": "fault-account", "email": "FAULT@EXAMPLE.COM",
            "password_hash": "sealed", "display_name": "Fault", "role": "admin",
            "created_at": 100, "metadata": {"payload": "x".repeat(20_000)},
        }),
        Some("fault-tenant-user-create"),
    )
}

fn assert_tenant_user_create_recovers_atomic_prefix(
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
    assert_eq!(replayed["id"], "fault-account");
    assert_eq!(replayed["owner_user_id"], 2);
    assert!(replayed.get("password_hash").is_none());
    let authentication = request(
        "tenant.user.authentication",
        1,
        json!({"email": "fault@example.com"}),
        None,
    );
    let authenticated = execute(&mut recovered, &authentication, 3_001).unwrap();
    assert_eq!(authenticated["password_hash"], "sealed");
    assert_eq!(authenticated["user"], replayed);
}

#[test]
fn every_tenant_user_create_fault_recovers_profile_indexes_sequence_and_receipt_atomically() {
    let command = tenant_user_fault_command();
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
        assert_tenant_user_create_recovers_atomic_prefix(vfs, &command);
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
        assert_tenant_user_create_recovers_atomic_prefix(vfs, &command);
    }
}

fn credential_create_command(credential_id: &str, expires_at: Value) -> Request {
    let digest = blake3::hash(credential_id.as_bytes());
    let secret_hash: String = digest
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut payload = json!({
        "credential_id": credential_id, "owner_user_id": 11,
        "tenant_id": "personal", "account_user_id": "",
        "name": "Expiry credential", "prefix": "tf_exp_",
        "secret_hash": secret_hash, "scopes": ["read"],
        "rate_limit_rpm": 60, "rate_limit_tpd": 1000,
        "created_at": 100, "metadata": {},
    });
    payload
        .as_object_mut()
        .unwrap()
        .insert("expires_at".to_owned(), expires_at);
    request("credential.create", 11, payload, Some(credential_id))
}

#[test]
fn credential_create_treats_explicit_null_expires_at_as_absent() {
    let mut database = simulated_database(prepared_vfs());
    // Explicit JSON null must behave identically to omitting expires_at.
    let null_create = credential_create_command("cred-null", Value::Null);
    let null_result = execute(&mut database, &null_create, 1_000).unwrap();
    assert_eq!(null_result["id"], "cred-null");
    assert!(null_result.get("expires_at").is_none() || null_result["expires_at"].is_null());
    // A valid numeric expiry is accepted.
    let numeric_create = credential_create_command("cred-numeric", json!(4_000));
    let numeric_result = execute(&mut database, &numeric_create, 1_001).unwrap();
    assert_eq!(numeric_result["expires_at"], json!(4_000.0));
    // A wrong-typed expiry is still rejected.
    let bad_create = credential_create_command("cred-bad", json!("abc"));
    assert!(matches!(
        execute(&mut database, &bad_create, 1_002),
        Err(SemanticExecutionError::InvalidPayloadFence(_))
    ));
}

#[test]
fn credential_operations_bind_boundary_owner_to_admitted_request() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let seed = request(
        "credential.create",
        12,
        json!({
            "credential_id": "owner-12-credential", "owner_user_id": 12,
            "tenant_id": "personal", "account_user_id": "",
            "name": "Owner twelve", "prefix": "tf_twelve_",
            "secret_hash": "a".repeat(64), "scopes": ["read"],
            "rate_limit_rpm": 60, "rate_limit_tpd": 1000,
            "created_at": 100, "metadata": {},
        }),
        Some("owner-12-create"),
    );
    let seeded = execute(&mut database, &seed, 1_000).unwrap();
    assert_eq!(seeded["id"], "owner-12-credential");
    assert_eq!(seeded["owner_user_id"], 12);
    let list_owner12 = |database: &mut AuthorityDatabase, now| {
        execute(
            database,
            &request(
                "credential.list",
                12,
                json!({"owner_user_id": 12, "tenant_id": "personal"}),
                None,
            ),
            now,
        )
        .unwrap()
    };
    let before = list_owner12(&mut database, 1_001);
    assert_eq!(before, json!([seeded]));

    let attacks: Vec<(&str, Value, Option<&str>)> = vec![
        (
            "credential.list",
            json!({"owner_user_id": 12, "tenant_id": "personal"}),
            None,
        ),
        (
            "credential.exists",
            json!({"owner_user_id": 12, "tenant_id": "personal"}),
            None,
        ),
        (
            "credential.get",
            json!({
                "credential_id": "owner-12-credential", "owner_user_id": 12,
                "tenant_id": "personal",
            }),
            None,
        ),
        (
            "credential.create",
            json!({
                "credential_id": "hijacked-credential", "owner_user_id": 12,
                "tenant_id": "personal", "account_user_id": "",
                "name": "Hijacked", "prefix": "tf_hijack_",
                "secret_hash": "d".repeat(64), "scopes": ["read"],
                "rate_limit_rpm": 60, "rate_limit_tpd": 1000,
                "created_at": 200, "metadata": {},
            }),
            Some("owner-11-hijack-create"),
        ),
        (
            "credential.update",
            json!({
                "credential_id": "owner-12-credential", "owner_user_id": 12,
                "tenant_id": "personal", "updates": {"name": "Hijacked"},
            }),
            Some("owner-11-hijack-update"),
        ),
        (
            "credential.touch",
            json!({
                "credential_id": "owner-12-credential", "owner_user_id": 12,
                "tenant_id": "personal", "used_at": 150, "touch_if_before": 100,
            }),
            Some("owner-11-hijack-touch"),
        ),
        (
            "credential.revoke",
            json!({
                "credential_id": "owner-12-credential", "owner_user_id": 12,
                "tenant_id": "personal", "revoked_at": 200,
            }),
            Some("owner-11-hijack-revoke"),
        ),
    ];
    for (operation, payload, command_id) in attacks {
        let error = execute(
            &mut database,
            &request(operation, 11, payload, command_id),
            1_100,
        )
        .expect_err(operation);
        assert!(
            matches!(error, SemanticExecutionError::AuthorityScopeMismatch),
            "{operation}: unexpected error {error:?}"
        );
    }
    assert_eq!(list_owner12(&mut database, 1_200), before);
    let read_owner12 = execute(
        &mut database,
        &request(
            "credential.get",
            12,
            json!({
                "credential_id": "owner-12-credential", "owner_user_id": 12,
                "tenant_id": "personal",
            }),
            None,
        ),
        1_201,
    )
    .unwrap();
    assert_eq!(read_owner12, seeded);
    let missing = execute(
        &mut database,
        &request(
            "credential.get",
            12,
            json!({
                "credential_id": "hijacked-credential", "owner_user_id": 12,
                "tenant_id": "personal",
            }),
            None,
        ),
        1_202,
    )
    .unwrap();
    assert!(missing.is_null());

    // Owner 11's own credential operations keep working on its own boundary.
    let created_owner11 = execute(
        &mut database,
        &request(
            "credential.create",
            11,
            json!({
                "credential_id": "owner-11-credential", "owner_user_id": 11,
                "tenant_id": "personal", "account_user_id": "",
                "name": "Owner eleven", "prefix": "tf_eleven_",
                "secret_hash": "c".repeat(64), "scopes": ["read"],
                "rate_limit_rpm": 60, "rate_limit_tpd": 1000,
                "created_at": 300, "metadata": {},
            }),
            Some("owner-11-create"),
        ),
        1_300,
    )
    .unwrap();
    assert_eq!(created_owner11["owner_user_id"], 11);
    let listed_owner11 = execute(
        &mut database,
        &request(
            "credential.list",
            11,
            json!({"owner_user_id": 11, "tenant_id": "personal"}),
            None,
        ),
        1_301,
    )
    .unwrap();
    assert_eq!(listed_owner11, json!([created_owner11]));
    let updated_owner11 = execute(
        &mut database,
        &request(
            "credential.update",
            11,
            json!({
                "credential_id": "owner-11-credential", "owner_user_id": 11,
                "tenant_id": "personal", "updates": {"name": "Renamed eleven"},
            }),
            Some("owner-11-update"),
        ),
        1_302,
    )
    .unwrap();
    assert_eq!(updated_owner11["name"], "Renamed eleven");
    let touched_owner11 = execute(
        &mut database,
        &request(
            "credential.touch",
            11,
            json!({
                "credential_id": "owner-11-credential", "owner_user_id": 11,
                "tenant_id": "personal", "used_at": 150, "touch_if_before": 100,
            }),
            Some("owner-11-touch"),
        ),
        1_303,
    )
    .unwrap();
    assert_eq!(touched_owner11, json!({"touched": true}));
    let revoked_owner11 = execute(
        &mut database,
        &request(
            "credential.revoke",
            11,
            json!({
                "credential_id": "owner-11-credential", "owner_user_id": 11,
                "tenant_id": "personal", "revoked_at": 200,
            }),
            Some("owner-11-revoke"),
        ),
        1_304,
    )
    .unwrap();
    assert_eq!(revoked_owner11["revoked"], true);
}

#[test]
fn credential_admin_user_key_mint_requires_active_admin_and_target_owner_match() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let owner_a = execute(
        &mut database,
        &request(
            "tenant.user.create",
            2,
            json!({
                "user_id": "acct-admin", "email": "admin@example.test",
                "password_hash": "", "display_name": "Admin", "role": "admin", "created_at": 100,
            }),
            Some("create-acct-admin"),
        ),
        1_000,
    )
    .unwrap();
    let owner_b = execute(
        &mut database,
        &request(
            "tenant.user.create",
            2,
            json!({
                "user_id": "acct-neighbor", "email": "neighbor@example.test",
                "password_hash": "", "display_name": "Neighbor", "role": "user", "created_at": 100,
            }),
            Some("create-acct-neighbor"),
        ),
        1_001,
    )
    .unwrap();
    assert_eq!(owner_a["owner_user_id"], 2);
    assert_eq!(owner_b["owner_user_id"], 3);

    for (cred_id, secret_char, scope) in [
        ("k-admin", "1", "admin"),
        ("k-member", "2", "conversations"),
    ] {
        execute(
            &mut database,
            &request(
                "credential.create",
                2,
                json!({
                    "credential_id": cred_id, "owner_user_id": 2, "tenant_id": "",
                    "account_user_id": "acct-admin", "name": cred_id, "prefix": "tofu_live_",
                    "secret_hash": secret_char.repeat(64), "scopes": [scope],
                    "rate_limit_rpm": 60, "rate_limit_tpd": 0, "created_at": 100.0,
                }),
                Some(cred_id),
            ),
            1_010,
        )
        .unwrap();
    }

    let mint_payload = |actor_cred: &str, requester: u64, target: u64, cred_id: &str, ch: &str| {
        json!({
            "user_id": requester,
            "owner_user_id": target,
            "actor": {
                "kind": "credential",
                "owner_user_id": requester,
                "credential_id": actor_cred,
                "tenant_id": "",
            },
            "credential": {
                "account_user_id": "acct-neighbor",
                "credential_id": cred_id,
                "name": "Minted neighbor key",
                "prefix": "tofu_live_",
                "secret_hash": ch.repeat(64),
                "scopes": ["conversations"],
                "rate_limit_rpm": 60,
                "rate_limit_tpd": 0,
                "created_at": 100.0,
            },
        })
    };

    // Non-admin actor is rejected.
    assert!(matches!(
        execute(
            &mut database,
            &request(
                "credential.create",
                2,
                mint_payload("k-member", 2, 3, "k-denied-member", "3"),
                Some("mint-denied-member"),
            ),
            1_020,
        ),
        Err(SemanticExecutionError::AuthorityScopeMismatch)
    ));
    // Wrong target owner is rejected.
    assert!(matches!(
        execute(
            &mut database,
            &request(
                "credential.create",
                2,
                mint_payload("k-admin", 2, 2, "k-denied-target", "4"),
                Some("mint-denied-target"),
            ),
            1_021,
        ),
        Err(SemanticExecutionError::AuthorityScopeMismatch)
    ));
    // Wrong requester owner is rejected.
    assert!(matches!(
        execute(
            &mut database,
            &request(
                "credential.create",
                2,
                mint_payload("k-admin", 3, 3, "k-denied-requester", "5"),
                Some("mint-denied-requester"),
            ),
            1_022,
        ),
        Err(SemanticExecutionError::AuthorityScopeMismatch)
    ));
    // Active admin minting for target owner succeeds and populates metadata.
    let minted = execute(
        &mut database,
        &request(
            "credential.create",
            2,
            mint_payload("k-admin", 2, 3, "k-neighbor-minted", "6"),
            Some("mint-ok"),
        ),
        1_030,
    )
    .unwrap();
    assert_eq!(minted["id"], "k-neighbor-minted");
    assert_eq!(minted["owner_user_id"], 3);
    assert_eq!(minted["account_user_id"], "acct-neighbor");
    assert_eq!(minted["metadata"]["origin"], "admin_mint");
    assert_eq!(minted["metadata"]["email"], "neighbor@example.test");
}

fn credential_fault_command() -> Request {
    request(
        "credential.create",
        11,
        json!({
            "credential_id": "fault-credential", "owner_user_id": 11,
            "tenant_id": "personal", "account_user_id": "",
            "name": "Fault credential", "prefix": "tf_fault_",
            "secret_hash": "b".repeat(64), "scopes": ["read", "write"],
            "rate_limit_rpm": 60, "rate_limit_tpd": 1000,
            "created_at": 100, "metadata": {"payload": "x".repeat(20_000)},
        }),
        Some("fault-credential-create"),
    )
}

fn assert_credential_create_recovers_atomic_prefix(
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
    assert_eq!(replayed["id"], "fault-credential");
    assert!(replayed.get("secret_hash").is_none());
    let validated = request(
        "credential.validate",
        11,
        json!({"secret_hash": "b".repeat(64), "now": 200}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &validated, 3_001).unwrap(),
        replayed
    );
    let listed = request(
        "credential.list",
        11,
        json!({"owner_user_id": 11, "tenant_id": "personal"}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &listed, 3_002).unwrap(),
        json!([replayed])
    );
}

#[test]
fn every_credential_create_fault_recovers_profile_indexes_count_and_receipt_atomically() {
    let command = credential_fault_command();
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
        assert_credential_create_recovers_atomic_prefix(vfs, &command);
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
        assert_credential_create_recovers_atomic_prefix(vfs, &command);
    }
}

fn billing_fault_command() -> Request {
    request(
        "billing.wallet.apply",
        11,
        json!({
            "user_id":"fault-billing", "amount_micro":10000,
            "kind":"topup", "ref_type":"payment", "ref_id":"fault-payment",
            "note":"durable credit", "ledger_id":"fault-ledger",
            "occurred_at":100, "allow_negative":false,
        }),
        Some("fault-billing-wallet-apply"),
    )
}

fn assert_billing_apply_recovers_atomic_prefix(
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
    assert_eq!(replay["wallet"]["balance_micro"], 10_000);
    let wallet = request(
        "billing.wallet.get",
        11,
        json!({"user_id":"fault-billing"}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &wallet, 3_001).unwrap()["balance_micro"],
        10_000
    );
    let recompute = request(
        "billing.ledger.recompute",
        11,
        json!({"user_id":"fault-billing"}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &recompute, 3_002).unwrap(),
        json!({"balance_micro":10000})
    );
    let list = request(
        "billing.ledger.list",
        11,
        json!({"user_id":"fault-billing","limit":10,"offset":0,"kinds":[]}),
        None,
    );
    let rows = execute(&mut recovered, &list, 3_003).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["id"], "fault-ledger");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_billing_wallet_apply_fault_recovers_one_complete_money_prefix() {
    let command = billing_fault_command();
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
        assert_billing_apply_recovers_atomic_prefix(vfs, &command);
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
        assert_billing_apply_recovers_atomic_prefix(vfs, &command);
    }
}

fn billing_payment_record_command() -> Request {
    request(
        "billing.payment.record",
        11,
        json!({
            "id":"fault-payment-record", "user_id":"fault-payment-user",
            "provider":"stripe", "provider_id":"fault-provider-payment",
            "amount_minor":499, "currency":"USD", "credit_micro":500,
            "status":"pending", "raw":{"phase":"created"},
        }),
        Some("fault-payment-record-command"),
    )
}

fn billing_payment_settle_command() -> Request {
    request(
        "billing.payment.settle",
        11,
        json!({
            "payment_id":"fault-payment-record", "ledger_id":"fault-payment-ledger",
            "raw":{"phase":"settled"},
        }),
        Some("fault-payment-settle-command"),
    )
}

fn prepared_billing_payment_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs);
    execute(&mut database, &billing_payment_record_command(), 2_000).unwrap();
    database
}

fn assert_billing_payment_settle_recovers_atomic_prefix(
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
    assert_eq!(replay["settled"], true);
    assert_eq!(replay["payment"]["status"], "settled");
    let wallet = request(
        "billing.wallet.get",
        11,
        json!({"user_id":"fault-payment-user"}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &wallet, 3_001).unwrap()["balance_micro"],
        500
    );
    let payment = request(
        "billing.payment.find",
        11,
        json!({"provider":"stripe","provider_id":"fault-provider-payment"}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &payment, 3_002).unwrap()["status"],
        "settled"
    );
    let ledger = request(
        "billing.ledger.list",
        11,
        json!({"user_id":"fault-payment-user","limit":10,"offset":0,"kinds":[]}),
        None,
    );
    let rows = execute(&mut recovered, &ledger, 3_003).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["id"], "fault-payment-ledger");
}

#[test]
fn every_billing_payment_settle_fault_recovers_payment_wallet_and_ledger_atomically() {
    let command = billing_payment_settle_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = prepared_billing_payment_database(baseline_vfs.clone());
    let setup_operations = baseline_vfs.trace().unwrap().len();
    execute(&mut baseline, &command, 3_000).unwrap();
    let trace = baseline_vfs.trace().unwrap()[setup_operations..].to_vec();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = prepared_billing_payment_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_billing_payment_settle_recovers_atomic_prefix(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = prepared_billing_payment_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_billing_payment_settle_recovers_atomic_prefix(vfs, &command);
    }
}

#[test]
fn redeem_mint_preserves_the_ten_thousand_code_contract_below_write_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap();
    let codes: Vec<String> = (0..10_000).map(|index| format!("c{index:05}")).collect();
    let mint = request(
        "billing.redeem_codes.mint",
        11,
        json!({
            "codes":codes, "amount_micro":1, "batch":"maximum-mint",
            "created_by":"budget-test", "created_at":100, "expires_at":0,
            "note":"ten thousand exact locators",
        }),
        Some("maximum-redeem-mint"),
    );
    let minted = execute(&mut database, &mint, 2_000).unwrap();
    assert_eq!(minted["created"], 10_000);
    assert_eq!(minted["codes"].as_array().unwrap().len(), 10_000);
    let listed = request(
        "billing.redeem_codes.list",
        11,
        json!({"batch":"maximum-mint","status":"all","limit":2,"offset":0}),
        None,
    );
    let rows = execute(&mut database, &listed, 2_001).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["code"], "c00000");
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap();
    assert_eq!(execute(&mut reopened, &mint, 3_000).unwrap(), minted);
}

fn redeem_fault_mint() -> Request {
    request(
        "billing.redeem_codes.mint",
        11,
        json!({
            "codes":["fault-redeem-code","fault-redeem-code-second"], "amount_micro":75,
            "batch":"fault-redeem-batch", "created_by":"test",
            "created_at":100, "expires_at":0, "note":"atomic redeem",
        }),
        Some("fault-redeem-mint"),
    )
}

fn redeem_fault_apply() -> Request {
    request(
        "billing.redeem_code.apply",
        11,
        json!({
            "code":"fault-redeem-code", "user_id":"fault-redeem-user",
            "redeemed_at":101, "ledger_id":"fault-redeem-ledger",
        }),
        Some("fault-redeem-apply"),
    )
}

fn prepared_redeem_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs);
    execute(&mut database, &redeem_fault_mint(), 2_000).unwrap();
    database
}

fn assert_redeem_mint_recovers_atomic_prefix(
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
        execute(&mut recovered, command, 3_000).unwrap()["created"],
        2
    );
    let codes = request(
        "billing.redeem_codes.list",
        11,
        json!({"batch":"fault-redeem-batch","status":"all","limit":10,"offset":0}),
        None,
    );
    let rows = execute(&mut recovered, &codes, 3_001).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["code"], "fault-redeem-code");
    assert_eq!(rows[1]["code"], "fault-redeem-code-second");
}

#[test]
fn every_redeem_mint_fault_recovers_all_directories_and_indexes_atomically() {
    let command = redeem_fault_mint();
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
        assert_redeem_mint_recovers_atomic_prefix(vfs, &command);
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
        assert_redeem_mint_recovers_atomic_prefix(vfs, &command);
    }
}

fn assert_redeem_apply_recovers_atomic_prefix(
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
        execute(&mut recovered, command, 3_000).unwrap()["status"],
        "redeemed"
    );
    let wallet = request(
        "billing.wallet.get",
        11,
        json!({"user_id":"fault-redeem-user"}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &wallet, 3_001).unwrap()["balance_micro"],
        75
    );
    let codes = request(
        "billing.redeem_codes.list",
        11,
        json!({"batch":"fault-redeem-batch","status":"redeemed","limit":10,"offset":0}),
        None,
    );
    let rows = execute(&mut recovered, &codes, 3_002).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["redeemed_by"], "fault-redeem-user");
    let ledger = request(
        "billing.ledger.list",
        11,
        json!({"user_id":"fault-redeem-user","limit":10,"offset":0,"kinds":[]}),
        None,
    );
    assert_eq!(
        execute(&mut recovered, &ledger, 3_003)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn every_redeem_apply_fault_recovers_code_wallet_and_ledger_atomically() {
    let command = redeem_fault_apply();
    let baseline_vfs = prepared_vfs();
    let mut baseline = prepared_redeem_database(baseline_vfs.clone());
    let setup_operations = baseline_vfs.trace().unwrap().len();
    execute(&mut baseline, &command, 3_000).unwrap();
    let trace = baseline_vfs.trace().unwrap()[setup_operations..].to_vec();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = prepared_redeem_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_redeem_apply_recovers_atomic_prefix(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = prepared_redeem_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 3_000);
        drop(database);
        assert_redeem_apply_recovers_atomic_prefix(vfs, &command);
    }
}

fn queue_fault_request() -> Request {
    request(
        "queue.enqueue",
        11,
        json!({
            "conv_id":"queue-fault-conversation", "user_id":11,
            "queue_id":"queue-fault-item", "message":{"text":"durable"},
            "config":{"model":"m"}, "kind":"real", "priority":10,
            "created_at_ms":2_000
        }),
        Some("queue-fault-enqueue"),
    )
}

fn seeded_queue_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"queue-fault-conversation","user_id":11}),
            Some("queue-fault-conversation-create"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_queue_enqueue_fault_replay_converges(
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
    assert_eq!(replayed["queueId"], "queue-fault-item");
    assert_eq!(replayed["deduped"], false);
    let listed = execute(
        &mut recovered,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"queue-fault-conversation","user_id":11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["payload"]["text"], "durable");
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "queue.list",
                12,
                json!({"conv_id":"queue-fault-conversation","user_id":12}),
                None,
            ),
            3_001,
        )
        .unwrap(),
        json!([])
    );
    let global = execute(
        &mut recovered,
        &request("queue.conversations.list_all", 11, json!({}), None),
        3_002,
    )
    .unwrap();
    assert_eq!(
        global,
        json!([{"userId":11,"convId":"queue-fault-conversation"}])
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
fn every_queue_enqueue_fault_recovers_core_state_claim_order_summary_receipt_and_outbox() {
    let command = queue_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_queue_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_queue_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_queue_enqueue_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_queue_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_queue_enqueue_fault_replay_converges(vfs, &command);
    }
}

fn seeded_expired_queue_lease(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = seeded_queue_database(vfs.clone());
    execute(&mut database, &queue_fault_request(), 2_000).unwrap();
    execute(
        &mut database,
        &request(
            "queue.dequeue",
            11,
            json!({
                "conv_id":"queue-fault-conversation", "user_id":11,
                "now_ms":2_001, "lease_ms":1
            }),
            Some("queue-fault-dequeue"),
        ),
        2_001,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_queue_reap_fault_replay_converges(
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
        json!({
            "ok":true,
            "conversations":[{"userId":11,"convId":"queue-fault-conversation"}]
        })
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        4
    );
    let dequeued = execute(
        &mut recovered,
        &request(
            "queue.dequeue",
            11,
            json!({
                "conv_id":"queue-fault-conversation", "user_id":11,
                "now_ms":3_001, "lease_ms":1
            }),
            Some("queue-fault-dequeue-after-reap"),
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(dequeued["queueId"], "queue-fault-item");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        5
    );
}

#[test]
fn every_queue_reap_fault_recovers_lease_index_state_receipt_and_outbox_atomically() {
    let command = request(
        "queue.reap",
        11,
        json!({"now_ms":2_003}),
        Some("queue-fault-reap"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_expired_queue_lease(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_003).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_expired_queue_lease(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_003);
        drop(database);
        assert_queue_reap_fault_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_expired_queue_lease(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_003);
        drop(database);
        assert_queue_reap_fault_replay_converges(vfs, &command);
    }
}
