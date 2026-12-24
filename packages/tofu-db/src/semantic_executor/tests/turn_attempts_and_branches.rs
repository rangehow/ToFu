//! Domain semantic-executor tests: turn attempts and branches.

use super::*;

#[test]
fn conversation_updated_index_matches_sql_descending_order_and_rekeys() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for (conversation_id, updated_at, folder_id) in [
        ("a", 100, "folder-1"),
        ("aa", 100, "folder-1"),
        ("b", 100, "folder-2"),
        ("z", 200, "folder-2"),
    ] {
        let create = request(
            "conversation.create",
            11,
            json!({
                "conv_id": conversation_id,
                "user_id": 11,
                "title": conversation_id.to_uppercase(),
                "updated_at": updated_at,
                "settings": {"folderId": folder_id, "projectPath": "/project"}
            }),
            Some(&format!("create-index-{conversation_id}")),
        );
        execute(&mut database, &create, 1_000).unwrap();
    }
    let indexed_ids = |database: &AuthorityDatabase| {
        let mut transaction = database.begin(7, 11).unwrap();
        let (start, end) = EntityKey::prefix_range(
            7,
            11,
            crate::generated_tofudb_ir::CONVERSATION_UPDATED_INDEX_NAMESPACE,
            b"",
        )
        .unwrap();
        database
            .entity_scan(&mut transaction, &start, &end, 10)
            .unwrap()
            .into_iter()
            .map(|(_, value)| {
                let (logical_key, document) =
                    crate::versioned_document::materialize_stored_document(
                        database,
                        7,
                        11,
                        &value,
                        "conversations",
                    )
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&document).unwrap()["id"],
                    logical_key
                );
                logical_key
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(indexed_ids(&database), ["z", "b", "aa", "a"]);

    let list_ids = |value: &Value| {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|document| document["metadata"]["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let recent = request(
        "conversation.list",
        11,
        json!({"user_id": 11, "include_messages": false, "limit": 10}),
        None,
    );
    assert_eq!(
        list_ids(&execute(&mut database, &recent, 1_500).unwrap()),
        ["z", "b", "aa", "a"]
    );
    let by_id = request(
        "conversation.list",
        11,
        json!({
            "user_id": 11,
            "order_by": "id_asc",
            "project_path": "/project",
            "title_contains": "A",
            "settings_keys": ["folderId"],
            "limit": 10
        }),
        None,
    );
    let by_id_value = execute(&mut database, &by_id, 1_501).unwrap();
    assert_eq!(list_ids(&by_id_value), ["a", "aa"]);
    assert_eq!(
        by_id_value[0]["metadata"]["settings"],
        json!({"folderId": "folder-1"})
    );
    let catalog = request(
        "conversation.list",
        11,
        json!({
            "user_id": 11,
            "catalog_page": true,
            "include_messages": false,
            "limit": 2,
            "settings_keys": []
        }),
        None,
    );
    let first_page = execute(&mut database, &catalog, 1_502).unwrap();
    assert_eq!(first_page["total_count"], 4);
    assert_eq!(first_page["has_more"], true);
    assert_eq!(list_ids(&first_page["items"]), ["z", "b"]);
    assert_eq!(first_page["items"][0]["metadata"]["settings"], json!({}));
    let second_page = request(
        "conversation.list",
        11,
        json!({
            "user_id": 11,
            "catalog_page": true,
            "before_updated_at": 100,
            "before_id": "b",
            "limit": 2
        }),
        None,
    );
    let second_page = execute(&mut database, &second_page, 1_503).unwrap();
    assert_eq!(list_ids(&second_page["items"]), ["aa", "a"]);
    assert_eq!(second_page["has_more"], false);
    let folder_page = request(
        "conversation.list",
        11,
        json!({
            "user_id": 11,
            "catalog_page": true,
            "folder_id": "folder-1",
            "limit": 10
        }),
        None,
    );
    let folder_page = execute(&mut database, &folder_page, 1_504).unwrap();
    assert_eq!(folder_page["total_count"], 2);
    assert_eq!(list_ids(&folder_page["items"]), ["aa", "a"]);

    let update = request(
        "conversation.metadata.update",
        11,
        json!({
            "conv_id": "a",
            "user_id": 11,
            "updates": {"updated_at": 300}
        }),
        Some("rekey-index-a"),
    );
    execute(&mut database, &update, 2_000).unwrap();
    assert_eq!(indexed_ids(&database), ["a", "z", "b", "aa"]);
}

#[test]
fn sidebar_catalog_survives_a_tombstone_dense_updated_index() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for n in 1..=4 {
        execute(
            &mut database,
            &request(
                "conversation.create",
                11,
                json!({"conv_id": format!("catalog-{n}"), "user_id": 11,
                    "title": "Catalog", "settings": {}, "created_at": n * 10,
                    "updated_at": n * 10}),
                Some(&format!("create-catalog-{n}")),
            ),
            1_000,
        )
        .unwrap();
    }
    // Retired covering-index keys left by historical metadata updates.
    // Primary headers stay small; tombstones remain for OCC, not as rows.
    for batch in 0..64 {
        let mut transaction = database.begin(7, 11).unwrap();
        for n in batch * 128..(batch + 1) * 128 {
            let mut raw = (!25_u64).to_be_bytes().to_vec();
            for byte in format!("retired-{n:0248}").bytes() {
                raw.extend_from_slice(&[!byte, 0]);
            }
            raw.push(u8::MAX);
            let key = EntityKey::new(
                7,
                11,
                crate::generated_tofudb_ir::CONVERSATION_UPDATED_INDEX_NAMESPACE,
                &raw,
            )
            .unwrap();
            database.entity_delete(&mut transaction, key).unwrap();
        }
        database.commit(transaction).unwrap();
    }
    let page = execute(
        &mut database,
        &request(
            "conversation.list",
            11,
            json!({"user_id": 11, "catalog_page": true, "include_messages": false,
                "limit": 500, "settings_keys": []}),
            None,
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(page["total_count"], 4);
    assert_eq!(page["has_more"], false);
    let ids: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["catalog-4", "catalog-3", "catalog-2", "catalog-1"]);
}

#[test]
fn settled_turn_append_cow_write_footprint_stays_bounded_as_transcript_grows() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "append-footprint", "user_id": 11,
                    "title": "Turns", "settings": {}, "created_at": 1, "updated_at": 1}),
            Some("append-footprint-create"),
        ),
        1_000,
    )
    .unwrap();

    // Exercise the real receipted write path, not a synthetic single-key
    // append. Keep IDs and projection sizes fixed while the transcript and
    // all of its indexes grow. Count staged immutable blocks rather than
    // elapsed time: fsync latency is not a deterministic regression oracle.
    let mut early_bytes = 0;
    for index in 0..256 {
        let command_id = format!("append-footprint-{index:04}");
        let turn_id = format!("turn-{index:04}");
        let before = database.engine_mut_for_test().block_write_metrics();
        let result = execute(
            &mut database,
            &request(
                "turn.append_settled",
                11,
                json!({"conversation_id": "append-footprint", "user_id": 11,
                        "command_id": command_id, "actor": "assistant",
                        "projection": {"content": "x".repeat(128)},
                        "created_at": index + 2, "turn_id": turn_id}),
                Some(&command_id),
            ),
            2_000 + index * 1_000,
        )
        .unwrap();
        assert_eq!(result["turn"]["ordinal"], index);
        if index > 0 {
            assert_eq!(
                result["turn"]["parentTurnId"],
                format!("turn-{:04}", index - 1)
            );
        }
        let after = database.engine_mut_for_test().block_write_metrics();
        let blocks = after.blocks_staged - before.blocks_staged;
        let bytes = after.bytes_staged - before.bytes_staged;
        // These ceilings allow page splits and ancestor growth, but not
        // rewriting the accumulated transcript on each append.
        assert!(blocks <= 64, "append {index}: {blocks} staged blocks");
        assert!(bytes <= 512 * 1024, "append {index}: {bytes} staged bytes");
        if index == 31 {
            early_bytes = bytes;
        }
        if index == 255 {
            // Transcript-archive seal rounds (every SEAL_MIN_MESSAGES
            // appends) write one bounded transcript page + manifest —
            // a documented ~4 KiB/append amortized cost, not transcript
            // rewriting — so the growth comparison uses an ordinary
            // floor under the early baseline.
            let ordinary_baseline = early_bytes.max(4 * 1024);
            assert!(
                bytes <= ordinary_baseline * 3,
                "8x transcript growth: {early_bytes} -> {bytes} staged bytes"
            );
        }
        if matches!(index, 0 | 31 | 127 | 255) {
            eprintln!(
                "append footprint turns={} blocks={blocks} bytes={bytes}",
                index + 1
            );
        }
    }
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let turn = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({"conversation_id": "append-footprint", "user_id": 11,
                    "turn_id": "turn-0255"}),
            None,
        ),
        300_000,
    )
    .unwrap();
    assert_eq!(turn["ordinal"], 255);
    assert_eq!(turn["parentTurnId"], "turn-0254");
}

