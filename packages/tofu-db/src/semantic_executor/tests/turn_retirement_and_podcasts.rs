//! Domain semantic-executor tests: turn retirement and podcasts.

use super::*;

// A closed Turn's late background receipt, attached as round-0 evidence by
// `turn.projection.update`, retires its queue rows in the same commit
// (`background_command_retirement`; incident receipt b15df8be).
const RETIRE_CONV: &str = "retire-conv";

const RETIRE_TURN: &str = "retire-turn";

const RETIRE_BLOCK: &str = "injection:background-command:retire";

fn retirement_row(index: usize, attempt_id: &str) -> crate::queue::EnqueueItemRequest {
    let receipt = index == 0;
    crate::queue::EnqueueItemRequest {
        conversation_id: RETIRE_CONV.to_owned(),
        queue_id: format!("retire-row-{index:04}"),
        kind: if receipt {
            "background_receipt"
        } else {
            "workflow_step"
        }
        .to_owned(),
        priority: 50,
        message: if receipt {
            json!({"text":"late output","_backgroundCommand":"bg_late"})
        } else {
            json!({"text":format!("keep {index}")})
        }
        .as_object()
        .unwrap()
        .clone(),
        config: Map::new(),
        created_at_ms: 1_200 + index as u64,
        input_turn_id: String::new(),
        output_turn_id: String::new(),
        attempt_id: attempt_id.to_owned(),
        dedupe_by_kind: false,
        include_documents: false,
    }
}

/// A settled Turn and a queue of `rows` items whose first is its late receipt;
/// the rows share one seed transaction (a database without a logical outbox).
/// Returns the Turn's projection revision.
fn seed_retirement(database: &mut AuthorityDatabase, rows: usize) -> u64 {
    seed_retirement_turn(database);
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for index in 0..rows {
        crate::queue::enqueue_item(database, &mut seed, &retirement_row(index, "")).unwrap();
    }
    database.commit(seed).unwrap();
    retire_turn(database)["projectionRevision"]
        .as_u64()
        .unwrap()
}

/// The same, with every row enqueued by the executor, which captures a
/// configured logical outbox atomically.
fn seed_retirement_through_executor(database: &mut AuthorityDatabase, rows: usize) -> u64 {
    seed_retirement_turn(database);
    for index in 0..rows {
        let row = retirement_row(index, "");
        execute(
            database,
            &request(
                "queue.enqueue",
                11,
                json!({"conv_id":RETIRE_CONV,"user_id":11,"queue_id":row.queue_id,
                       "kind":row.kind,"priority":row.priority,"message":row.message,
                       "config":{},"created_at_ms":row.created_at_ms}),
                Some(&format!("retire-enqueue-{index}")),
            ),
            1_200 + index as u64,
        )
        .unwrap();
    }
    retire_turn(database)["projectionRevision"]
        .as_u64()
        .unwrap()
}

