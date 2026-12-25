//! Domain semantic-executor tests: turn pairs and visible sync.

use super::*;

#[test]
fn turn_search_backfill_enumerates_owner_scopes_beyond_the_caller() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    // Seed tenant-global conversation claims for two owners; the caller
    // authenticates as owner 11 only.
    let mut seed = database
        .begin_with_identity_claim_scopes(7, crate::conversation_header::TENANT_GLOBAL_OWNER_ID)
        .unwrap();
    for (conversation_id, owner) in [("c00", 11u64), ("c01", 11), ("c02", 12)] {
        database
            .entity_put(
                &mut seed,
                EntityKey::new(
                    7,
                    crate::conversation_header::TENANT_GLOBAL_OWNER_ID,
                    crate::generated_tofudb_ir::CONVERSATION_ID_CLAIM_NAMESPACE,
                    conversation_id.as_bytes(),
                )
                .unwrap(),
                owner.to_be_bytes().to_vec(),
            )
            .unwrap();
    }
    database.commit(seed).unwrap();
    let first = execute(
        &mut database,
        &request(
            "turn.search.backfill",
            11,
            json!({"cursor": "", "max_rows": 2, "max_bytes": 2_000_000}),
            Some("backfill-round-1"),
        ),
        1_000,
    )
    .unwrap();
    assert_eq!(first["scanned"], 2);
    assert_eq!(first["nextCursor"], "c01");
    assert_eq!(first["remaining"], true);
    let second = execute(
        &mut database,
        &request(
            "turn.search.backfill",
            11,
            json!({"cursor": "c01", "max_rows": 2, "max_bytes": 2_000_000}),
            Some("backfill-round-2"),
        ),
        1_001,
    )
    .unwrap();
    assert_eq!(second["scanned"], 1);
    assert_eq!(second["remaining"], false);
    // The sweep scheduled a real rebuild for owner 12 even though the
    // authenticated caller is owner 11: global semantics, not an
    // authenticated-owner rebuild.
    let owner12 = search_backfill::load(&database, &mut database.begin(7, 12).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(owner12.generation, 1);
    assert!(!owner12.complete);
    assert!(
        search_backfill::load(&database, &mut database.begin(7, 11).unwrap())
            .unwrap()
            .is_some()
    );
    assert!(
        search_backfill::load(&database, &mut database.begin(8, 11).unwrap())
            .unwrap()
            .is_none()
    );
    // The command is receipt-free: a lost-ACK retry with the consumed
    // cursor re-executes as a no-op reporting the durable sweep position.
    let retry = execute(
        &mut database,
        &request(
            "turn.search.backfill",
            11,
            json!({"cursor": "c01", "max_rows": 2, "max_bytes": 2_000_000}),
            Some("backfill-round-2-retry"),
        ),
        1_002,
    )
    .unwrap();
    assert_eq!(retry["scanned"], 0);
    assert_eq!(retry["nextCursor"], "c02");
    assert_eq!(retry["remaining"], false);
    // A cursor from the sweep's future fails closed.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.search.backfill",
                11,
                json!({"cursor": "c99"}),
                Some("backfill-stale"),
            ),
            1_003,
        ),
        Err(SemanticExecutionError::InvalidPayloadFence(
            "turn.search.backfill: invalid payload".to_owned()
        )),
    );
}