#[test]
fn settled_turn_append_is_owner_scoped_ordered_receipted_and_blob_capable() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    database
        .configure_logical_outbox(&[81; 32], 8 * 1024 * 1024, 4 * 1024 * 1024)
        .unwrap();
    let create = request(
        "conversation.create",
        11,
        json!({
            "conv_id": "turn-conversation",
            "user_id": 11,
            "title": "Turns",
            "settings": {},
            "created_at": 1,
            "updated_at": 1
        }),
        Some("turn-conversation-create"),
    );
    execute(&mut database, &create, 1_000).unwrap();

    let first = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "command_id": "ingest-human",
            "actor": "human",
            "projection": {
                "content": "question",
                "timestamp": 2,
                "role": "untrusted-duplicate",
                "turnId": "untrusted-duplicate"
            },
            "created_at": 0,
            "turn_id": "turn-human"
        }),
        Some("turn-append-human"),
    );
    let first_result = execute(&mut database, &first, 2_000).unwrap();
    assert_eq!(first_result["turn"]["turnId"], "turn-human");
    assert_eq!(first_result["turn"]["ordinal"], 0);
    assert_eq!(first_result["turn"]["parentTurnId"], Value::Null);
    assert_eq!(
        first_result["turn"]["projection"],
        json!({"content": "question", "timestamp": 2})
    );
    assert_eq!(first_result["turn"]["createdAt"], 0);
    assert_eq!(first_result["attempt"], Value::Null);
    assert_eq!(first_result["conversationRevision"], 1);
    assert_eq!(execute(&mut database, &first, 9_000).unwrap(), first_result);

    let second = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "command_id": "ingest-assistant",
            "actor": "assistant",
            "kind": "fixture",
            "projection": {
                "content": "x".repeat(20 * 1024),
                "timestamp": 3,
                "images": [
                    {
                        "base64": "aGVsbG8=",
                        "preview": "data:image/png;base64,aGVsbG8=",
                        "mediaType": " IMAGE/PNG "
                    },
                    {"preview": "data:image/webp;base64,d2VicA=="}
                ]
            },
            "created_at": 3,
            "turn_id": "turn-assistant"
        }),
        Some("turn-append-assistant"),
    );
    let second_result = execute(&mut database, &second, 3_000).unwrap();
    assert_eq!(second_result["turn"]["ordinal"], 1);
    assert_eq!(second_result["turn"]["parentTurnId"], "turn-human");
    assert_eq!(
        second_result["turn"]["projection"]["content"]
            .as_str()
            .unwrap()
            .len(),
        20 * 1024
    );
    assert_eq!(second_result["attempt"]["operation"], "ingest");
    assert_eq!(second_result["conversationRevision"], 2);

    let activity = request(
        "conversation.activity_dates",
        11,
        json!({
            "user_id": 11,
            "updated_at_gte": 0,
            "day_boundaries_ms": [1, 3, 4]
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &activity, 3_100).unwrap(),
        json!({"candidate_count": 1, "counts": [1, 1]})
    );

    let exists = request(
        "turn.exists",
        11,
        json!({"conversation_id": "turn-conversation", "user_id": 11}),
        None,
    );
    assert_eq!(execute(&mut database, &exists, 4_000).unwrap(), json!(true));
    let revision = request(
        "turn.revision",
        11,
        json!({"conversation_id": "turn-conversation", "user_id": 11}),
        None,
    );
    assert_eq!(execute(&mut database, &revision, 4_000).unwrap(), json!(2));
    let list = request(
        "turn.list",
        11,
        json!({"conversation_id": "turn-conversation", "user_id": 11}),
        None,
    );
    let listed = execute(&mut database, &list, 4_000).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["turnId"], "turn-human");
    assert_eq!(listed[1], second_result["turn"]);
    let delta = request(
        "turn.list_delta",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "since_ms": 5_002
        }),
        None,
    );
    let delta = execute(&mut database, &delta, 5_500).unwrap();
    assert_eq!(delta["turns"], json!([second_result["turn"]]));
    assert_eq!(delta["deletedTurnIds"], json!([]));
    assert_eq!(delta["serverNowMs"], 5_500);
    let deduplicated_delta = request(
        "turn.list_delta",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "since_ms": 5_002,
            "known_revisions": {"turn-assistant": 1}
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &deduplicated_delta, 5_600).unwrap(),
        json!({"turns": [], "deletedTurnIds": [], "serverNowMs": 5_600})
    );
    let get = request(
        "turn.get",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "turn_id": "turn-assistant"
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &get, 4_000).unwrap(),
        second_result["turn"]
    );
    let image = |owner, revision, index| {
        request(
            "turn.image.get",
            owner,
            json!({
                "conversation_id": "turn-conversation",
                "user_id": owner,
                "turn_id": "turn-assistant",
                "projection_revision": revision,
                "image_index": index
            }),
            None,
        )
    };
    assert_eq!(
        execute(&mut database, &image(11, 1, 0), 4_000).unwrap(),
        json!({
            "stale": false,
            "projectionRevision": 1,
            "mediaType": "image/png",
            "base64": "aGVsbG8="
        })
    );
    assert_eq!(
        execute(&mut database, &image(11, 1, 1), 4_000).unwrap(),
        json!({
            "stale": false,
            "projectionRevision": 1,
            "mediaType": "image/webp",
            "base64": "d2VicA=="
        })
    );
    assert_eq!(
        execute(&mut database, &image(11, 2, 0), 4_000).unwrap(),
        json!({"stale": true, "projectionRevision": 1})
    );
    assert_eq!(
        execute(&mut database, &image(11, 1, 2), 4_000).unwrap(),
        Value::Null
    );
    assert_eq!(
        execute(&mut database, &image(12, 1, 0), 4_000).unwrap(),
        Value::Null
    );

    let wrong_owner = request(
        "turn.get",
        12,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 12,
            "turn_id": "turn-assistant"
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &wrong_owner, 4_000).unwrap(),
        Value::Null
    );
    let other_create = request(
        "conversation.create",
        12,
        json!({
            "conv_id": "other-owner-conversation",
            "user_id": 12,
            "title": "Other",
            "settings": {},
            "created_at": 1,
            "updated_at": 1
        }),
        Some("other-owner-conversation-create"),
    );
    execute(&mut database, &other_create, 4_100).unwrap();
    let cross_owner_turn_collision = request(
        "turn.append_settled",
        12,
        json!({
            "conversation_id": "other-owner-conversation",
            "user_id": 12,
            "command_id": "cross-owner-turn-collision",
            "actor": "human",
            "projection": {"content": "must not commit"},
            "turn_id": "turn-human"
        }),
        Some("cross-owner-turn-collision"),
    );
    assert_eq!(
        execute(&mut database, &cross_owner_turn_collision, 4_200).unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let mut attempt_collision = database.begin_with_identity_claim_scopes(7, 12).unwrap();
    let existing_attempt_id = second_result["attempt"]["attemptId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        crate::turn::append_settled(
            &database,
            &mut attempt_collision,
            &crate::turn::AppendSettledRequest {
                conversation_id: "other-owner-conversation".to_owned(),
                actor: "assistant".to_owned(),
                status: "completed".to_owned(),
                projection_json: b"{}".to_vec(),
                projection_timestamp: None,
                settlement_json: b"{}".to_vec(),
                lane_id: "main".to_owned(),
                command_id: "cross-owner-attempt-collision".to_owned(),
                kind: "fixture".to_owned(),
                run_id: String::new(),
                turn_id: "unique-other-owner-turn".to_owned(),
                attempt_id: Some(existing_attempt_id),
                created_at_ms: 4_300,
                committed_at_ms: 4_300,
                defaults: crate::conversation_header::TurnDefaults {
                    allow_create: false,
                    title: "unused".to_owned(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 4_300,
                },
            },
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::WouldBlock
    );
    let changed_replay = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "command_id": "ingest-human",
            "actor": "human",
            "projection": {"content": "changed"},
            "turn_id": "turn-human"
        }),
        Some("turn-append-human"),
    );
    assert_eq!(
        execute(&mut database, &changed_replay, 5_000).unwrap_err(),
        SemanticExecutionError::ConflictFence(crate::semantic_executor::COMMAND_ID_REUSED)
    );

    let conversation_get = request(
        "conversation.get",
        11,
        json!({"conv_id": "turn-conversation", "user_id": 11}),
        None,
    );
    let projected = execute(&mut database, &conversation_get, 5_000).unwrap();
    assert_eq!(projected["metadata"]["msg_count"], 2);
    assert_eq!(projected["messages"][0]["role"], "user");
    assert_eq!(projected["messages"][0]["_turnId"], "turn-human");
    assert_eq!(projected["messages"][1]["role"], "assistant");
    assert_eq!(projected["messages"][1]["_turnId"], "turn-assistant");
    let windowed_get = request(
        "conversation.get",
        11,
        json!({
            "conv_id": "turn-conversation",
            "user_id": 11,
            "message_window": 1,
            "before_sequence": 1
        }),
        None,
    );
    let windowed = execute(&mut database, &windowed_get, 5_000).unwrap();
    assert_eq!(
        windowed["message_page"],
        json!({"total_count": 2, "start": 0, "end": 1})
    );
    assert_eq!(windowed["messages"][0]["_turnId"], "turn-human");
    let conversation_list = request(
        "conversation.list",
        11,
        json!({
            "user_id": 11,
            "ids": ["turn-conversation"],
            "include_messages": true
        }),
        None,
    );
    let projected_list = execute(&mut database, &conversation_list, 5_000).unwrap();
    assert_eq!(projected_list[0]["messages"], projected["messages"]);

    let attempt_get = request(
        "turn.attempt.get",
        11,
        json!({
            "attempt_id": second_result["attempt"]["attemptId"],
            "user_id": 11
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &attempt_get, 5_000).unwrap(),
        second_result["attempt"]
    );
    let foreign_attempt_get = request(
        "turn.attempt.get",
        12,
        json!({
            "attempt_id": second_result["attempt"]["attemptId"],
            "user_id": 12
        }),
        None,
    );
    assert_eq!(
        execute(&mut database, &foreign_attempt_get, 5_000).unwrap(),
        Value::Null
    );
    let snapshot = request(
        "turn.sync.snapshot",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "turn_limit": 1,
            "include_artifact_hint": true
        }),
        None,
    );
    let snapshot = execute(&mut database, &snapshot, 5_000).unwrap();
    assert_eq!(snapshot["conversationRevision"], 2);
    assert_eq!(snapshot["syncSequence"], 2);
    assert_eq!(snapshot["turns"], json!([second_result["turn"]]));
    assert_eq!(snapshot["attempts"], json!([second_result["attempt"]]));
    assert_eq!(snapshot["queueItems"], json!([]));
    assert_eq!(snapshot["hasArtifacts"], false);
    assert_eq!(
        snapshot["turnWindow"],
        json!({"laneId": "main", "nextBeforeOrdinal": 1, "hasMore": true, "totalTurns": 2})
    );
    let changes = request(
        "turn.sync.changes",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "after": 0,
            "limit": 1
        }),
        None,
    );
    let changes = execute(&mut database, &changes, 5_000).unwrap();
    assert_eq!(changes["head"], 2);
    assert_eq!(changes["events"].as_array().unwrap().len(), 1);
    assert_eq!(changes["events"][0]["syncSeq"], 1);
    assert_eq!(changes["events"][0]["turnId"], "turn-human");
    assert!(changes["events"][0].get("attemptId").is_none());
    assert_eq!(
        changes["events"][0]["payload"]["turns"][0],
        first_result["turn"]
    );
    assert_eq!(changes["hasMore"], true);
    assert_eq!(changes["resetRequired"], false);
    let second_change = execute(
        &mut database,
        &request(
            "turn.sync.changes",
            11,
            json!({
                "conversation_id": "turn-conversation",
                "user_id": 11,
                "after": 1,
                "limit": 1
            }),
            None,
        ),
        5_000,
    )
    .unwrap();
    assert_eq!(second_change["events"][0]["turnId"], "turn-assistant");
    assert_eq!(
        second_change["events"][0]["attemptId"],
        second_result["attempt"]["attemptId"]
    );
    let page = request(
        "turn.sync.page",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "lane_id": "main",
            "sync_sequence": 2,
            "limit": 1
        }),
        None,
    );
    let page = execute(&mut database, &page, 5_000).unwrap();
    assert_eq!(page["turns"], json!([second_result["turn"]]));
    assert_eq!(page["attempts"], json!([second_result["attempt"]]));
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["totalTurns"], 2);

    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(execute(&mut reopened, &list, 6_000).unwrap(), listed);
    assert_eq!(execute(&mut reopened, &revision, 6_000).unwrap(), json!(2));

    let branch = request(
        "turn.append_settled",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "command_id": "ingest-branch",
            "actor": "assistant",
            "lane_id": "branch-a",
            "projection": {"content": "alternate"},
            "created_at": 4,
            "turn_id": "turn-branch"
        }),
        Some("turn-append-branch"),
    );
    let branch = execute(&mut reopened, &branch, 6_100).unwrap();
    assert_eq!(branch["turn"]["ordinal"], 0);
    assert_eq!(branch["turn"]["parentTurnId"], Value::Null);
    assert_eq!(branch["conversationRevision"], 3);
    let main_document = execute(&mut reopened, &conversation_get, 6_200).unwrap();
    assert_eq!(main_document["metadata"]["msg_count"], 2);
    assert_eq!(main_document["messages"].as_array().unwrap().len(), 2);
    let branch_list = request(
        "turn.list",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "lane_id": "branch-a"
        }),
        None,
    );
    assert_eq!(
        execute(&mut reopened, &branch_list, 6_200).unwrap(),
        json!([branch["turn"]])
    );
    let branched_snapshot = request(
        "turn.sync.snapshot",
        11,
        json!({
            "conversation_id": "turn-conversation",
            "user_id": 11,
            "turn_limit": 1
        }),
        None,
    );
    let branched_snapshot = execute(&mut reopened, &branched_snapshot, 6_200).unwrap();
    assert_eq!(branched_snapshot["turns"].as_array().unwrap().len(), 3);
    assert!(branched_snapshot.get("turnWindow").is_none());
}