fn seed_retirement_turn(database: &mut AuthorityDatabase) {
    execute(
        database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":RETIRE_CONV,"user_id":11,"created_at":1,"updated_at":1}),
            Some("retire-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        database,
        &request(
            "turn.append_settled",
            11,
            json!({"conversation_id":RETIRE_CONV,"user_id":11,
                   "command_id":"retire-seed","actor":"assistant",
                   "kind":"reply","status":"completed",
                   "projection":{"content":"report","thinking":"","segments":[]},
                   "settlement":{"outcome":"completed","cause":"seed","resumeOptions":[]},
                   "turn_id":RETIRE_TURN,"created_at":1_100}),
            Some("retire-seed-command"),
        ),
        1_100,
    )
    .unwrap();
}

fn retire_turn(database: &mut AuthorityDatabase) -> Value {
    execute(
        database,
        &request(
            "turn.get",
            11,
            json!({"conversation_id":RETIRE_CONV,"turn_id":RETIRE_TURN,"user_id":11}),
            None,
        ),
        5_000,
    )
    .unwrap()
}

fn retire_queue(database: &mut AuthorityDatabase) -> Vec<(String, u64)> {
    let listed = execute(
        database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":RETIRE_CONV,"user_id":11}),
            None,
        ),
        5_001,
    )
    .unwrap();
    listed
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["queueId"].as_str().unwrap().to_owned(),
                row["position"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn retirement_projection(round: u64, queue_id: &str, command_id: &str) -> Value {
    json!({"content":"report","thinking":"","segments":[],
               "_bgCommandInjects":[{"blockId":RETIRE_BLOCK,"round":round,"count":1,
                   "previews":[{"queueId":queue_id,"commandId":command_id,"text":"late output"}]}]})
}

fn retirement_member(disposition: &str, deliveries: Value) -> Value {
    json!({"block_id":RETIRE_BLOCK,"disposition":disposition,"deliveries":deliveries})
}

fn late_delivery() -> Value {
    json!([{"queue_id":"retire-row-0000","command_id":"bg_late"}])
}

fn retire_request(command: &str, expected: u64, projection: Value, member: Value) -> Request {
    request(
        "turn.projection.update",
        11,
        json!({"conversation_id":RETIRE_CONV,"user_id":11,"turn_id":RETIRE_TURN,
                   "projection":projection,"expected_projection_revision":expected,
                   "preserve_activity":true,"background_command_retirement":member}),
        Some(command),
    )
}

fn kept_rows(rows: usize) -> Vec<(String, u64)> {
    (1..rows)
        .map(|index| (format!("retire-row-{index:04}"), index as u64))
        .collect()
}

#[test]
fn turn_projection_retirement_removes_the_late_receipt_with_its_evidence_block() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let revision = seed_retirement(&mut database, 3);
    let retired = execute(
        &mut database,
        &retire_request(
            "retire-1",
            revision,
            retirement_projection(0, "retire-row-0000", "bg_late"),
            retirement_member("settled_as_evidence", late_delivery()),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(retired["removedQueueIds"], json!(["retire-row-0000"]));
    assert_eq!(retire_queue(&mut database), kept_rows(3));
    let turn = retire_turn(&mut database);
    assert_eq!(turn["projectionRevision"], json!(revision + 1));
    assert_eq!(
        turn["projection"]["_bgCommandInjects"][0]["blockId"],
        RETIRE_BLOCK
    );
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":RETIRE_CONV,"user_id":11,"after":0}),
            None,
        ),
        2_001,
    )
    .unwrap();
    let patches: Vec<&Value> = changes["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "turn.patch")
        .collect();
    assert_eq!(patches.len(), 1);
    assert_eq!(
        patches[0]["payload"]["removedQueueIds"],
        json!(["retire-row-0000"])
    );
    // A lost-ACK replay, or a block attached before retirement existed,
    // sends the unchanged projection: missing rows retire nothing else.
    let again = execute(
        &mut database,
        &retire_request(
            "retire-2",
            revision + 1,
            retirement_projection(0, "retire-row-0000", "bg_late"),
            retirement_member("settled_as_evidence", late_delivery()),
        ),
        2_002,
    )
    .unwrap();
    assert_eq!(again["removedQueueIds"], json!([]));
    assert_eq!(retire_queue(&mut database), kept_rows(3));
}

#[test]
fn a_refused_retirement_changes_neither_the_turn_nor_the_queue() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let revision = seed_retirement(&mut database, 3);
    // A row bound to an attempt is protected intent, never retired as evidence.
    let mut bind = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let mut bound = retirement_row(0, "bound-attempt");
    bound.queue_id = "retire-bound".to_owned();
    bound
        .message
        .insert("_backgroundCommand".to_owned(), json!("bg_bound"));
    crate::queue::enqueue_item(&database, &mut bind, &bound).unwrap();
    database.commit(bind).unwrap();
    let (turn, queue) = (retire_turn(&mut database), retire_queue(&mut database));
    let late = || retirement_projection(0, "retire-row-0000", "bg_late");
    let evidence = |deliveries| retirement_member("settled_as_evidence", deliveries);
    let mut guidance = retire_request(
        "retire-guidance",
        revision,
        late(),
        evidence(late_delivery()),
    );
    let mut payload: Value = serde_json::from_slice(&guidance.payload).unwrap();
    payload["human_guidance_answer"] = json!({"guidanceId":"g","response":"yes","commandId":"c"});
    guidance.payload = serde_json::to_vec(&payload).unwrap();
    let invalid = [
        retire_request(
            "retire-round",
            revision,
            retirement_projection(3, "retire-row-0000", "bg_late"),
            evidence(late_delivery()),
        ),
        retire_request(
            "retire-disposition",
            revision,
            late(),
            retirement_member("consumed", late_delivery()),
        ),
        retire_request("retire-empty", revision, late(), evidence(json!([]))),
        retire_request(
            "retire-duplicate",
            revision,
            late(),
            evidence(json!([
                {"queue_id":"retire-row-0000","command_id":"bg_late"},
                {"queue_id":"retire-row-0000","command_id":"bg_late"}])),
        ),
        retire_request(
            "retire-disagree",
            revision,
            late(),
            evidence(json!([
                {"queue_id":"retire-row-0001","command_id":"bg_late"}])),
        ),
        retire_request(
            "retire-not-object",
            revision,
            late(),
            json!(["retire-row-0000"]),
        ),
        guidance,
    ];
    for command in &invalid {
        let error = execute(&mut database, command, 2_100).expect_err(&command.operation);
        assert!(
            matches!(
                error,
                SemanticExecutionError::InvalidPayload
                    | SemanticExecutionError::InvalidPayloadFence(_)
            ),
            "{:?}: {error:?}",
            command.command_id
        );
        assert_eq!(retire_turn(&mut database), turn);
        assert_eq!(retire_queue(&mut database), queue);
    }
    let conflicting = [
        // The stored row belongs to bg_late, not to the command the block names.
        retire_request(
            "retire-other-command",
            revision,
            retirement_projection(0, "retire-row-0000", "bg_other"),
            evidence(json!([{"queue_id":"retire-row-0000","command_id":"bg_other"}])),
        ),
        retire_request(
            "retire-bound",
            revision,
            retirement_projection(0, "retire-bound", "bg_bound"),
            evidence(json!([{"queue_id":"retire-bound","command_id":"bg_bound"}])),
        ),
    ];
    for command in &conflicting {
        let error = execute(&mut database, command, 2_200).expect_err(&command.operation);
        assert!(
            matches!(
                error,
                SemanticExecutionError::Conflict | SemanticExecutionError::ConflictFence(_)
            ),
            "{:?}: {error:?}",
            command.command_id
        );
        assert_eq!(retire_turn(&mut database), turn);
        assert_eq!(retire_queue(&mut database), queue);
    }
    let stale = execute(
        &mut database,
        &retire_request(
            "retire-stale",
            revision + 5,
            late(),
            evidence(late_delivery()),
        ),
        2_300,
    )
    .expect_err("stale projection");
    assert!(
        matches!(stale, SemanticExecutionError::TurnProjectionStale),
        "{stale:?}"
    );
    assert_eq!(retire_queue(&mut database), queue);
}

#[test]
fn a_retirement_never_reaches_another_owners_queue_row() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let revision = seed_retirement(&mut database, 1);
    execute(
        &mut database,
        &request(
            "conversation.create",
            12,
            json!({"conv_id":"other-conv","user_id":12,"created_at":1,"updated_at":1}),
            Some("other-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "queue.enqueue",
            12,
            json!({"conv_id":"other-conv","user_id":12,"queue_id":"other-row",
                   "kind":"background_receipt","priority":50,
                   "message":{"text":"theirs","_backgroundCommand":"bg_theirs"},
                   "config":{},"created_at_ms":2}),
            Some("other-enqueue"),
        ),
        1_300,
    )
    .unwrap();
    let retired = execute(
        &mut database,
        &retire_request(
            "retire-foreign",
            revision,
            retirement_projection(0, "other-row", "bg_theirs"),
            retirement_member(
                "settled_as_evidence",
                json!([{"queue_id":"other-row","command_id":"bg_theirs"}]),
            ),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(retired["removedQueueIds"], json!([]));
    let theirs = execute(
        &mut database,
        &request(
            "queue.list",
            12,
            json!({"conv_id":"other-conv","user_id":12}),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(theirs.as_array().unwrap().len(), 1);
    assert_eq!(
        retire_queue(&mut database),
        vec![("retire-row-0000".to_owned(), 1)]
    );
}

/// Retires the queue's first row in one transaction; returns the overlay room
/// left before commit (0: the commit takes the exact legacy tree path) and the queue.
fn retire_queue_head(rows: usize) -> (usize, Vec<(String, u64)>) {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_for_test(true);
    let revision = seed_retirement(&mut database, rows);
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::update_projection(
        &database,
        &mut transaction,
        &crate::turn::ProjectionUpdateRequest {
            preserve_activity: true,
            conversation_id: RETIRE_CONV.to_owned(),
            turn_id: RETIRE_TURN.to_owned(),
            projection_json: serde_json::to_vec(&retirement_projection(
                0,
                "retire-row-0000",
                "bg_late",
            ))
            .unwrap(),
            expected_projection_revision: revision,
            updated_at_ms: 3_000,
            committed_at_ms: 3_000,
        },
        Some(&retirement_member("settled_as_evidence", late_delivery())),
    )
    .unwrap();
    let room = database.entity_overlay_delta_room(&transaction);
    database.commit(transaction).unwrap();
    (room, retire_queue(&mut database))
}

/// Opens a replay of an applied retirement (its row already gone), commits a
/// concurrent enqueue of `queue_id` while it is open, then commits the replay.
fn replay_beside_concurrent_enqueue(queue_id: &str) -> (io::Result<()>, Vec<(String, u64)>) {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database.set_write_overlay_for_test(true);
    let revision = seed_retirement(&mut database, 2);
    execute(
        &mut database,
        &retire_request(
            "retire-first",
            revision,
            retirement_projection(0, "retire-row-0000", "bg_late"),
            retirement_member("settled_as_evidence", late_delivery()),
        ),
        2_000,
    )
    .unwrap();
    let mut replay = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let response = crate::turn::update_projection(
        &database,
        &mut replay,
        &crate::turn::ProjectionUpdateRequest {
            preserve_activity: true,
            conversation_id: RETIRE_CONV.to_owned(),
            turn_id: RETIRE_TURN.to_owned(),
            projection_json: serde_json::to_vec(&retirement_projection(
                0,
                "retire-row-0000",
                "bg_late",
            ))
            .unwrap(),
            expected_projection_revision: revision + 1,
            updated_at_ms: 3_000,
            committed_at_ms: 3_000,
        },
        Some(&retirement_member("settled_as_evidence", late_delivery())),
    )
    .unwrap();
    let response: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(response["removedQueueIds"], json!([]));
    let mut enqueue = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let mut row = retirement_row(if queue_id == "retire-row-0000" { 0 } else { 9 }, "");
    row.queue_id = queue_id.to_owned();
    crate::queue::enqueue_item(&database, &mut enqueue, &row).unwrap();
    database.commit(enqueue).unwrap();
    let outcome = database.commit(replay).map(|_| ());
    (outcome, retire_queue(&mut database))
}

#[test]
fn a_fully_missing_replay_commits_beside_a_concurrent_enqueue_and_changes_no_row() {
    // Nothing matched, so the replay reads no order range: an enqueue of
    // another row cannot conflict with it.
    let (outcome, queue) = replay_beside_concurrent_enqueue("retire-row-0100");
    outcome.unwrap();
    assert_eq!(
        queue,
        vec![
            ("retire-row-0001".to_owned(), 1),
            ("retire-row-0100".to_owned(), 2)
        ]
    );
}

#[test]
fn an_absent_listed_row_is_a_witness_so_its_concurrent_creation_conflicts() {
    let (outcome, queue) = replay_beside_concurrent_enqueue("retire-row-0000");
    assert!(
        outcome.is_err(),
        "a replay committed over a concurrently created listed row"
    );
    assert_eq!(
        queue,
        vec![
            ("retire-row-0001".to_owned(), 1),
            ("retire-row-0000".to_owned(), 2)
        ]
    );
}

#[test]
fn a_retirement_renumbers_a_long_queue_on_the_overlay_path_and_past_its_room() {
    // 63 renumbered rows fit the overlay envelope; 399 exceed it, so that
    // commit takes the exact legacy tree path. The end state is the same.
    for (rows, overlay) in [(64, true), (400, false)] {
        let (room, queue) = retire_queue_head(rows);
        assert_eq!(room > 0, overlay, "{rows} rows left overlay room {room}");
        assert_eq!(queue, kept_rows(rows));
    }
}

fn seeded_retirement_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, u64) {
    let mut database = simulated_database(vfs.clone());
    let revision = seed_retirement_through_executor(&mut database, 3);
    vfs.arm_fault(None).unwrap();
    (database, revision)
}

fn assert_retirement_recovers_all_or_nothing(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[73; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let queue = retire_queue(&mut recovered);
    let turn = retire_turn(&mut recovered);
    let changes = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":RETIRE_CONV,"user_id":11,"after":0}),
            None,
        ),
        6_000,
    )
    .unwrap();
    let patches: Vec<&Value> = changes["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "turn.patch")
        .collect();
    match queue.len() {
        3 => {
            assert!(
                turn["projection"].get("_bgCommandInjects").is_none(),
                "{turn}"
            );
            assert!(patches.is_empty());
        }
        2 => {
            assert_eq!(queue, kept_rows(3));
            assert_eq!(
                turn["projection"]["_bgCommandInjects"][0]["blockId"],
                RETIRE_BLOCK
            );
            assert_eq!(patches.len(), 1);
            assert_eq!(
                patches[0]["payload"]["removedQueueIds"],
                json!(["retire-row-0000"])
            );
        }
        count => panic!("a partial retirement recovered with {count} queue rows"),
    }
}

#[test]
fn every_turn_projection_retirement_commit_fault_recovers_all_or_nothing() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, revision) = seeded_retirement_fault_database(baseline_vfs.clone());
    let command = retire_request(
        "fault-retire",
        revision,
        retirement_projection(0, "retire-row-0000", "bg_late"),
        retirement_member("settled_as_evidence", late_delivery()),
    );
    execute(&mut baseline, &command, 2_000).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_retirement_recovers_all_or_nothing(baseline_vfs);
    let mut cases = Vec::new();
    for operation_number in 1..=trace.len() as u64 {
        cases.push(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        });
    }
    for (index, operation) in trace.iter().enumerate() {
        let operation_number = index as u64 + 1;
        match operation {
            Operation::Write => cases.push(FaultRule {
                operation_number,
                action: FaultAction::ShortWrite(7),
            }),
            // The WAL frame is lost after the rows were deleted in memory.
            Operation::SyncData | Operation::SyncAll => cases.push(FaultRule {
                operation_number,
                action: FaultAction::DropSync,
            }),
            _ => {}
        }
    }
    for rule in cases {
        let vfs = prepared_vfs();
        let (mut database, _) = seeded_retirement_fault_database(vfs.clone());
        vfs.arm_fault(Some(rule)).unwrap();
        let _ = execute(&mut database, &command, 2_000);
        drop(database);
        assert_retirement_recovers_all_or_nothing(vfs);
    }
}

#[test]
fn queue_injection_ack_drains_only_never_accepted_inbox_rows() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[95; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"ack-conv","user_id":11,
                       "created_at":1,"updated_at":1}),
            Some("ack-conv-create"),
        ),
        1_000,
    )
    .unwrap();
    let enqueue = |queue_id: &str, kind: &str, priority: u64, message: Value| {
        request(
            "queue.enqueue",
            11,
            json!({"conv_id":"ack-conv","user_id":11,"queue_id":queue_id,
                       "kind":kind,"priority":priority,"message":message,
                       "config":{},"created_at_ms":2}),
            Some(&format!("ack-enqueue-{queue_id}")),
        )
    };
    execute(
        &mut database,
        &enqueue(
            "ack-workflow",
            "workflow_step",
            50,
            json!({"text":"bg done","_backgroundCommand":"bg_1"}),
        ),
        1_001,
    )
    .unwrap();
    execute(
        &mut database,
        &enqueue(
            "ack-peer",
            "peer_msg",
            10,
            json!({"_peerMessage":true,"_peerText":"hello","_fromConv":"other"}),
        ),
        1_002,
    )
    .unwrap();
    execute(
        &mut database,
        &enqueue(
            "ack-peer-human",
            "peer_msg",
            10,
            json!({"_peerMessage":true,"_peerHuman":true,"_peerText":"hi"}),
        ),
        1_003,
    )
    .unwrap();
    execute(
        &mut database,
        &enqueue(
            "ack-workflow-plain",
            "workflow_step",
            40,
            json!({"text":"plain"}),
        ),
        1_004,
    )
    .unwrap();
    execute(
        &mut database,
        &enqueue("ack-real", "real", 10, json!({"text":"human"})),
        1_005,
    )
    .unwrap();
    // A bound Turn-pair queue row is never an inbox drain.
    execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({"conversation_id":"ack-conv","user_id":11,
                       "command_id":"ack-pair-command",
                       "input_projection":"queued",
                       "dispatch_mode":"conversation_executor",
                       "queue_binding":{"queueId":"ack-bound","kind":"real","priority":7},
                       "conversation_defaults":{"allowCreate":false},"now":7}),
            Some("ack-pair-receipt"),
        ),
        1_006,
    )
    .unwrap();
    // A missing conversation acknowledges nothing.
    let missing = execute(
        &mut database,
        &request(
            "queue.injection.ack",
            11,
            json!({"conv_id":"ack-missing","user_id":11,"queue_ids":["ack-peer"]}),
            Some("ack-missing-1"),
        ),
        1_007,
    )
    .unwrap();
    assert_eq!(missing, json!({"removed":0,"removedQueueIds":[]}));
    // Payload validation precedes authority work.
    for payload in [
        json!({"conv_id":"ack-conv","user_id":11}),
        json!({"conv_id":"ack-conv","user_id":11,"queue_ids":"ack-peer"}),
        json!({"conv_id":"ack-conv","user_id":11,"queue_ids":[""]}),
        json!({"conv_id":"ack-conv","user_id":11,"queue_ids":[Value::Null]}),
        json!({"conv_id":"ack-conv","user_id":11,"queue_ids":["x".repeat(257)]}),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &request("queue.injection.ack", 11, payload, Some("ack-invalid")),
                1_008,
            ),
            Err(SemanticExecutionError::InvalidPayloadFence(
                "queue.injection.ack: invalid payload".to_owned()
            )),
        );
    }
    let ack = execute(
        &mut database,
        &request(
            "queue.injection.ack",
            11,
            json!({"conv_id":"ack-conv","user_id":11,"queue_ids":[
                    "ack-peer","ack-workflow","ack-peer-human",
                    "ack-workflow-plain","ack-real","ack-bound","ack-peer",
                    "ack-unknown"]}),
            Some("ack-1"),
        ),
        1_009,
    )
    .unwrap();
    // Legacy (position, id) reporting order: positions stay in
    // insertion order unless a synthetic continuation is superseded.
    assert_eq!(
        ack,
        json!({"removed":2,"removedQueueIds":["ack-workflow","ack-peer"]})
    );
    let listed = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"ack-conv","user_id":11}),
            None,
        ),
        1_010,
    )
    .unwrap();
    let remaining: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["queueId"].as_str().unwrap())
        .collect();
    assert_eq!(
        remaining,
        [
            "ack-bound",
            "ack-peer-human",
            "ack-real",
            "ack-workflow-plain"
        ]
    );
    for (index, item) in listed.as_array().unwrap().iter().enumerate() {
        assert_eq!(item["position"], json!(index + 1));
    }
    // One turn.upsert change carries the drain; the header revision and
    // the bound pair stay untouched.
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":"ack-conv","user_id":11,"after":0}),
            None,
        ),
        1_011,
    )
    .unwrap();
    let events = changes["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["type"], "turn.upsert");
    assert_eq!(
        events[1]["payload"]["removedQueueIds"],
        json!(["ack-workflow", "ack-peer"])
    );
    assert!(events[1]["payload"].get("conversationRevision").is_none());
    let revision = execute(
        &mut database,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id":"ack-conv","user_id":11}),
            None,
        ),
        1_012,
    )
    .unwrap();
    assert_eq!(revision, json!(1));
    // Re-ack is a stable no-op publishing no further change.
    let again = execute(
        &mut database,
        &request(
            "queue.injection.ack",
            11,
            json!({"conv_id":"ack-conv","user_id":11,
                       "queue_ids":["ack-peer","ack-workflow"]}),
            Some("ack-2"),
        ),
        1_013,
    )
    .unwrap();
    assert_eq!(again, json!({"removed":0,"removedQueueIds":[]}));
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":"ack-conv","user_id":11,"after":0}),
            None,
        ),
        1_014,
    )
    .unwrap();
    assert_eq!(changes["events"].as_array().unwrap().len(), 2);
}