#[test]
fn turn_create_pair_is_atomic_queue_aware_and_command_replayable() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[94; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let payload = json!({
        "conversation_id": "pair-conversation",
        "user_id": 11,
        "command_id": "pair-command",
        "input_projection": {"content": "hello"},
        "config": {"model": "test", "_conversationExecutionIdentity": {
            "capabilities": ["schedule_manage.run.provider_probe_daily"],
            "capabilityBinding": null,
        }},
        "conversation_defaults": {"allowCreate": true, "title": "Pair"},
        "now": 1_000
    });
    let first = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            payload.clone(),
            Some("pair-receipt-1"),
        ),
        1_000,
    )
    .unwrap();
    assert_eq!(first["submittedTurn"]["projection"]["content"], "hello");
    assert_eq!(first["submittedTurn"]["ordinal"], 0);
    assert_eq!(first["turn"]["ordinal"], 1);
    assert_eq!(
        first["turn"]["parentTurnId"],
        first["submittedTurn"]["turnId"]
    );
    assert_eq!(first["attempt"]["queueBinding"], Value::Null);
    assert_eq!(first["conversationRevision"], 1);
    assert_eq!(first["streamCursor"], 1);
    assert_eq!(first["_needsStart"], true);
    assert_eq!(first["idempotentReplay"], false);

    let private_attempt = execute(
        &mut database,
        &request(
            "turn.attempt.get",
            11,
            json!({
                "attempt_id": first["attempt"]["attemptId"],
                "user_id": 11,
                "include_execution_config": true,
            }),
            None,
        ),
        1_000,
    )
    .unwrap();
    assert_eq!(
        private_attempt["config"]["_conversationExecutionIdentity"]["capabilityBinding"],
        json!({
            "conversationId": first["turn"]["conversationId"],
            "turnId": first["turn"]["turnId"],
            "attemptId": first["attempt"]["attemptId"],
        })
    );

    let replay = execute(
        &mut database,
        &request("turn.create_pair", 11, payload, Some("pair-receipt-2")),
        1_001,
    )
    .unwrap();
    assert_eq!(replay["turn"], first["turn"]);
    assert_eq!(replay["attempt"], first["attempt"]);
    assert_eq!(replay["conversationRevision"], 1);
    assert_eq!(replay["idempotentReplay"], true);

    let mut queued_config = private_attempt["config"].clone();
    queued_config["_conversationExecutionIdentity"]["capabilityBinding"] = Value::Null;
    let queued = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "queued-pair",
                "user_id": 11,
                "command_id": "queued-pair-command",
                "input_projection": "queued hello",
                "config": queued_config,
                "dispatch_mode": "conversation_executor",
                "queue_binding": {"queueId": "queue-pair", "kind": "real", "priority": 7},
                "conversation_defaults": {"allowCreate": true},
                "now": 2_000
            }),
            Some("queued-pair-receipt"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(queued["queued"], true);
    assert_eq!(queued["queueId"], "queue-pair");
    assert_eq!(queued["position"], 1);
    assert_eq!(queued["_needsStart"], false);
    assert_eq!(queued["attempt"]["queueBinding"]["queueId"], "queue-pair");
    assert_eq!(
        queued["queueItem"]["attemptId"],
        queued["attempt"]["attemptId"]
    );

    let read_queued_attempt = |owner, private| {
        request(
            "turn.attempt.get",
            owner,
            json!({
                "attempt_id": queued["attempt"]["attemptId"],
                "user_id": owner,
                "include_execution_config": private,
            }),
            None,
        )
    };
    let bound = execute(&mut database, &read_queued_attempt(11, true), 2_001).unwrap();
    assert_eq!(
        bound["config"]["_conversationExecutionIdentity"]["capabilityBinding"],
        json!({
            "conversationId": "queued-pair",
            "turnId": queued["turn"]["turnId"],
            "attemptId": queued["attempt"]["attemptId"],
        })
    );
    let queue_list = request(
        "queue.list",
        11,
        json!({"conv_id": "queued-pair", "user_id": 11}),
        None,
    );
    let rows = execute(&mut database, &queue_list, 2_001).unwrap();
    assert_eq!(rows[0]["config"], bound["config"]);
    let public = execute(&mut database, &read_queued_attempt(11, false), 2_001).unwrap();
    assert_eq!(public["attemptId"], queued["attempt"]["attemptId"]);
    assert!(public.get("config").is_none());
    assert!(public.get("_config").is_none());
    assert_eq!(
        execute(&mut database, &read_queued_attempt(12, true), 2_001).unwrap(),
        Value::Null,
    );

    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id": "queued-pair", "user_id": 11, "after": 0}),
            None,
        ),
        2_001,
    )
    .unwrap();
    assert_eq!(changes["events"].as_array().unwrap().len(), 1);
    assert_eq!(
        changes["events"][0]["payload"]["turns"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        changes["events"][0]["payload"]["queueItemUpserts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A queued Turn pair is durable before its attempt starts, so the
    // transcript has no other block that could explain the pending output
    // Turn. The snapshot must carry this row, not an empty list that leaves
    // that Turn rendering as a header-only ghost.
    let queued_snapshot = execute(
        &mut database,
        &request(
            "turn.sync.snapshot",
            11,
            json!({"conversation_id": "queued-pair", "user_id": 11}),
            None,
        ),
        2_005,
    )
    .unwrap();
    let snapshot_queue = queued_snapshot["queueItems"].as_array().unwrap();
    assert_eq!(snapshot_queue.len(), 1);
    assert_eq!(snapshot_queue[0]["queueId"], "queue-pair");
    assert_eq!(snapshot_queue[0]["position"], 1);
    assert_eq!(snapshot_queue[0]["text"], "queued hello");
    assert_eq!(snapshot_queue[0]["outputTurnId"], queued["turn"]["turnId"]);
    assert_eq!(
        snapshot_queue[0]["attemptId"],
        queued["attempt"]["attemptId"]
    );
    // Storage documents belong to `queue.list`, never to the transcript
    // contract (`ConversationQueueItem.additionalProperties: false`).
    assert!(snapshot_queue[0].get("payload").is_none());
    assert!(snapshot_queue[0].get("config").is_none());
    assert!(snapshot_queue[0].get("userId").is_none());

    let activate_request = request(
        "turn.queue.activate",
        11,
        json!({
            "conversation_id": "queued-pair",
            "queue_id": "queue-pair",
            "user_id": 11
        }),
        Some("queue-pair-activate"),
    );
    let activated = execute(&mut database, &activate_request, 2_010).unwrap();
    assert_eq!(activated["queued"], false);
    assert_eq!(activated["queueId"], "queue-pair");
    assert_eq!(activated["_needsStart"], true);
    assert_eq!(activated["conversationRevision"], 2);
    assert_eq!(activated["attempt"]["queueBinding"], Value::Null);
    // `turn.queue.activate` is receipt-free per the canonical contract
    // (`contracts/storage_operations_v1.json`), matching the legacy
    // SQLite authority: a replayed activation re-executes the handler
    // and the retired queue row yields `database_not_found`.
    assert_eq!(
        execute(&mut database, &activate_request, 2_011).unwrap_err(),
        SemanticExecutionError::NotFound
    );
    let queue_after_activate = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id": "queued-pair", "user_id": 11}),
            None,
        ),
        2_012,
    )
    .unwrap();
    assert_eq!(queue_after_activate, json!([]));
    let dispatchable = execute(
        &mut database,
        &request(
            "turn.attempt.dispatchable.list",
            11,
            json!({"user_id": 11, "created_before_ms": 3_000, "limit": 32}),
            None,
        ),
        2_012,
    )
    .unwrap();
    assert!(dispatchable
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["attempt"].get("attemptId") == activated["attempt"].get("attemptId")));
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id": "queued-pair", "user_id": 11, "after": 1}),
            None,
        ),
        2_013,
    )
    .unwrap();
    assert_eq!(
        changes["events"][0]["payload"]["removedQueueIds"],
        json!(["queue-pair"])
    );

    let copied_pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "activate-conflict",
                "user_id": 11,
                "command_id": "activate-conflict-live",
                "config": private_attempt["config"],
                "conversation_defaults": {"allowCreate": true},
                "now": 2_014
            }),
            Some("activate-conflict-live-create"),
        ),
        2_014,
    )
    .unwrap();
    let copied = execute(
            &mut database,
            &request(
                "turn.attempt.get",
                11,
                json!({"attempt_id": copied_pair["attempt"]["attemptId"], "user_id": 11, "include_execution_config": true}),
                None,
            ),
            2_014,
        )
        .unwrap();
    assert_eq!(copied["config"], private_attempt["config"]);
    execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "activate-conflict",
                "user_id": 11,
                "command_id": "activate-conflict-queued",
                "queue_binding": {"queueId": "activate-conflict-queue"},
                "now": 2_015
            }),
            Some("activate-conflict-queued-create"),
        ),
        2_015,
    )
    .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.queue.activate",
                11,
                json!({
                    "conversation_id":"activate-conflict",
                    "queue_id":"activate-conflict-queue",
                    "user_id":11
                }),
                Some("activate-conflict-command"),
            ),
            2_016,
        )
        .unwrap_err(),
        SemanticExecutionError::TurnInProgress
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "queue.list",
                11,
                json!({"conv_id":"activate-conflict", "user_id":11}),
                None,
            ),
            2_017,
        )
        .unwrap()
        .as_array()
        .unwrap()
        .len(),
        1
    );

    let cancellable = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "cancelled-pair",
                "user_id": 11,
                "command_id": "cancelled-pair-command",
                "input_projection": "cancel me",
                "queue_binding": {"queueId": "cancelled-pair-queue"},
                "conversation_defaults": {"allowCreate": true},
                "now": 2_020
            }),
            Some("cancelled-pair-create"),
        ),
        2_020,
    )
    .unwrap();
    let cancel_request = request(
        "turn.queue.cancel",
        11,
        json!({
            "conversation_id": "cancelled-pair",
            "queue_id": "cancelled-pair-queue",
            "user_id": 11
        }),
        Some("cancelled-pair-cancel"),
    );
    let cancelled = execute(&mut database, &cancel_request, 2_030).unwrap();
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["conversationRevision"], 2);
    assert_eq!(cancelled["inputTurn"], cancellable["submittedTurn"]);
    assert_eq!(cancelled["deletedTurnIds"].as_array().unwrap().len(), 2);
    // `turn.queue.cancel` is likewise receipt-free: a replay re-executes
    // the handler, and the legacy authority answers the missing queue row
    // with the not-cancelled idempotent shape at the current revision
    // instead of the stored first response.
    let cancel_replay = execute(&mut database, &cancel_request, 2_031).unwrap();
    assert_eq!(cancel_replay["conversationId"], "cancelled-pair");
    assert_eq!(cancel_replay["conversationRevision"], 2);
    assert_eq!(cancel_replay["queueId"], "cancelled-pair-queue");
    assert_eq!(cancel_replay["cancelled"], false);
    assert_eq!(cancel_replay["inputTurn"], Value::Null);
    assert_eq!(cancel_replay["deletedTurnIds"], json!([]));
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.list",
                11,
                json!({"conversation_id":"cancelled-pair", "user_id":11}),
                None,
            ),
            2_032,
        )
        .unwrap(),
        json!([])
    );

    let invalid_parent = request(
        "turn.create_pair",
        11,
        json!({
            "conversation_id": "queued-pair", "user_id": 11,
            "command_id": "invalid-parent-command",
            "parent_turn_id": "missing-parent",
            "queue_binding": {"queueId": "invalid-parent-queue"}
        }),
        Some("invalid-parent-receipt"),
    );
    assert_eq!(
        execute(&mut database, &invalid_parent, 2_100).unwrap_err(),
        SemanticExecutionError::TurnParentInvalid
    );
    let stale_tail = request(
        "turn.create_pair",
        11,
        json!({
            "conversation_id": "queued-pair", "user_id": 11,
            "command_id": "stale-tail-command",
            "parent_turn_id": queued["submittedTurn"]["turnId"],
            "require_parent_is_lane_tail": true,
            "queue_binding": {"queueId": "stale-tail-queue"}
        }),
        Some("stale-tail-receipt"),
    );
    assert_eq!(
        execute(&mut database, &stale_tail, 2_200).unwrap_err(),
        SemanticExecutionError::TurnLaneAdvanced
    );
    execute(
        &mut database,
        &request(
            "queue.enqueue",
            11,
            json!({
                "conv_id": "queued-pair",
                "queue_id": "queued-pair-human-blocker",
                "kind": "real",
                "message": {"text": "new human message"},
                "config": {},
                "created_at_ms": 2_250,
                "user_id": 11
            }),
            Some("queued-pair-human-blocker-enqueue"),
        ),
        2_250,
    )
    .unwrap();
    let superseded = request(
        "turn.create_pair",
        11,
        json!({
            "conversation_id": "queued-pair", "user_id": 11,
            "command_id": "superseded-command",
            "input_actor": "virtual_user",
            "reject_if_human_queued": true
        }),
        Some("superseded-receipt"),
    );
    assert_eq!(
        execute(&mut database, &superseded, 2_300).unwrap_err(),
        SemanticExecutionError::TurnSupersededByHuman
    );
}