#[test]
fn turn_resume_plan_read_returns_only_the_current_owned_settled_source_pin() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({"conv_id": "resume-plan", "user_id": 11, "title": "Fixture", "settings": {}}),
            Some("resume-plan-conversation"),
        ),
        1_000,
    )
    .unwrap();
    let mut attempts = std::collections::BTreeMap::new();
    for status in ["failed", "interrupted", "truncated", "completed"] {
        let turn_id = format!("turn-{status}");
        let settled = execute(
            &mut database,
            &request(
                "turn.append_settled",
                11,
                json!({
                    "conversation_id": "resume-plan", "user_id": 11,
                    "command_id": turn_id, "actor": "assistant", "status": status,
                    "turn_id": turn_id,
                    "projection": {"content": "must not appear in pin"}
                }),
                Some(&turn_id),
            ),
            2_000,
        )
        .unwrap();
        attempts.insert(
            status,
            settled["attempt"]["attemptId"].as_str().unwrap().to_owned(),
        );
    }
    let snapshot = request(
        "turn.sync.snapshot",
        11,
        json!({"conversation_id": "resume-plan", "user_id": 11}),
        None,
    );
    let before = execute(&mut database, &snapshot, 3_000).unwrap();
    let read = |owner, turn: &str, attempt: &str, revision: Value| {
        request(
            "turn.resume.plan.read",
            owner,
            json!({
                "user_id": owner, "conversation_id": "resume-plan", "turn_id": turn,
                "attempt_id": attempt, "projection_revision": revision
            }),
            None,
        )
    };
    for status in ["failed", "interrupted", "truncated"] {
        let turn_id = format!("turn-{status}");
        let attempt_id = attempts[status].as_str();
        assert_eq!(
            execute(
                &mut database,
                &read(11, &turn_id, attempt_id, json!(1)),
                3_000
            )
            .unwrap(),
            json!({
                "status": "source_pinned", "conversationId": "resume-plan", "turnId": turn_id,
                "attemptId": attempt_id, "projectionRevision": 1, "sourceStatus": status
            })
        );
    }
    for (owner, turn, attempt, revision, status) in [
        (11, "turn-failed", "failed", 0, "stale_source"),
        (11, "turn-failed", "truncated", 1, "stale_source"),
        (11, "turn-completed", "completed", 1, "source_unavailable"),
        (11, "missing", "failed", 1, "source_unavailable"),
        (12, "turn-failed", "failed", 1, "source_unavailable"),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &read(owner, turn, attempts[attempt].as_str(), json!(revision)),
                3_000,
            )
            .unwrap(),
            json!({"status": status})
        );
    }
    assert_eq!(
        execute(
            &mut database,
            &read(11, "turn-failed", attempts["failed"].as_str(), json!(-1)),
            3_000,
        )
        .unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "turn.resume.plan.read: invalid payload".to_owned()
        )
    );
    assert_eq!(execute(&mut database, &snapshot, 3_000).unwrap(), before);
}

