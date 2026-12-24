//! Domain semantic-executor tests: conversations and trash.

use super::*;

#[test]
fn conversation_create_preserves_count_receipt_owner_and_global_id_semantics() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
        database
            .configure_logical_outbox(&[73; 32], 4 * 1024 * 1024, 2 * 1024 * 1024)
            .unwrap();
        let create = request(
            "conversation.create",
            11,
            json!({
                "conv_id": "conversation-1",
                "user_id": 11,
                "title": "界".repeat(501),
                "settings": {"large": "x".repeat(16 * 1024)},
                "created_at": 0,
                "updated_at": 0
            }),
            Some("conversation-create-1"),
        );
        assert_eq!(
            execute(&mut database, &create, 2_000).unwrap(),
            json!({"applied": true, "rev": 0})
        );
        assert_eq!(
            execute(&mut database, &create, 9_000).unwrap(),
            json!({"applied": true, "rev": 0})
        );
        let get = request(
            "conversation.get",
            11,
            json!({
                "conv_id": "conversation-1",
                "user_id": 11,
                "message_window": 5
            }),
            None,
        );
        assert_eq!(
            execute(&mut database, &get, 9_000).unwrap(),
            json!({
                "metadata": {
                    "id": "conversation-1",
                    "user_id": 11,
                    "title": "界".repeat(500),
                    "created_at": 0,
                    "updated_at": 0,
                    "settings": {"large": "x".repeat(16 * 1024)},
                    "msg_count": 0,
                    "search_text": "",
                    "rev": 0
                },
                "messages": [],
                "source": "sidecar",
                "message_page": {"total_count": 0, "start": 0, "end": 0}
            })
        );
        let settings_update = request(
            "conversation.settings.update",
            11,
            json!({
                "conv_id": "conversation-1",
                "user_id": 11,
                "updates": {"model": "new"},
                "expected_rev": 0
            }),
            Some("conversation-settings-1"),
        );
        assert_eq!(
            execute(&mut database, &settings_update, 9_010).unwrap(),
            json!({"applied": true, "missing": false, "conflict": false, "rev": 0})
        );
        assert_eq!(
            execute(&mut database, &settings_update, 9_011).unwrap(),
            json!({"applied": true, "missing": false, "conflict": false, "rev": 0})
        );
        let replacement_conflict = request(
            "conversation.settings.update",
            11,
            json!({
                "conv_id": "conversation-1",
                "user_id": 11,
                "updates": {"only": true},
                "replace": true,
                "expected_settings": {"model": "stale"}
            }),
            Some("conversation-settings-conflict"),
        );
        assert_eq!(
            execute(&mut database, &replacement_conflict, 9_020).unwrap(),
            json!({"applied": false, "missing": false, "conflict": true, "rev": 0})
        );
        let metadata_update = request(
            "conversation.metadata.update",
            11,
            json!({
                "conv_id": "conversation-1",
                "user_id": 11,
                "updates": {"title": "renamed", "updated_at": 0}
            }),
            Some("conversation-metadata-1"),
        );
        assert_eq!(
            execute(&mut database, &metadata_update, 9_030).unwrap(),
            json!({"applied": true, "missing": false, "rev": 0})
        );
        let updated = execute(&mut database, &get, 9_040).unwrap();
        assert_eq!(updated["metadata"]["title"], "renamed");
        assert_eq!(updated["metadata"]["updated_at"], 0);
        assert_eq!(updated["metadata"]["rev"], 0);
        assert_eq!(updated["metadata"]["settings"]["model"], "new");
        assert_eq!(
            updated["metadata"]["settings"]["large"],
            Value::String("x".repeat(16 * 1024))
        );
        let cross_owner_get = request(
            "conversation.get",
            12,
            json!({"conv_id": "conversation-1", "user_id": 12}),
            None,
        );
        assert_eq!(
            execute(&mut database, &cross_owner_get, 9_000).unwrap(),
            Value::Null
        );
        let owner_count = request("conversation.count", 11, json!({"user_id": 11}), None);
        assert_eq!(
            execute(&mut database, &owner_count, 9_001).unwrap(),
            json!({"count": 1})
        );
        let other_count = request("conversation.count", 12, json!({"user_id": 12}), None);
        assert_eq!(
            execute(&mut database, &other_count, 9_002).unwrap(),
            json!({"count": 0})
        );
        let cross_owner_duplicate = request(
            "conversation.create",
            12,
            json!({"conv_id": "conversation-1", "user_id": 12}),
            Some("conversation-create-2"),
        );
        assert_eq!(
            execute(&mut database, &cross_owner_duplicate, 9_003).unwrap_err(),
            SemanticExecutionError::Conflict
        );
        assert_eq!(
            database.logical_outbox_status(7, 11).unwrap().last_sequence,
            4
        );

        let mut scoped = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        let unrelated_global_key =
            EntityKey::new(7, u64::MAX, "not_conversation_claims", b"x").unwrap();
        assert_eq!(
            database
                .entity_get(&mut scoped, &unrelated_global_key)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        for namespace in [
            crate::generated_tofudb_ir::CONVERSATION_ID_CLAIM_NAMESPACE,
            crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
            crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE,
        ] {
            let claim_key = EntityKey::new(7, u64::MAX, namespace, b"probe").unwrap();
            assert!(database
                .entity_get(&mut scoped, &claim_key)
                .unwrap()
                .is_none());
        }
        let wrong_tenant_claim = EntityKey::new(
            8,
            u64::MAX,
            crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
            b"probe",
        )
        .unwrap();
        assert_eq!(
            database
                .entity_get(&mut scoped, &wrong_tenant_claim)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let mut ordinary = database.begin(7, 11).unwrap();
        let global_claim = EntityKey::new(
            7,
            u64::MAX,
            crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
            b"turn-human",
        )
        .unwrap();
        assert_eq!(
            database
                .entity_get(&mut ordinary, &global_claim)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let owner_count = request("conversation.count", 11, json!({"user_id": 11}), None);
    assert_eq!(
        execute(&mut reopened, &owner_count, 10_000).unwrap(),
        json!({"count": 1})
    );
}

#[test]
fn conversation_get_windows_around_a_main_lane_turn_anchor() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for index in 0..7_u64 {
        let turn = format!("anchor-turn-{index}");
        let actor = if index % 2 == 0 { "human" } else { "assistant" };
        execute(
            &mut database,
            &request(
                "turn.append_settled",
                11,
                json!({
                    "conversation_id": "anchored", "user_id": 11, "actor": actor,
                    "command_id": format!("{turn}-command"), "turn_id": turn,
                    "projection": {"content": format!("message {index}")},
                    "conversation_defaults": {"allowCreate": true, "title": "Anchored"},
                    "now": 1_000 + index,
                }),
                Some(&format!("anchor-turn-{index}-receipt")),
            ),
            1_000 + index,
        )
        .unwrap();
    }
    let mut read = |payload: Value| {
        execute(
            &mut database,
            &request(
                "conversation.get",
                11,
                json!({"conv_id": "anchored", "user_id": 11})
                    .as_object()
                    .unwrap()
                    .clone()
                    .into_iter()
                    .chain(payload.as_object().unwrap().clone())
                    .collect(),
                None,
            ),
            2_000,
        )
    };
    for (anchor, window, expected_turns, page) in [
        (
            "anchor-turn-3",
            3,
            vec![2, 3, 4],
            json!({"total_count": 7, "start": 2, "end": 5, "anchor_sequence": 3}),
        ),
        (
            "anchor-turn-6",
            4,
            vec![3, 4, 5, 6],
            json!({"total_count": 7, "start": 3, "end": 7, "anchor_sequence": 6}),
        ),
        (
            "anchor-turn-0",
            5,
            vec![0, 1, 2],
            json!({"total_count": 7, "start": 0, "end": 3, "anchor_sequence": 0}),
        ),
        (
            "missing-turn",
            3,
            vec![],
            json!({"total_count": 7, "start": 0, "end": 0, "anchor_sequence": null}),
        ),
    ] {
        let document = read(json!({"message_window": window, "anchor_turn_id": anchor})).unwrap();
        assert_eq!(document["message_page"], page, "{anchor}");
        let turns: Vec<String> = document["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["_turnId"].as_str().unwrap().to_owned())
            .collect();
        let expected: Vec<String> = expected_turns
            .iter()
            .map(|index| format!("anchor-turn-{index}"))
            .collect();
        assert_eq!(turns, expected, "{anchor}");
    }
    let plain = read(json!({"message_window": 2})).unwrap();
    assert!(plain["message_page"].get("anchor_sequence").is_none());
    for invalid in [
        json!({"anchor_turn_id": "anchor-turn-1"}),
        json!({"message_window": 2, "before_sequence": 4, "anchor_turn_id": "anchor-turn-1"}),
        json!({"message_window": 2, "anchor_turn_id": ""}),
        json!({"message_window": 2, "anchor_turn_id": "x".repeat(129)}),
        json!({"message_window": 2, "anchor_turn_id": 7}),
        json!({"message_window": 2, "derive_messages": false, "anchor_turn_id": "anchor-turn-1"}),
    ] {
        assert_eq!(
            read(invalid.clone()),
            Err(SemanticExecutionError::InvalidPayloadFence(
                "conversation.get: invalid payload".to_owned()
            )),
            "{invalid}"
        );
    }
}

#[test]
fn large_compaction_archive_uses_blob_budget_and_survives_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id":"large-archive", "user_id":11}),
            Some("large-create"),
        ),
        1_000,
    )
    .unwrap();
    let content = "界".repeat(3 * 1024 * 1024);
    let create = request(
        "compaction_archive.create",
        11,
        json!({
            "archive_id":"large-archive-1", "conversation_id":"large-archive", "user_id":11,
            "messages":[{"role":"tool", "content":content}], "created_at_ms":2_000
        }),
        Some("large-archive-create"),
    );
    assert!(create.payload.len() > crate::protocol::MAX_PAYLOAD_BYTES);
    let saved = execute(&mut database, &create, 2_000).unwrap();
    assert_eq!(execute(&mut database, &create, 2_001).unwrap(), saved);
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let get = request(
        "compaction_archive.get",
        11,
        json!({
            "archive_id":"large-archive-1", "conversation_id":"large-archive", "user_id":11,
            "include_messages":true
        }),
        None,
    );
    let recovered = execute(&mut database, &get, 3_000).unwrap();
    assert_eq!(recovered["messages"][0]["content"], content);
    let foreign = request(
        "compaction_archive.get",
        12,
        json!({
            "archive_id":"large-archive-1", "conversation_id":"large-archive", "user_id":12
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &foreign, 3_001),
        Err(SemanticExecutionError::NotFound)
    );
}

