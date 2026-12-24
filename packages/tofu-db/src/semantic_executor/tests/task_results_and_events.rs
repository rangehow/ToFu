//! Domain semantic-executor tests: task results and events.

use super::*;

#[test]
fn task_result_record_witness_is_owned_blob_bounded_and_survives_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let value = json!({"user_id":11,"task_id":"witness-task","status":"running",
            "content":"x".repeat(256 * 1024), "metadata":{"source":"preserve"}});
    let query = |owner, explicit_owner| {
        request(
            "record.get",
            owner,
            json!({"namespace":"task_results","key":"witness-task","user_id":explicit_owner}),
            None,
        )
    };
    assert_eq!(
        execute(&mut database, &query(11, 11), 1000).unwrap(),
        Value::Null
    );
    execute(
        &mut database,
        &request(
            "task_results.checkpoint",
            11,
            json!({"key":"witness-task","value":value,"expected_version":0}),
            Some("witness-checkpoint"),
        ),
        2000,
    )
    .unwrap();
    let expected = json!({"value":value,"version":1,"updated_at_ms":2000});
    assert_eq!(
        execute(&mut database, &query(11, 11), 2001).unwrap(),
        expected
    );
    assert_eq!(
        execute(&mut database, &query(12, 12), 2002).unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(&mut database, &query(11, 12), 2003).unwrap(),
        Value::Null
    );
    execute(
        &mut database,
        &request(
            "task_results.abort",
            11,
            json!({"task_id":"witness-task","user_id":11,"source":"user"}),
            Some("witness-abort"),
        ),
        2100,
    )
    .unwrap();
    let mut after_abort = expected.clone();
    after_abort["version"] = json!(2);
    after_abort["updated_at_ms"] = json!(2100);
    after_abort["value"]["abort_requested_at"] = json!(2100);
    after_abort["value"]["abort_source"] = json!("user");
    assert_eq!(
        execute(&mut database, &query(11, 11), 2200).unwrap(),
        after_abort
    );
    execute(
        &mut database,
        &request(
            "task_results.recover_running",
            11,
            json!({"interrupted_reason":"server_restart","max_rows":1,"scan_limit":10}),
            Some("witness-recover"),
        ),
        3000,
    )
    .unwrap();
    let mut recovered = after_abort;
    recovered["version"] = json!(3);
    recovered["updated_at_ms"] = json!(3000);
    recovered["value"]["status"] = json!("interrupted");
    recovered["value"]["completed_at"] = json!(3000);
    recovered["value"]["interruptedReason"] = json!("server_restart");
    assert_eq!(
        execute(&mut database, &query(11, 11), 3001).unwrap(),
        recovered
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(
        execute(&mut reopened, &query(11, 11), 3100).unwrap(),
        recovered
    );
}

#[test]
fn segmented_task_record_assembles_rounds_segments_and_messages() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let segment = |version: u64, value: Value| {
        request(
            "record.put",
            11,
            json!({
                "namespace": "task_results_segments",
                "key": format!("seg-task:{version:06}"),
                "value": value,
                "user_id": 11,
            }),
            Some(&format!("segment-{version}")),
        )
    };
    execute(&mut database, &segment(0, json!({
            "from": [0, 0, 0],
            "rounds": [{"toolCallId": "c1", "toolContent": "one"}],
            "segments": [{"type": "tool_use", "id": "c1"}],
            "messages": [{"role": "user", "content": "q"}, {"role": "assistant", "tool_calls": []}],
        })), 1000).unwrap();
    execute(
        &mut database,
        &segment(
            1,
            json!({
                "from": [1, 1, 2],
                "rounds": [{"toolCallId": "c2", "toolContent": "two"}],
                "segments": [{"type": "tool_use", "id": "c2"}],
                "messages": [{"role": "tool", "content": "one"}],
            }),
        ),
        1001,
    )
    .unwrap();
    // Orphaned segment from a crashed checkpoint write: beyond the
    // head's upto fence, never assembled.
    execute(
        &mut database,
        &segment(
            2,
            json!({
                "from": [2, 2, 3],
                "rounds": [{"toolCallId": "c3", "toolContent": "three"}],
                "segments": [{"type": "tool_use", "id": "c3"}],
                "messages": [],
            }),
        ),
        1002,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "task_results.checkpoint",
            11,
            json!({
                "key": "seg-task",
                "value": {"user_id": 11, "task_id": "seg-task", "status": "running",
                          "content": "working", "_segmented": {"upto": 1, "lens": [2, 2, 3]}},
                "expected_version": 0,
            }),
            Some("seg-checkpoint"),
        ),
        1003,
    )
    .unwrap();
    let got = execute(
        &mut database,
        &request(
            "record.get",
            11,
            json!({
                "namespace": "task_results", "key": "seg-task", "user_id": 11,
            }),
            None,
        ),
        1004,
    )
    .unwrap();
    assert_eq!(
        got["value"]["toolRounds"],
        json!([
            {"toolCallId": "c1", "toolContent": "one"},
            {"toolCallId": "c2", "toolContent": "two"},
        ])
    );
    assert_eq!(got["value"]["segments"].as_array().unwrap().len(), 2);
    assert_eq!(
        got["value"]["messages_snapshot"].as_array().unwrap().len(),
        3
    );
    assert!(got["value"].get("_segmented").is_none());
    assert_eq!(got["value"]["status"], "running");
}