fn seeded_queue_injection_ack_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> AuthorityDatabase {
    let mut database = simulated_database(vfs.clone());
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"fault-ack-conv","user_id":11,
                       "created_at":1,"updated_at":1}),
            Some("fault-ack-create"),
        ),
        1_000,
    )
    .unwrap();
    for (queue_id, kind, priority, message, command) in [
        (
            "fault-ack-workflow",
            "workflow_step",
            50,
            json!({"text":"done","_backgroundCommand":"bg_1"}),
            "fault-ack-enqueue-1",
        ),
        (
            "fault-ack-peer",
            "peer_msg",
            10,
            json!({"_peerMessage":true,"_peerText":"hi"}),
            "fault-ack-enqueue-2",
        ),
        (
            "fault-ack-real",
            "real",
            10,
            json!({"text":"human"}),
            "fault-ack-enqueue-3",
        ),
    ] {
        execute(
            &mut database,
            &request(
                "queue.enqueue",
                11,
                json!({"conv_id":"fault-ack-conv","user_id":11,
                           "queue_id":queue_id,"kind":kind,"priority":priority,
                           "message":message,"config":{},"created_at_ms":2}),
                Some(command),
            ),
            1_001,
        )
        .unwrap();
    }
    vfs.arm_fault(None).unwrap();
    database
}