#[test]
fn compaction_archives_are_bounded_owner_scoped_and_clone_without_payload_rewrite() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[91; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    for (owner, conversation, command) in [
        (11, "archive-source", "archive-conversation-1"),
        (12, "archive-foreign", "archive-conversation-2"),
    ] {
        execute(
                &mut database,
                &request(
                    "conversation.create",
                    owner,
                    json!({"conv_id": conversation, "user_id": owner, "title": "Archive", "settings": {}}),
                    Some(command),
                ),
                1_000,
            )
            .unwrap();
    }
    assert_eq!(
        execute(
            &mut database,
            &request(
                "compaction_archive.create",
                11,
                json!({
                    "archive_id": "private-envelope",
                    "conversation_id": "archive-source",
                    "user_id": 11,
                    "messages": [{"_tofuArchivedMessageCodec": {}}]
                }),
                Some("private-envelope-create"),
            ),
            1_500,
        ),
        Err(SemanticExecutionError::InvalidPayloadFence(
            "compaction_archive.create: invalid payload".to_owned()
        ))
    );
    let large_content = "payload".repeat(20_000);
    let create = request(
        "compaction_archive.create",
        11,
        json!({
            "archive_id": "archive-1",
            "conversation_id": "archive-source",
            "user_id": 11,
            "messages": [{"role": "user", "content": large_content}],
            "summary": "before",
            "receipt": {},
            "trigger": "manual",
            "task_id": "historical-task",
            "round_num": 4,
            "model": "model-a",
            "tokens_before": 900,
            "tokens_after": 0,
            "msgs_before": 1,
            "msgs_after": 0,
            "reason": "budget",
            "created_at_ms": 2_000
        }),
        Some("archive-create-1"),
    );
    assert_eq!(
        execute(&mut database, &create, 2_000).unwrap(),
        json!({"created": true, "archiveId": "archive-1"})
    );
    assert_eq!(
        execute(&mut database, &create, 9_000).unwrap(),
        json!({"created": true, "archiveId": "archive-1"})
    );
    let list = request(
        "compaction_archive.list",
        11,
        json!({"conversation_id": "archive-source", "user_id": 11}),
        None,
    );
    let listed = execute(&mut database, &list, 3_000).unwrap();
    assert_eq!(listed["archives"][0]["id"], "archive-1");
    assert_eq!(listed["archives"][0]["summaryPreview"], "before");
    assert!(listed["archives"][0].get("receipt").is_none());
    let source_messages_reference_before = {
        let mut transaction = database.begin(7, 11).unwrap();
        let key = EntityKey::new(
            7,
            11,
            crate::generated_tofudb_ir::COMPACTION_ARCHIVE_MESSAGES_NAMESPACE,
            b"archive-1",
        )
        .unwrap();
        let stored = database
            .entity_get(&mut transaction, &key)
            .unwrap()
            .unwrap();
        crate::versioned_document::stored_blob_reference(&stored)
            .unwrap()
            .expect("large archive messages must use a blob")
    };

    let update = request(
        "compaction_archive.update_summary",
        11,
        json!({
            "archive_id": "archive-1",
            "user_id": 11,
            "summary": "after",
            "tokens_after": 300,
            "msgs_after": 2,
            "receipt": {"status": "completed", "strategy": "selective_summary"}
        }),
        Some("archive-update-1"),
    );
    assert_eq!(
        execute(&mut database, &update, 4_000).unwrap(),
        json!({"updated": true})
    );
    let get = request(
        "compaction_archive.get",
        11,
        json!({"conversation_id": "archive-source", "archive_id": "archive-1", "user_id": 11, "include_messages": true}),
        None,
    );
    let loaded = execute(&mut database, &get, 5_000).unwrap();
    assert_eq!(loaded["archive"]["summary"], "after");
    assert_eq!(loaded["archive"]["resultStatus"], "completed");
    assert_eq!(loaded["messages"][0]["content"], large_content);
    let source_messages_reference_after = {
        let mut transaction = database.begin(7, 11).unwrap();
        let key = EntityKey::new(
            7,
            11,
            crate::generated_tofudb_ir::COMPACTION_ARCHIVE_MESSAGES_NAMESPACE,
            b"archive-1",
        )
        .unwrap();
        let stored = database
            .entity_get(&mut transaction, &key)
            .unwrap()
            .unwrap();
        crate::versioned_document::stored_blob_reference(&stored)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        source_messages_reference_after,
        source_messages_reference_before
    );

    let collision = request(
        "compaction_archive.create",
        12,
        json!({"archive_id": "archive-1", "conversation_id": "archive-foreign", "user_id": 12, "messages": []}),
        Some("archive-collision"),
    );
    assert_eq!(
        execute(&mut database, &collision, 6_000),
        Err(SemanticExecutionError::Conflict)
    );

    let clone = request(
        "conversation.clone",
        11,
        json!({"conv_id": "archive-source", "destination_conv_id": "archive-clone", "user_id": 11}),
        Some("archive-clone-command"),
    );
    assert_eq!(
        execute(&mut database, &clone, 7_000).unwrap()["archiveCount"],
        1
    );
    let clone_list = execute(
        &mut database,
        &request(
            "compaction_archive.list",
            11,
            json!({"conversation_id": "archive-clone", "user_id": 11}),
            None,
        ),
        8_000,
    )
    .unwrap();
    let cloned_id = clone_list["archives"][0]["id"].as_str().unwrap().to_owned();
    assert_ne!(cloned_id, "archive-1");
    assert_ne!(clone_list["archives"][0]["taskId"], "historical-task");
    let cloned = execute(
        &mut database,
        &request(
            "compaction_archive.get",
            11,
            json!({"conversation_id": "archive-clone", "archive_id": cloned_id, "user_id": 11}),
            None,
        ),
        8_100,
    )
    .unwrap();
    assert_eq!(cloned["messages"], loaded["messages"]);
    assert_eq!(cloned["archive"]["summary"], "after");
    let cloned_messages_reference = {
        let mut transaction = database.begin(7, 11).unwrap();
        let key = EntityKey::new(
            7,
            11,
            crate::generated_tofudb_ir::COMPACTION_ARCHIVE_MESSAGES_NAMESPACE,
            cloned_id.as_bytes(),
        )
        .unwrap();
        let stored = database
            .entity_get(&mut transaction, &key)
            .unwrap()
            .unwrap();
        crate::versioned_document::stored_blob_reference(&stored)
            .unwrap()
            .unwrap()
    };
    assert_eq!(cloned_messages_reference, source_messages_reference_before);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.purge",
                11,
                json!({"conv_id": "archive-clone", "user_id": 11}),
                Some("archive-clone-purge"),
            ),
            8_200,
        )
        .unwrap(),
        json!({"purged": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "compaction_archive.create",
                12,
                json!({
                    "archive_id": cloned_id,
                    "conversation_id": "archive-foreign",
                    "user_id": 12,
                    "messages": []
                }),
                Some("archive-reuse-after-purge"),
            ),
            8_300,
        )
        .unwrap()["created"],
        true
    );

    execute(
        &mut database,
        &request(
            "compaction_archive.create",
            11,
            json!({
                "archive_id": "archive-2",
                "conversation_id": "archive-source",
                "user_id": 11,
                "messages": [{"role": "user", "content": "newer"}],
                "created_at_ms": 8_500
            }),
            Some("archive-create-2"),
        ),
        8_500,
    )
    .unwrap();
    assert_eq!(
        execute(
            &mut database,
            &request(
                "compaction_archive.prune",
                11,
                json!({"conversation_id": "archive-source", "user_id": 11, "keep": 1}),
                Some("archive-prune"),
            ),
            8_600,
        )
        .unwrap(),
        json!({"deleted": 1})
    );
    assert_eq!(
        execute(&mut database, &list, 8_700).unwrap()["archives"][0]["id"],
        "archive-2"
    );
    execute(
        &mut database,
        &request(
            "conversation.delete",
            11,
            json!({"conv_id": "archive-source", "user_id": 11}),
            Some("archive-source-delete"),
        ),
        8_800,
    )
    .unwrap();
    assert_eq!(
        execute(&mut database, &list, 8_850),
        Err(SemanticExecutionError::NotFound)
    );
    execute(
        &mut database,
        &request(
            "conversation.restore",
            11,
            json!({"conv_id": "archive-source", "user_id": 11}),
            Some("archive-source-restore"),
        ),
        8_900,
    )
    .unwrap();
    assert_eq!(
        execute(&mut database, &list, 8_950).unwrap()["archives"][0]["id"],
        "archive-2"
    );

    assert_eq!(
        execute(
            &mut database,
            &request(
                "compaction_archive.delete_conversation",
                11,
                json!({"conversation_id": "archive-source", "user_id": 11}),
                Some("archive-delete-all")
            ),
            9_000,
        )
        .unwrap(),
        json!({"deleted": 1})
    );
    assert_eq!(
        execute(&mut database, &list, 9_100).unwrap(),
        json!({"archives": []})
    );
    assert_eq!(
        database.logical_outbox_status(7, 11).unwrap().last_sequence,
        10
    );
}