#[test]
fn segmented_task_record_rejects_missing_tail_segment() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "record.put",
            11,
            json!({
                "namespace": "task_results_segments",
                "key": "seg-tail-task:000000",
                "value": {"from": [0, 0, 0],
                          "rounds": [{"toolCallId": "c1"}],
                          "segments": [{"type": "tool_use", "id": "c1"}],
                          "messages": [{"role": "user", "content": "q"}]},
                "user_id": 11,
            }),
            Some("segment-tail-0"),
        ),
        2000,
    )
    .unwrap();
    // The head declares two rounds but only the first round's segment
    // exists: assembly has no holes, yet the tail is missing. That is
    // corruption, never a partial record.
    execute(
        &mut database,
        &request(
            "task_results.checkpoint",
            11,
            json!({
                "key": "seg-tail-task",
                "value": {"user_id": 11, "task_id": "seg-tail-task", "status": "running",
                          "content": "working", "_segmented": {"upto": 0, "lens": [2, 1, 1]}},
                "expected_version": 0,
            }),
            Some("seg-tail-checkpoint"),
        ),
        2001,
    )
    .unwrap();
    let error = execute(
        &mut database,
        &request(
            "record.get",
            11,
            json!({
                "namespace": "task_results", "key": "seg-tail-task", "user_id": 11,
            }),
            None,
        ),
        2002,
    )
    .expect_err("missing tail segment must fail closed");
    assert_eq!(error.code(), "database_integrity");
    assert!(
        matches!(error, SemanticExecutionError::Integrity(ref msg) if msg.contains("incomplete")),
        "expected integrity failure for incomplete task result segments, got {error:?}"
    );
}

/// A resumed Worker keeps its workspace task id. Only its Turn's current
/// Attempt bound to that id takes over the record recovery interrupted;
/// the interrupted predecessor stays fenced before and after.
#[test]
fn task_result_reused_identity_admits_only_the_current_bound_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let task = "project-worker:assignment";
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "worker", "user_id": 11, "command_id": "worker-pair",
                "input_projection": {"content": "work"}, "config": {"model": "worker-model"},
                "conversation_defaults": {"allowCreate": true}, "now": 1_000,
            }),
            Some("worker-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let turn = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let predecessor = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let enter = |database: &mut AuthorityDatabase, attempt: &str, at: u64| {
        for operation in ["turn.attempt.bind", "turn.attempt.start"] {
            execute(
                database,
                &request(
                    operation,
                    11,
                    json!({"attempt_id": attempt, "task_id": task, "user_id": 11}),
                    Some(&format!("{operation}-{attempt}")),
                ),
                at,
            )
            .unwrap();
        }
    };
    let write =
        |database: &mut AuthorityDatabase, attempt: &str, status: &str, version: u64, at: u64| {
            execute(
                database,
                &request(
                    "task_results.checkpoint",
                    11,
                    json!({
                        "key": task,
                        "value": {"user_id": 11, "task_id": task, "conv_id": "worker",
                                  "status": status, "content": attempt,
                                  "metadata": {"turnId": turn, "attemptId": attempt}},
                        "expected_version": version,
                        "guard_contract": TASK_RESULT_CHECKPOINT_GUARD_CONTRACT,
                        "require_parent": true,
                    }),
                    Some(&format!("write-{attempt}-{status}-{version}")),
                ),
                at,
            )
            .unwrap()
        };
    enter(&mut database, &predecessor, 1_100);
    assert_eq!(
        write(&mut database, &predecessor, "running", 0, 1_200)["owned"],
        true
    );
    execute(
        &mut database,
        &request(
            "turn.recover",
            11,
            json!({"user_id": 11}),
            Some("worker-turn-recover"),
        ),
        2_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "task_results.recover_running",
            11,
            json!({"interrupted_reason": "server_restart", "max_rows": 8, "scan_limit": 8}),
            Some("worker-result-recover"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(
        write(&mut database, &predecessor, "done", 2, 2_100)["owned"],
        false
    );

    let revision = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "worker", "turn_id": turn, "user_id": 11,
            }),
            None,
        ),
        2_200,
    )
    .unwrap()["projectionRevision"]
        .clone();
    let resumed = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "worker", "turn_id": turn, "user_id": 11,
                "command_id": "worker-resume", "operation": "regenerate",
                "target_actor": "assistant", "target_kind": "reply",
                "expected_projection_revision": revision, "config": {"model": "worker-model"},
            }),
            Some("worker-resume-receipt"),
        ),
        2_300,
    )
    .unwrap()["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    // Accepted but not yet bound to the workspace task: no takeover.
    assert_eq!(
        write(&mut database, &resumed, "running", 2, 2_400)["owned"],
        false
    );
    enter(&mut database, &resumed, 2_500);
    let taken = write(&mut database, &resumed, "running", 2, 2_600);
    assert_eq!(
        (taken["owned"].clone(), taken["version"].clone()),
        (json!(true), json!(3))
    );
    assert_eq!(
        write(&mut database, &predecessor, "done", 3, 2_700)["owned"],
        false
    );
    assert_eq!(
        write(&mut database, &resumed, "done", 3, 2_800)["owned"],
        true
    );

    let record = execute(
        &mut database,
        &request(
            "record.get",
            11,
            json!({"namespace": "task_results", "key": task, "user_id": 11}),
            None,
        ),
        2_900,
    )
    .unwrap();
    assert_eq!(record["version"], 4);
    assert_eq!(record["value"]["status"], "done");
    assert_eq!(record["value"]["content"], resumed.as_str());
    assert!(record["value"].get("interruptedReason").is_none());
}

