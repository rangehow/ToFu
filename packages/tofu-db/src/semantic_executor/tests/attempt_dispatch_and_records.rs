//! Domain semantic-executor tests: attempt dispatch and records.

use super::*;

#[test]
fn conversation_attempt_worker_dispatch_is_global_ordered_atomic_and_replayable() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let ((later, _later_source), (earlier, earlier_source)) = {
        let mut create_dispatchable =
            |owner_user_id: u64, conversation_id: &str, turn_id: &str, created_at_ms: u64| {
                let projection = if owner_user_id == 11 {
                    let attempt_id = deterministic_attempt_id_for_test(
                        conversation_id,
                        turn_id,
                        &format!("create-{turn_id}"),
                    );
                    json!({
                        "content": "partial",
                        "timingTrace": {
                            "version": 1,
                            "taskId": format!("conversation-attempt:{attempt_id}"),
                            "status": "running",
                            "running": true
                        }
                    })
                } else {
                    json!({"content": "partial"})
                };
                let seed = execute(
                    &mut database,
                    &request(
                        "turn.append_settled",
                        owner_user_id,
                        json!({
                            "conversation_id": conversation_id,
                            "user_id": owner_user_id,
                            "command_id": format!("seed-{turn_id}"),
                            "actor": "assistant",
                            "kind": "reply",
                            "projection": projection,
                            "settlement": {
                                "outcome": "completed",
                                "resumeOptions": [{"operation": "continue", "anchor": {}}]
                            },
                            "turn_id": turn_id,
                            "conversation_defaults": {
                                "allowCreate": true,
                                "title": "Dispatch",
                                "settings": {}
                            }
                        }),
                        Some(&format!("seed-receipt-{turn_id}")),
                    ),
                    created_at_ms - 1,
                )
                .unwrap();
                let accepted = execute(
                    &mut database,
                    &request(
                        "turn.attempt.create",
                        owner_user_id,
                        json!({
                            "conversation_id": conversation_id,
                            "turn_id": turn_id,
                            "user_id": owner_user_id,
                            "command_id": format!("create-{turn_id}"),
                            "operation": "continue",
                            "dispatch_mode": "conversation_executor",
                            "expected_projection_revision": 1,
                            "config": {"model": format!("model-{owner_user_id}")}
                        }),
                        Some(&format!("create-receipt-{turn_id}")),
                    ),
                    created_at_ms,
                )
                .unwrap();
                (accepted, seed["attempt"]["attemptId"].clone())
            };
        (
            create_dispatchable(11, "dispatch-a", "turn-a", 3_000),
            create_dispatchable(12, "dispatch-b", "turn-b", 2_000),
        )
    };

    let list = request(
        "turn.attempt.dispatchable.list",
        99,
        json!({"created_before_ms": 3_000, "limit": 32}),
        None,
    );
    let listed = execute(&mut database, &list, 3_100).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["userId"], 12);
    assert_eq!(listed[0]["attempt"], earlier["attempt"]);
    assert_eq!(
        listed[0]["config"],
        json!({
            "model": "model-12",
            "_resumeSource": {
                "attemptId": earlier_source,
                "taskId": "",
                "status": "completed",
                "cause": "ingested"
            }
        })
    );
    assert_eq!(listed[1]["userId"], 11);
    assert_eq!(listed[1]["turn"], later["turn"]);

    let attempt_id = later["attempt"]["attemptId"].as_str().unwrap();
    let dispatch = request(
        "turn.attempt.dispatch_worker",
        11,
        json!({
            "attempt_id": attempt_id,
            "user_id": 11,
            "principal": {
                "kind": "user",
                "subject_id": "user-11",
                "owner_user_id": 11,
                "tenant_id": "tenant-seven",
                "scopes": ["chat:read", "chat:write"]
            },
            "priority": 7,
            "now_ms": 3_200
        }),
        Some("dispatch-worker-command"),
    );
    let dispatched = execute(&mut database, &dispatch, 3_200).unwrap();
    assert_eq!(dispatched["created"], true);
    assert_eq!(
        dispatched["attempt"]["taskId"],
        format!("conversation-attempt:{attempt_id}")
    );
    assert_eq!(dispatched["job"]["payload"]["attemptId"], attempt_id);
    assert_eq!(
        dispatched["job"]["payload"]["principal"]["owner_user_id"],
        11
    );
    assert_eq!(dispatched["job"]["priority"], 7);

    let remaining = execute(&mut database, &list, 3_300).unwrap();
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["userId"], 12);

    let replay = execute(&mut database, &dispatch, 3_400).unwrap();
    assert_eq!(replay["created"], false);
    assert_eq!(replay["idempotentReplay"], true);
    assert_eq!(replay["attempt"], dispatched["attempt"]);
    assert_eq!(replay["job"], dispatched["job"]);

    let task_id = dispatched["attempt"]["taskId"].as_str().unwrap();
    let timing_list = execute(
        &mut database,
        &request(
            "turn.timing_trace.list",
            11,
            json!({"conversation_id": "dispatch-a", "user_id": 11, "limit": 10}),
            None,
        ),
        3_403,
    )
    .unwrap();
    assert_eq!(timing_list["has_more"], false);
    assert_eq!(timing_list["records"].as_array().unwrap().len(), 1);
    assert_eq!(timing_list["records"][0]["attempt_id"], attempt_id);
    assert_eq!(timing_list["records"][0]["task_id"], task_id);
    assert_eq!(timing_list["records"][0]["created_at"], 3_000);
    assert_eq!(timing_list["records"][0]["settled_at"], Value::Null);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.timing_trace.list",
                11,
                json!({
                    "conversation_id": "dispatch-a",
                    "user_id": 11,
                    "before_created_at": 3_000
                }),
                None,
            ),
            3_404,
        )
        .unwrap(),
        json!({"records": [], "has_more": false})
    );
    let timing = execute(
        &mut database,
        &request(
            "turn.timing_trace.get",
            11,
            json!({"task_id": task_id, "user_id": 11}),
            None,
        ),
        3_405,
    )
    .unwrap();
    assert_eq!(timing["attemptId"], attempt_id);
    assert_eq!(timing["attemptStatus"], "pending");
    assert_eq!(timing["turnId"], "turn-a");
    assert_eq!(timing["timingTrace"]["taskId"], task_id);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.timing_trace.get",
                12,
                json!({"task_id": task_id, "user_id": 12}),
                None,
            ),
            3_406,
        )
        .unwrap(),
        Value::Null
    );

    let wrong_principal = request(
        "turn.attempt.dispatch_worker",
        12,
        json!({
            "attempt_id": earlier["attempt"]["attemptId"],
            "user_id": 12,
            "principal": {
                "kind": "user",
                "subject_id": "wrong-owner",
                "owner_user_id": 11,
                "tenant_id": null,
                "scopes": []
            },
            "now_ms": 3_500
        }),
        Some("wrong-principal-command"),
    );
    assert_eq!(
        execute(&mut database, &wrong_principal, 3_500).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    assert_eq!(execute(&mut database, &list, 3_600).unwrap(), remaining);
}