fn queue_injection_ack_fault_request() -> Request {
    request(
        "queue.injection.ack",
        11,
        json!({"conv_id":"fault-ack-conv","user_id":11,
                   "queue_ids":["fault-ack-peer","fault-ack-workflow",
                                "fault-ack-real"]}),
        Some("fault-queue-injection-ack"),
    )
}

fn assert_queue_injection_ack_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[72; 32], 1024 * 1024, 128 * 1024)
        .unwrap();
    let queue = execute(
        &mut recovered,
        &request(
            "queue.list",
            11,
            json!({"conv_id":"fault-ack-conv","user_id":11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let changes = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":"fault-ack-conv","user_id":11,"after":0}),
            None,
        ),
        2_001,
    )
    .unwrap();
    let events = changes["events"].as_array().unwrap();
    match queue.as_array().unwrap().len() {
        3 => assert_eq!(events.len(), 0),
        1 => {
            assert_eq!(queue.as_array().unwrap()[0]["queueId"], "fault-ack-real");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["type"], "turn.upsert");
            assert_eq!(
                events[0]["payload"]["removedQueueIds"],
                json!(["fault-ack-workflow", "fault-ack-peer"])
            );
        }
        count => panic!("partial injection acknowledgement recovered with {count} queue rows"),
    }
}