#[test]
fn task_result_checkpoint_is_blob_bounded_owner_scoped_and_replay_safe() {
    let directory = tempfile::tempdir().unwrap();
    let content = "x".repeat(9 * 1024 * 1024);
    let first = request(
        "task_results.checkpoint",
        11,
        json!({
            "key": "task-large",
            "value": {
                "user_id": 11,
                "task_id": "task-large",
                "status": "pending",
                "content": content,
            },
            "expected_version": 0,
        }),
        Some("task-checkpoint-first"),
    );
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database
            .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
            .unwrap();
        let committed = execute(&mut database, &first, 2_000).unwrap();
        assert_eq!(
            committed,
            json!({"key": "task-large", "version": 1, "updated_at_ms": 2000})
        );
        let replay = request(
            "task_results.checkpoint",
            11,
            serde_json::from_slice(&first.payload).unwrap(),
            Some("task-checkpoint-lost-ack"),
        );
        assert_eq!(execute(&mut database, &replay, 3_000).unwrap(), committed);

        let mut changed: Value = serde_json::from_slice(&first.payload).unwrap();
        changed["value"]["status"] = json!("running");
        let stale = request(
            "task_results.checkpoint",
            11,
            changed,
            Some("task-checkpoint-stale"),
        );
        assert_eq!(
            execute(&mut database, &stale, 4_000).unwrap_err(),
            SemanticExecutionError::Conflict
        );
        let foreign = request(
            "task_results.checkpoint",
            12,
            serde_json::from_slice(&first.payload).unwrap(),
            Some("task-checkpoint-foreign"),
        );
        assert_eq!(
            execute(&mut database, &foreign, 4_100).unwrap_err(),
            SemanticExecutionError::AuthorityScopeMismatch
        );
    }
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(execute(&mut reopened, &first, 5_000).unwrap()["version"], 1);
}

#[test]
fn task_result_recovery_pending_tracks_live_task_and_attempt_state() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let probe = request("task_results.recovery_pending", 11, json!({}), None);
    assert_eq!(
        execute(&mut database, &probe, 1_000).unwrap(),
        json!({"pending": false})
    );

    let checkpoint = request(
        "task_results.checkpoint",
        11,
        json!({
            "key": "task-live",
            "value": {
                "user_id": 11,
                "task_id": "task-live",
                "status": "running",
                "content": "payload",
            },
            "expected_version": 0,
        }),
        Some("task-live-checkpoint"),
    );
    execute(&mut database, &checkpoint, 2_000).unwrap();
    assert_eq!(
        execute(&mut database, &probe, 2_100).unwrap(),
        json!({"pending": true})
    );

    let recover = request(
        "task_results.recover_running",
        11,
        json!({"interrupted_reason": "server_restart", "max_rows": 32,
                   "scan_limit": 10_000}),
        Some("task-live-recover"),
    );
    execute(&mut database, &recover, 3_000).unwrap();
    assert_eq!(
        execute(&mut database, &probe, 3_100).unwrap(),
        json!({"pending": false})
    );
}

#[test]
fn task_result_replay_summary_and_abort_never_rewrite_the_payload_document() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let checkpoint = request(
        "task_results.checkpoint",
        11,
        json!({
            "key": "task-compact",
            "value": {
                "user_id": 11,
                "task_id": "task-compact",
                "conv_id": "conversation-compact",
                "status": "running",
                "content": "x".repeat(20_000),
                "thinking": "private",
                "metadata": {"model": "test-model", "rounds": 2},
                "created_at": 100,
            },
            "expected_version": 0,
        }),
        Some("task-compact-checkpoint"),
    );
    execute(&mut database, &checkpoint, 2_000).unwrap();
    let payload_key = EntityKey::new(
        7,
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        crate::generated_tofudb_ir::TASK_RESULT_DOCUMENT_NAMESPACE,
        b"task-compact",
    )
    .unwrap();
    let payload_before = {
        let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        database.entity_get(&mut transaction, &payload_key).unwrap()
    };

    let replay = request(
        "task_results.replay_get",
        11,
        json!({"key": "task-compact", "user_id": 11}),
        None,
    );
    let compact = execute(&mut database, &replay, 2_100).unwrap();
    assert_eq!(compact["metadata"], json!({"model": "test-model"}));
    assert!(compact.get("content").is_none());
    let summary = request(
        "task_results.summary_list",
        11,
        json!({"user_id": 11, "conv_id": "conversation-compact"}),
        None,
    );
    assert_eq!(
        execute(&mut database, &summary, 2_200).unwrap()["scanned"],
        1
    );
    let abort = request(
        "task_results.abort",
        11,
        json!({"task_id": "task-compact", "user_id": 11, "source": "test"}),
        Some("task-compact-abort"),
    );
    assert_eq!(execute(&mut database, &abort, 2_300).unwrap()["version"], 2);
    let payload_after = {
        let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        database.entity_get(&mut transaction, &payload_key).unwrap()
    };
    assert_eq!(payload_after, payload_before);

    let requested = request(
        "task_results.abort_requested",
        11,
        json!({"task_id": "task-compact", "user_id": 11}),
        None,
    );
    assert_eq!(
        execute(&mut database, &requested, 2_400).unwrap(),
        json!({"requested": true})
    );
    assert_eq!(
        execute(&mut database, &checkpoint, 2_500).unwrap_err(),
        SemanticExecutionError::Conflict
    );
}

#[test]
fn record_pages_are_complete_beyond_former_quota_and_corrupt_envelopes_fail_closed() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for index in 0..10 {
        let put = request(
            "record.put",
            11,
            json!({
                "namespace": "bounded",
                "key": format!("row-{index:02}"),
                "value": "x".repeat(900_000),
            }),
            Some(&format!("bounded-put-{index}")),
        );
        execute(&mut database, &put, 1_000 + index).unwrap();
    }
    let list = request(
        "record.list",
        11,
        json!({"namespace": "bounded", "limit": 10}),
        None,
    );
    let rows = execute(&mut database, &list, 2_000).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 10);
    for (index, row) in rows.as_array().unwrap().iter().enumerate() {
        assert_eq!(row["key"], format!("row-{index:02}"));
        assert_eq!(row["version"], 1);
        let text = row["value"].as_str().unwrap();
        assert_eq!(text.len(), 900_000);
        assert!(text.bytes().all(|byte| byte == b'x'));
    }

    let corrupt_key = record_key(7, 11, "corrupt", "row").unwrap();
    let mut transaction = database.begin(7, 11).unwrap();
    database
        .entity_put(&mut transaction, corrupt_key, b"not-a-document".to_vec())
        .unwrap();
    database.commit(transaction).unwrap();
    let get = request(
        "record.get",
        11,
        json!({"namespace": "corrupt", "key": "row"}),
        None,
    );
    assert!(matches!(
        execute(&mut database, &get, 2_100).unwrap_err(),
        SemanticExecutionError::Integrity(_)
    ));
}

