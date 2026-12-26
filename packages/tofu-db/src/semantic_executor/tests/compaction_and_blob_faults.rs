//! Domain semantic-executor tests: compaction and blob faults.

use super::*;

fn turn_compaction_fault_request() -> Request {
    request(
        "turn.compact",
        11,
        json!({
            "conversation_id": "fault-compact-conversation",
            "user_id": 11,
            "expected_conversation_revision": 3,
            "summary_turn_id": "fault-compact-summary",
            "summary_projection": {
                "content": "folded history",
                "thinking": "",
                "segments": [],
                "toolRounds": [],
                "compaction": {"blockId": "compaction"}
            },
            "delete_turn_ids": ["fault-compact-t1"],
            "projection_updates": [{
                "turn_id": "fault-compact-t2",
                "expected_projection_revision": 1,
                "projection": {
                    "content": "retained",
                    "thinking": "",
                    "segments": [],
                    "toolRounds": []
                }
            }],
            "insert_after_turn_id": "fault-compact-t0",
            "insert_before_turn_id": "fault-compact-t2"
        }),
        Some("fault-turn-compact"),
    )
}

fn seeded_turn_compaction_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    seeded_turn_compaction_database_with_settings(vfs, json!({}))
}

fn seeded_turn_compaction_database_with_settings(
    vfs: std::sync::Arc<DeterministicVfs>,
    settings: Value,
) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    for (ordinal, turn_id) in [
        (0_u64, "fault-compact-t0"),
        (1, "fault-compact-t1"),
        (2, "fault-compact-t2"),
    ] {
        execute(
            &mut database,
            &request(
                "turn.append_settled",
                11,
                json!({
                    "conversation_id": "fault-compact-conversation",
                    "user_id": 11,
                    "command_id": format!("fault-compact-append-{ordinal}"),
                    "actor": "human",
                    "projection": {"content": format!("turn {ordinal}")},
                    "turn_id": turn_id,
                    "conversation_defaults": {
                        "allowCreate": true,
                        "title": "Fault Compact",
                        "settings": settings
                    }
                }),
                Some(&format!("fault-compact-append-{ordinal}")),
            ),
            1_000 + ordinal,
        )
        .unwrap();
    }
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_turn_compaction_replay_converges(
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
    let replay = execute(&mut recovered, command, 2_000).unwrap();
    assert_eq!(replay["applied"], true);
    assert_eq!(replay["conversationRevision"], 4);
    assert_eq!(replay["deletedTurnIds"], json!(["fault-compact-t1"]));
    let turns = execute(
        &mut recovered,
        &request(
            "turn.list",
            11,
            json!({
                "conversation_id": "fault-compact-conversation",
                "user_id": 11
            }),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 3);
    assert_eq!(turns[0]["turnId"], "fault-compact-t0");
    assert_eq!(turns[1]["turnId"], "fault-compact-summary");
    assert_eq!(turns[2]["turnId"], "fault-compact-t2");
    assert_eq!(turns[2]["parentTurnId"], "fault-compact-summary");
    assert_eq!(turns[2]["projectionRevision"], 2);
}

#[test]
fn turn_compaction_preserves_large_summary_and_retained_projection_after_reopen() {
    let content = "c".repeat(9 * 1024 * 1024);
    let mut command = turn_compaction_fault_request();
    let mut payload: Value = serde_json::from_slice(&command.payload).unwrap();
    payload["summary_projection"]["content"] = json!(content);
    payload["projection_updates"][0]["projection"]["content"] = json!(content);
    command.payload = serde_json::to_vec(&payload).unwrap();
    let vfs = prepared_vfs();
    let mut database = seeded_turn_compaction_database(vfs.clone());
    let result = execute(&mut database, &command, 2_000).unwrap();
    assert_eq!(result["conversationRevision"], 4);
    drop(database);
    assert_turn_compaction_replay_converges(vfs.clone(), &command);
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    for turn_id in ["fault-compact-summary", "fault-compact-t2"] {
        let turn = execute(
            &mut recovered,
            &request(
                "turn.get",
                11,
                json!({
                    "conversation_id": "fault-compact-conversation", "user_id": 11,
                    "turn_id": turn_id
                }),
                None,
            ),
            2_001,
        )
        .unwrap();
        assert!(
            turn["projection"]["content"].as_str() == Some(content.as_str()),
            "compaction must preserve complete summary and retained Turn content"
        );
    }
}

#[test]
fn turn_compaction_rechecks_project_binding_after_the_planned_revision() {
    use sha2::{Digest, Sha256};

    let project = "/fixture/compaction/project";
    let vfs = prepared_vfs();
    let database = seeded_turn_compaction_database_with_settings(
        vfs.clone(),
        json!({"projectPath": format!("{project}/")}),
    );
    // Reopen without installing the optional logical outbox. The direct
    // commit below isolates the entity read witness from outbox sequence
    // conflicts between commands in the same owner scope.
    drop(database);
    let mut database =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    let view = request(
        "conversation.get",
        11,
        json!({"conv_id": "fault-compact-conversation", "user_id": 11}),
        None,
    );
    let before = execute(&mut database, &view, 1_500).unwrap();
    assert_eq!(before["metadata"]["rev"], 3);
    let compact = turn_compaction_fault_request();
    let admitted = admit_request(
        &compact,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: STORAGE_SCHEMA_VERSION,
        },
        AuthenticatedScope {
            owner_id: 11,
            tenant_id: Some(7),
        },
        1_550,
    )
    .unwrap();
    let compiled = compile_turn(admitted, 1_550).unwrap();
    let [TransactionIrStep::TurnCompact {
        request: prepared, ..
    }] = compiled.steps.as_slice()
    else {
        panic!("expected a single compact step");
    };
    let mut pending = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let response = crate::turn::compact(&database, &mut pending, prepared).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap()["applied"],
        true
    );

    let key = format!("11:{:x}", Sha256::digest(project.as_bytes()));
    let binding = |version, target| {
        request(
            "record.put",
            11,
            json!({
                "namespace": "project.coordination.binding.v1",
                "key": key,
                "expected_version": version,
                "value": {"user_id": 11, "projectPath": project, "conversationId": target}
            }),
            Some(&format!("compaction-binding-{version}")),
        )
    };
    execute(&mut database, &binding(0, "project-router"), 1_600).unwrap();
    // A binding committed after compaction staged its rewrite. The
    // earlier miss must remain a commit witness.
    let conflict = database.commit(pending).unwrap_err();
    assert_eq!(conflict.kind(), io::ErrorKind::WouldBlock, "{conflict}");
    assert_eq!(
        execute(&mut database, &compact, 2_000).unwrap_err().code(),
        "database_conflict"
    );
    assert_eq!(execute(&mut database, &view, 2_001).unwrap(), before);
    execute(&mut database, &binding(1, ""), 3_000).unwrap();
    assert_eq!(
        execute(&mut database, &compact, 3_001).unwrap_err().code(),
        "database_conflict"
    );
    drop(database);
    let mut database =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    assert_eq!(execute(&mut database, &view, 4_000).unwrap(), before);
}