#[test]
fn every_queue_injection_ack_commit_fault_recovers_one_atomic_prefix() {
    let command = queue_injection_ack_fault_request();
    let baseline_vfs = prepared_vfs();
    let mut baseline = seeded_queue_injection_ack_fault_database(baseline_vfs.clone());
    execute(&mut baseline, &command, 1_100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_queue_injection_ack_recovers_atomic_prefix(baseline_vfs);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let mut database = seeded_queue_injection_ack_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_100);
        drop(database);
        assert_queue_injection_ack_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let mut database = seeded_queue_injection_ack_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &command, 1_100);
        drop(database);
        assert_queue_injection_ack_recovers_atomic_prefix(vfs);
    }
}

fn seeded_turn_steer_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String) {
    let mut database = simulated_database(vfs.clone());
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"fault-turn-steer",
                "user_id":11,
                "command_id":"fault-turn-steer-pair",
                "input_projection":{"content":"question"},
                "conversation_defaults":{"allowCreate":true},
                "now":1_000
            }),
            Some("fault-turn-steer-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"fault-steer-task", "user_id":11}),
            Some("fault-turn-steer-bind"),
        ),
        1_010,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, attempt_id)
}

fn turn_steer_fault_request(attempt_id: &str) -> Request {
    request(
        "turn.steer.commit",
        11,
        json!({
            "conversation_id":"fault-turn-steer",
            "attempt_id":attempt_id,
            "command_id":"fault-operator-command",
            "text":"preserve this injection atomically",
            "user_id":11
        }),
        Some("fault-turn-steer-receipt"),
    )
}