#[test]
fn turn_create_pair_applies_the_shared_presentation_identity_bound() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let bound = crate::generated_tofudb_ir::MAX_TURN_PRESENTATION_ID_CHARACTERS;
    assert_eq!(bound, 512);
    let accepted = "p".repeat(bound);
    let create = |command_id: &str, presentation: &str| {
        json!({
            "conversation_id": "presentation-bound-conversation",
            "user_id": 11,
            "command_id": command_id,
            "input_projection": {"content": "hello"},
            "input_presentation_id": presentation,
            "output_presentation_id": presentation,
            "conversation_defaults": {"allowCreate": true, "title": "Bound"},
            "now": 1_000
        })
    };
    let created = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            create("presentation-bound", &accepted),
            Some("presentation-bound-receipt"),
        ),
        1_000,
    )
    .unwrap();
    assert_eq!(created["submittedTurn"]["presentationId"], accepted);
    assert_eq!(created["turn"]["presentationId"], accepted);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.create_pair",
                11,
                create("presentation-too-long", &"p".repeat(bound + 1)),
                Some("presentation-too-long-receipt"),
            ),
            1_001,
        )
        .unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "turn.create_pair: input_presentation_id must be a short string".to_owned()
        )
    );
}

#[test]
fn turn_steer_commit_fences_the_live_window_and_replays_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "steer-conversation",
                "user_id": 11,
                "command_id": "steer-pair",
                "input_projection": {"content": "question"},
                "conversation_defaults": {"allowCreate": true},
                "now": 1_000
            }),
            Some("steer-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.steer.commit",
                11,
                json!({
                    "conversation_id":"steer-conversation",
                    "attempt_id":attempt_id,
                    "command_id":"too-early",
                    "text":"task binding is required",
                    "user_id":11
                }),
                Some("too-early-steer"),
            ),
            1_005,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"steer-task", "user_id":11}),
            Some("steer-bind"),
        ),
        1_010,
    )
    .unwrap();
    let long_text = "界".repeat(1_201);
    let author = json!({"actor": "human", "text": long_text});
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.steer.commit",
                11,
                json!({
                    "conversation_id":"steer-conversation",
                    "attempt_id":attempt_id,
                    "command_id":"malformed-author",
                    "text":"author must be an object",
                    "author":"human",
                    "user_id":11
                }),
                Some("malformed-author-steer"),
            ),
            1_015,
        )
        .unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "turn.steer.commit: invalid payload".to_owned()
        )
    );
    let steer_request = request(
        "turn.steer.commit",
        11,
        json!({
            "conversation_id":"steer-conversation",
            "attempt_id":attempt_id,
            "command_id":"operator-command",
            "text":long_text,
            "author":author,
            "user_id":11
        }),
        Some("steer-receipt"),
    );
    let steered = execute(&mut database, &steer_request, 1_020).unwrap();
    assert_eq!(steered["steered"], true);
    assert_eq!(steered["injectionId"], "operator-command");
    assert_eq!(steered["blockId"], "injection:user-steer:operator-command");
    assert_eq!(steered["conversationId"], "steer-conversation");
    assert_eq!(steered["conversationRevision"], 3);
    assert!(steered.get("turn").is_none());
    let live_projection = |database: &mut AuthorityDatabase, at: u64| {
        let turns = execute(
            database,
            &request(
                "turn.list",
                11,
                json!({"conversation_id":"steer-conversation", "user_id":11}),
                None,
            ),
            at,
        )
        .unwrap();
        let output = turns.as_array().unwrap().last().unwrap();
        assert_eq!(output["turnId"], steered["turnId"]);
        output.clone()
    };
    let output = live_projection(&mut database, 1_021);
    assert_eq!(output["projectionRevision"], 3);
    let preview = output["projection"]["_userSteerInjects"][0]["previews"][0]["text"]
        .as_str()
        .unwrap();
    assert_eq!(preview.chars().count(), 1_200);
    assert!(preview.chars().all(|character| character == '界'));
    assert_eq!(
        output["projection"]["_userSteerInjects"][0]["author"],
        author
    );
    assert_eq!(
        execute(&mut database, &steer_request, 1_022).unwrap(),
        steered
    );

    let deduplicated = execute(
        &mut database,
        &request(
            "turn.steer.commit",
            11,
            json!({
                "conversation_id":"steer-conversation",
                "attempt_id":attempt_id,
                "command_id":"operator-command",
                "text":"ignored duplicate text",
                "author":{"actor":"human", "text":"ignored duplicate text"},
                "user_id":11
            }),
            Some("different-steer-receipt"),
        ),
        1_030,
    )
    .unwrap();
    assert_eq!(deduplicated["conversationRevision"], 4);
    assert!(deduplicated.get("turn").is_none());
    let output = live_projection(&mut database, 1_031);
    assert_eq!(output["projectionRevision"], 4);
    assert_eq!(
        output["projection"]["_userSteerInjects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        output["projection"]["_userSteerInjects"][0]["author"],
        author
    );
    let changes = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({"conversation_id":"steer-conversation", "user_id":11, "after":0}),
            None,
        ),
        1_031,
    )
    .unwrap();
    assert_eq!(changes["events"].as_array().unwrap().len(), 4);
    assert_eq!(changes["events"][2]["type"], "conversation.activity");
    assert_eq!(changes["events"][2]["turnId"], steered["turnId"]);
    assert_eq!(changes["events"][2]["payload"]["requiresSnapshot"], true);
    assert_eq!(changes["events"][2]["payload"]["conversationRevision"], 3);
    assert_eq!(changes["events"][3]["type"], "conversation.activity");

    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.steer.commit",
                12,
                json!({
                    "conversation_id":"steer-conversation",
                    "attempt_id":attempt_id,
                    "command_id":"foreign-command",
                    "text":"must not cross owners",
                    "user_id":12
                }),
                Some("foreign-steer-receipt"),
            ),
            1_040,
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
}