#[test]
fn event_domain_preserves_sparse_natural_keys_bounds_order_and_owner_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[73; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    for sequence in [9_u64, 3, 12] {
        let append = request(
            "event.append",
            11,
            json!({"task_id": "sparse", "sequence": sequence, "event": {"type": "progress", "sequence": sequence}}),
            Some(&format!("event-{sequence}")),
        );
        assert_eq!(
            execute(&mut database, &append, 1_000 + sequence).unwrap()["inserted"],
            true
        );
    }
    let replay = request(
        "event.append",
        11,
        json!({"task_id": "sparse", "sequence": 9, "event": {"type": "progress", "sequence": 9}}),
        Some("event-9-replay"),
    );
    assert_eq!(
        execute(&mut database, &replay, 2_000).unwrap()["inserted"],
        false
    );
    let conflict = request(
        "event.append",
        11,
        json!({"task_id": "sparse", "sequence": 9, "event": {"type": "different"}}),
        Some("event-9-conflict"),
    );
    assert_eq!(
        execute(&mut database, &conflict, 2_100).unwrap_err(),
        SemanticExecutionError::Conflict
    );

    let bounds = request("event.bounds", 11, json!({"task_id": "sparse"}), None);
    assert_eq!(
        execute(&mut database, &bounds, 2_200).unwrap(),
        json!({"retained_count": 3, "base_cursor": 3, "next_cursor": 13})
    );
    let list = request(
        "event.list",
        11,
        json!({"task_id": "sparse", "after_sequence": 3, "limit": 10}),
        None,
    );
    let listed = execute(&mut database, &list, 2_300).unwrap();
    assert_eq!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![9, 12]
    );
    let latest = request("event.latest", 11, json!({"task_id": "sparse"}), None);
    assert_eq!(
        execute(&mut database, &latest, 2_400).unwrap()["sequence"],
        12
    );
    let foreign = request("event.bounds", 12, json!({"task_id": "sparse"}), None);
    assert_eq!(
        execute(&mut database, &foreign, 2_500).unwrap(),
        json!({"retained_count": 0, "base_cursor": 0, "next_cursor": 0})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        3
    );
}

#[test]
fn event_execution_clock_survives_delayed_commit_and_replay() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[74; 32], 4 * 1024 * 1024, 512 * 1024)
        .unwrap();
    let event = json!({"type": "delta", "content": "synthetic token",
            "executionAtMs": 1123, "executionOriginAtMs": 1000,
            "executionClockId": "producer-clock"});
    let append = request(
        "event.append",
        11,
        json!({"task_id": "event-clock", "sequence": 0, "event": event}),
        Some("event-clock-append"),
    );
    execute(&mut database, &append, 9000).unwrap();
    let read = request(
        "event.list",
        11,
        json!({"task_id": "event-clock", "payload_types": []}),
        None,
    );
    let rows = execute(&mut database, &read, 10000).unwrap();
    assert_eq!(rows[0]["created_at_ms"], 1123);
    assert_eq!(rows[0]["event"], json!({"type": "delta"}));
    let mut delta_spine = event.clone();
    delta_spine
        .as_object_mut()
        .unwrap()
        .remove("executionOriginAtMs");
    delta_spine
        .as_object_mut()
        .unwrap()
        .remove("executionClockId");
    let payload = json!({"task_id": "delta-clock", "sequence": 0, "event": delta_spine});
    assert_eq!(
        compile_event_item(payload.as_object().unwrap(), 9000)
            .unwrap()
            .created_at_ms,
        1123
    );
    for invalid in [Value::Bool(true), Value::Null, json!(-1), json!(1.5)] {
        let mut malformed = event.clone();
        malformed["executionAtMs"] = invalid;
        let payload = json!({"task_id": "invalid-clock", "sequence": 0, "event": malformed});
        assert!(compile_event_item(payload.as_object().unwrap(), 9000).is_err());
    }
}

#[test]
fn event_time_spine_selects_payloads_without_changing_replay_or_owner_scope() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[74; 32], 4 * 1024 * 1024, 512 * 1024)
        .unwrap();
    let events = [
        json!({"type": "delta", "content": "x".repeat(2048)}),
        json!({"type": "round_start", "roundNum": 2}),
        json!({"type": "delta", "content": "y".repeat(2048)}),
    ];
    for (index, event) in events.iter().enumerate() {
        let append = request(
            "event.append",
            11,
            json!({"task_id": "time-spine", "sequence": index, "event": event}),
            Some(&format!("time-spine-{index}")),
        );
        execute(&mut database, &append, 1000 + index as u64).unwrap();
    }
    let full_request = request("event.list", 11, json!({"task_id": "time-spine"}), None);
    let full = execute(&mut database, &full_request, 9000).unwrap();
    let selected_request = request(
        "event.list",
        11,
        json!({"task_id": "time-spine", "payload_types": ["round_start"]}),
        None,
    );
    let selected = execute(&mut database, &selected_request, 9000).unwrap();
    assert_eq!(selected[0]["event"], json!({"type": "delta"}));
    assert_eq!(selected[1], full[1]);
    assert_eq!(selected[2]["event"], json!({"type": "delta"}));
    for index in 0..3 {
        assert_eq!(selected[index]["sequence"], full[index]["sequence"]);
        assert_eq!(
            selected[index]["created_at_ms"],
            full[index]["created_at_ms"]
        );
    }
    let null_selection = request(
        "event.list",
        11,
        json!({"task_id": "time-spine", "payload_types": null}),
        None,
    );
    assert_eq!(execute(&mut database, &null_selection, 9000).unwrap(), full);
    let filtered = request(
        "event.list",
        11,
        json!({"task_id": "time-spine", "types": ["delta"],
                "after_sequence": 0, "limit": 1, "payload_types": []}),
        None,
    );
    assert_eq!(
        execute(&mut database, &filtered, 9000).unwrap(),
        json!([{"sequence": 2, "created_at_ms": 1002, "event": {"type": "delta"}}])
    );
    let latest = request(
        "event.latest",
        11,
        json!({"task_id": "time-spine", "metadata_only": true}),
        None,
    );
    assert_eq!(
        execute(&mut database, &latest, 9000).unwrap(),
        json!({"sequence": 2, "created_at_ms": 1002, "event": {"type": "delta"}})
    );
    let latest_full = request("event.latest", 11, json!({"task_id": "time-spine"}), None);
    assert_eq!(execute(&mut database, &latest_full, 9000).unwrap(), full[2]);
    let other_owner = request(
        "event.list",
        12,
        json!({"task_id": "time-spine", "payload_types": []}),
        None,
    );
    assert_eq!(
        execute(&mut database, &other_owner, 9000).unwrap(),
        json!([])
    );
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(
        execute(&mut database, &selected_request, 9000).unwrap(),
        selected
    );
}