fn assert_turn_steer_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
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
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let output = turns.as_array().unwrap().last().unwrap();
    let revision = execute(
        &mut recovered,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        2_001,
    )
    .unwrap()
    .as_u64()
    .unwrap();
    let changes = execute(
        &mut recovered,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":"fault-turn-steer", "user_id":11, "after":0}),
            None,
        ),
        2_002,
    )
    .unwrap();
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    match revision {
        2 => {
            assert_eq!(output["projectionRevision"], 2);
            assert!(output["projection"].get("_userSteerInjects").is_none());
            assert_eq!(changes["events"].as_array().unwrap().len(), 2);
            assert_eq!(outbox_sequence, 2);
        }
        3 => {
            assert_eq!(output["projectionRevision"], 3);
            assert_eq!(
                output["projection"]["_userSteerInjects"][0]["blockId"],
                "injection:user-steer:fault-operator-command"
            );
            assert_eq!(changes["events"].as_array().unwrap().len(), 3);
            assert_eq!(outbox_sequence, 3);
        }
        revision => panic!("partial Turn steer recovered at revision {revision}"),
    }
    // Authority reopen alone missed a stale derived byte index. Exercise
    // the actual application recovery transaction after every crash cell.
    let before = output["projection"].clone();
    assert_eq!(recover_owner(&mut recovered, 11, 2_010)["recovered"], 1);
    let settled = execute(
        &mut recovered,
        &request(
            "turn.get",
            11,
            json!({"conversation_id":"fault-turn-steer","user_id":11,
                "turn_id":output["turnId"]}),
            None,
        ),
        2_011,
    )
    .unwrap();
    assert_eq!(settled["projection"], before);
    assert_eq!(settled["status"], "interrupted");
}

#[test]
fn every_turn_steer_commit_fault_recovers_one_atomic_prefix() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, attempt_id) = seeded_turn_steer_fault_database(baseline_vfs.clone());
    let command = turn_steer_fault_request(&attempt_id);
    execute(&mut baseline, &command, 1_100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_turn_steer_recovers_atomic_prefix(baseline_vfs);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, attempt_id) = seeded_turn_steer_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(&mut database, &turn_steer_fault_request(&attempt_id), 1_100);
        drop(database);
        assert_turn_steer_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, attempt_id) = seeded_turn_steer_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(&mut database, &turn_steer_fault_request(&attempt_id), 1_100);
        drop(database);
        assert_turn_steer_recovers_atomic_prefix(vfs);
    }
}