#[test]
fn turn_attempt_create_is_atomic_owner_scoped_and_lost_ack_replayable() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "attempt-create-conversation",
                "user_id": 11,
                "title": "Attempt create",
                "settings": {}
            }),
            Some("attempt-create-conversation-command"),
        ),
        1_000,
    )
    .unwrap();
    let settled = execute(
        &mut database,
        &request(
            "turn.append_settled",
            11,
            json!({
                "conversation_id": "attempt-create-conversation",
                "user_id": 11,
                "command_id": "attempt-create-seed",
                "actor": "assistant",
                "kind": "reply",
                "projection": {
                    "content": "partial answer",
                    "thinking": "private tail",
                    "segments": [],
                    "toolRounds": []
                },
                "settlement": {
                    "outcome": "completed",
                    "cause": "fixture",
                    "resumeOptions": [{"operation": "continue", "anchor": {}}]
                },
                "turn_id": "attempt-create-turn"
            }),
            Some("attempt-create-seed-receipt"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(settled["turn"]["projectionRevision"], 1);

    let create = request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": "attempt-create-conversation",
            "turn_id": "attempt-create-turn",
            "user_id": 11,
            "command_id": "attempt-create-idempotency",
            "operation": "regenerate",
            "dispatch_mode": "conversation_executor",
            "target_actor": "assistant",
            "target_kind": "reply",
            "expected_projection_revision": 1,
            "config": {"temperature": 0.25, "_conversationExecutionIdentity": {
                "capabilities": ["schedule_manage.run.provider_probe_daily"],
                "capabilityBinding": null,
            }}
        }),
        Some("attempt-create-receipt"),
    );
    let created = execute(&mut database, &create, 3_000).unwrap();
    assert_eq!(created["turn"]["status"], "pending");
    assert_eq!(created["turn"]["projectionRevision"], 2);
    assert_eq!(created["turn"]["projection"]["content"], "");
    assert_eq!(created["turn"]["projection"]["thinking"], "");
    assert_eq!(created["attempt"]["operation"], "regenerate");
    assert_eq!(created["attempt"]["status"], "pending");
    assert_eq!(
        created["attempt"]["commandId"],
        "attempt-create-idempotency"
    );
    assert!(created["attempt"].get("_config").is_none());
    assert_eq!(created["conversationRevision"], 2);
    assert_eq!(created["streamCursor"], 1);
    assert_eq!(created["idempotentReplay"], false);
    assert_eq!(created["_needsStart"], true);

    let read = request(
        "turn.attempt.get",
        11,
        json!({"attempt_id": created["attempt"]["attemptId"], "user_id": 11, "include_execution_config": true}),
        None,
    );
    let private_attempt = execute(&mut database, &read, 3_001).unwrap();
    assert_eq!(private_attempt["config"]["temperature"], 0.25);
    assert_eq!(
        private_attempt["config"]["_conversationExecutionIdentity"]["capabilityBinding"],
        json!({
            "conversationId": created["turn"]["conversationId"],
            "turnId": created["turn"]["turnId"],
            "attemptId": created["attempt"]["attemptId"],
        })
    );
    let mut stale = create.clone();
    let mut stale_payload: Value = serde_json::from_slice(&stale.payload).unwrap();
    stale_payload["command_id"] = json!("attempt-create-stale");
    stale.payload = serde_json::to_vec(&stale_payload).unwrap();
    stale.command_id = Some("attempt-create-stale".to_owned());
    assert_eq!(
        execute(&mut database, &stale, 3_002).unwrap_err(),
        SemanticExecutionError::TurnProjectionStale,
    );
    assert_eq!(
        execute(&mut database, &read, 3_002).unwrap(),
        private_attempt
    );

    let mut replay_request = create.clone();
    replay_request.command_id = Some("attempt-create-replay-receipt".to_owned());
    let replay = execute(&mut database, &replay_request, 9_000).unwrap();
    assert_eq!(replay["attempt"], created["attempt"]);
    assert_eq!(replay["turn"], created["turn"]);
    assert_eq!(replay["conversationRevision"], 2);
    assert_eq!(replay["idempotentReplay"], true);

    let foreign = request(
        "turn.attempt.create",
        12,
        json!({
            "conversation_id": "attempt-create-conversation",
            "turn_id": "attempt-create-turn",
            "user_id": 12,
            "command_id": "foreign-attempt-create",
            "operation": "regenerate",
            "target_actor": "assistant",
            "target_kind": "reply",
            "expected_projection_revision": 1
        }),
        Some("foreign-attempt-create-receipt"),
    );
    assert_eq!(
        execute(&mut database, &foreign, 4_000).unwrap_err(),
        SemanticExecutionError::NotFound
    );
}