fn attempt_create_command() -> Request {
    request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": "fault-create-conversation",
            "turn_id": "fault-create-turn",
            "user_id": 11,
            "command_id": "fault-create-idempotency",
            "operation": "regenerate",
            "dispatch_mode": "conversation_executor",
            "target_actor": "assistant",
            "target_kind": "reply",
            "expected_projection_revision": 1,
            "config": {}
        }),
        Some("fault-create-command"),
    )
}

fn seeded_attempt_create_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        &database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: "fault-create-conversation".to_owned(),
            actor: "assistant".to_owned(),
            status: "completed".to_owned(),
            projection_json:
                br#"{"content":"done","thinking":"trace","segments":[],"toolRounds":[]}"#.to_vec(),
            projection_timestamp: None,
            settlement_json: br#"{"outcome":"completed","resumeOptions":[]}"#.to_vec(),
            lane_id: "main".to_owned(),
            command_id: "fault-create-seed".to_owned(),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: "fault-create-turn".to_owned(),
            attempt_id: Some("fault-create-old-attempt".to_owned()),
            created_at_ms: 1_000,
            committed_at_ms: 1_000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Fault create".to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
            },
        },
    )
    .unwrap();
    database.commit(seed).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_attempt_create_replay_converges(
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
    let result = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(result["turn"]["status"], "pending");
    assert_eq!(result["turn"]["projectionRevision"], 2);
    assert_eq!(result["attempt"]["operation"], "regenerate");
    assert_eq!(result["streamCursor"], 1);
    let events = execute(
        &mut recovered,
        &request(
            "turn.events.list",
            11,
            json!({
                "attempt_id": result["attempt"]["attemptId"],
                "user_id": 11,
                "projection_mode": "patch"
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(events.as_array().unwrap().len(), 1);
    assert_eq!(events[0]["type"], "status_changed");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

fn attempt_dispatch_worker_command() -> Request {
    request(
        "turn.attempt.dispatch_worker",
        11,
        json!({
            "attempt_id": deterministic_attempt_id_for_test(
                "fault-create-conversation",
                "fault-create-turn",
                "fault-create-idempotency"
            ),
            "user_id": 11,
            "principal": {
                "kind": "user",
                "subject_id": "fault-user",
                "owner_user_id": 11,
                "tenant_id": null,
                "scopes": []
            },
            "now_ms": 2_000
        }),
        Some("fault-dispatch-worker-command"),
    )
}

fn deterministic_attempt_id_for_test(
    conversation_id: &str,
    turn_id: &str,
    command_id: &str,
) -> String {
    let request = request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": conversation_id,
            "turn_id": turn_id,
            "user_id": 11,
            "command_id": command_id,
            "operation": "continue",
            "expected_projection_revision": 1
        }),
        Some("attempt-id-probe"),
    );
    let negotiated = NegotiatedProtocol {
        protocol_version: PROTOCOL_VERSION,
        schema_id: STORAGE_SCHEMA_VERSION,
    };
    let scope = AuthenticatedScope {
        owner_id: 11,
        tenant_id: Some(7),
    };
    let admitted = admit_request(&request, negotiated, scope, 1).unwrap();
    deterministic_attempt_id(admitted, conversation_id, turn_id, command_id).unwrap()
}

fn seeded_attempt_dispatch_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = seeded_attempt_create_database(vfs.clone());
    execute(&mut database, &attempt_create_command(), 1_100).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_attempt_dispatch_replay_converges(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let command = attempt_dispatch_worker_command();
    let dispatched = execute(&mut recovered, &command, 3_000).unwrap();
    let attempt_id = command.payload.as_slice();
    let attempt_id = serde_json::from_slice::<Value>(attempt_id).unwrap()["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let task_id = format!("conversation-attempt:{attempt_id}");
    assert_eq!(dispatched["attempt"]["taskId"], task_id);
    assert_eq!(dispatched["job"]["taskId"], task_id);
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "worker_job.get",
                11,
                json!({"task_id": task_id, "user_id": 11}),
                None,
            ),
            3_001,
        )
        .unwrap()["payload"]["attemptId"],
        attempt_id
    );
    assert_eq!(
        execute(
            &mut recovered,
            &request(
                "turn.attempt.dispatchable.list",
                99,
                json!({"created_before_ms": 10_000}),
                None,
            ),
            3_002,
        )
        .unwrap(),
        json!([])
    );
}