fn seeded_turn_related_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String, String) {
    let (mut database, attempt_id) = seeded_turn_steer_fault_database(vfs.clone());
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        1_020,
    )
    .unwrap();
    let related_turn_id = turns[0]["turnId"].as_str().unwrap().to_owned();
    execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id":attempt_id,
                "task_id":"fault-steer-task",
                "user_id":11,
                "slim":true,
                "content":"x".repeat(100 * 1024),
                "thinking":"",
                "now":1_030
            }),
            Some("fault-turn-related-live-head"),
        ),
        1_030,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, attempt_id, related_turn_id)
}

fn turn_related_fault_request(attempt_id: &str, related_turn_id: &str) -> Request {
    request(
        "turn.related.announce",
        11,
        json!({
            "attempt_id":attempt_id,
            "turn_ids":[related_turn_id],
            "user_id":11
        }),
        Some("fault-turn-related-command"),
    )
}

fn assert_turn_related_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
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
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let root = turns.as_array().unwrap().last().unwrap();
    let attempt_id = root["currentAttemptId"].as_str().unwrap();
    let revision = execute(
        &mut recovered,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        2_001,
    )
    .unwrap()
    .as_u64()
    .unwrap();
    let events = execute(
        &mut recovered,
        &request(
            "turn.events.list",
            11,
            json!({"attempt_id":attempt_id, "user_id":11, "projection_mode":"patch"}),
            None,
        ),
        2_002,
    )
    .unwrap();
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    match revision {
        3 => {
            assert_eq!(root["projectionRevision"], 3);
            assert_eq!(events.as_array().unwrap().len(), 3);
            assert_eq!(outbox_sequence, 3);
        }
        4 => {
            assert_eq!(root["projectionRevision"], 4);
            assert_eq!(events.as_array().unwrap().len(), 4);
            assert_eq!(events[3]["payload"]["updateKind"], "related_turns_created");
            assert_eq!(outbox_sequence, 4);
        }
        revision => panic!("partial related Turn announce recovered at revision {revision}"),
    }
}

#[test]
fn every_turn_related_announce_fault_recovers_one_atomic_prefix() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, attempt_id, turn_id) =
        seeded_turn_related_fault_database(baseline_vfs.clone());
    let command = turn_related_fault_request(&attempt_id, &turn_id);
    execute(&mut baseline, &command, 1_100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_turn_related_recovers_atomic_prefix(baseline_vfs);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, attempt_id, turn_id) = seeded_turn_related_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &turn_related_fault_request(&attempt_id, &turn_id),
            1_100,
        );
        drop(database);
        assert_turn_related_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, attempt_id, turn_id) = seeded_turn_related_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &turn_related_fault_request(&attempt_id, &turn_id),
            1_100,
        );
        drop(database);
        assert_turn_related_recovers_atomic_prefix(vfs);
    }
}

fn seeded_turn_visible_fault_database(
    vfs: std::sync::Arc<DeterministicVfs>,
) -> (AuthorityDatabase, String, String) {
    let (mut database, attempt_id) = seeded_turn_steer_fault_database(vfs.clone());
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        1_020,
    )
    .unwrap();
    let root_turn_id = turns.as_array().unwrap().last().unwrap()["turnId"]
        .as_str()
        .unwrap()
        .to_owned();
    execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id":attempt_id,
                "task_id":"fault-steer-task",
                "user_id":11,
                "content":"live",
                "thinking":"",
                "now":1_030
            }),
            Some("fault-turn-visible-live-head"),
        ),
        1_030,
    )
    .unwrap();
    vfs.arm_fault(None).unwrap();
    (database, attempt_id, root_turn_id)
}

fn turn_visible_fault_request(attempt_id: &str, root_turn_id: &str) -> Request {
    request(
        "turn.visible.sync",
        11,
        json!({
            "conversation_id":"fault-turn-steer",
            "attempt_id":attempt_id,
            "root_turn_id":root_turn_id,
            "default_kind":"flow_node",
            "run_id":"fault-visible-run",
            "user_id":11,
            "messages":[
                {"role":"assistant", "_isFlowPlanner":true, "content":"plan"},
                {"role":"user", "_isFlowReview":true, "_flowApproved":false,
                 "content":"revise"}
            ]
        }),
        Some("fault-turn-visible-command"),
    )
}

fn assert_turn_visible_recovers_atomic_prefix(vfs: std::sync::Arc<DeterministicVfs>) {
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
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        2_000,
    )
    .unwrap();
    let root = &turns[1];
    let attempt_id = root["currentAttemptId"].as_str().unwrap();
    let revision = execute(
        &mut recovered,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id":"fault-turn-steer", "user_id":11}),
            None,
        ),
        2_001,
    )
    .unwrap()
    .as_u64()
    .unwrap();
    let events = execute(
        &mut recovered,
        &request(
            "turn.events.list",
            11,
            json!({"attempt_id":attempt_id, "user_id":11, "projection_mode":"patch"}),
            None,
        ),
        2_002,
    )
    .unwrap();
    let outbox_sequence = recovered
        .logical_outbox_status(7, 11)
        .unwrap()
        .last_sequence;
    match revision {
        3 => {
            assert_eq!(turns.as_array().unwrap().len(), 2);
            assert_eq!(root["projectionRevision"], 3);
            assert_eq!(events.as_array().unwrap().len(), 3);
            assert_eq!(outbox_sequence, 3);
        }
        4 => {
            assert_eq!(turns.as_array().unwrap().len(), 3);
            assert_eq!(root["projectionRevision"], 4);
            assert_eq!(root["actor"], "planner");
            assert_eq!(events.as_array().unwrap().len(), 4);
            assert_eq!(
                events[3]["payload"]["updateKind"],
                "visible_turns_committed"
            );
            assert_eq!(events[3]["payload"]["turns"].as_array().unwrap().len(), 1);
            assert_eq!(outbox_sequence, 4);
        }
        revision => panic!("partial visible Turn sync recovered at revision {revision}"),
    }
}