#[test]
fn event_time_spine_rejects_unbounded_or_malformed_selection() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for selection in [
        json!(true),
        json!("delta"),
        json!([null]),
        json!([""]),
        json!(["x".repeat(129)]),
        json!(vec!["delta"; 65]),
    ] {
        let req = request(
            "event.list",
            11,
            json!({"task_id": "time-spine", "payload_types": selection}),
            None,
        );
        assert_eq!(
            execute(&mut database, &req, 1000).unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence("event.list: invalid payload".to_owned())
        );
    }
    for selection in [Value::Null, json!("true"), json!(1)] {
        let req = request(
            "event.latest",
            11,
            json!({"task_id": "time-spine", "metadata_only": selection}),
            None,
        );
        assert_eq!(
            execute(&mut database, &req, 1000).unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence("event.latest: invalid payload".to_owned())
        );
    }
}

#[test]
fn event_time_spine_read_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[74; 32], 4 * 1024 * 1024, 512 * 1024)
        .unwrap();
    let events = (0..200)
        .map(|index| {
            json!({
                "task_id": "spine-budget", "sequence": index,
                "event": {"type": "delta", "content": "x".repeat(2048)},
            })
        })
        .collect::<Vec<_>>();
    execute(
        &mut database,
        &request(
            "event.append_batch",
            11,
            json!({"events": events}),
            Some("spine-budget-batch"),
        ),
        1000,
    )
    .unwrap();
    let full = request(
        "event.list",
        11,
        json!({"task_id": "spine-budget", "limit": 200}),
        None,
    );
    let spine = request(
        "event.list",
        11,
        json!({"task_id": "spine-budget", "limit": 200, "payload_types": []}),
        None,
    );
    let mut elapsed = [Vec::new(), Vec::new()];
    let mut lengths = [0; 2];
    for _ in 0..5 {
        for (lane, req) in [&full, &spine].into_iter().enumerate() {
            let start = std::time::Instant::now();
            let rows = execute(&mut database, req, 9000).unwrap();
            elapsed[lane].push(start.elapsed().as_micros());
            assert_eq!(rows.as_array().unwrap().len(), 200);
            lengths[lane] = serde_json::to_vec(&rows).unwrap().len();
        }
    }
    elapsed.iter_mut().for_each(|values| values.sort_unstable());
    assert!(lengths[1] * 10 < lengths[0]);
    eprintln!("event_time_spine_budget rows=200 token_bytes=2048 full_bytes={} spine_bytes={} full_median_us={} spine_median_us={}",
            lengths[0], lengths[1], elapsed[0][2], elapsed[1][2]);
}