#[test]
fn conversation_clone_remaps_an_inert_snapshot_without_touching_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[83; 32], 1024 * 1024, 256 * 1024)
        .unwrap();
    let create = request(
        "conversation.create",
        11,
        json!({
            "conv_id": "clone-source",
            "user_id": 11,
            "title": "Source",
            "settings": {"folderId": "folder-a", "activeTaskId": "live-task",
                "desktopEnabled": true, "desktopControlEnabled": true}
        }),
        Some("clone-source-create"),
    );
    execute(&mut database, &create, 1_000).unwrap();
    let human = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "clone-source",
            "user_id": 11,
            "actor": "human",
            "command_id": "clone-source-human-command",
            "turn_id": "clone-source-human",
            "projection": {"content": "hello"}
        }),
        Some("clone-source-human-receipt"),
    );
    execute(&mut database, &human, 1_010).unwrap();
    let assistant = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "clone-source",
            "user_id": 11,
            "actor": "assistant",
            "command_id": "clone-source-assistant-command",
            "turn_id": "clone-source-assistant",
            "projection": {
                "content": "world",
                "approvalRequired": {"id": "must-not-copy"},
                "toolRounds": [{"taskId": "source-task", "status": "done"}],
                "timingTrace": {"taskId": "source-task", "status": "done", "running": false}
            }
        }),
        Some("clone-source-assistant-receipt"),
    );
    let source_assistant = execute(&mut database, &assistant, 1_020).unwrap();
    let source_attempt_id = source_assistant["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let clone = request(
        "conversation.clone",
        11,
        json!({
            "conv_id": "clone-source",
            "destination_conv_id": "clone-destination",
            "user_id": 11,
            "title": "Snapshot"
        }),
        Some("clone-source-to-destination"),
    );
    let cloned = execute(&mut database, &clone, 2_000).unwrap();
    assert_eq!(
        cloned,
        json!({
            "cloned": true,
            "missing": false,
            "busy": false,
            "conversationId": "clone-destination",
            "turnCount": 2,
            "archiveCount": 0,
            "rev": 0
        })
    );
    assert_eq!(execute(&mut database, &clone, 2_001).unwrap(), cloned);
    let get_destination = request(
        "conversation.get",
        11,
        json!({"conv_id": "clone-destination", "user_id": 11}),
        None,
    );
    let destination = execute(&mut database, &get_destination, 2_010).unwrap();
    assert_eq!(destination["metadata"]["title"], "Snapshot");
    assert_eq!(
        destination["metadata"]["settings"],
        json!({"folderId": "folder-a", "clonedFrom": "clone-source"})
    );
    assert_eq!(destination["metadata"]["msg_count"], 2);
    assert_eq!(destination["messages"][0]["content"], "hello");
    assert_eq!(destination["messages"][1]["content"], "world");
    assert_ne!(
        destination["messages"][0]["_turnId"],
        Value::String("clone-source-human".to_owned())
    );
    assert!(destination["messages"][0].get("_msgId").is_none());
    assert!(destination["messages"][1]["_attemptId"].is_null());
    assert!(destination["messages"][1].get("approvalRequired").is_none());
    let cloned_task = destination["messages"][1]["toolRounds"][0]["taskId"]
        .as_str()
        .unwrap();
    assert!(cloned_task.starts_with("clone-task-"));
    assert_ne!(cloned_task, "source-task");
    assert_eq!(
        destination["messages"][1]["timingTrace"]["taskId"],
        cloned_task
    );
    let snapshot = request(
        "turn.sync.snapshot",
        11,
        json!({"conversation_id": "clone-destination", "user_id": 11}),
        None,
    );
    let snapshot = execute(&mut database, &snapshot, 2_020).unwrap();
    assert_eq!(
        snapshot["turns"][1]["parentTurnId"],
        snapshot["turns"][0]["turnId"]
    );
    let source_attempt = request(
        "turn.attempt.get",
        11,
        json!({"attempt_id": source_attempt_id, "user_id": 11}),
        None,
    );
    assert!(!execute(&mut database, &source_attempt, 2_030)
        .unwrap()
        .is_null());
    let owner_count = request("conversation.count", 11, json!({"user_id": 11}), None);
    assert_eq!(
        execute(&mut database, &owner_count, 2_040).unwrap()["count"],
        2
    );
    let foreign = request(
        "conversation.clone",
        12,
        json!({
            "conv_id": "clone-source",
            "destination_conv_id": "foreign-clone",
            "user_id": 12
        }),
        Some("foreign-clone"),
    );
    assert_eq!(
        execute(&mut database, &foreign, 2_050).unwrap(),
        json!({"cloned": false, "missing": true, "busy": false})
    );
}