#[test]
fn turn_steer_commit_stores_preview_images_like_the_sql_authority() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "steer-images",
                "user_id": 11,
                "command_id": "steer-images-pair",
                "input_projection": {"content": "question"},
                "conversation_defaults": {"allowCreate": true},
                "now": 1_000
            }),
            Some("steer-images-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"steer-images-task", "user_id":11}),
            Some("steer-images-bind"),
        ),
        1_010,
    )
    .unwrap();
    let images = json!([
        {"preview": "/api/images/shot.png", "url": "/api/images/shot.png", "sizeKB": 96},
        {"preview": "data:image/png;base64,iVBORw0KGgo="}
    ]);
    // Any non-list value carries no images, as on the SQL authority.
    for (command_id, value, at) in [
        ("with-images", images.clone(), 1_020),
        ("text-only", Value::Null, 1_030),
        ("not-a-list", json!("/api/images/shot.png"), 1_040),
        ("empty-list", json!([]), 1_050),
    ] {
        let mut payload = json!({
            "conversation_id":"steer-images",
            "attempt_id":attempt_id,
            "command_id":command_id,
            "text":"see the screenshot",
            "user_id":11
        });
        if !value.is_null() {
            payload["images"] = value;
        }
        let receipt = format!("{command_id}-receipt");
        execute(
            &mut database,
            &request("turn.steer.commit", 11, payload, Some(receipt.as_str())),
            at,
        )
        .unwrap();
    }
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"steer-images", "user_id":11}),
            None,
        ),
        1_060,
    )
    .unwrap();
    let records = &turns.as_array().unwrap().last().unwrap()["projection"]["_userSteerInjects"];
    assert_eq!(
        records[0]["previews"],
        json!([{"text": "see the screenshot", "images": images}])
    );
    for index in 1..=3 {
        assert_eq!(
            records[index]["previews"],
            json!([{"text": "see the screenshot"}])
        );
    }
}