#[test]
fn event_batch_is_atomic_filtered_and_supports_five_hundred_streams() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[74; 32], 4 * 1024 * 1024, 512 * 1024)
        .unwrap();

    let events = (0..100)
        .map(|index| {
            json!({
                "task_id": format!("batch-task-{}", index % 2),
                "sequence": index / 2,
                "event": {
                    "type": if index % 4 < 2 { "progress" } else { "terminal.done" },
                    "index": index,
                },
            })
        })
        .collect::<Vec<_>>();
    let append = request(
        "event.append_batch",
        11,
        json!({"events": events.clone()}),
        Some("event-batch-1"),
    );
    let appended = execute(&mut database, &append, 2_000).unwrap();
    assert_eq!(appended["inserted"], 100);
    assert_eq!(appended["deduplicated"], 0);
    assert_eq!(appended["results"].as_array().unwrap().len(), 100);

    let replay = request(
        "event.append_batch",
        11,
        json!({"events": events}),
        Some("event-batch-replay"),
    );
    let replayed = execute(&mut database, &replay, 2_100).unwrap();
    assert_eq!(replayed["inserted"], 0);
    assert_eq!(replayed["deduplicated"], 100);
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        1
    );

    let exact_filter = request(
        "event.list",
        11,
        json!({"task_id": "batch-task-0", "types": ["progress"], "limit": 100}),
        None,
    );
    let exact_rows = execute(&mut database, &exact_filter, 2_110).unwrap();
    assert_eq!(exact_rows.as_array().unwrap().len(), 25);
    assert!(exact_rows
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["event"]["type"] == "progress"));
    let prefix_filter = request(
        "event.list",
        11,
        json!({
            "task_id": "batch-task-0",
            "types": ["progress"],
            "type_prefixes": ["terminal."],
            "after_sequence": 9,
            "limit": 10
        }),
        None,
    );
    let prefix_rows = execute(&mut database, &prefix_filter, 2_120).unwrap();
    assert_eq!(prefix_rows.as_array().unwrap().len(), 10);
    assert_eq!(prefix_rows[0]["sequence"], 10);
    let invalid_prefix = request(
        "event.list",
        11,
        json!({"task_id": "batch-task-0", "type_prefixes": ["tool*"]}),
        None,
    );
    assert_eq!(
        execute(&mut database, &invalid_prefix, 2_130).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence("event.list: invalid payload".to_owned())
    );

    let maximum_events = (0..500)
        .map(|index| {
            json!({
                "task_id": format!("maximum-task-{index}"),
                "sequence": 0,
                "event": {"type": format!("kind-{index}"), "index": index},
            })
        })
        .collect::<Vec<_>>();
    let maximum = request(
        "event.append_batch",
        11,
        json!({"events": maximum_events}),
        Some("event-batch-maximum"),
    );
    let maximum_result = execute(&mut database, &maximum, 2_150).unwrap();
    assert_eq!(maximum_result["inserted"], 500);
    assert_eq!(maximum_result["results"].as_array().unwrap().len(), 500);

    let wide_events = (0..200)
        .map(|index| {
            json!({
                "task_id": format!("wide-task-{index}"),
                "sequence": 0,
                "event": {"type": "created", "index": index},
            })
        })
        .collect::<Vec<_>>();
    let wide = request(
        "event.append_batch",
        11,
        json!({"events": wide_events}),
        Some("event-batch-wide"),
    );
    let wide_result = execute(&mut database, &wide, 2_200).unwrap();
    assert_eq!(wide_result["inserted"], 200);
    assert_eq!(wide_result["results"].as_array().unwrap().len(), 200);
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        3
    );

    let excessive_items = (0..501)
        .map(|_| {
            json!({
                "task_id": "excessive-task",
                "sequence": 0,
                "event": null,
            })
        })
        .collect::<Vec<_>>();
    let excessive = request(
        "event.append_batch",
        11,
        json!({"events": excessive_items}),
        Some("event-batch-excessive-items"),
    );
    let beyond_former_quota = execute(&mut database, &excessive, 2_250).unwrap();
    assert_eq!(beyond_former_quota["inserted"], 1);
    assert_eq!(beyond_former_quota["deduplicated"], 500);
    assert_eq!(
        beyond_former_quota["results"].as_array().unwrap().len(),
        501
    );

    for batch in 0..=2 {
        let start = batch * 500;
        let end = (start + 500).min(1_001);
        if start == end {
            continue;
        }
        let scan_events = (start..end)
            .map(|sequence| {
                json!({
                    "task_id": "filter-scan-budget",
                    "sequence": sequence,
                    "event": {
                        "type": if sequence == 1_000 { "target" } else { "noise" }
                    },
                })
            })
            .collect::<Vec<_>>();
        let append_scan = request(
            "event.append_batch",
            11,
            json!({"events": scan_events}),
            Some(&format!("event-filter-scan-{batch}")),
        );
        execute(&mut database, &append_scan, 2_260 + batch).unwrap();
    }
    let indexed_beyond_primary_scan_budget = request(
        "event.list",
        11,
        json!({"task_id": "filter-scan-budget", "types": ["target"], "limit": 1}),
        None,
    );
    let indexed_result =
        execute(&mut database, &indexed_beyond_primary_scan_budget, 2_270).unwrap();
    assert_eq!(indexed_result.as_array().unwrap().len(), 1);
    assert_eq!(indexed_result[0]["sequence"], 1_000);

    for batch in 0..2 {
        let catalog_events = (batch * 500..(batch + 1) * 500)
            .map(|sequence| {
                json!({
                    "task_id": "filter-catalog-budget",
                    "sequence": sequence,
                    "event": {"type": format!("catalog.{sequence:04}")},
                })
            })
            .collect::<Vec<_>>();
        let append_catalog = request(
            "event.append_batch",
            11,
            json!({"events": catalog_events}),
            Some(&format!("event-filter-catalog-{batch}")),
        );
        execute(&mut database, &append_catalog, 2_280 + batch).unwrap();
    }
    let excessive_catalog = request(
        "event.list",
        11,
        json!({
            "task_id": "filter-catalog-budget",
            "type_prefixes": ["catalog."],
            "limit": 1
        }),
        None,
    );
    let selected = execute(&mut database, &excessive_catalog, 2_290).unwrap();
    assert_eq!(selected.as_array().unwrap().len(), 1);
    assert_eq!(selected[0]["event"]["type"], "catalog.0000");

    let conflicting = request(
        "event.append_batch",
        11,
        json!({"events": [
            {"task_id": "atomic-conflict", "sequence": 0, "event": {"value": "first"}},
            {"task_id": "atomic-conflict", "sequence": 0, "event": {"value": "second"}}
        ]}),
        Some("event-batch-conflict"),
    );
    assert_eq!(
        execute(&mut database, &conflicting, 2_300).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let bounds = request(
        "event.bounds",
        11,
        json!({"task_id": "atomic-conflict"}),
        None,
    );
    assert_eq!(
        execute(&mut database, &bounds, 2_400).unwrap(),
        json!({"retained_count": 0, "base_cursor": 0, "next_cursor": 0})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        9
    );
}