#[test]
fn conversation_clone_copies_a_transcript_larger_than_one_legacy_document() {
    // A real long agent conversation serializes to tens of megabytes. The
    // clone used to hold every Turn projection in memory behind the 8 MiB
    // single-document ceiling, so a conversation that the authority had
    // already stored could not be copied at all (2026-10-22 report).
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let create = request(
        "conversation.create",
        11,
        json!({"conv_id": "large-source", "user_id": 11, "title": "Large"}),
        Some("large-source-create"),
    );
    execute(&mut database, &create, 1_000).unwrap();
    const TURNS: usize = 12;
    let payload = "x".repeat(1024 * 1024);
    for index in 0..TURNS {
        let append = request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "large-source",
                "user_id": 11,
                "actor": if index % 2 == 0 { "human" } else { "assistant" },
                "command_id": format!("large-source-command-{index}"),
                "turn_id": format!("large-source-turn-{index}"),
                "projection": {"content": payload.clone()}
            }),
            Some(format!("large-source-receipt-{index}").leak()),
        );
        execute(&mut database, &append, 1_010 + index as u64).unwrap();
    }
    let clone = request(
        "conversation.clone",
        11,
        json!({
            "conv_id": "large-source",
            "destination_conv_id": "large-destination",
            "user_id": 11,
            "title": "Large copy"
        }),
        Some("large-source-clone"),
    );
    let cloned = execute(&mut database, &clone, 2_000).unwrap();
    assert_eq!(cloned["cloned"], true);
    assert_eq!(cloned["turnCount"], TURNS as u64);
    let snapshot = request(
        "turn.sync.snapshot",
        11,
        json!({"conversation_id": "large-destination", "user_id": 11}),
        None,
    );
    let snapshot = execute(&mut database, &snapshot, 2_010).unwrap();
    assert_eq!(snapshot["turns"].as_array().unwrap().len(), TURNS);
    assert_eq!(
        snapshot["turns"][TURNS - 1]["projection"]["content"]
            .as_str()
            .unwrap()
            .len(),
        1024 * 1024
    );
}