#[test]
fn turn_attempt_create_regenerate_discards_later_turns_only_on_an_exact_acknowledgement() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for conversation_id in ["later-turns", "later-turns-continue"] {
        execute(&mut database, &request("conversation.create", 11, json!({
                "conv_id": conversation_id, "user_id": 11, "title": "Later turns", "settings": {}
            }), Some(&format!("{conversation_id}-conversation"))), 1_000).unwrap();
        for (turn_id, actor, settlement) in [
            ("question", "human", json!({})),
            (
                "interrupted",
                "assistant",
                json!({
                    "outcome": "interrupted", "cause": "server_restart",
                    "resumeOptions": [{"operation": "continue", "anchor": {}}]
                }),
            ),
            ("owner-later", "human", json!({})),
            ("reply-later", "assistant", json!({"outcome": "completed"})),
        ] {
            execute(&mut database, &request("turn.append_settled", 11, json!({
                    "conversation_id": conversation_id, "user_id": 11,
                    "command_id": format!("{conversation_id}-seed-{turn_id}"), "actor": actor,
                    "kind": "reply", "turn_id": format!("{conversation_id}-{turn_id}"),
                    "settlement": settlement,
                    "projection": {"content": turn_id, "thinking": "", "segments": [], "toolRounds": []}
                }), Some(&format!("{conversation_id}-seed-{turn_id}-receipt"))), 2_000).unwrap();
        }
    }
    let attempt =
        |conversation_id: &str, operation: &str, command: &str, acknowledgement: Option<Value>| {
            let mut payload = json!({
                "conversation_id": conversation_id, "user_id": 11,
                "turn_id": format!("{conversation_id}-interrupted"),
                "command_id": command, "operation": operation,
                "dispatch_mode": "conversation_executor",
                "expected_projection_revision": 1, "config": {}
            });
            if operation == "regenerate" {
                payload["target_actor"] = json!("assistant");
                payload["target_kind"] = json!("reply");
            }
            if let Some(acknowledgement) = acknowledgement {
                payload["discard_later_turn_ids"] = acknowledgement;
            }
            request(
                "turn.attempt.create",
                11,
                payload,
                Some(&format!("{command}-receipt")),
            )
        };
    let turn_count = |database: &mut AuthorityDatabase, conversation_id: &str| {
        execute(
            database,
            &request(
                "turn.sync.snapshot",
                11,
                json!({
                    "conversation_id": conversation_id, "user_id": 11
                }),
                None,
            ),
            3_500,
        )
        .unwrap()["turns"]
            .as_array()
            .unwrap()
            .len()
    };
    // Continue completes the old Turn in place: no acknowledgement, no loss.
    let continued = execute(
        &mut database,
        &attempt("later-turns-continue", "continue", "continue", None),
        3_000,
    )
    .unwrap();
    assert_eq!(continued["deletedTurnIds"], json!([]));
    assert_eq!(turn_count(&mut database, "later-turns-continue"), 4);
    let regenerate = |command: &str, acknowledgement: Option<Value>| {
        attempt("later-turns", "regenerate", command, acknowledgement)
    };
    assert_eq!(
        execute(&mut database, &regenerate("unacknowledged", None), 3_000).unwrap_err(),
        SemanticExecutionError::TurnLaterTurnsUnacknowledged
    );
    assert_eq!(
        execute(
            &mut database,
            &regenerate("stale", Some(json!(["later-turns-owner-later"]))),
            3_000
        )
        .unwrap_err(),
        SemanticExecutionError::TurnLaterTurnsChanged
    );
    for malformed in [
        json!(["later-turns-owner-later", "later-turns-owner-later"]),
        json!([""]),
        json!([7]),
        json!("later-turns-owner-later"),
    ] {
        assert_eq!(
            execute(
                &mut database,
                &regenerate("malformed", Some(malformed)),
                3_000
            )
            .unwrap_err(),
            SemanticExecutionError::InvalidPayloadFence(
                "turn.attempt.create: invalid payload".to_owned()
            )
        );
    }
    assert_eq!(turn_count(&mut database, "later-turns"), 4);
    let created = execute(
        &mut database,
        &regenerate(
            "acknowledged",
            Some(json!([
                "later-turns-reply-later",
                "later-turns-owner-later"
            ])),
        ),
        4_000,
    )
    .unwrap();
    assert_eq!(
        created["deletedTurnIds"],
        json!(["later-turns-owner-later", "later-turns-reply-later"])
    );
    assert_eq!(created["attempt"]["operation"], "regenerate");
    assert_eq!(turn_count(&mut database, "later-turns"), 2);
}