#[test]
fn turn_related_announce_bridges_a_large_live_projection_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"related-conversation",
                "user_id":11,
                "command_id":"related-pair",
                "input_projection":{"content":"question"},
                "conversation_defaults":{"allowCreate":true},
                "now":1_000
            }),
            Some("related-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let root_turn_id = pair["turn"]["turnId"].as_str().unwrap();
    let input_turn_id = pair["submittedTurn"]["turnId"].as_str().unwrap();
    let initial_projection_revision = pair["turn"]["projectionRevision"].as_u64().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"related-task", "user_id":11}),
            Some("related-bind"),
        ),
        1_010,
    )
    .unwrap();
    let large = "x".repeat(100 * 1024);
    for index in 0_u64..11 {
        let event_at = 1_020 + index;
        execute(
            &mut database,
            &request(
                "turn.event.record",
                11,
                json!({
                    "attempt_id":attempt_id,
                    "task_id":"related-task",
                    "user_id":11,
                    "slim":true,
                    "content":format!("{large} {index}"),
                    "thinking":"",
                    "now":event_at
                }),
                Some(&format!("related-event-{index}")),
            ),
            event_at,
        )
        .unwrap();
    }
    let announced = execute(
        &mut database,
        &request(
            "turn.related.announce",
            11,
            json!({
                "attempt_id":attempt_id,
                "turn_ids":[input_turn_id],
                "user_id":11
            }),
            Some("related-announce"),
        ),
        1_040,
    )
    .unwrap();
    assert_eq!(announced, json!({"changed":true}));
    let root = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id":"related-conversation",
                "turn_id":root_turn_id,
                "user_id":11
            }),
            None,
        ),
        1_041,
    )
    .unwrap();
    assert_eq!(root["projection"]["content"], format!("{large} 10"));
    assert_eq!(root["projectionRevision"], initial_projection_revision + 13);
    let events = execute(
        &mut database,
        &request(
            "turn.events.list",
            11,
            json!({
                "attempt_id":attempt_id,
                "user_id":11,
                "projection_mode":"patch"
            }),
            None,
        ),
        1_042,
    )
    .unwrap();
    let related_event = events.as_array().unwrap().last().unwrap();
    assert_eq!(related_event["type"], "projection_updated");
    assert_eq!(
        related_event["payload"]["updateKind"],
        "related_turns_created"
    );
    assert_eq!(
        related_event["payload"]["turns"][0]["turnId"],
        input_turn_id
    );
    assert_eq!(
        related_event["payload"]["projectionPatch"]["baseRevision"],
        initial_projection_revision + 12
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.related.announce",
                12,
                json!({
                    "attempt_id":attempt_id,
                    "turn_ids":[input_turn_id],
                    "user_id":12
                }),
                Some("foreign-related-announce"),
            ),
            1_043,
        )
        .unwrap(),
        false
    );
}