fn certify_attempt_dispatch_faults() {
    let command = attempt_dispatch_worker_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_attempt_dispatch_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_dispatch_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_attempt_dispatch_replay_converges(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_dispatch_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_attempt_dispatch_replay_converges(vfs);
    }
}

#[test]
fn every_attempt_worker_dispatch_commit_fault_recovers_one_atomic_prefix() {
    certify_attempt_dispatch_faults();
}

#[test]
fn every_attempt_create_commit_fault_recovers_one_complete_attempt_prefix() {
    let command = attempt_create_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_attempt_create_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_create_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_attempt_create_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_create_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_attempt_create_replay_converges(vfs, &command);
    }
}

#[test]
fn settled_turn_append_can_atomically_create_its_conversation_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[82; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap();
    let append = request(
        "turn.append_settled",
        21,
        json!({
            "conversation_id": "created-with-turn",
            "user_id": 21,
            "command_id": "created-with-turn-command",
            "actor": "human",
            "projection": {"text": "hello"},
            "turn_id": "created-with-turn-id",
            "conversation_defaults": {
                "allowCreate": true,
                "title": "Imported",
                "createdAt": 7,
                "settings": {"model": "m1", "activeTaskId": "must-not-persist"}
            }
        }),
        Some("created-with-turn-receipt"),
    );
    assert_eq!(
        execute(&mut database, &append, 8_000).unwrap()["conversationRevision"],
        1
    );
    let get = request(
        "conversation.get",
        21,
        json!({"conv_id": "created-with-turn", "user_id": 21}),
        None,
    );
    let conversation = execute(&mut database, &get, 9_000).unwrap();
    assert_eq!(conversation["metadata"]["title"], "Imported");
    assert_eq!(conversation["metadata"]["created_at"], 7);
    assert_eq!(conversation["metadata"]["updated_at"], 8_000);
    assert_eq!(conversation["metadata"]["msg_count"], 1);
    assert_eq!(conversation["metadata"]["rev"], 1);
    assert_eq!(
        conversation["metadata"]["settings"],
        json!({"model": "m1", "preset": "m1"})
    );
}