#[test]
fn conversation_clone_terminalizes_a_live_authority_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let create = request(
        "conversation.create",
        11,
        json!({"conv_id": "live-source", "user_id": 11, "title": "Live"}),
        Some("live-source-create"),
    );
    execute(&mut database, &create, 1_000).unwrap();
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::turn::append_settled(
        &database,
        &mut transaction,
        &crate::turn::AppendSettledRequest {
            conversation_id: "live-source".to_owned(),
            actor: "assistant".to_owned(),
            status: "running".to_owned(),
            projection_json: serde_json::to_vec(&json!({
                "content": "visible partial answer",
                "approvalRequired": {"id": "live-approval"},
                "activeTaskId": "live-task",
                "toolRounds": [
                    {"taskId": "live-task", "status": "done", "toolContent": "kept"},
                    {"taskId": "live-task", "status": "awaiting_human"}
                ],
                "timingTrace": {"taskId": "live-task", "status": "running", "running": true},
                "segments": [
                    {"type": "tool_use", "result": {"status": "done"}},
                    {"type": "tool_use", "result": {"status": "running"}}
                ]
            }))
            .unwrap(),
            projection_timestamp: None,
            settlement_json: serde_json::to_vec(&json!({
                "outcome": "running",
                "cause": "streaming",
                "resumeOptions": []
            }))
            .unwrap(),
            lane_id: "main".to_owned(),
            command_id: "live-turn-command".to_owned(),
            kind: "reply".to_owned(),
            run_id: "live-run".to_owned(),
            turn_id: "live-source-turn".to_owned(),
            attempt_id: Some("live-source-attempt".to_owned()),
            created_at_ms: 1_010,
            committed_at_ms: 1_010,
            defaults: crate::conversation_header::TurnDefaults {
                allow_create: false,
                title: String::new(),
                settings_json: b"{}".to_vec(),
                created_at_ms: 1_000,
            },
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();
    let clone = request(
        "conversation.clone",
        11,
        json!({
            "conv_id": "live-source",
            "destination_conv_id": "live-destination",
            "user_id": 11
        }),
        Some("live-source-clone"),
    );
    assert!(execute(&mut database, &clone, 2_000).unwrap()["cloned"]
        .as_bool()
        .unwrap());
    let snapshot = request(
        "turn.sync.snapshot",
        11,
        json!({"conversation_id": "live-destination", "user_id": 11}),
        None,
    );
    let cloned = execute(&mut database, &snapshot, 2_010).unwrap();
    let turn = &cloned["turns"][0];
    assert_eq!(turn["status"], "interrupted");
    assert!(turn["currentAttemptId"].is_null());
    assert_eq!(turn["runId"], "");
    assert_eq!(turn["settlement"]["cause"], "conversation_cloned_snapshot");
    assert_eq!(turn["projection"]["content"], "visible partial answer");
    assert!(turn["projection"].get("approvalRequired").is_none());
    assert!(turn["projection"].get("activeTaskId").is_none());
    assert_eq!(turn["projection"]["toolRounds"][0]["status"], "done");
    assert_eq!(turn["projection"]["toolRounds"][1]["status"], "aborted");
    assert_eq!(turn["projection"]["toolRounds"][0]["toolContent"], "kept");
    assert_eq!(turn["projection"]["timingTrace"]["status"], "aborted");
    assert_eq!(turn["projection"]["timingTrace"]["running"], false);
    assert_eq!(
        turn["projection"]["segments"][0]["result"]["status"],
        "done"
    );
    assert_eq!(
        turn["projection"]["segments"][1]["result"]["status"],
        "aborted"
    );
    let cloned_task_id = turn["projection"]["toolRounds"][0]["taskId"]
        .as_str()
        .unwrap();
    assert!(cloned_task_id.starts_with("clone-task-"));
    assert_eq!(turn["projection"]["timingTrace"]["taskId"], cloned_task_id);
    let source = request(
        "turn.get",
        11,
        json!({
            "conversation_id": "live-source",
            "turn_id": "live-source-turn",
            "user_id": 11
        }),
        None,
    );
    let source = execute(&mut database, &source, 2_020).unwrap();
    assert_eq!(source["status"], "running");
    assert_eq!(source["currentAttemptId"], "live-source-attempt");
    assert_eq!(source["runId"], "live-run");
}

#[test]
fn conversation_clone_range_witness_rejects_a_mixed_projection_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "clone-race-source", "user_id": 11}),
            Some("clone-race-source-create"),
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
                "conversation_id": "clone-race-source",
                "user_id": 11,
                "command_id": "clone-race-turn-command",
                "actor": "assistant",
                "turn_id": "clone-race-turn",
                "projection": {"content": "before"}
            }),
            Some("clone-race-turn-append"),
        ),
        1_010,
    )
    .unwrap();
    let mut clone_transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::conversation_header::clone_conversation(
        &database,
        &mut clone_transaction,
        &crate::conversation_header::CloneRequest {
            source_conversation_id: "clone-race-source".to_owned(),
            destination_conversation_id: "clone-race-destination".to_owned(),
            title: None,
            identity_seed: [91; 32],
            committed_at_ms: 2_000,
        },
    )
    .unwrap();
    let update = request(
        "turn.projection.update",
        11,
        json!({
            "conversation_id": "clone-race-source",
            "turn_id": "clone-race-turn",
            "user_id": 11,
            "projection": {"content": "after"},
            "expected_projection_revision": 1,
            "updated_at": 2_001
        }),
        Some("clone-race-source-update"),
    );
    execute(&mut database, &update, 2_001).unwrap();
    assert_eq!(
        database.commit(clone_transaction).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let destination = request(
        "conversation.get",
        11,
        json!({"conv_id": "clone-race-destination", "user_id": 11}),
        None,
    );
    assert!(execute(&mut database, &destination, 2_010)
        .unwrap()
        .is_null());
    let source = request(
        "turn.get",
        11,
        json!({
            "conversation_id": "clone-race-source",
            "turn_id": "clone-race-turn",
            "user_id": 11
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &source, 2_011).unwrap()["projection"]["content"],
        "after"
    );
}

#[test]
fn conversation_delete_atomically_detaches_active_and_executable_state() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[84; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "trash-conversation",
                "user_id": 11,
                "title": "Recoverable",
                "settings": {"activeTaskId": "must-not-reactivate"}
            }),
            Some("trash-create"),
        ),
        1_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "trash-conversation-child", "user_id": 11}),
            Some("trash-prefix-neighbor-create"),
        ),
        1_001,
    )
    .unwrap();
    let appended = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "trash-conversation",
                "user_id": 11,
                "command_id": "trash-append",
                "actor": "assistant",
                "projection": {"content": "x".repeat(20 * 1024)},
                "turn_id": "trash-turn"
            }),
            Some("trash-append"),
        ),
        2_000,
    )
    .unwrap();
    let attempt_id = appended["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    let delete_request = request(
        "conversation.delete",
        11,
        json!({"conv_id": "trash-conversation", "user_id": 11}),
        Some("trash-delete"),
    );
    let deleted = json!({"deleted": true, "recoverable": true, "deletedAt": 3_000});
    assert_eq!(
        execute(&mut database, &delete_request, 3_000).unwrap(),
        deleted
    );
    assert_eq!(
        execute(&mut database, &delete_request, 9_000).unwrap(),
        deleted
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.get",
                11,
                json!({"conv_id": "trash-conversation", "user_id": 11}),
                None,
            ),
            3_001,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(
            &mut database,
            &request("conversation.count", 11, json!({"user_id": 11}), None),
            3_002,
        )
        .unwrap(),
        json!({"count": 1})
    );
    assert!(execute(
        &mut database,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "trash-conversation-child", "user_id": 11}),
            None,
        ),
        3_002,
    )
    .unwrap()
    .is_object());
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.list",
                11,
                json!({"conversation_id": "trash-conversation", "user_id": 11}),
                None,
            ),
            3_003,
        )
        .unwrap(),
        json!([])
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "turn.attempt.get",
                11,
                json!({"attempt_id": attempt_id, "user_id": 11}),
                None,
            ),
            3_004,
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.delete",
                11,
                json!({"conv_id": "trash-conversation", "user_id": 11}),
                Some("trash-delete-again"),
            ),
            3_005,
        )
        .unwrap(),
        json!({"deleted": false, "alreadyDeleted": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.restore",
                12,
                json!({"conv_id": "trash-conversation", "user_id": 12}),
                Some("foreign-trash-restore"),
            ),
            3_006,
        )
        .unwrap(),
        json!({"restored": false, "conflict": false, "missing": true})
    );

    let pin_id = {
        let transaction = database.begin(7, 11).unwrap();
        crate::conversation_header::trash_pin_id(&transaction, "trash-conversation")
    };
    let mut trash = database
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .unwrap();
    let trashed_turns = crate::turn::list_values_until(
        &database,
        &mut trash,
        "trash-conversation",
        None,
        &mut || false,
    )
    .unwrap();
    assert_eq!(trashed_turns.len(), 1);
    assert_eq!(
        trashed_turns[0]["projection"]["content"]
            .as_str()
            .unwrap()
            .len(),
        20 * 1024
    );
    drop(trash);
    drop(database);

    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[84; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    let mut trash = database
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::turn::list_values_until(
            &database,
            &mut trash,
            "trash-conversation",
            None,
            &mut || false
        )
        .unwrap()
        .len(),
        1
    );
    drop(trash);

    let restore_request = request(
        "conversation.restore",
        11,
        json!({"conv_id": "trash-conversation", "user_id": 11}),
        Some("trash-restore"),
    );
    let restored = json!({
        "restored": true,
        "conflict": false,
        "missing": false,
        "rev": 2,
        "turnCount": 1
    });
    assert_eq!(
        execute(&mut database, &restore_request, 4_000).unwrap(),
        restored
    );
    assert_eq!(
        execute(&mut database, &restore_request, 9_000).unwrap(),
        restored
    );
    assert!(database
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .is_none());
    let conversation = execute(
        &mut database,
        &request(
            "conversation.get",
            11,
            json!({"conv_id": "trash-conversation", "user_id": 11}),
            None,
        ),
        4_001,
    )
    .unwrap();
    assert_eq!(conversation["metadata"]["rev"], 2);
    assert_eq!(conversation["metadata"]["settings"], json!({}));
    let turns = execute(
        &mut database,
        &request(
            "turn.list",
            11,
            json!({"conversation_id": "trash-conversation", "user_id": 11}),
            None,
        ),
        4_002,
    )
    .unwrap();
    assert_eq!(turns.as_array().unwrap().len(), 1);
    assert_eq!(turns[0]["currentAttemptId"], Value::Null);
    assert_eq!(turns[0]["runId"], "");
    assert!(turns[0].get("_executionEpoch").is_none());
    assert_eq!(
        turns[0]["projection"]["content"].as_str().unwrap().len(),
        20 * 1024
    );
    let snapshot = execute(
        &mut database,
        &request(
            "turn.sync.snapshot",
            11,
            json!({"conversation_id": "trash-conversation", "user_id": 11}),
            None,
        ),
        4_003,
    )
    .unwrap();
    assert_eq!(snapshot["attempts"], json!([]));
    assert_eq!(snapshot["syncSequence"], 0);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.restore",
                11,
                json!({"conv_id": "trash-conversation", "user_id": 11}),
                Some("trash-restore-again"),
            ),
            4_004,
        )
        .unwrap(),
        json!({"restored": false, "conflict": true, "missing": false})
    );
    let appended_after_restore = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "trash-conversation",
                "user_id": 11,
                "command_id": "post-restore-append",
                "actor": "assistant",
                "projection": {"content": "new"},
                "turn_id": "post-restore-turn"
            }),
            Some("post-restore-append"),
        ),
        5_000,
    )
    .unwrap();
    let new_attempt = appended_after_restore["attempt"]["attemptId"]
        .as_str()
        .unwrap();
    assert!(execute(
        &mut database,
        &request(
            "turn.attempt.get",
            11,
            json!({"attempt_id": new_attempt, "user_id": 11}),
            None,
        ),
        5_001,
    )
    .unwrap()
    .is_object());
}