#[test]
fn turn_visible_sync_filters_ghosts_inherits_live_tools_and_replays_idempotently() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.visible.sync",
                11,
                json!({
                    "conversation_id":"missing-visible-conversation", "user_id":11,
                    "attempt_id":"missing-visible-attempt",
                    "root_turn_id":"missing-visible-root",
                    "messages":[
                        {"role":"user", "_isVirtualUser":true, "content":""},
                        {"role":"assistant", "content":"", "thinking":"",
                         "finishReason":"aborted", "toolRounds":[]}
                    ]
                }),
                Some("visible-ghost-only"),
            ),
            990,
        )
        .unwrap(),
        Value::Null
    );
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"visible-conversation", "user_id":11,
                "command_id":"visible-pair", "input_projection":{"content":"question"},
                "conversation_defaults":{"allowCreate":true}, "now":1_000
            }),
            Some("visible-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let root_turn_id = pair["turn"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"visible-task", "user_id":11}),
            Some("visible-bind"),
        ),
        1_010,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id":attempt_id, "task_id":"visible-task", "user_id":11,
                "projection":{"content":"live", "thinking":"", "toolRounds":[{
                    "roundNum":1, "toolCallId":"visible-tool", "toolName":"run_command",
                    "toolArgs":{"cmd":"cargo test"}, "toolContent":"passed", "status":"done"
                }]}, "now":1_020
            }),
            Some("visible-live"),
        ),
        1_020,
    )
    .unwrap();
    let visible_request = request(
        "turn.visible.sync",
        11,
        json!({
            "conversation_id":"visible-conversation", "user_id":11,
            "attempt_id":attempt_id, "root_turn_id":root_turn_id,
            "default_kind":"flow_node", "run_id":"visible-run",
            "messages":[
                {"role":"user", "_isVirtualUser":true, "content":"   "},
                {"role":"assistant", "content":"", "thinking":"", "finishReason":"aborted", "toolRounds":[]},
                {"role":"assistant", "_isFlowPlanner":true, "_flowIteration":2,
                 "content":"planner result", "thinking":"", "model":"visible-model",
                 "provider_id":"visible-provider", "toolRounds":[{
                    "roundNum":1, "toolCallId":"visible-tool", "toolName":"run_command",
                    "status":"done"
                 }]},
                {"role":"user", "_isFlowReview":true, "_flowIteration":2,
                 "_flowApproved":false, "content":"review this"}
            ]
        }),
        Some("visible-sync"),
    );
    let synced = execute(&mut database, &visible_request, 1_030).unwrap();
    assert_eq!(synced["visibleTurnIds"].as_array().unwrap().len(), 2);
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"visible-conversation", "user_id":11}),
            None,
        ),
        1_031,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 3);
    let root = &turns[1];
    assert_eq!(root["actor"], "planner");
    assert_eq!(root["kind"], "flow_node");
    assert_eq!(
        root["projection"]["toolRounds"][0]["toolArgs"]["cmd"],
        "cargo test"
    );
    assert_eq!(root["projection"]["segments"][0]["type"], "tool_use");
    // Sealing preserves the observed live text under its durable block
    // and records the completion text as the terminal deliverable.
    assert_eq!(root["projection"]["segments"][1]["text"], "live");
    assert_eq!(root["projection"]["segments"][1]["terminal"], Value::Null);
    assert_eq!(root["projection"]["segments"][2]["text"], "planner result");
    assert_eq!(root["projection"]["segments"][2]["terminal"], json!(true));
    assert_eq!(
        root["projection"]["routeSnapshot"]["actual_model"]["model_id"],
        "visible-model"
    );
    assert_eq!(
        root["projection"]["routeSnapshot"]["provider_id"],
        "visible-provider"
    );
    assert_eq!(turns[2]["projection"]["orchestration"]["approved"], false);
    let revision = execute(
        &mut database,
        &request(
            "turn.revision",
            11,
            json!({"conversation_id":"visible-conversation", "user_id":11}),
            None,
        ),
        1_032,
    )
    .unwrap();
    assert_eq!(revision, 4);
    let replayed = execute(
        &mut database,
        &request(
            "turn.visible.sync",
            11,
            serde_json::from_slice(&visible_request.payload).unwrap(),
            Some("visible-sync-replay"),
        ),
        1_040,
    )
    .unwrap();
    assert_eq!(replayed, synced);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.revision",
                11,
                json!({"conversation_id":"visible-conversation", "user_id":11}),
                None,
            ),
            1_041,
        )
        .unwrap(),
        4
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.visible.sync",
                12,
                json!({
                    "conversation_id":"visible-conversation", "user_id":12,
                    "attempt_id":attempt_id, "root_turn_id":root_turn_id,
                    "messages":[{"role":"assistant", "content":"foreign"}]
                }),
                Some("visible-foreign"),
            ),
            1_050,
        )
        .unwrap(),
        Value::Null
    );
}