#[test]
fn manual_turn_compaction_finalizes_only_its_owned_pending_archive() {
    let vfs = prepared_vfs();
    let mut database = seeded_turn_compaction_database(vfs.clone());
    let conversation = "fault-compact-conversation";
    let view = request(
        "conversation.get",
        11,
        json!({
            "conv_id": conversation, "user_id": 11
        }),
        None,
    );
    let before = execute(&mut database, &view, 1_300).unwrap();
    let other = "separate-compaction-conversation";
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id":other, "user_id":11,
            }),
            Some("other-compaction-conv"),
        ),
        1_301,
    )
    .unwrap();
    for (archive_id, conv_id) in [("manual-other", other), ("manual-owned", conversation)] {
        let create = request(
            "compaction_archive.create",
            11,
            json!({
                "archive_id": archive_id,
                "conversation_id": conv_id,
                "user_id": 11,
                "trigger": "manual",
                "messages": before["messages"],
                "receipt": {"status":"pending","sourceConversationRevision":3}
            }),
            Some(archive_id),
        );
        execute(&mut database, &create, 1_400).unwrap();
    }
    let archive_view = |archive_id, conv_id| {
        request(
            "compaction_archive.get",
            11,
            json!({
                "archive_id": archive_id, "conversation_id": conv_id, "user_id":11,
                "include_post_messages": true,
            }),
            None,
        )
    };
    let manual = |archive_id, revision, receipt_complete: bool, command_id: &str| {
        let mut command = turn_compaction_fault_request();
        let mut payload: Value = serde_json::from_slice(&command.payload).unwrap();
        payload["expected_conversation_revision"] = json!(revision);
        payload["summary_projection"]["compaction"] =
            json!({"blockId":"compaction", "archiveId":archive_id, "trigger":"manual"});
        payload["manual_archive"] = json!({
            "summary": "folded history",
            "tokens_after": 7,
            "receipt": {"status":"completed","trigger":"manual","summary":{
                "complete":receipt_complete, "accepted":true
            }},
            "post_messages": [{"role":"assistant","content":"folded history"},
                {"role":"user","content":"retained"}]
        });
        command.payload = serde_json::to_vec(&payload).unwrap();
        command.command_id = Some(command_id.to_owned());
        command
    };
    let pending = execute(
        &mut database,
        &archive_view("manual-owned", conversation),
        1_500,
    )
    .unwrap();
    let foreign = execute(&mut database, &archive_view("manual-other", other), 1_500).unwrap();
    let wrong_archive = manual("manual-other", 3, true, "wrong-manual-archive");
    assert_eq!(
        execute(&mut database, &wrong_archive, 1_601)
            .unwrap_err()
            .code(),
        "database_conflict"
    );
    let stale = manual("manual-owned", 2, true, "stale-manual-archive");
    assert_eq!(
        execute(&mut database, &stale, 1_602).unwrap()["applied"],
        false
    );
    let truncated = manual("manual-owned", 3, false, "incomplete-manual-archive");
    assert_eq!(
        execute(&mut database, &truncated, 1_603)
            .unwrap_err()
            .code(),
        "database_protocol_error"
    );
    assert_eq!(execute(&mut database, &view, 1_604).unwrap(), before);
    assert_eq!(
        execute(&mut database, &archive_view("manual-other", other), 1_605).unwrap(),
        foreign
    );
    assert_eq!(
        execute(
            &mut database,
            &archive_view("manual-owned", conversation),
            1_606
        )
        .unwrap(),
        pending
    );

    let accepted = manual("manual-owned", 3, true, "accepted-manual-archive");
    let result = execute(&mut database, &accepted, 1_700).unwrap();
    assert_eq!(result["applied"], true);
    assert_eq!(result["conversationRevision"], 4);
    assert_eq!(execute(&mut database, &accepted, 1_701).unwrap(), result);
    drop(database);
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    let published = execute(
        &mut recovered,
        &archive_view("manual-owned", conversation),
        1_800,
    )
    .unwrap();
    assert_eq!(published["archive"]["receipt"]["status"], "completed");
    assert_eq!(published["postMessages"][0]["content"], "folded history");
    assert_eq!(
        execute(&mut recovered, &view, 1_801).unwrap()["metadata"]["rev"],
        4
    );
}