#[test]
fn turn_delete_removes_branch_closure_and_publishes_delta_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for (command_id, actor, lane_id, turn_id, projection) in [
        (
            "append-parent",
            "human",
            "main",
            "parent",
            json!({"content": "parent", "_branchLanes": [{"laneId": "branch-a"}]}),
        ),
        (
            "append-child",
            "assistant",
            "branch-a",
            "branch-child",
            json!({"content": "child"}),
        ),
        (
            "append-tail",
            "human",
            "main",
            "tail",
            json!({"content": "tail"}),
        ),
    ] {
        let append = request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "command_id": command_id,
                "actor": actor,
                "lane_id": lane_id,
                "projection": projection,
                "turn_id": turn_id,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Delete",
                    "settings": {}
                }
            }),
            Some(command_id),
        );
        execute(&mut database, &append, 1_000).unwrap();
    }
    let encode_text = |output: &mut Vec<u8>, value: &str| {
        output.extend_from_slice(&(value.len() as u16).to_be_bytes());
        output.extend_from_slice(value.as_bytes());
    };
    let mut conversation_prefix = Vec::new();
    encode_text(&mut conversation_prefix, "delete-conversation");
    let mut ancient_tombstone = conversation_prefix.clone();
    ancient_tombstone.extend_from_slice(&1_u64.to_be_bytes());
    ancient_tombstone.extend_from_slice(b"ancient");
    let mut ancient_age = 1_u64.to_be_bytes().to_vec();
    encode_text(&mut ancient_age, "delete-conversation");
    encode_text(&mut ancient_age, "ancient");
    let mut stale = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for key in [
        EntityKey::new(
            7,
            11,
            crate::generated_tofudb_ir::TURN_TOMBSTONE_NAMESPACE,
            &ancient_tombstone,
        )
        .unwrap(),
        EntityKey::new(
            7,
            11,
            crate::generated_tofudb_ir::TURN_TOMBSTONE_AGE_INDEX_NAMESPACE,
            &ancient_age,
        )
        .unwrap(),
    ] {
        database.entity_put(&mut stale, key, Vec::new()).unwrap();
    }
    database
        .entity_put(
            &mut stale,
            EntityKey::new(
                7,
                crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
                crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
                b"ancient",
            )
            .unwrap(),
            11_u64.to_be_bytes().to_vec(),
        )
        .unwrap();
    database.commit(stale).unwrap();
    database
        .configure_logical_outbox(&[83; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    let child_attempt = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "turn_id": "branch-child"
            }),
            None,
        ),
        1_100,
    )
    .unwrap()["currentAttemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let delete = request(
        "turn.delete",
        11,
        json!({
            "conversation_id": "delete-conversation",
            "user_id": 11,
            "turn_ids": ["parent"]
        }),
        Some("delete-parent"),
    );
    let delete_now = 7 * 24 * 60 * 60 * 1_000 + 2_000;
    assert_eq!(
        execute(&mut database, &delete, delete_now).unwrap(),
        json!({
            "deletedTurnIds": ["branch-child", "parent"],
            "conversationRevision": 4
        })
    );
    let remaining = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id": "delete-conversation", "user_id": 11}),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["turnId"], "tail");
    let conversation = execute(
        &mut database,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "delete-conversation", "user_id": 11}),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(conversation["metadata"]["rev"], 4);
    assert_eq!(conversation["metadata"]["msg_count"], 1);
    assert_eq!(conversation["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.attempt.get",
                11,
                json!({"attempt_id": child_attempt, "user_id": 11}),
                None,
            ),
            2_002,
        )
        .unwrap(),
        Value::Null
    );
    let delta = execute(
        &mut database,
        &request(
            "turn.list_delta",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "since_ms": 0
            }),
            None,
        ),
        2_003,
    )
    .unwrap();
    assert_eq!(delta["turns"], json!([remaining[0]]));
    assert_eq!(delta["deletedTurnIds"], json!(["branch-child", "parent"]));
    let mut claim_read = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let ancient_claim = EntityKey::new(
        7,
        crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
        crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
        b"ancient",
    )
    .unwrap();
    assert!(database
        .entity_get(&mut claim_read, &ancient_claim)
        .unwrap()
        .is_none());
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "after": 3
            }),
            None,
        ),
        2_004,
    )
    .unwrap();
    assert_eq!(changes["head"], 4);
    assert_eq!(changes["events"][0]["type"], "turn.deleted");
    assert_eq!(
        changes["events"][0]["payload"]["deletedTurnIds"],
        json!(["branch-child", "parent"])
    );
    let empty_branch_page = execute(
        &mut database,
        &request(
            "turn.sync.page",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "lane_id": "branch-a",
                "sync_sequence": 4
            }),
            None,
        ),
        2_005,
    )
    .unwrap();
    assert_eq!(empty_branch_page["totalTurns"], 0);
    assert_eq!(empty_branch_page["turns"], json!([]));
    let recreated_branch = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "command_id": "append-recreated-branch",
                "actor": "assistant",
                "lane_id": "branch-a",
                "projection": {"content": "recreated branch"},
                "turn_id": "recreated-branch"
            }),
            Some("append-recreated-branch"),
        ),
        delete_now + 50,
    )
    .unwrap();
    assert_eq!(recreated_branch["turn"]["ordinal"], 1);
    assert_eq!(recreated_branch["turn"]["parentTurnId"], Value::Null);
    let after_delete = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "command_id": "append-after-delete",
                "actor": "human",
                "projection": {"content": "after delete"},
                "turn_id": "after-delete"
            }),
            Some("append-after-delete"),
        ),
        delete_now + 100,
    )
    .unwrap();
    assert_eq!(after_delete["turn"]["ordinal"], 2);
    assert_eq!(after_delete["turn"]["parentTurnId"], "tail");
    let main_page = execute(
        &mut database,
        &request(
            "turn.sync.page",
            11,
            json!({
                "conversation_id": "delete-conversation",
                "user_id": 11,
                "lane_id": "main",
                "sync_sequence": 6
            }),
            None,
        ),
        delete_now + 101,
    )
    .unwrap();
    assert_eq!(main_page["totalTurns"], 2);
    assert_eq!(
        main_page["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|turn| turn["ordinal"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
}

#[test]
fn turn_projection_update_cas_rekeys_lane_delta_and_compact_replay_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[84; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "edit-conversation",
                "user_id": 11,
                "command_id": "append-editable",
                "actor": "assistant",
                "projection": {
                    "content": "hello",
                    "segments": [{"text": "hello"}],
                    "toolRounds": []
                },
                "turn_id": "editable",
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Edit",
                    "settings": {}
                }
            }),
            Some("append-editable"),
        ),
        1_000,
    )
    .unwrap();
    let update = request(
        "turn.projection.update",
        11,
        json!({
            "conversation_id": "edit-conversation",
            "user_id": 11,
            "turn_id": "editable",
            "expected_projection_revision": 1,
            "projection": {
                "content": "hello!",
                "segments": [{"text": "hello!"}],
                "toolRounds": [{"toolCallId": "call-1", "status": "done"}],
                "role": "forged",
                "provider_id": "provider-a"
            }
        }),
        Some("update-editable"),
    );
    let updated = execute(&mut database, &update, 2_000).unwrap();
    assert_eq!(updated["conversationRevision"], 2);
    assert_eq!(updated["turn"]["projectionRevision"], 2);
    assert_eq!(updated["turn"]["projection"]["content"], "hello!");
    assert_eq!(updated["turn"]["projection"]["providerId"], "provider-a");
    assert!(updated["turn"]["projection"].get("role").is_none());

    let lane = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({
                "conversation_id": "edit-conversation",
                "user_id": 11,
                "lane_id": "main"
            }),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(lane[0], updated["turn"]);
    let delta = execute(
        &mut database,
        &request(
            "turn.list_delta",
            11,
            json!({
                "conversation_id": "edit-conversation",
                "user_id": 11,
                "since_ms": 1_500,
                "known_revisions": {"editable": 1}
            }),
            None,
        ),
        2_002,
    )
    .unwrap();
    assert_eq!(delta["turns"], json!([updated["turn"]]));
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "edit-conversation",
                "user_id": 11,
                "after": 1
            }),
            None,
        ),
        2_003,
    )
    .unwrap();
    assert_eq!(changes["head"], 2);
    assert_eq!(changes["events"][0]["type"], "turn.patch");
    assert_eq!(changes["events"][0]["turnId"], "editable");
    assert!(changes["events"][0].get("attemptId").is_none());
    assert_eq!(
        changes["events"][0]["payload"]["turnPatches"][0]["projectionPatch"]["operations"],
        json!([
            {"op": "set", "path": ["providerId"], "value": "provider-a"},
            {"op": "append_text", "path": ["content"], "value": "!"},
            {"op": "append_text", "path": ["segments", 0, "text"], "value": "!"},
            {"op": "append", "path": ["toolRounds"], "value": [{"toolCallId": "call-1", "status": "done"}]}
        ])
    );
    assert!(changes["events"][0]["payload"].get("turns").is_none());
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );
    assert_eq!(
        execute(&mut database, &update, 2_100).unwrap_err(),
        SemanticExecutionError::TurnProjectionStale
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        2
    );
}