#[test]
fn conversation_purge_removes_trash_capsule_age_indexes_and_global_identities() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[85; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "purge-conversation", "user_id": 11}),
            Some("purge-create"),
        ),
        1_000,
    )
    .unwrap();
    let appended = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "purge-conversation",
                "user_id": 11,
                "command_id": "purge-append",
                "actor": "assistant",
                "projection": {"content": "retired"},
                "turn_id": "purge-turn"
            }),
            Some("purge-append"),
        ),
        2_000,
    )
    .unwrap();
    let attempt_id = appended["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    execute(
        &mut database,
        &request(
            "turn.delete",
            11,
            json!({
                "conversation_id": "purge-conversation",
                "user_id": 11,
                "turn_ids": ["purge-turn"]
            }),
            Some("purge-turn-delete"),
        ),
        3_000,
    )
    .unwrap();
    execute(
        &mut database,
        &request(
            "conversation.delete",
            11,
            json!({"conv_id": "purge-conversation", "user_id": 11}),
            Some("purge-delete"),
        ),
        4_000,
    )
    .unwrap();
    let pin_id = {
        let transaction = database.begin(7, 11).unwrap();
        crate::conversation_header::trash_pin_id(&transaction, "purge-conversation")
    };
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.purge",
                11,
                json!({"conv_id": "purge-conversation", "user_id": 11}),
                Some("purge-final")
            ),
            5_000,
        )
        .unwrap(),
        json!({"purged": true})
    );
    assert!(database
        .begin_persistent_snapshot(7, 11, &pin_id)
        .unwrap()
        .is_none());
    let mut claims = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for (namespace, identity) in [
        (
            crate::generated_tofudb_ir::CONVERSATION_ID_CLAIM_NAMESPACE,
            "purge-conversation",
        ),
        (
            crate::generated_tofudb_ir::TURN_ID_CLAIM_NAMESPACE,
            "purge-turn",
        ),
        (
            crate::generated_tofudb_ir::ATTEMPT_ID_CLAIM_NAMESPACE,
            attempt_id.as_str(),
        ),
    ] {
        let key = EntityKey::new(7, u64::MAX, namespace, identity.as_bytes()).unwrap();
        assert!(database.entity_get(&mut claims, &key).unwrap().is_none());
    }
    drop(claims);
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.purge",
                11,
                json!({"conv_id": "purge-conversation", "user_id": 11}),
                Some("purge-missing")
            ),
            5_001,
        )
        .unwrap(),
        json!({"purged": false})
    );
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "purge-conversation", "user_id": 11}),
            Some("purge-recreate"),
        ),
        6_000,
    )
    .unwrap();
    assert!(execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "purge-conversation",
                "user_id": 11,
                "command_id": "purge-reappend",
                "actor": "human",
                "projection": {"content": "reused safely"},
                "turn_id": "purge-turn"
            }),
            Some("purge-reappend"),
        ),
        7_000,
    )
    .unwrap()
    .is_object());
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.purge",
                11,
                json!({"conv_id": "purge-conversation", "user_id": 11}),
                Some("purge-active")
            ),
            8_000,
        )
        .unwrap(),
        json!({"purged": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request("conversation.count", 11, json!({"user_id": 11}), None),
            8_001,
        )
        .unwrap(),
        json!({"count": 0})
    );
}