#[test]
fn every_turn_visible_sync_fault_recovers_one_atomic_prefix() {
    let baseline_vfs = prepared_vfs();
    let (mut baseline, attempt_id, root_turn_id) =
        seeded_turn_visible_fault_database(baseline_vfs.clone());
    let command = turn_visible_fault_request(&attempt_id, &root_turn_id);
    execute(&mut baseline, &command, 1_100).unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);
    assert_turn_visible_recovers_atomic_prefix(baseline_vfs);
    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_vfs();
        let (mut database, attempt_id, root_turn_id) =
            seeded_turn_visible_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &turn_visible_fault_request(&attempt_id, &root_turn_id),
            1_100,
        );
        drop(database);
        assert_turn_visible_recovers_atomic_prefix(vfs);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_vfs();
        let (mut database, attempt_id, root_turn_id) =
            seeded_turn_visible_fault_database(vfs.clone());
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let _ = execute(
            &mut database,
            &turn_visible_fault_request(&attempt_id, &root_turn_id),
            1_100,
        );
        drop(database);
        assert_turn_visible_recovers_atomic_prefix(vfs);
    }
}

fn paper_podcast_upsert_command(owner: u64, command_id: &str) -> Request {
    request(
        "paper.podcast.upsert",
        owner,
        json!({
            "user_id": owner,
            "paper_hash": "podcast-fault-paper",
            "mode": "short",
            "lang": "zh",
            "voice": "alloy",
            "status": "generating",
            "script": {"segments": [{"text": "s".repeat(300_000)}]},
            "meta": {"task_id": "podcast-task"},
            "duration_sec": 0,
            "created_at": 100,
            "updated_at": 100,
        }),
        Some(command_id),
    )
}

#[test]
fn paper_podcasts_preserve_creation_and_interrupt_all_tenant_owners_boundedly() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[93; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    for owner in [11, 12] {
        execute(
            &mut database,
            &paper_podcast_upsert_command(owner, &format!("podcast-{owner}")),
            2_000,
        )
        .unwrap();
    }
    let interrupted = request(
        "paper.podcast.mark_interrupted",
        11,
        json!({"updated_at": 200}),
        Some("podcast-interrupt"),
    );
    assert_eq!(
        execute(&mut database, &interrupted, 2_001).unwrap(),
        json!({"changed": 2})
    );
    assert_eq!(
        execute(&mut database, &interrupted, 2_002).unwrap(),
        json!({"changed": 2})
    );
    for owner in [11, 12] {
        let value = execute(
            &mut database,
            &request(
                "paper.podcast.get",
                owner,
                json!({
                    "user_id": owner, "paper_hash": "podcast-fault-paper",
                    "mode": "short", "lang": "zh", "voice": "alloy",
                }),
                None,
            ),
            2_003,
        )
        .unwrap();
        assert_eq!(value["status"], "interrupted");
        assert_eq!(value["updated_at"], 200);
        assert_eq!(value["created_at"], 100);
    }
    let completed = request(
        "paper.podcast.upsert",
        11,
        json!({
            "user_id": 11, "paper_hash": "podcast-fault-paper",
            "mode": "short", "lang": "zh", "voice": "alloy",
            "status": "done", "script": {"segments": [{"text": "complete"}]},
            "meta": {}, "duration_sec": 3.5,
            "created_at": 999, "updated_at": 300,
        }),
        Some("podcast-complete"),
    );
    execute(&mut database, &completed, 2_004).unwrap();
    let value = execute(
        &mut database,
        &request(
            "paper.podcast.get",
            11,
            json!({
                "user_id": 11, "paper_hash": "podcast-fault-paper",
                "mode": "short", "lang": "zh", "voice": "alloy",
            }),
            None,
        ),
        2_005,
    )
    .unwrap();
    assert_eq!(value["created_at"], 100);
    assert_eq!(value["duration_sec"], 3.5);
}

fn assert_paper_podcast_fault_replay(vfs: std::sync::Arc<DeterministicVfs>, command: &Request) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered =
        AuthorityDatabase::open_with_vfs(std::path::Path::new("/data"), vfs).unwrap();
    recovered
        .configure_logical_outbox(&[71; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    execute(&mut recovered, command, 3_000).unwrap();
    let value = execute(
        &mut recovered,
        &request(
            "paper.podcast.get",
            11,
            json!({
                "user_id": 11, "paper_hash": "podcast-fault-paper",
                "mode": "short", "lang": "zh", "voice": "alloy",
            }),
            None,
        ),
        3_001,
    )
    .unwrap();
    assert_eq!(value["status"], "generating");
    assert_eq!(
        value["script_json"]["segments"][0]["text"]
            .as_str()
            .unwrap()
            .len(),
        300_000
    );
}

#[test]
fn every_paper_podcast_upsert_fault_recovers_documents_active_index_counts_and_receipt() {
    let command = paper_podcast_upsert_command(11, "podcast-fault");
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
        assert_paper_podcast_fault_replay(vfs, &command);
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
        assert_paper_podcast_fault_replay(vfs, &command);
    }
}