#[test]
fn turn_branch_lifecycle_removes_nested_lane_with_one_compact_patch() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[84; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "command_id": "branch-parent-append",
                "actor": "human",
                "projection": {"content": "parent"},
                "turn_id": "branch-parent",
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Branches",
                    "settings": {}
                }
            }),
            Some("branch-parent-append"),
        ),
        1_000,
    )
    .unwrap();
    let created = execute(
        &mut database,
        &request(
            "turn.branch.create",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "parent_turn_id": "branch-parent",
                "expected_projection_revision": 1,
                "title": "Alternative",
                "kind": "comparison",
                "anchor_text": "anchor",
                "parent_selection": "selected"
            }),
            Some("create-outer-branch"),
        ),
        2_000,
    )
    .unwrap();
    let lane_id = created["lane"]["laneId"].as_str().unwrap().to_owned();
    assert!(lane_id.starts_with("lane_"));
    assert_eq!(created["conversationRevision"], 2);
    assert_eq!(created["turn"]["projectionRevision"], 2);
    assert_eq!(created["lane"]["parentTurnId"], "branch-parent");
    assert_eq!(created["lane"]["icon"], "⑂");

    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "command_id": "branch-child-append",
                "actor": "assistant",
                "lane_id": lane_id,
                "projection": {"content": "child"},
                "turn_id": "branch-child"
            }),
            Some("branch-child-append"),
        ),
        3_000,
    )
    .unwrap();
    let nested = execute(
        &mut database,
        &request(
            "turn.branch.create",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "parent_turn_id": "branch-child",
                "expected_projection_revision": 1
            }),
            Some("create-nested-branch"),
        ),
        4_000,
    )
    .unwrap();
    let nested_lane_id = nested["lane"]["laneId"].as_str().unwrap().to_owned();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "command_id": "nested-child-append",
                "actor": "assistant",
                "lane_id": nested_lane_id,
                "projection": {"content": "nested"},
                "turn_id": "nested-child"
            }),
            Some("nested-child-append"),
        ),
        5_000,
    )
    .unwrap();
    let deleted = execute(
        &mut database,
        &request(
            "turn.branch.delete",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "parent_turn_id": "branch-parent",
                "lane_id": lane_id
            }),
            Some("delete-outer-branch"),
        ),
        6_000,
    )
    .unwrap();
    assert_eq!(deleted["deletedLaneId"], lane_id);
    assert_eq!(
        deleted["deletedTurnIds"],
        json!(["branch-child", "nested-child"])
    );
    assert_eq!(deleted["conversationRevision"], 6);
    assert_eq!(deleted["turn"]["projectionRevision"], 3);
    assert_eq!(deleted["turn"]["projection"]["_branchLanes"], json!([]));

    let conversation = execute(
        &mut database,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "branch-conversation", "user_id": 11}),
            None,
        ),
        6_001,
    )
    .unwrap();
    assert_eq!(conversation["metadata"]["rev"], 6);
    assert_eq!(conversation["metadata"]["msg_count"], 1);
    assert_eq!(conversation["messages"].as_array().unwrap().len(), 1);
    assert_eq!(conversation["messages"][0]["content"], "parent");
    assert_eq!(conversation["messages"][0]["_projectionRevision"], 3);
    assert_eq!(conversation["messages"][0]["_branchLanes"], json!([]));
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "after": 5
            }),
            None,
        ),
        6_002,
    )
    .unwrap();
    assert_eq!(changes["head"], 6);
    assert_eq!(changes["events"].as_array().unwrap().len(), 1);
    assert_eq!(changes["events"][0]["type"], "turn.patch");
    assert_eq!(
        changes["events"][0]["payload"]["deletedTurnIds"],
        json!(["branch-child", "nested-child"])
    );
    assert_eq!(
        changes["events"][0]["payload"]["turnPatches"][0]["targetProjectionRevision"],
        3
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        6
    );
    let empty = execute(
        &mut database,
        &request(
            "turn.branch.create",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "parent_turn_id": "branch-parent",
                "expected_projection_revision": 3
            }),
            Some("create-empty-branch"),
        ),
        7_000,
    )
    .unwrap();
    let empty_lane_id = empty["lane"]["laneId"].as_str().unwrap();
    let empty_deleted = execute(
        &mut database,
        &request(
            "turn.branch.delete",
            11,
            json!({
                "conversation_id": "branch-conversation",
                "user_id": 11,
                "parent_turn_id": "branch-parent",
                "lane_id": empty_lane_id
            }),
            Some("delete-empty-branch"),
        ),
        8_000,
    )
    .unwrap();
    assert_eq!(empty_deleted["deletedTurnIds"], json!([]));
    assert_eq!(empty_deleted["conversationRevision"], 8);
    assert_eq!(empty_deleted["turn"]["projectionRevision"], 5);
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        8
    );
}