#[test]
fn turn_visible_sync_admits_live_phases_with_offsets() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"live-visible-conversation", "user_id":11,
                "command_id":"live-visible-pair", "input_projection":{"content":"goal"},
                "conversation_defaults":{"allowCreate":true}, "now":1_000
            }),
            Some("live-visible-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let root_turn_id = pair["turn"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"live-visible-task", "user_id":11}),
            Some("live-visible-bind"),
        ),
        1_010,
    )
    .unwrap();
    // Live worker admission at the root (start_index 0): flips the root
    // to a flow node without sealing it, and creates no child rows.
    let live_worker = execute(
        &mut database,
        &request(
            "turn.visible.sync",
            11,
            json!({
                "conversation_id":"live-visible-conversation", "user_id":11,
                "attempt_id":attempt_id, "root_turn_id":root_turn_id,
                "live":true, "start_index":0,
                "messages":[{"role":"assistant", "content":"", "thinking":"",
                             "_flowLivePhase":true, "_flowIteration":1}]
            }),
            Some("live-visible-worker"),
        ),
        1_020,
    )
    .unwrap();
    assert_eq!(
        live_worker["visibleTurnIds"].as_array().unwrap(),
        &[json!(root_turn_id)]
    );
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"live-visible-conversation", "user_id":11}),
            None,
        ),
        1_021,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 2);
    assert_eq!(turns[1]["kind"], "flow_node");
    // Incident regression (conv mucq7uwwhww6o0, 2026-09-22): the live
    // virtual-user shell must survive admission. The ghost filter ate it
    // (no `_flowLivePhase` exemption), visible_sync returned Null, and
    // the flow aborted with a bogus "no longer owns its conversation
    // attempt" error.
    let vu_shell = json!({
        "conversation_id":"live-visible-conversation", "user_id":11,
        "attempt_id":attempt_id, "root_turn_id":root_turn_id,
        "live":true, "start_index":1,
        "messages":[{"role":"user", "_isVirtualUser":true, "_flowLivePhase":true,
                     "_flowIteration":1, "_autopilotRunId":"run-1", "content":""}]
    });
    let live_vu = execute(
        &mut database,
        &request(
            "turn.visible.sync",
            11,
            vu_shell.clone(),
            Some("live-visible-vu"),
        ),
        1_030,
    )
    .unwrap();
    let vu_turn_id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("turn-attempt:{attempt_id}:visible:1").as_bytes(),
    )
    .to_string();
    let vu_attempt_id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("turn-attempt:{attempt_id}:visible-attempt:1").as_bytes(),
    )
    .to_string();
    assert_eq!(
        live_vu["visibleTurnIds"].as_array().unwrap(),
        &[json!(root_turn_id), json!(vu_turn_id)]
    );
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"live-visible-conversation", "user_id":11}),
            None,
        ),
        1_031,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 3);
    let vu = &turns[2];
    assert_eq!(vu["turnId"], json!(vu_turn_id));
    assert_eq!(vu["actor"], "virtual_user");
    assert_eq!(vu["kind"], "autopilot_virtual_user");
    assert_eq!(vu["status"], "running");
    assert_eq!(vu["parentTurnId"], json!(root_turn_id));
    assert_eq!(vu["currentAttemptId"], json!(vu_attempt_id));
    assert_eq!(vu["projection"]["orchestration"]["iteration"], json!(1));
    // The live phase attempt must accept its own checkpoints through the
    // flow-root fence (running status + immutable flowRootAttemptId
    // config proving the declared root).
    let checkpoint = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id":vu_attempt_id, "user_id":11,
                "task_id":"live-visible-task",
                "flow_root_attempt_id":attempt_id,
                "projection":{"content":"continue", "thinking":"", "toolRounds":[]},
                "now":1_040
            }),
            Some("live-visible-vu-checkpoint"),
        ),
        1_040,
    )
    .unwrap();
    assert_eq!(checkpoint["applied"], true);
    // Idempotent live replay re-admits the in-flight phase without error.
    let replayed_vu = execute(
        &mut database,
        &request(
            "turn.visible.sync",
            11,
            vu_shell.clone(),
            Some("live-visible-vu-replay"),
        ),
        1_050,
    )
    .unwrap();
    assert_eq!(
        replayed_vu["visibleTurnIds"].as_array().unwrap(),
        &[json!(root_turn_id), json!(vu_turn_id)]
    );
    // Once the phase settles, a live replay can never reopen it.
    let settled = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id":vu_attempt_id, "user_id":11,
                "task_id":"live-visible-task",
                "flow_root_attempt_id":attempt_id,
                "terminal":true, "status":"completed",
                "projection":{"content":"continue", "thinking":"", "toolRounds":[]},
                "settlement":{"outcome":"completed","cause":"phase_completed",
                              "resumeOptions":[]},
                "now":1_060
            }),
            Some("live-visible-vu-settle"),
        ),
        1_060,
    )
    .unwrap();
    assert_eq!(settled["applied"], true);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.visible.sync",
                11,
                vu_shell.clone(),
                Some("live-visible-vu-reopen"),
            ),
            1_070,
        ),
        Err(SemanticExecutionError::Conflict)
    );
    // Window validation (SQL sidecar parity): a live sync admits exactly
    // one phase, and the absolute phase window is bounded.
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.visible.sync",
                11,
                json!({
                    "conversation_id":"live-visible-conversation", "user_id":11,
                    "attempt_id":attempt_id, "root_turn_id":root_turn_id,
                    "live":true, "start_index":2,
                    "messages":[{"role":"assistant","content":"a"},
                                {"role":"assistant","content":"b"}]
                }),
                Some("live-visible-two"),
            ),
            1_080,
        ),
        Err(SemanticExecutionError::InvalidPayloadFence(
            "turn.visible.sync: invalid payload".to_owned()
        ))
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.visible.sync",
                11,
                json!({
                    "conversation_id":"live-visible-conversation", "user_id":11,
                    "attempt_id":attempt_id, "root_turn_id":root_turn_id,
                    "live":true, "start_index":4096,
                    "messages":[{"role":"assistant","content":"a"}]
                }),
                Some("live-visible-overflow"),
            ),
            1_090,
        ),
        Err(SemanticExecutionError::InvalidPayloadFence(
            "turn.visible.sync: invalid payload".to_owned()
        ))
    );
    // A settled root attempt owns no further visible phases.
    let settled_root = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id":attempt_id, "user_id":11,
                "task_id":"live-visible-task",
                "terminal":true, "status":"failed",
                "projection":{"content":"", "thinking":"", "toolRounds":[]},
                "settlement":{"outcome":"failed","cause":"generation_error",
                              "resumeOptions":[]},
                "now":1_100
            }),
            Some("live-visible-root-settle"),
        ),
        1_100,
    )
    .unwrap();
    assert_eq!(settled_root["applied"], true);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.visible.sync",
                11,
                json!({
                    "conversation_id":"live-visible-conversation", "user_id":11,
                    "attempt_id":attempt_id, "root_turn_id":root_turn_id,
                    "live":true, "start_index":2,
                    "messages":[{"role":"assistant","content":"","thinking":"",
                                 "_flowLivePhase":true}]
                }),
                Some("live-visible-after-settle"),
            ),
            1_110,
        )
        .unwrap(),
        Value::Null
    );
}