#[test]
fn every_turn_compaction_commit_fault_recovers_one_complete_graph() {
    let command = turn_compaction_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_turn_compaction_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_turn_compaction_replay_converges(baseline_vfs, &command);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_turn_compaction_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_turn_compaction_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_turn_compaction_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_turn_compaction_replay_converges(vfs, &command);
    }
}

fn seeded_projection_update_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "fault-edit-conversation",
                "user_id": 11,
                "command_id": "fault-edit-append",
                "actor": "assistant",
                "projection": {
                    "content": "before", "toolRounds": [], "timestamp": 100
                },
                "turn_id": "fault-edit-turn",
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Fault Edit",
                    "settings": {}
                }
            }),
            Some("fault-edit-append"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_projection_update_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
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
                "conversation_id": "fault-edit-conversation",
                "user_id": 11,
                "turn_id": "fault-edit-turn"
            }),
            None,
        ),
        3_000,
    )
    .unwrap();
    let lane = execute(
        &mut recovered,
        &request(
            "turn.list",
            11,
            json!({
                "conversation_id": "fault-edit-conversation",
                "user_id": 11,
                "lane_id": "main"
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    let conversation = execute(
        &mut recovered,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "fault-edit-conversation", "user_id": 11}),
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
                "conversation_id": "fault-edit-conversation",
                "user_id": 11,
                "turn_limit": 1
            }),
            None,
        ),
        3_003,
    )
    .unwrap();
    assert_eq!(lane[0], turn);
    assert_eq!(
        conversation["messages"][0]["content"],
        turn["projection"]["content"]
    );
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
                "day_boundaries_ms": [0, 150, 300]
            }),
            None,
        ),
        3_004,
    )
    .unwrap();
    match turn["projectionRevision"].as_u64().unwrap() {
        1 => {
            assert_eq!(turn["projection"]["content"], "before");
            assert_eq!(conversation["metadata"]["rev"], 1);
            assert_eq!(snapshot["syncSequence"], 1);
            assert_eq!(outbox_sequence, 1);
            assert_eq!(activity, json!({"candidate_count": 1, "counts": [1, 0]}));
        }
        2 => {
            assert_eq!(turn["projection"]["content"], "after");
            assert_eq!(conversation["metadata"]["rev"], 2);
            assert_eq!(snapshot["syncSequence"], 2);
            assert_eq!(outbox_sequence, 2);
            assert_eq!(activity, json!({"candidate_count": 1, "counts": [0, 1]}));
        }
        revision => panic!("unexpected recovered projection revision {revision}"),
    }
}