#[test]
fn event_inspector_summary_folds_type_metadata_and_discovers_only_agent_children() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[75; 32], 1024 * 1024, 256 * 1024)
        .unwrap();
    let append = request(
        "event.append_batch",
        11,
        json!({"events": [
            {"task_id": "inspector-root", "sequence": 0, "event": {"type": "messages_snapshot", "kind": "request"}},
            {"task_id": "inspector-root", "sequence": 1, "event": {"type": "messages_snapshot", "kind": "state"}},
            {"task_id": "inspector-root", "sequence": 2, "event": {"type": "messages_snapshot"}},
            {"task_id": "inspector-root", "sequence": 3, "event": {"type": "delta"}},
            {"task_id": "inspector-root", "sequence": 4, "event": {"type": "flow_iteration"}},
            {"task_id": "inspector-root", "sequence": 5, "event": {"type": "endpoint_iteration"}},
            {"task_id": "inspector-root#agent:research", "sequence": 0, "event": {"type": "messages_snapshot", "kind": "request"}},
            {"task_id": "inspector-root#agent;escaped", "sequence": 0, "event": {"type": "flow_iteration"}}
        ]}),
        Some("inspector-events"),
    );
    execute(&mut database, &append, 5_000).unwrap();

    let summary = request(
        "event.inspector_summary",
        11,
        json!({"task_ids": ["inspector-root"]}),
        None,
    );
    assert_eq!(
        execute(&mut database, &summary, 5_100).unwrap(),
        json!({"records": [
            {
                "task_id": "inspector-root",
                "request_count": 1,
                "state_count": 1,
                "legacy_count": 1,
                "event_count": 5,
                "first_event_at_ms": 5_000
            },
            {
                "task_id": "inspector-root#agent:research",
                "request_count": 1,
                "state_count": 0,
                "legacy_count": 0,
                "event_count": 1,
                "first_event_at_ms": 5_000
            }
        ]})
    );
    let foreign = request(
        "event.inspector_summary",
        12,
        json!({"task_ids": ["inspector-root"]}),
        None,
    );
    assert_eq!(
        execute(&mut database, &foreign, 5_200).unwrap(),
        json!({"records": []})
    );
    let excessive = request(
        "event.inspector_summary",
        11,
        json!({"task_ids": (0..101).map(|index| format!("task-{index}")).collect::<Vec<_>>() }),
        None,
    );
    assert_eq!(
        execute(&mut database, &excessive, 5_300).unwrap(),
        json!({"records": []})
    );
}

#[test]
fn event_prune_matches_retention_tiers_and_repairs_all_logical_indexes() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[76; 32], 1024 * 1024, 256 * 1024)
        .unwrap();
    let cases = [
        (11, "retention-a", 10, json!({"type": "delta"}), 100),
        (
            11,
            "retention-a",
            2,
            json!({"type": "messages_snapshot", "kind": "request"}),
            200,
        ),
        (11, "retention-a", 30, json!({"opaque": true}), 300),
        (
            11,
            "retention-a",
            20,
            json!({"type": "messages_snapshot", "kind": "state"}),
            400,
        ),
        (11, "retention-a", 40, json!({"type": "delta"}), 500),
        (11, "retention-b", 7, json!({"type": "progress"}), 150),
        (12, "retention-a", 1, json!({"type": "delta"}), 50),
    ];
    for (owner, task_id, sequence, event, timestamp) in cases {
        let append = request(
            "event.append",
            owner,
            json!({"task_id": task_id, "sequence": sequence, "event": event}),
            Some(&format!("retention-{owner}-{task_id}-{sequence}")),
        );
        execute(&mut database, &append, timestamp).unwrap();
    }

    let streaming = request(
        "event.prune",
        11,
        json!({
            "created_before_ms": 400,
            "retention_class": "streaming",
            "limit": 2
        }),
        Some("retention-streaming-first"),
    );
    assert_eq!(
        execute(&mut database, &streaming, 1_000).unwrap(),
        json!({"deleted": 2, "has_more": true, "index_mode": "tier_partial_v2"})
    );
    let physical_a = crate::stream::StreamKey::new(7, 11, "task_event", b"retention-a").unwrap();
    assert_eq!(
        database
            .stream_read(7, 11, &physical_a, 1, 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        database
            .stream_read(7, 11, &physical_a, 2, 1)
            .unwrap()
            .events[0]
            .sequence,
        2
    );
    let list_a = request("event.list", 11, json!({"task_id": "retention-a"}), None);
    assert_eq!(
        execute(&mut database, &list_a, 1_001)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 20, 30, 40]
    );
    let bounds = request("event.bounds", 11, json!({"task_id": "retention-a"}), None);
    assert_eq!(
        execute(&mut database, &bounds, 1_002).unwrap(),
        json!({"retained_count": 4, "base_cursor": 2, "next_cursor": 41})
    );

    let structural = request(
        "event.prune",
        11,
        json!({
            "created_before_ms": 350,
            "retention_class": "structural",
            "limit": 1
        }),
        Some("retention-structural-first"),
    );
    assert_eq!(
        execute(&mut database, &structural, 1_010).unwrap()["deleted"],
        1
    );
    let summary = request(
        "event.inspector_summary",
        11,
        json!({"task_ids": ["retention-a"]}),
        None,
    );
    assert_eq!(
        execute(&mut database, &summary, 1_011).unwrap(),
        json!({"records": [{
            "task_id": "retention-a",
            "request_count": 0,
            "state_count": 1,
            "legacy_count": 0,
            "event_count": 1,
            "first_event_at_ms": 400
        }]})
    );
    let structural_blank = request(
        "event.prune",
        11,
        json!({"created_before_ms": 350, "retention_class": "structural"}),
        Some("retention-structural-blank"),
    );
    assert_eq!(
        execute(&mut database, &structural_blank, 1_020).unwrap()["deleted"],
        1
    );
    let final_streaming = request(
        "event.prune",
        11,
        json!({"created_before_ms": 1_000, "retention_class": "streaming"}),
        Some("retention-streaming-final"),
    );
    assert_eq!(
        execute(&mut database, &final_streaming, 1_030).unwrap()["deleted"],
        1
    );
    assert_eq!(
        execute(&mut database, &list_a, 1_031)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["sequence"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![20]
    );
    let foreign = request("event.list", 12, json!({"task_id": "retention-a"}), None);
    assert_eq!(
        execute(&mut database, &foreign, 1_032).unwrap()[0]["sequence"],
        1
    );
    let zero_cutoff = request(
        "event.prune",
        11,
        json!({"created_before_ms": 0, "retention_class": "streaming"}),
        Some("zero-retention-cutoff"),
    );
    assert_eq!(
        execute(&mut database, &zero_cutoff, 1_035).unwrap(),
        json!({"deleted": 0, "has_more": false, "index_mode": "tier_partial_v2"})
    );
    let physical_b = crate::stream::StreamKey::new(7, 11, "task_event", b"retention-b").unwrap();
    assert_eq!(
        database
            .stream_read(7, 11, &physical_b, 1, 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let append_after_retirement = request(
        "event.append",
        11,
        json!({"task_id": "retention-b", "sequence": 8, "event": {"type": "progress"}}),
        Some("retention-b-after-retirement"),
    );
    execute(&mut database, &append_after_retirement, 1_036).unwrap();
    assert_eq!(
        database
            .stream_read(7, 11, &physical_b, 2, 1)
            .unwrap()
            .events[0]
            .sequence,
        2
    );

    for payload in [
        json!({"created_before_ms": -1, "retention_class": "streaming"}),
        json!({"created_before_ms": 1, "retention_class": "unknown"}),
        json!({"created_before_ms": 1, "retention_class": "streaming", "limit": 1001}),
    ] {
        let invalid = request("event.prune", 11, payload, Some("invalid-retention"));
        assert_eq!(
            execute(&mut database, &invalid, 1_040).unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence("event.prune: invalid payload".to_owned())
        );
    }
}

#[test]
fn event_prune_admits_one_thousand_distinct_tasks_within_hard_write_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[77; 32], 4 * 1024 * 1024, 512 * 1024)
        .unwrap();
    for batch in 0..2 {
        let events = (batch * 500..(batch + 1) * 500)
            .map(|index| {
                json!({
                    "task_id": format!("retention-maximum-{index:04}"),
                    "sequence": index * 2,
                    "event": {"type": "delta", "index": index}
                })
            })
            .collect::<Vec<_>>();
        let append = request(
            "event.append_batch",
            11,
            json!({"events": events}),
            Some(&format!("retention-maximum-batch-{batch}")),
        );
        assert_eq!(
            execute(&mut database, &append, 1_000 + batch).unwrap()["inserted"],
            500
        );
    }
    let prune = request(
        "event.prune",
        11,
        json!({
            "created_before_ms": 2_000,
            "retention_class": "streaming",
            "limit": 1_000
        }),
        Some("retention-maximum-prune"),
    );
    assert_eq!(
        execute(&mut database, &prune, 2_000).unwrap(),
        json!({"deleted": 1_000, "has_more": true, "index_mode": "tier_partial_v2"})
    );
    for index in [0, 499, 999] {
        let bounds = request(
            "event.bounds",
            11,
            json!({"task_id": format!("retention-maximum-{index:04}")}),
            None,
        );
        assert_eq!(
            execute(&mut database, &bounds, 2_001).unwrap(),
            json!({"retained_count": 0, "base_cursor": 0, "next_cursor": 0})
        );
    }
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        3
    );
}