#[test]
fn regenerate_admits_the_anchor_its_resume_option_advertises() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        &request(
            "conversation.create",
            11,
            json!({
                "conv_id": "regenerate-anchor", "user_id": 11, "title": "Regenerate", "settings": {}
            }),
            Some("regenerate-anchor-conversation"),
        ),
        1_000,
    )
    .unwrap();
    execute(&mut database, &request("turn.append_settled", 11, json!({
            "conversation_id": "regenerate-anchor", "user_id": 11, "command_id": "regenerate-anchor-seed",
            "actor": "assistant", "kind": "reply", "turn_id": "regenerate-anchor-turn",
            "projection": {"content": "done", "thinking": "", "segments": [], "toolRounds": []},
            "settlement": {"outcome": "completed", "cause": "fixture", "resumeOptions": [
                {"operation": "regenerate", "anchor": {"type": "turn_start"}}]}
        }), Some("regenerate-anchor-seed-receipt")), 2_000).unwrap();
    let create = |command: &str, anchor: Value| {
        request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "regenerate-anchor", "turn_id": "regenerate-anchor-turn",
                "user_id": 11, "command_id": command, "operation": "regenerate",
                "dispatch_mode": "conversation_executor", "target_actor": "assistant",
                "target_kind": "reply", "expected_projection_revision": 1, "config": {},
                "resume_anchor": anchor
            }),
            Some(&format!("{command}-receipt")),
        )
    };
    assert_eq!(
        execute(
            &mut database,
            &create("stale-anchor", json!({"type": "tool_checkpoint"})),
            3_000
        )
        .unwrap_err(),
        SemanticExecutionError::Conflict
    );
    let created = execute(
        &mut database,
        &create("advertised-anchor", json!({"type": "turn_start"})),
        3_000,
    )
    .unwrap();
    assert_eq!(created["attempt"]["operation"], "regenerate");
    assert_eq!(
        created["attempt"]["resumeAnchor"],
        json!({"type": "turn_start"})
    );
}