#[test]
fn tenant_global_turn_claim_serializes_concurrent_cross_owner_appends() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for (owner_user_id, conversation_id) in [(11, "owner-a"), (12, "owner-b")] {
        let mut transaction = database
            .begin_with_identity_claim_scopes(7, owner_user_id)
            .unwrap();
        crate::conversation_header::create(
            &database,
            &mut transaction,
            &crate::conversation_header::CreateRequest {
                conversation_id: conversation_id.to_owned(),
                title: conversation_id.to_owned(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1,
                updated_at_ms: 1,
                committed_at_ms: 1,
            },
        )
        .unwrap();
        database.commit(transaction).unwrap();
    }

    let append_request = |conversation_id: &str| crate::turn::AppendSettledRequest {
        conversation_id: conversation_id.to_owned(),
        actor: "human".to_owned(),
        status: "completed".to_owned(),
        projection_json: b"{}".to_vec(),
        projection_timestamp: None,
        settlement_json: b"{}".to_vec(),
        lane_id: "main".to_owned(),
        command_id: format!("append-{conversation_id}"),
        kind: "fixture".to_owned(),
        run_id: String::new(),
        turn_id: "tenant-global-turn".to_owned(),
        attempt_id: None,
        created_at_ms: 2,
        committed_at_ms: 2,
        defaults: crate::conversation_header::TurnDefaults {
            allow_create: false,
            title: "unused".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: 2,
        },
    };
    let mut owner_a = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let mut owner_b = database.begin_with_identity_claim_scopes(7, 12).unwrap();
    crate::turn::append_settled(&database, &mut owner_a, &append_request("owner-a")).unwrap();
    crate::turn::append_settled(&database, &mut owner_b, &append_request("owner-b")).unwrap();
    database.commit(owner_a).unwrap();
    assert_eq!(
        database.commit(owner_b).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    let owner_a_list = request(
        "turn.list",
        11,
        json!({"conversation_id": "owner-a", "user_id": 11}),
        None,
    );
    let owner_b_list = request(
        "turn.list",
        12,
        json!({"conversation_id": "owner-b", "user_id": 12}),
        None,
    );
    assert_eq!(
        execute(&mut database, &owner_a_list, 3)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(execute(&mut database, &owner_b_list, 3)
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn conversation_list_crosses_range_pages_without_n_plus_one_point_reads() {
    let vfs = prepared_vfs();
    let data_dir = std::path::Path::new("/data");
    let mut database = AuthorityDatabase::initialize_with_vfs(data_dir, vfs.clone()).unwrap();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for index in 0..=1_000 {
        let conversation_id = format!("conversation-{index:04}");
        crate::conversation_header::create(
            &database,
            &mut transaction,
            &crate::conversation_header::CreateRequest {
                conversation_id: conversation_id.clone(),
                title: conversation_id,
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
                committed_at_ms: 1_000,
            },
        )
        .unwrap();
    }
    database.commit(transaction).unwrap();
    database.checkpoint_for_test().unwrap();
    drop(database);
    vfs.crash().unwrap();

    let mut database = AuthorityDatabase::open_with_vfs(data_dir, vfs.clone()).unwrap();
    vfs.arm_fault(None).unwrap();
    let small_list = request(
        "conversation.list",
        11,
        json!({"user_id": 11, "include_messages": false, "limit": 50}),
        None,
    );
    let small_documents = execute(&mut database, &small_list, 2_000).unwrap();
    let small_reads = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    drop(database);
    let mut database = AuthorityDatabase::open_with_vfs(data_dir, vfs.clone()).unwrap();
    vfs.arm_fault(None).unwrap();

    let list = request(
        "conversation.list",
        11,
        json!({"user_id": 11, "include_messages": false, "limit": 1_001}),
        None,
    );
    let documents = execute(&mut database, &list, 2_000).unwrap();
    let full_reads = vfs
        .trace()
        .unwrap()
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    let documents = documents.as_array().unwrap();
    assert_eq!(documents.len(), 1_001);
    assert_eq!(documents[0]["metadata"]["id"], "conversation-1000");
    assert_eq!(documents[1_000]["metadata"]["id"], "conversation-0000");
    assert_eq!(small_documents.as_array().unwrap(), &documents[..50]);
    assert!(
            small_reads * 4 < full_reads,
            "a cold 50-row page must avoid reading the 1,001-row catalog: small={small_reads}, full={full_reads}"
        );

    drop(database);
    let mut database = AuthorityDatabase::open_with_vfs(data_dir, vfs.clone()).unwrap();
    vfs.arm_fault(None).unwrap();
    let catalog = request(
        "conversation.list",
        11,
        json!({"user_id": 11, "catalog_page": true, "limit": 50}),
        None,
    );
    let page = execute(&mut database, &catalog, 2_000).unwrap();
    let catalog_trace = vfs.trace().unwrap();
    let catalog_reads = catalog_trace
        .iter()
        .filter(|operation| **operation == Operation::Read)
        .count();
    assert_eq!(page["items"].as_array().unwrap(), &documents[..50]);
    assert_eq!(page["total_count"], 1_001);
    assert_eq!(page["has_more"], true);
    assert!(!catalog_trace.contains(&Operation::Write));
    assert!(
            catalog_reads * 4 < full_reads,
            "a cold catalog page must read only its results and has_more witness: catalog={catalog_reads}, full={full_reads}"
        );
    eprintln!(
            "cold conversation reads: list50={small_reads}, catalog50={catalog_reads}, list1001={full_reads}"
        );
    let following_page = request(
        "conversation.list",
        11,
        json!({"user_id": 11, "catalog_page": true, "limit": 1_000,
                "before_updated_at": 1_000, "before_id": "conversation-0951"}),
        None,
    );
    let remaining = execute(&mut database, &following_page, 2_000).unwrap();
    assert_eq!(remaining["items"].as_array().unwrap(), &documents[50..]);
    assert_eq!(remaining["total_count"], 1_001);
    assert_eq!(remaining["has_more"], false);

    let filtered_list = request(
        "conversation.list",
        11,
        json!({"user_id": 11, "include_messages": false, "limit": 1,
                "title_contains": "conversation-0000"}),
        None,
    );
    let filtered = execute(&mut database, &filtered_list, 2_000).unwrap();
    assert_eq!(filtered.as_array().unwrap(), &documents[1_000..]);
}

#[test]
fn device_policy_lifecycle_witness_survives_removal_and_version_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(dir.path()).unwrap();
    let node = |credential: &str, command: &str| {
        request(
            "record.put",
            11,
            json!({"namespace": "desktop.node.v1", "key": "11:n",
                    "expected_version": 0, "value": {"owner": 11, "nodeId": "n",
                        "credentialId": credential, "state": "active"}}),
            Some(command),
        )
    };
    let commit = |revision, witnesses, value, command: &str| {
        request(
            "record.device_policy_commit",
            11,
            json!({"owner": 11,
                    "expected_version": revision, "nodes": witnesses, "check_only": false,
                    "value": value}),
            Some(command),
        )
    };
    let witness = json!({"id": "n", "version": 1, "credential": "original", "active": true});
    let mut deletion = witness.clone();
    deletion["next"] = Value::Null;
    let empty = json!({"owner": 11, "ceilings": {}, "defaults": {}});
    let elevated = json!({"owner": 11, "ceilings": {"n": {"exec": true}}});
    execute(&mut db, &node("original", "original"), 1_000).unwrap();
    let write = commit(0, json!([witness]), elevated.clone(), "write-first");
    assert_eq!(execute(&mut db, &write, 2_000).unwrap()["version"], 1);
    let stale_delete = commit(0, json!([deletion]), empty.clone(), "stale-delete");
    assert_eq!(
        execute(&mut db, &stale_delete, 3_000).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let delete = commit(1, json!([deletion]), empty.clone(), "delete");
    assert_eq!(execute(&mut db, &delete, 4_000).unwrap()["version"], 2);
    let late = commit(2, json!([witness]), elevated, "late");
    assert_eq!(
        execute(&mut db, &late, 5_000).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    execute(&mut db, &node("replacement", "replacement"), 6_000).unwrap();
    assert_eq!(
        execute(&mut db, &late, 7_000).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    drop(db);
    let mut db = AuthorityDatabase::open(dir.path()).unwrap();
    let read = request(
        "record.get",
        11,
        json!({"namespace": "desktop.device_policy.v1", "key": "11"}),
        None,
    );
    assert_eq!(execute(&mut db, &read, 8_000).unwrap()["value"], empty);
    let replacement = json!({"id":"n", "version":1, "credential":"replacement", "active":true});
    let defaults = json!({"owner":11, "ceilings":{}, "defaults":{"server":"n"}});
    let select = commit(2, json!([replacement]), defaults.clone(), "default");
    assert_eq!(execute(&mut db, &select, 9_000).unwrap()["version"], 3);
    let mut check = commit(3, json!([replacement]), empty.clone(), "check");
    let mut payload: Value = serde_json::from_slice(&check.payload).unwrap();
    payload["check_only"] = json!(true);
    check.payload = serde_json::to_vec(&payload).unwrap();
    assert_eq!(execute(&mut db, &check, 10_000).unwrap()["version"], 3);
    assert_eq!(execute(&mut db, &read, 10_001).unwrap()["value"], defaults);

    let target_row = request(
        "record.put",
        11,
        json!({"namespace":"desktop.node.v1",
            "key":"11:new", "expected_version":0, "value":{"owner":11,"nodeId":"new",
                "credentialId":"target","state":"active"}}),
        Some("target"),
    );
    execute(&mut db, &target_row, 11_000).unwrap();
    let mut retire = replacement;
    retire["next"] = Value::Null;
    let mut target = json!({"id":"new", "version":1, "credential":"wrong", "active":true});
    let transferred = json!({"owner":11,"ceilings":{},"defaults":{"server":"new"}});
    let failed = commit(
        3,
        json!([retire, target]),
        transferred.clone(),
        "bad-transfer",
    );
    assert_eq!(
        execute(&mut db, &failed, 12_000).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let old = request(
        "record.get",
        11,
        json!({"namespace":"desktop.node.v1","key":"11:n"}),
        None,
    );
    assert_eq!(
        execute(&mut db, &old, 12_001).unwrap()["value"]["credentialId"],
        "replacement"
    );
    assert_eq!(execute(&mut db, &read, 12_002).unwrap()["value"], defaults);
    target["credential"] = json!("target");
    let transfer = commit(3, json!([retire, target]), transferred.clone(), "transfer");
    assert_eq!(execute(&mut db, &transfer, 13_000).unwrap()["version"], 4);
    drop(db);
    let mut db = AuthorityDatabase::open(dir.path()).unwrap();
    assert_eq!(execute(&mut db, &old, 14_000).unwrap(), Value::Null);
    assert_eq!(
        execute(&mut db, &read, 14_001).unwrap()["value"],
        transferred
    );
}

#[test]
fn record_domain_matches_version_cas_prefix_order_owner_scope_and_blob_reopen() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database
            .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
            .unwrap();
        let missing = request(
            "record.get",
            11,
            json!({"namespace": "contract", "key": "a"}),
            None,
        );
        assert_eq!(
            execute(&mut database, &missing, 1_000).unwrap(),
            Value::Null
        );

        let large_value = "值".repeat(10_000);
        let put_a = request(
            "record.put",
            11,
            json!({"namespace": "contract", "key": "a", "value": large_value.clone()}),
            Some("record-put-a"),
        );
        let first = execute(&mut database, &put_a, 2_000).unwrap();
        assert_eq!(
            first,
            json!({"key": "a", "version": 1, "updated_at_ms": 2000})
        );
        assert_eq!(execute(&mut database, &put_a, 9_000).unwrap(), first);

        for (key, command) in [("aa", "record-put-aa"), ("b", "record-put-b")] {
            let put = request(
                "record.put",
                11,
                json!({"namespace": "contract", "key": key, "value": key}),
                Some(command),
            );
            execute(&mut database, &put, 3_000).unwrap();
        }
        let list = request(
            "record.list",
            11,
            json!({"namespace": "contract", "prefix": "a", "limit": 10}),
            None,
        );
        let listed = execute(&mut database, &list, 4_000).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 2);
        assert_eq!(listed[0]["key"], "a");
        assert_eq!(listed[1]["key"], "aa");
        assert_eq!(listed[0]["value"], large_value);

        let foreign_get = request(
            "record.get",
            12,
            json!({"namespace": "contract", "key": "a"}),
            None,
        );
        assert_eq!(
            execute(&mut database, &foreign_get, 4_100).unwrap(),
            Value::Null
        );

        let stale = request(
            "record.put",
            11,
            json!({"namespace": "contract", "key": "a", "value": 2, "expected_version": 0}),
            Some("record-stale"),
        );
        assert_eq!(
            execute(&mut database, &stale, 5_000).unwrap_err(),
            SemanticExecutionError::ConflictFence(crate::semantic_executor::VERSION_CONFLICT)
        );
        let delete = request(
            "record.delete",
            11,
            json!({"namespace": "contract", "key": "aa", "expected_version": 1}),
            Some("record-delete-aa"),
        );
        assert_eq!(
            execute(&mut database, &delete, 6_000).unwrap(),
            json!({"deleted": true})
        );
        assert_eq!(
            execute(&mut database, &delete, 7_000).unwrap(),
            json!({"deleted": true})
        );
        assert_eq!(
            database.logical_outbox_status(7, 11).unwrap().last_sequence,
            4
        );
    }
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    reopened
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
        .unwrap();
    let get_a = request(
        "record.get",
        11,
        json!({"namespace": "contract", "key": "a"}),
        None,
    );
    assert_eq!(
        execute(&mut reopened, &get_a, 8_000).unwrap()["value"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        10_000
    );
    let unsupported = request(
        "record.list",
        11,
        json!({"namespace": "task_results", "key": "task"}),
        None,
    );
    assert_eq!(
        execute(&mut reopened, &unsupported, 8_100).unwrap_err(),
        SemanticExecutionError::UnsupportedOperation
    );
}