#[test]
fn every_projection_update_commit_fault_recovers_one_complete_state_prefix() {
    let update = request(
        "turn.projection.update",
        11,
        json!({
            "conversation_id": "fault-edit-conversation",
            "user_id": 11,
            "turn_id": "fault-edit-turn",
            "expected_projection_revision": 1,
            "projection": {
                "content": "after", "toolRounds": [], "timestamp": 200
            }
        }),
        Some("fault-edit-update"),
    );
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_projection_update_database(baseline_vfs.clone());
    execute(&mut baseline, &update, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_projection_update_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &update, 2_000);
        drop(database);
        assert_projection_update_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_projection_update_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &update, 2_000);
        drop(database);
        assert_projection_update_recovers_atomic_prefix(vfs);
    }
}

fn seeded_branch_parent_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "fault-branch-conversation",
                "user_id": 11,
                "command_id": "fault-branch-parent-append",
                "actor": "human",
                "projection": {"content": "parent"},
                "turn_id": "fault-branch-parent",
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "Fault Branch",
                    "settings": {}
                }
            }),
            Some("fault-branch-parent-append"),
        ),
        1_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn branch_create_fault_request() -> Request {
    request(
        "turn.branch.create",
        11,
        json!({
            "conversation_id": "fault-branch-conversation",
            "user_id": 11,
            "parent_turn_id": "fault-branch-parent",
            "expected_projection_revision": 1,
            "title": "Fault lane"
        }),
        Some("fault-branch-create"),
    )
}

fn assert_branch_create_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let parent = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "fault-branch-conversation",
                "user_id": 11,
                "turn_id": "fault-branch-parent"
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
            json!({"conv_id": "fault-branch-conversation", "user_id": 11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    let descriptors = parent["projection"]["_branchLanes"]
        .as_array()
        .map(Vec::len)
        .unwrap_or(0);
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    match parent["projectionRevision"].as_u64().unwrap() {
        1 => {
            assert_eq!(descriptors, 0);
            assert_eq!(conversation["metadata"]["rev"], 1);
            assert_eq!(outbox_sequence, 1);
        }
        2 => {
            assert_eq!(descriptors, 1);
            assert_eq!(conversation["metadata"]["rev"], 2);
            assert_eq!(outbox_sequence, 2);
        }
        revision => panic!("unexpected recovered branch-create revision {revision}"),
    }
}

fn seeded_branch_delete_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String) {
    let mut database = seeded_branch_parent_database(vfs.clone());
    let created = execute(&mut database, &branch_create_fault_request(), 2_000).unwrap();
    let lane_id = created["lane"]["laneId"].as_str().unwrap().to_owned();
    execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "fault-branch-conversation",
                "user_id": 11,
                "command_id": "fault-branch-child-append",
                "actor": "assistant",
                "lane_id": lane_id,
                "projection": {"content": "child"},
                "turn_id": "fault-branch-child"
            }),
            Some("fault-branch-child-append"),
        ),
        3_000,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, lane_id)
}

fn branch_delete_fault_request(lane_id: &str) -> Request {
    request(
        "turn.branch.delete",
        11,
        json!({
            "conversation_id": "fault-branch-conversation",
            "user_id": 11,
            "parent_turn_id": "fault-branch-parent",
            "lane_id": lane_id
        }),
        Some("fault-branch-delete"),
    )
}

fn assert_branch_delete_recovers_atomic_prefix(
    vfs: std::sync::Arc<DeterministicVfs>,
    lane_id: &str,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let parent = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "fault-branch-conversation",
                "user_id": 11,
                "turn_id": "fault-branch-parent"
            }),
            None,
        ),
        4_000,
    )
    .unwrap();
    let child = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "fault-branch-conversation",
                "user_id": 11,
                "turn_id": "fault-branch-child"
            }),
            None,
        ),
        4_001,
    )
    .unwrap();
    let lane = execute(
        &mut recovered,
        &request(
            "turn.list",
            11,
            json!({
                "conversation_id": "fault-branch-conversation",
                "user_id": 11,
                "lane_id": lane_id
            }),
            None,
        ),
        4_002,
    )
    .unwrap();
    let conversation = execute(
        &mut recovered,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "fault-branch-conversation", "user_id": 11}),
            None,
        ),
        4_003,
    )
    .unwrap();
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    match parent["projectionRevision"].as_u64().unwrap() {
        2 => {
            assert_eq!(
                parent["projection"]["_branchLanes"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(child["turnId"], "fault-branch-child");
            assert_eq!(lane.as_array().unwrap().len(), 1);
            assert_eq!(conversation["metadata"]["rev"], 3);
            assert_eq!(outbox_sequence, 3);
        }
        3 => {
            assert_eq!(parent["projection"]["_branchLanes"], json!([]));
            assert!(child.is_null());
            assert_eq!(lane, json!([]));
            assert_eq!(conversation["metadata"]["rev"], 4);
            assert_eq!(outbox_sequence, 4);
        }
        revision => panic!("unexpected recovered branch-delete revision {revision}"),
    }
}

#[test]
fn every_branch_create_commit_fault_recovers_one_complete_state_prefix() {
    let command = branch_create_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_branch_parent_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_branch_parent_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_branch_create_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_branch_parent_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_branch_create_recovers_atomic_prefix(vfs);
    }
}