#[test]
fn resume_context_rebind_ir_rejects_content_and_oversized_snapshots() {
    let request = request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": "resume-context", "turn_id": "reply", "user_id": 11,
            "command_id": "resume-context", "operation": "continue",
            "expected_projection_revision": 1,
            "input_update": {"contextSnapshot": null}
        }),
        Some("resume-context-receipt"),
    );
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
    let mut ir = compile_turn(admitted, 1_000).unwrap();
    ir.validate().unwrap();
    for update in [
        json!({"content": "changed"}),
        json!({"contextSnapshot": {"snapshot": {"model": "x".repeat(17 * 1024)}}}),
        json!({"contextSnapshot": null, "content": "changed"}),
    ] {
        match &mut ir.steps[0] {
            TransactionIrStep::TurnAttemptCreate { request, .. } => {
                request.input_update = Some(update.as_object().unwrap().clone());
            }
            _ => panic!("expected attempt-create transaction"),
        }
        let error = ir.validate().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{update}");
        assert_eq!(error.to_string(), "invalid Turn attempt create", "{update}");
    }
}

#[test]
fn resume_attempt_create_rebinds_context_snapshot_without_rewriting_submitted() {
    // Pause → switch-model → continue refreshes ONLY the submitted rail:
    // the contextSnapshot rebind applies surgically onto the CURRENT
    // parent projection (legacy `_ctx` dropped, no client revision
    // fence), while any content edit stays regenerate-only. Mirrors the
    // sidecar contract locked by
    // packages/tofu-turn-lifecycle/tests
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let pair = execute(
        &mut database,
        &request(
            "turn.create_pair",
            11,
            json!({
                "conversation_id": "resume-ctx-conversation",
                "user_id": 11,
                "command_id": "resume-ctx-pair",
                "input_projection": {"content": "hello"},
                "conversation_defaults": {"allowCreate": true},
                "now": 1_000
            }),
            Some("resume-ctx-pair-receipt"),
        ),
        1_000,
    )
    .unwrap();
    let turn_id = pair["turn"]["turnId"].as_str().unwrap().to_owned();
    let parent_id = pair["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let interrupted = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": pair["attempt"]["attemptId"],
                "user_id": 11,
                "terminal": true,
                "status": "interrupted",
                "settlement": {
                    "outcome": "interrupted",
                    "cause": "user",
                    "resumeOptions": [{"operation": "continue", "anchor": {}}]
                },
                "now": 2_000
            }),
            Some("resume-ctx-settle"),
        ),
        2_000,
    )
    .unwrap();
    assert_eq!(interrupted["applied"], true);
    // Seed the legacy `_ctx` rail the rebind must drop.
    execute(
        &mut database,
        &request(
            "turn.projection.update",
            11,
            json!({
                "conversation_id": "resume-ctx-conversation",
                "turn_id": parent_id,
                "user_id": 11,
                "projection": {"content": "hello", "_ctx": {"model": "gpt-4o"}},
                "expected_projection_revision": 1,
                "updated_at": 2_500
            }),
            Some("resume-ctx-seed-ctx"),
        ),
        2_500,
    )
    .unwrap();
    let settled = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "resume-ctx-conversation",
                "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        2_600,
    )
    .unwrap();

    // A content edit stays regenerate-only.
    let edit = request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": "resume-ctx-conversation",
            "turn_id": turn_id,
            "user_id": 11,
            "command_id": "resume-ctx-edit",
            "operation": "continue",
            "expected_projection_revision": settled["projectionRevision"],
            "input_update": {"content": "rewritten"}
        }),
        Some("resume-ctx-edit-receipt"),
    );
    assert_eq!(
        execute(&mut database, &edit, 3_000).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "turn.attempt.create: invalid payload".to_owned()
        )
    );

    // An oversized snapshot is refused outright.
    let oversized = request(
        "turn.attempt.create",
        11,
        json!({
            "conversation_id": "resume-ctx-conversation",
            "turn_id": turn_id,
            "user_id": 11,
            "command_id": "resume-ctx-oversized",
            "operation": "continue",
            "expected_projection_revision": settled["projectionRevision"],
            "input_update": {"contextSnapshot": {
                "blockId": "turn-context",
                "snapshot": {"model": "x".repeat(17 * 1024)}
            }}
        }),
        Some("resume-ctx-oversized-receipt"),
    );
    assert_eq!(
        execute(&mut database, &oversized, 3_000).unwrap_err(),
        SemanticExecutionError::InvalidPayloadFence(
            "turn.attempt.create: invalid payload".to_owned()
        )
    );

    // The rail rebind merges into the CURRENT parent projection; a stale
    // expected_input_projection_revision is display-state, never a fence.
    let rail = json!({
        "blockId": "turn-context",
        "snapshot": {"model": "kimi-k3", "toolsLabel": "Tools"}
    });
    let resumed = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "resume-ctx-conversation",
                "turn_id": turn_id,
                "user_id": 11,
                "command_id": "resume-ctx-continue",
                "operation": "continue",
                "expected_projection_revision": settled["projectionRevision"],
                "expected_input_projection_revision": 0,
                "input_update": {"contextSnapshot": rail}
            }),
            Some("resume-ctx-continue-receipt"),
        ),
        3_100,
    )
    .unwrap();
    assert_eq!(resumed["turn"]["status"], "pending");
    let submitted = &resumed["submittedTurn"];
    assert_eq!(submitted["projection"]["content"], "hello");
    assert_eq!(submitted["projection"]["contextSnapshot"], rail);
    assert!(submitted["projection"].get("_ctx").is_none());
    assert_eq!(submitted["projectionRevision"], 3);

    // A null contextSnapshot clears the rail on the next resume.
    let interrupted_again = execute(
        &mut database,
        &request(
            "turn.event.record",
            11,
            json!({
                "attempt_id": resumed["attempt"]["attemptId"],
                "user_id": 11,
                "terminal": true,
                "status": "interrupted",
                "settlement": {
                    "outcome": "interrupted",
                    "cause": "user",
                    "resumeOptions": [{"operation": "continue", "anchor": {}}]
                },
                "now": 4_000
            }),
            Some("resume-ctx-settle-again"),
        ),
        4_000,
    )
    .unwrap();
    assert_eq!(interrupted_again["applied"], true);
    let settled_again = execute(
        &mut database,
        &request(
            "turn.get",
            11,
            json!({
                "conversation_id": "resume-ctx-conversation", "turn_id": turn_id,
                "user_id": 11
            }),
            None,
        ),
        4_050,
    )
    .unwrap();
    let cleared = execute(
        &mut database,
        &request(
            "turn.attempt.create",
            11,
            json!({
                "conversation_id": "resume-ctx-conversation",
                "turn_id": turn_id,
                "user_id": 11,
                "command_id": "resume-ctx-clear",
                "operation": "continue",
                "expected_projection_revision": settled_again["projectionRevision"],
                "input_update": {"contextSnapshot": Value::Null}
            }),
            Some("resume-ctx-clear-receipt"),
        ),
        4_100,
    )
    .unwrap();
    let cleared_submitted = &cleared["submittedTurn"];
    assert_eq!(cleared_submitted["projection"]["content"], "hello");
    assert!(cleared_submitted["projection"]
        .get("contextSnapshot")
        .is_none());
    assert_eq!(cleared_submitted["projectionRevision"], 4);
}