#[test]
fn event_prune_resumes_a_stream_retirement_queue_beyond_one_segment_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[78; 32], 4 * 1024 * 1024, 512 * 1024)
        .unwrap();
    for index in 1..=130_u64 {
        let append = request(
            "event.append",
            11,
            json!({
                "task_id": "retirement-resume",
                "sequence": index,
                "event": {"type": "delta", "index": index}
            }),
            Some(&format!("retirement-resume-{index}")),
        );
        execute(&mut database, &append, 1_000 + index).unwrap();
    }
    let prune = request(
        "event.prune",
        11,
        json!({
            "created_before_ms": 2_000,
            "retention_class": "streaming",
            "limit": 1_000
        }),
        Some("retirement-resume-prune"),
    );
    assert_eq!(
        execute(&mut database, &prune, 3_000).unwrap(),
        json!({"deleted": 130, "has_more": true, "index_mode": "tier_partial_v2"})
    );
    let resume = request(
        "event.prune",
        11,
        json!({"created_before_ms": 0, "retention_class": "streaming"}),
        Some("retirement-resume-drain"),
    );
    assert_eq!(
        execute(&mut database, &resume, 3_001).unwrap(),
        json!({"deleted": 0, "has_more": false, "index_mode": "tier_partial_v2"})
    );
    let physical =
        crate::stream::StreamKey::new(7, 11, "task_event", b"retirement-resume").unwrap();
    assert_eq!(
        database
            .stream_read(7, 11, &physical, 130, 1)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(
        database
            .stream_read(7, 11, &physical, 131, 1)
            .unwrap()
            .end_of_stream
    );
}

#[test]
fn owner_payload_and_command_identity_fail_closed() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let wrong_owner = request(
        "desktop.egress_agent.get",
        11,
        json!({"owner_user_id": 12}),
        None,
    );
    assert_eq!(
        execute(&mut database, &wrong_owner, 1_000).unwrap_err(),
        SemanticExecutionError::AuthorityScopeMismatch
    );
    let oversized = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "x".repeat(129)}),
        Some("oversized-agent"),
    );
    assert_eq!(
        execute(&mut database, &oversized, 1_000).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "desktop.egress_agent.set: agent_id is malformed".to_owned()
        )
    );
    let unicode_boundary = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "中".repeat(128)}),
        Some("unicode-boundary"),
    );
    assert_eq!(
        execute(&mut database, &unicode_boundary, 1_500).unwrap()["agent_id"],
        Value::String("中".repeat(128))
    );
    let unicode_oversized = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "中".repeat(129)}),
        Some("unicode-oversized"),
    );
    assert_eq!(
        execute(&mut database, &unicode_oversized, 1_600).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "desktop.egress_agent.set: agent_id is malformed".to_owned()
        )
    );
    let first = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "agent-1"}),
        Some("same-command"),
    );
    execute(&mut database, &first, 2_000).unwrap();
    let reused = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "agent-2"}),
        Some("same-command"),
    );
    assert_eq!(
        execute(&mut database, &reused, 3_000).unwrap_err(),
        SemanticExecutionError::ConflictFence(crate::semantic_executor::COMMAND_ID_REUSED)
    );
}