#[test]
fn every_branch_delete_commit_fault_recovers_one_complete_state_prefix() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, lane_id) = seeded_branch_delete_database(baseline_vfs.clone());
    let command = branch_delete_fault_request(&lane_id);
    execute(&mut baseline, &command, 4_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, seeded_lane_id) = seeded_branch_delete_database(vfs.clone());
        assert_eq!(seeded_lane_id, lane_id);
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_branch_delete_recovers_atomic_prefix(vfs, &lane_id);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, seeded_lane_id) = seeded_branch_delete_database(vfs.clone());
        assert_eq!(seeded_lane_id, lane_id);
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 4_000);
        drop(database);
        assert_branch_delete_recovers_atomic_prefix(vfs, &lane_id);
    }
}

fn seeded_attempt_claim_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database =
        AuthorityDatabase::initialize_with_vfs(std::path::Path::new("/data"), vfs.clone()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        &database,
        &mut seed,
        &crate::turn::AppendSettledRequest {
            conversation_id: "fault-claim-conversation".to_owned(),
            actor: "assistant".to_owned(),
            status: "pending".to_owned(),
            projection_json: br#"{"content":""}"#.to_vec(),
            projection_timestamp: None,
            settlement_json: b"{}".to_vec(),
            lane_id: "main".to_owned(),
            command_id: "fault-claim-seed".to_owned(),
            kind: "reply".to_owned(),
            run_id: String::new(),
            turn_id: "fault-claim-turn".to_owned(),
            attempt_id: Some("fault-claim-attempt".to_owned()),
            created_at_ms: 1_000,
            committed_at_ms: 1_000,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: true,
                title: "Fault claim".to_owned(),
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

fn assert_attempt_claim_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(&mut recovered, command, 3_000).unwrap(),
        json!(true)
    );
    let attempt = execute(
        &mut recovered,
        &request(
            "turn.attempt.get",
            11,
            json!({"attempt_id": "fault-claim-attempt", "user_id": 11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(
        attempt["taskId"],
        "@dispatching:fault-claim-attempt:fault-worker"
    );
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

fn attempt_claim_command() -> Request {
    request(
        "turn.attempt.claim",
        11,
        json!({
            "attempt_id": "fault-claim-attempt",
            "user_id": 11,
            "dispatch_owner_id": "fault-worker"
        }),
        Some("fault-claim-command"),
    )
}

fn attempt_bind_command() -> Request {
    request(
        "turn.attempt.bind",
        11,
        json!({
            "attempt_id": "fault-claim-attempt",
            "task_id": "fault-task",
            "user_id": 11,
            "dispatch_owner_id": "fault-worker"
        }),
        Some("fault-bind-command"),
    )
}

fn attempt_start_command() -> Request {
    request(
        "turn.attempt.start",
        11,
        json!({
            "attempt_id": "fault-claim-attempt",
            "task_id": "fault-task",
            "user_id": 11
        }),
        Some("fault-start-command"),
    )
}

fn seeded_attempt_bind_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = seeded_attempt_claim_database(vfs.clone());
    execute(&mut database, &attempt_claim_command(), 1_100).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn seeded_attempt_start_database(vfs: std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase {
    let mut database = seeded_attempt_bind_database(vfs.clone());
    execute(&mut database, &attempt_bind_command(), 1_200).unwrap();
    vfs.arm_fault(None).unwrap();
    database
}

fn assert_attempt_lifecycle_replay_converges(
    vfs: std::sync::Arc<DeterministicVfs>,
    command: &Request,
    expected_status: &str,
    expected_projection_revision: u64,
    expected_sequence: u64,
) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let attempt = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(attempt["taskId"], "fault-task");
    assert_eq!(attempt["status"], expected_status);
    let turn = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "fault-claim-conversation",
                "turn_id": "fault-claim-turn",
                "user_id": 11
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(turn["status"], expected_status);
    assert_eq!(turn["projectionRevision"], expected_projection_revision);
    let timing_list = execute(
        &mut recovered,
        &request(
            "turn.timing_trace.list",
            11,
            json!({
                "conversation_id": "fault-claim-conversation",
                "user_id": 11,
                "limit": 10
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(timing_list["records"].as_array().unwrap().len(), 1);
    assert_eq!(timing_list["records"][0]["task_id"], "fault-task");
    assert_eq!(timing_list["records"][0]["status"], expected_status);
    let changes = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "fault-claim-conversation",
                "user_id": 11,
                "after": expected_sequence - 1
            }),
            None,
        ),
        3_002,
    )
    .unwrap();
    assert_eq!(changes["head"], expected_sequence);
    assert_eq!(changes["events"][0]["type"], "attempt.event");
    assert_eq!(changes["events"][0]["attemptId"], "fault-claim-attempt");
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        expected_sequence
    );
}

fn certify_attempt_lifecycle_faults(
    seed: fn(std::sync::Arc<DeterministicVfs>) -> AuthorityDatabase,
    command: &Request,
    expected_status: &str,
    expected_projection_revision: u64,
    expected_sequence: u64,
) {
    let baseline_vfs = prepared_vfs();
    let mut baseline = seed(baseline_vfs.clone());
    execute(&mut baseline, command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seed(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, command, 2_000);
        drop(database);
        assert_attempt_lifecycle_replay_converges(
            vfs,
            command,
            expected_status,
            expected_projection_revision,
            expected_sequence,
        );
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seed(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, command, 2_000);
        drop(database);
        assert_attempt_lifecycle_replay_converges(
            vfs,
            command,
            expected_status,
            expected_projection_revision,
            expected_sequence,
        );
    }
}

fn perception_record_command() -> Request {
    request(
        "turn.perception.record",
        11,
        json!({
            "conversation_id": "fault-claim-conversation",
            "turn_id": "fault-claim-turn",
            "attempt_id": "fault-claim-attempt",
            "user_id": 11,
            "observation": {
                "observationId": "paint:terminal:1",
                "attemptId": "fault-claim-attempt",
                "kind": "terminal_painted",
                "clientId": "fault-page",
                "serverEmittedAt": 1_900,
                "receivedAt": 2_025,
                "paintedAt": 2_060,
                "projectionRevision": 3,
                "visibility": "visible"
            }
        }),
        Some("fault-perception-command"),
    )
}

fn assert_perception_record_replay_converges(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replay = execute(&mut recovered, &perception_record_command(), 3_000).unwrap();
    assert_eq!(replay["conversationRevision"], 2);
    assert_eq!(replay["projectionRevision"], 2);
    let trace = execute(
        &mut recovered,
        &request(
            "turn.timing_trace.get",
            11,
            json!({"task_id": "fault-task", "user_id": 11}),
            None,
        ),
        3_001,
    )
    .unwrap();
    let observations = trace["timingTrace"]["clientObservations"]
        .as_array()
        .unwrap();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0]["observationId"], "paint:terminal:1");
    assert_eq!(observations[0]["renderMs"], 35);
    assert_eq!(observations[0]["transportMs"], 125);
    let idempotent = execute(&mut recovered, &perception_record_command(), 3_100).unwrap();
    assert_eq!(idempotent["applied"], false);
    assert_eq!(idempotent["idempotentReplay"], true);
    let sync = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "fault-claim-conversation",
                "user_id": 11,
                "after": 0
            }),
            None,
        ),
        3_101,
    )
    .unwrap();
    assert_eq!(sync["head"], 2);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        2
    );
}