#[test]
fn turn_visible_sync_completed_import_keeps_live_marked_shells() {
    // `_partition_visible_messages` parity: completed imports drop empty
    // virtual-user ghosts, but never a shell carrying its live-phase
    // marker (it is a real admitted phase, not a projection ghost).
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[72; 32], 4 * 1024 * 1024, 128 * 1024)
        .unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id":"live-marked-conversation", "user_id":11,
                "command_id":"live-marked-pair", "input_projection":{"content":"goal"},
                "conversation_defaults":{"allowCreate":true}, "now":1_000
            }),
            Some("live-marked-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap();
    let root_turn_id = pair["turn"]["turnId"].as_str().unwrap();
    execute(
        &mut database,
        &request(
            "turn.attempt.bind",
            11,
            json!({"attempt_id":attempt_id, "task_id":"live-marked-task", "user_id":11}),
            Some("live-marked-bind"),
        ),
        1_010,
    )
    .unwrap();
    let synced = execute(
        &mut database,
        &request(
            "turn.visible.sync",
            11,
            json!({
                "conversation_id":"live-marked-conversation", "user_id":11,
                "attempt_id":attempt_id, "root_turn_id":root_turn_id,
                "start_index":0,
                "messages":[
                    {"role":"assistant", "_isFlowPlanner":true, "_flowIteration":1,
                     "content":"plan", "thinking":"", "toolRounds":[]},
                    {"role":"user", "_isVirtualUser":true, "_flowLivePhase":true,
                     "_flowIteration":1, "content":""},
                    {"role":"user", "_isVirtualUser":true, "content":"  "}
                ]
            }),
            Some("live-marked-sync"),
        ),
        1_020,
    )
    .unwrap();
    // The planner (root) and the live-marked shell survive; the bare
    // ghost is filtered.
    let shell_turn_id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("turn-attempt:{attempt_id}:visible:1").as_bytes(),
    )
    .to_string();
    assert_eq!(
        synced["visibleTurnIds"].as_array().unwrap(),
        &[json!(root_turn_id), json!(shell_turn_id)]
    );
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id":"live-marked-conversation", "user_id":11}),
            None,
        ),
        1_030,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 3);
    assert_eq!(turns[2]["actor"], "virtual_user");
    assert_eq!(turns[2]["parentTurnId"], json!(root_turn_id));
}

#[test]
fn queue_cancel_expected_instance_is_atomic_and_snapshot_exposes_identity_presentation() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    fn pair(database: &mut AuthorityDatabase, command_id: &str) {
        execute(
            database,
            &request(
                "turn.create_pair",
                11,
                json!({
                    "conversation_id": "expected-instance-cancel",
                    "user_id": 11,
                    "command_id": command_id,
                    "input_projection": "cancel me",
                    "queue_binding": {"queueId": "expected-instance-queue"},
                    "conversation_defaults": {"allowCreate": true},
                    "now": 2_000
                }),
                Some(&format!("create-{command_id}")),
            ),
            2_000,
        )
        .unwrap();
    }
    pair(&mut database, "expected-instance-1");
    let listed = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id": "expected-instance-cancel", "user_id": 11}),
            None,
        ),
        2_001,
    )
    .unwrap();
    let first_id = listed[0]["rowInstanceId"].as_str().unwrap().to_owned();
    let presentation = listed[0]["drainPresentationId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(presentation.ends_with(":input"), "{presentation}");
    let snapshot = execute(
        &mut database,
        &request(
            "turn.sync.snapshot",
            11,
            json!({"conversation_id": "expected-instance-cancel", "user_id": 11}),
            None,
        ),
        2_002,
    )
    .unwrap();
    assert_eq!(snapshot["queueItems"][0]["rowInstanceId"], json!(first_id));
    assert_eq!(
        snapshot["queueItems"][0]["drainPresentationId"],
        json!(presentation)
    );

    let stale = execute(
        &mut database,
        &request(
            "turn.queue.cancel",
            11,
            json!({
                "conversation_id": "expected-instance-cancel",
                "queue_id": "expected-instance-queue",
                "user_id": 11,
                "expected_row_instance_id": "stale-instance"
            }),
            Some("cancel-stale-1"),
        ),
        2_003,
    )
    .unwrap_err();
    assert_eq!(stale.code(), "database_conflict", "{stale:?}");
    let still_there = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id": "expected-instance-cancel", "user_id": 11}),
            None,
        ),
        2_004,
    )
    .unwrap();
    assert_eq!(still_there.as_array().unwrap().len(), 1);

    let cancelled = execute(
        &mut database,
        &request(
            "turn.queue.cancel",
            11,
            json!({
                "conversation_id": "expected-instance-cancel",
                "queue_id": "expected-instance-queue",
                "user_id": 11,
                "expected_row_instance_id": first_id
            }),
            Some("cancel-match-1"),
        ),
        2_005,
    )
    .unwrap();
    assert_eq!(cancelled["cancelled"], true);

    pair(&mut database, "expected-instance-2");
    let listed = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id": "expected-instance-cancel", "user_id": 11}),
            None,
        ),
        2_006,
    )
    .unwrap();
    let second_id = listed[0]["rowInstanceId"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);
    let stale = execute(
        &mut database,
        &request(
            "turn.queue.cancel",
            11,
            json!({
                "conversation_id": "expected-instance-cancel",
                "queue_id": "expected-instance-queue",
                "user_id": 11,
                "expected_row_instance_id": first_id
            }),
            Some("cancel-stale-2"),
        ),
        2_007,
    )
    .unwrap_err();
    assert_eq!(stale.code(), "database_conflict", "{stale:?}");
    let listed = execute(
        &mut database,
        &request(
            "queue.list",
            11,
            json!({"conv_id": "expected-instance-cancel", "user_id": 11}),
            None,
        ),
        2_008,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let cancelled = execute(
        &mut database,
        &request(
            "turn.queue.cancel",
            11,
            json!({
                "conversation_id": "expected-instance-cancel",
                "queue_id": "expected-instance-queue",
                "user_id": 11,
                "expected_row_instance_id": second_id
            }),
            Some("cancel-match-2"),
        ),
        2_009,
    )
    .unwrap();
    assert_eq!(cancelled["cancelled"], true);
}