#[test]
fn conversation_trash_prune_is_owner_scoped_oldest_first_and_bounded() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[86; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    for (conversation_id, deleted_at_ms) in [("prune-old", 2_000), ("prune-new", 3_000)] {
        execute(
            &mut database,
            &request(
                "conversation.create",
                11,
                json!({"conv_id": conversation_id, "user_id": 11}),
                Some(&format!("create-{conversation_id}")),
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
                Some(&format!("delete-{conversation_id}")),
            ),
            deleted_at_ms,
        )
        .unwrap();
    }
    let prune = |command_id: &str| {
        request(
            "conversation.trash.prune",
            11,
            json!({"deleted_before_ms": 4_000, "max_conversations": 1}),
            Some(command_id),
        )
    };
    assert_eq!(
        execute(&mut database, &prune("prune-page-1"), 5_000).unwrap(),
        json!({"purgedConversations": 1, "remaining": true})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.restore",
                11,
                json!({"conv_id": "prune-old", "user_id": 11}),
                Some("restore-pruned-old")
            ),
            5_001,
        )
        .unwrap(),
        json!({"restored": false, "conflict": false, "missing": true})
    );
    assert_eq!(
        execute(&mut database, &prune("prune-page-2"), 5_002).unwrap(),
        json!({"purgedConversations": 1, "remaining": false})
    );
    assert_eq!(
        execute(
            &mut database,
            &request(
                "conversation.trash.prune",
                12,
                json!({"deleted_before_ms": 4_000, "max_conversations": 1}),
                Some("foreign-prune")
            ),
            5_003,
        )
        .unwrap(),
        json!({"purgedConversations": 0, "remaining": false})
    );
}