#[test]
fn every_perception_record_commit_fault_recovers_one_receipt_without_sync_or_outbox_churn() {
    let command = perception_record_command();
    let command_payload: Value = serde_json::from_slice(&command.payload).unwrap();
    assert!(crate::turn::perception_observation_is_valid(
        command_payload["observation"].as_object().unwrap(),
        "fault-claim-attempt",
    ));
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_attempt_start_database(baseline_vfs.clone());
    let first = execute(&mut baseline, &command, 2_000).unwrap();
    assert_eq!(first["applied"], true);
    assert!(first.get("idempotentReplay").is_none());
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_start_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_perception_record_replay_converges(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_start_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_perception_record_replay_converges(vfs);
    }
}

#[test]
fn every_attempt_bind_commit_fault_recovers_one_bound_prefix() {
    certify_attempt_lifecycle_faults(
        seeded_attempt_bind_database,
        &attempt_bind_command(),
        "pending",
        2,
        2,
    );
}

#[test]
fn every_attempt_start_commit_fault_recovers_one_running_prefix() {
    certify_attempt_lifecycle_faults(
        seeded_attempt_start_database,
        &attempt_start_command(),
        "running",
        3,
        3,
    );
}

#[test]
fn every_attempt_claim_commit_fault_recovers_one_claimed_prefix() {
    let command = attempt_claim_command();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_attempt_claim_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_claim_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_attempt_claim_replay_converges(vfs, &command);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_attempt_claim_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_attempt_claim_replay_converges(vfs, &command);
    }
}

fn assert_semantic_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert!(
        replayed == present_preference("agent-1", 2_000)
            || replayed == present_preference("agent-1", 3_000)
    );
    let get = request(
        "desktop.egress_agent.get",
        11,
        json!({"owner_user_id": 11}),
        None,
    );
    assert_eq!(execute(&mut recovered, &get, 3_001).unwrap(), replayed);
    let status = recovered.logical_outbox_status(7, 11).unwrap();
    assert_eq!(status.last_sequence, 1);
    assert_eq!(status.published_sequence, 0);
}

#[test]
fn every_semantic_commit_fault_converges_mutation_receipt_and_outbox_atomically() {
    let command = request(
        "desktop.egress_agent.set",
        11,
        json!({"owner_user_id": 11, "agent_id": "agent-1"}),
        Some("faulted-command"),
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
        assert_semantic_replay_converges(vfs, &command);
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
        assert_semantic_replay_converges(vfs, &command);
    }
}

fn assert_record_blob_replay_converges(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let replayed = execute(&mut recovered, command, 3_000).unwrap();
    assert_eq!(replayed["version"], 1);
    assert!(replayed["updated_at_ms"] == 2_000 || replayed["updated_at_ms"] == 3_000);
    let get = request(
        "record.get",
        11,
        json!({"namespace": "fault", "key": "large"}),
        None,
    );
    let stored = execute(&mut recovered, &get, 3_001).unwrap();
    assert_eq!(stored["version"], 1);
    assert_eq!(stored["updated_at_ms"], replayed["updated_at_ms"]);
    assert_eq!(stored["value"].as_str().unwrap().len(), 20_000);
    assert_eq!(
        recovered
            .logical_outbox_status(7, 11)
            .unwrap()
            .last_sequence,
        1
    );
}

#[test]
fn every_record_blob_commit_fault_recovers_one_atomic_semantic_version() {
    let command = request(
        "record.put",
        11,
        json!({"namespace": "fault", "key": "large", "value": "x".repeat(20_000)}),
        Some("faulted-record-blob"),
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
        assert_record_blob_replay_converges(vfs, &command);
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
        assert_record_blob_replay_converges(vfs, &command);
    }
}

fn assert_task_result_checkpoint_replay_converges(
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
    assert_eq!(replayed["version"], 1);
    assert!(replayed["updated_at_ms"] == 2_000 || replayed["updated_at_ms"] == 3_000);

    let mut advanced_payload: Value = serde_json::from_slice(&command.payload).unwrap();
    advanced_payload["value"]["status"] = json!("running");
    advanced_payload["expected_version"] = json!(1);
    let advanced = request(
        "task_results.checkpoint",
        11,
        advanced_payload,
        Some("faulted-task-result-advance"),
    );
    assert_eq!(
        execute(&mut recovered, &advanced, 3_001).unwrap()["version"],
        2
    );
}

#[test]
fn every_task_result_blob_commit_fault_recovers_one_atomic_checkpoint() {
    let command = request(
        "task_results.checkpoint",
        11,
        json!({
            "key": "fault-task-result",
            "value": {
                "user_id": 11,
                "task_id": "fault-task-result",
                "status": "pending",
                "content": "x".repeat(20_000),
            },
            "expected_version": 0,
        }),
        Some("faulted-task-result"),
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
        assert_task_result_checkpoint_replay_converges(vfs, &command);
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
        assert_task_result_checkpoint_replay_converges(vfs, &command);
    }
}

#[test]
fn turn_compact_and_turn_delete_reset_context_ledger_frame_zero_atomically() {
    use crate::turn::ledger_ops::{LedgerOp, LedgerOwner, TofuDbLedgerOpExt};
    use crate::turn::reconcile_watermarks::POLICY_CODING_REACT;
    use crate::turn::span_ledger::{FrameId, SpanRole};
    use tofu_compaction::context_ledger::context_compiler::CompileMode;
    use tofu_compaction::context_ledger::ops::{
        AppendGroupRequest, CompileViewRequest, IncomingSpan,
    };

    let vfs = prepared_vfs();
    let database = seeded_turn_compaction_database(vfs.clone());
    // Reopen without installing the optional logical outbox so direct ledger
    // fixture seeding transactions can commit without an outbox capture.
    drop(database);
    let mut database =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    let owner = LedgerOwner {
        owner_user_id: 11,
        conversation_id: "fault-compact-conversation".to_owned(),
        frame_id: FrameId(0),
    };
    let seed_ledger = |db: &mut AuthorityDatabase, text: &str| {
        let mut tx = db.begin_with_identity_claim_scopes(7, 11).unwrap();
        let op = LedgerOp::AppendGroup(AppendGroupRequest {
            owner: owner.clone(),
            turn_group_id: None,
            created_at_ms: 1_500,
            spans: vec![IncomingSpan {
                role: SpanRole::User,
                content_text: text.to_owned(),
                is_meta: false,
                images: Vec::new(),
                videos: Vec::new(),
                reasoning_blocks: Vec::new(),
                tool_calls: Vec::new(),
                tool_arguments_json: None,
                l0_recalled_attachment: None,
            }],
            b_hist_tokens: 4_000,
            policy: POLICY_CODING_REACT,
        });
        op.execute(db, &mut tx).unwrap();
        db.commit(tx).unwrap();
    };
    let compile_ledger = |db: &mut AuthorityDatabase| -> Value {
        let mut tx = db.begin(7, 11).unwrap();
        let op = LedgerOp::CompileView(CompileViewRequest {
            owner: owner.clone(),
            mode: CompileMode::Normal,
            system_prompt: "SYS".to_owned(),
        });
        op.execute(db, &mut tx).unwrap()
    };

    // 1. Seed context ledger frame 0 before manual `turn.compact`.
    seed_ledger(&mut database, "stale-pre-compaction-span");
    let before_compact = compile_ledger(&mut database);
    assert!(
        before_compact
            .to_string()
            .contains("stale-pre-compaction-span"),
        "expected seeded ledger span before compaction: {before_compact}"
    );

    // Execute `turn.compact`; frame 0 must be atomically reset so pre-compaction spans vanish.
    let compacted = execute(&mut database, &turn_compaction_fault_request(), 2_000).unwrap();
    assert_eq!(compacted["applied"], true);
    let after_compact = compile_ledger(&mut database);
    assert!(
        !after_compact
            .to_string()
            .contains("stale-pre-compaction-span"),
        "turn.compact must atomically reset context ledger frame 0: {after_compact}"
    );

    // 2. Seed context ledger frame 0 again, then execute `turn.delete`.
    seed_ledger(&mut database, "stale-pre-delete-span");
    let before_delete = compile_ledger(&mut database);
    assert!(before_delete.to_string().contains("stale-pre-delete-span"));

    let deleted = execute(
        &mut database,
        &request(
            "turn.delete",
            11,
            json!({
                "conversation_id": "fault-compact-conversation",
                "user_id": 11,
                "turn_ids": ["fault-compact-t2"]
            }),
            Some("delete-turn-reset-ledger"),
        ),
        2_100,
    )
    .unwrap();
    assert!(
        deleted["deletedTurnIds"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty()),
        "expected turn.delete to delete turn: {deleted}"
    );
    let after_delete = compile_ledger(&mut database);
    assert!(
        !after_delete.to_string().contains("stale-pre-delete-span"),
        "turn.delete must atomically reset context ledger frame 0: {after_delete}"
    );

    // 3. Seed context ledger frame 0 again, then append a `session_boundary` Turn on `main`.
    seed_ledger(&mut database, "stale-pre-session-clear-span");
    let before_boundary = compile_ledger(&mut database);
    assert!(before_boundary
        .to_string()
        .contains("stale-pre-session-clear-span"));

    let boundary = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "fault-compact-conversation",
                "user_id": 11,
                "command_id": "sb-reset-ledger-1",
                "turn_id": "sb-reset-turn-1",
                "actor": "assistant",
                "kind": "session_boundary",
                "status": "completed",
                "lane_id": "main",
                "run_id": "",
                "projection": {
                    "content": "",
                    "segments": [],
                    "sessionBoundary": {
                        "blockId": "session-boundary",
                        "epoch": 1,
                        "mode": "handoff",
                        "clearedAt": 2_200,
                        "floorOrdinal": 1,
                        "archivedTurnCount": 1
                    }
                },
                "settlement": {
                    "outcome": "completed",
                    "cause": "session_clear",
                    "resumeOptions": []
                },
                "created_at": 2_200
            }),
            Some("sb-reset-ledger-1"),
        ),
        2_200,
    )
    .unwrap();
    assert_eq!(boundary["turn"]["kind"], json!("session_boundary"));
    let after_boundary = compile_ledger(&mut database);
    assert!(
        !after_boundary
            .to_string()
            .contains("stale-pre-session-clear-span"),
        "session_boundary turn.append_settled must atomically reset context ledger frame 0: {after_boundary}"
    );

    // Verify the emitted sync change asks connected SSE clients to re-anchor on a snapshot.
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "fault-compact-conversation",
                "user_id": 11,
                "after_sequence": 0,
                "limit": 100
            }),
            None,
        ),
        2_250,
    )
    .unwrap();
    let events = changes["events"].as_array().expect("sync events array");
    let latest = events.last().expect("latest sync event");
    assert_eq!(latest["type"], json!("conversation.activity"));
    assert_eq!(latest["payload"]["requiresSnapshot"], json!(true));
}
