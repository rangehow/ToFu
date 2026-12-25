use super::*;
use std::path::Path;
use std::sync::Arc;

use crate::vfs::{DeterministicVfs, FaultAction, FaultRule, Operation, Vfs};

fn deadline_fixture_conversation(database: &mut AuthorityDatabase, id: &str, with_turn: bool) {
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create(
        database,
        &mut tx,
        &CreateRequest {
            conversation_id: id.to_owned(),
            title: format!("Deadline fixture {id}"),
            settings_json: b"{}".to_vec(),
            created_at_ms: 1,
            updated_at_ms: 1,
            committed_at_ms: 1,
        },
    )
    .unwrap();
    if with_turn {
        crate::turn::append_settled(
            database,
            &mut tx,
            &crate::turn::AppendSettledRequest {
                conversation_id: id.to_owned(),
                actor: "assistant".to_owned(),
                status: "pending".to_owned(),
                projection_json: br#"{"content":"","thinking":"","segments":[],"toolRounds":[]}"#
                    .to_vec(),
                projection_timestamp: None,
                settlement_json: b"{}".to_vec(),
                lane_id: "main".to_owned(),
                command_id: format!("command-{id}"),
                kind: "reply".to_owned(),
                run_id: String::new(),
                turn_id: format!("{id}-turn"),
                attempt_id: Some(format!("{id}-attempt")),
                created_at_ms: 1,
                committed_at_ms: 1,
                defaults: TurnDefaults {
                    allow_create: false,
                    title: String::new(),
                    settings_json: b"{}".to_vec(),
                    created_at_ms: 1,
                },
            },
        )
        .unwrap();
    }
    database.commit(tx).unwrap();
}

#[test]
fn list_include_messages_fails_loud_when_the_deadline_elapses() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    deadline_fixture_conversation(&mut database, "conv-a", false);
    deadline_fixture_conversation(&mut database, "conv-b", false);
    for order in [ListOrder::IdAscending, ListOrder::UpdatedDescending] {
        let request = ListRequest {
            project_path: None,
            title_contains: None,
            ids: None,
            updated_at_gte: None,
            updated_at_gt: None,
            created_at_lt: None,
            order,
            settings_keys: None,
            include_messages: true,
            limit: 10,
        };
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        // Unlimited budget: both conversations hydrate (empty lanes).
        let listed = list(&database, &mut tx, &request, &mut || false).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&listed)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // The first hydration check passes, the second reports the
        // deadline spent: a list cannot degrade one entry's history
        // silently, so the whole operation fails as `deadline_elapsed`.
        let mut checks = 0;
        let error = list(&database, &mut tx, &request, &mut || {
            checks += 1;
            checks > 1
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}

#[test]
fn get_with_messages_fails_loud_when_the_deadline_elapses() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    deadline_fixture_conversation(&mut database, "conv-get", true);
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    // Baseline: the message window reads through under an open budget.
    let full = get(&database, &mut tx, "conv-get", true, 0, None, &mut || false)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&full).unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // A spent budget surfaces as `deadline_elapsed` instead of a window
    // the caller cannot distinguish from a complete history.
    let error = get(&database, &mut tx, "conv-get", true, 0, None, &mut || true).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn small_owner_ordered_lists_preserve_filters_limits_and_settings() {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut database = AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs).unwrap();
    for (id, updated, project) in [("a", 10, "/one"), ("b", 20, "/two"), ("c", 20, "/one")] {
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        create(
            &database,
            &mut tx,
            &CreateRequest {
                conversation_id: id.to_owned(),
                title: format!("Fixture {id}"),
                settings_json: serde_json::to_vec(&json!({"projectPath":project,"retained":true}))
                    .unwrap(),
                created_at_ms: 1,
                updated_at_ms: updated,
                committed_at_ms: updated,
            },
        )
        .unwrap();
        database.commit(tx).unwrap();
    }
    let mut request = ListRequest {
        project_path: None,
        title_contains: None,
        ids: None,
        updated_at_gte: None,
        updated_at_gt: None,
        created_at_lt: None,
        order: ListOrder::UpdatedDescending,
        settings_keys: Some(vec!["retained".to_owned()]),
        include_messages: false,
        limit: 2,
    };
    let read = |request: &ListRequest| {
        let mut tx = database.begin(7, 11).unwrap();
        serde_json::from_slice::<Value>(&list(&database, &mut tx, request, &mut || false).unwrap())
            .unwrap()
    };
    let rows = read(&request);
    assert_eq!(rows[0]["metadata"]["id"], "c");
    assert_eq!(rows[1]["metadata"]["id"], "b");
    assert_eq!(rows[0]["metadata"]["settings"], json!({"retained":true}));
    request.project_path = Some("/one".to_owned());
    request.updated_at_gte = Some(10);
    request.created_at_lt = Some(2);
    request.include_messages = true;
    let rows = read(&request);
    assert_eq!(rows[0]["metadata"]["id"], "c");
    assert_eq!(rows[1]["metadata"]["id"], "a");
    assert_eq!(rows[0]["messages"], json!([]));
    request.ids = Some(["a".to_owned()].into_iter().collect());
    request.title_contains = Some("TURE A".to_owned());
    assert_eq!(read(&request).as_array().unwrap().len(), 1);
    request.updated_at_gt = Some(10);
    assert_eq!(read(&request), json!([]));
    request.updated_at_gt = None;
    request.limit = 0;
    assert_eq!(read(&request), json!([]));
}

fn create_fixture(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    timestamp: u64,
) {
    create(
        database,
        transaction,
        &CreateRequest {
            conversation_id: conversation_id.to_owned(),
            title: "Fixture".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: timestamp,
            updated_at_ms: timestamp,
            committed_at_ms: timestamp,
        },
    )
    .unwrap();
}

fn legacy_append_sequence(
    database: &mut AuthorityDatabase,
    conversation_id: &str,
    defaults: &TurnDefaults,
    now_ms: u64,
    increment: bool,
) -> (u64, u64) {
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    ensure_for_turn(
        database,
        &mut transaction,
        conversation_id,
        defaults,
        now_ms,
        now_ms,
    )
    .unwrap();
    let epoch = execution_epoch(database, &mut transaction, conversation_id).unwrap();
    let revision = advance_for_turn(
        database,
        &mut transaction,
        conversation_id,
        now_ms,
        now_ms,
        increment,
    )
    .unwrap();
    database.commit(transaction).unwrap();
    (epoch, revision)
}

fn fused_append_sequence(
    database: &mut AuthorityDatabase,
    conversation_id: &str,
    defaults: &TurnDefaults,
    now_ms: u64,
    increment: bool,
) -> (u64, u64) {
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let outcome = advance_for_turn_append(
        database,
        &mut transaction,
        conversation_id,
        defaults,
        now_ms,
        now_ms,
        increment,
    )
    .unwrap();
    database.commit(transaction).unwrap();
    outcome
}

fn header_state(
    database: &mut AuthorityDatabase,
    conversation_id: &str,
) -> (serde_json::Map<String, Value>, u64) {
    let mut read = database.begin(7, 11).unwrap();
    load_header(database, &mut read, conversation_id)
        .unwrap()
        .expect("fixture conversation exists")
}

#[test]
fn advance_for_turn_append_matches_the_legacy_three_call_sequence() {
    let defaults = TurnDefaults {
        allow_create: false,
        title: "Fixture".to_owned(),
        settings_json: b"{}".to_vec(),
        created_at_ms: 100,
    };
    // Keep directories alive until their databases have dropped. Dropping
    // inline TempDir temporaries removes live authority paths before commit.
    let legacy_directory = tempfile::tempdir().unwrap();
    let fused_directory = tempfile::tempdir().unwrap();
    let mut legacy = AuthorityDatabase::initialize(legacy_directory.path()).unwrap();
    let mut fused = AuthorityDatabase::initialize(fused_directory.path()).unwrap();
    let mut seed = legacy.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&legacy, &mut seed, "conversation", 100);
    legacy.commit(seed).unwrap();
    let mut seed = fused.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&fused, &mut seed, "conversation", 100);
    fused.commit(seed).unwrap();

    // Empty-settings appends take the fused single-store path.
    for (now, increment) in [(200u64, true), (300, true), (400, false)] {
        let expected =
            legacy_append_sequence(&mut legacy, "conversation", &defaults, now, increment);
        let actual = fused_append_sequence(&mut fused, "conversation", &defaults, now, increment);
        assert_eq!(expected, actual);
    }
    assert_eq!(
        header_state(&mut legacy, "conversation"),
        header_state(&mut fused, "conversation"),
        "fused header state diverged from the legacy sequence"
    );

    // Settings merges fall back to the legacy two-store version sequence.
    let merge_defaults = TurnDefaults {
        allow_create: false,
        title: "Fixture".to_owned(),
        settings_json: br#"{"activeTaskId":"task-9","projectPath":"/perf"}"#.to_vec(),
        created_at_ms: 100,
    };
    let expected = legacy_append_sequence(&mut legacy, "conversation", &merge_defaults, 500, true);
    let actual = fused_append_sequence(&mut fused, "conversation", &merge_defaults, 500, true);
    assert_eq!(expected, actual);
    let (legacy_header, fused_header) = (
        header_state(&mut legacy, "conversation"),
        header_state(&mut fused, "conversation"),
    );
    assert_eq!(legacy_header, fused_header);
    let settings = fused_header
        .0
        .get("settings")
        .and_then(Value::as_object)
        .unwrap();
    assert_eq!(
        settings.get("projectPath").and_then(Value::as_str),
        Some("/perf")
    );
    assert!(!settings.contains_key("activeTaskId"));

    // Missing conversation without allow_create is a NotFound in both paths.
    let missing_defaults = TurnDefaults {
        allow_create: false,
        ..defaults.clone()
    };
    let mut fused_missing = fused.begin_with_identity_claim_scopes(7, 11).unwrap();
    let error = advance_for_turn_append(
        &fused,
        &mut fused_missing,
        "missing",
        &missing_defaults,
        600,
        600,
        true,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);

    // Missing conversation with allow_create creates exactly like the
    // legacy sequence (create revision 1, then advance to 2).
    let create_defaults = TurnDefaults {
        allow_create: true,
        title: "Created".to_owned(),
        settings_json: b"{}".to_vec(),
        created_at_ms: 100,
    };
    let expected = legacy_append_sequence(
        &mut legacy,
        "created-conversation",
        &create_defaults,
        700,
        true,
    );
    let actual = fused_append_sequence(
        &mut fused,
        "created-conversation",
        &create_defaults,
        700,
        true,
    );
    assert_eq!(expected, actual);
    assert_eq!(
        header_state(&mut legacy, "created-conversation"),
        header_state(&mut fused, "created-conversation"),
    );
}

#[test]
fn legacy_owner_with_trash_never_claims_a_partial_candidate_index() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut first = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&database, &mut first, "legacy-trash", 100);
    database.commit(first).unwrap();

    let mut make_legacy = database.begin(7, 11).unwrap();
    let state = activity_candidate_state_key(&make_legacy).unwrap();
    let candidate = activity_candidate_key(7, 11, 100, "legacy-trash").unwrap();
    database.entity_delete(&mut make_legacy, state).unwrap();
    database.entity_delete(&mut make_legacy, candidate).unwrap();
    database.commit(make_legacy).unwrap();

    let mut delete_transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    delete(
        &mut database,
        &mut delete_transaction,
        &DeleteRequest {
            conversation_id: "legacy-trash".to_owned(),
            deleted_at_ms: 200,
        },
    )
    .unwrap();
    database.commit(delete_transaction).unwrap();

    let mut second = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&database, &mut second, "new-active", 300);
    database.commit(second).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    assert!(!activity_candidate_index_is_complete(&database, &mut read).unwrap());
    let response = activity_dates(
        &database,
        &mut read,
        &ActivityDatesRequest {
            updated_at_gte: 0,
            created_at_lt: None,
            day_boundaries_ms: vec![0, 1_000],
            limit: 10,
        },
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap(),
        json!({"candidate_count": 1, "counts": [0]})
    );
}

#[test]
fn activity_candidates_survive_stream_churn_and_keep_newest_limit() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&database, &mut seed, "a", 100);
    create_fixture(&database, &mut seed, "z", 200);
    database.commit(seed).unwrap();
    // More updates than the engine's scan-leaf budget, as a real streamed
    // conversation produces. The activity key must stay physically stable.
    for timestamp in 1_000..2_100 {
        let mut write = database.begin(7, 11).unwrap();
        update_metadata(
            &database,
            &mut write,
            &MetadataUpdateRequest {
                conversation_id: "a".to_owned(),
                title: None,
                expected_title: None,
                updated_at_ms: Some(timestamp),
                committed_at_ms: timestamp,
            },
        )
        .unwrap();
        database.commit(write).unwrap();
    }
    drop(database);
    let database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    assert_eq!(
        activity_candidate_key(7, 11, 100, "a").unwrap(),
        activity_candidate_key(7, 11, 2_099, "a").unwrap()
    );
    let response = activity_dates(
        &database,
        &mut read,
        &ActivityDatesRequest {
            updated_at_gte: 0,
            created_at_lt: None,
            day_boundaries_ms: vec![0, 3_000],
            limit: 1,
        },
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap()["candidate_count"],
        1
    );
    // Selecting newest is independent of stable-key scan order, and old
    // creation-time filters still apply before LIMIT.
    let response = activity_dates(
        &database,
        &mut read,
        &ActivityDatesRequest {
            updated_at_gte: 2_000,
            created_at_lt: Some(150),
            day_boundaries_ms: vec![0, 3_000],
            limit: 1,
        },
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&response).unwrap()["candidate_count"],
        1
    );
    let (start, end) =
        EntityKey::prefix_range(7, 11, CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE, b"")
            .unwrap();
    let rows = database.entity_scan(&mut read, &start, &end, 10).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(_, bytes)| bytes.len() < 64));
}

#[test]
fn activity_candidates_are_compact_upgrade_safe_and_count_checked() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut create_transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create(
        &database,
        &mut create_transaction,
        &CreateRequest {
            conversation_id: "large-settings".to_owned(),
            title: "Large".to_owned(),
            settings_json: serde_json::to_vec(&json!({
                "large": "x".repeat(20_000)
            }))
            .unwrap(),
            created_at_ms: 100,
            updated_at_ms: 200,
            committed_at_ms: 200,
        },
    )
    .unwrap();
    database.commit(create_transaction).unwrap();

    let mut inspect = database.begin(7, 11).unwrap();
    assert!(activity_candidate_index_is_complete(&database, &mut inspect).unwrap());
    let (start, end) =
        EntityKey::prefix_range(7, 11, CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE, b"")
            .unwrap();
    let rows = database.entity_scan(&mut inspect, &start, &end, 2).unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].1.len() < 300);
    assert_eq!(
        decode_activity_candidate(&rows[0].1).unwrap(),
        ("large-settings".to_owned(), 100, 200)
    );
    drop(inspect);

    let request = ActivityDatesRequest {
        updated_at_gte: 0,
        created_at_lt: None,
        day_boundaries_ms: vec![0, 1_000],
        limit: 10,
    };
    let mut indexed = database.begin(7, 11).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(
            activity_dates(&database, &mut indexed, &request)
                .unwrap()
                .as_slice()
        )
        .unwrap(),
        json!({"candidate_count": 1, "counts": [0]})
    );
    drop(indexed);

    // Simulate an authority created before the candidate index existed.
    let mut remove = database.begin(7, 11).unwrap();
    let candidate = activity_candidate_key(7, 11, 200, "large-settings").unwrap();
    let state = activity_candidate_state_key(&remove).unwrap();
    database.entity_delete(&mut remove, candidate).unwrap();
    database.entity_delete(&mut remove, state).unwrap();
    database.commit(remove).unwrap();
    let mut legacy = database.begin(7, 11).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(
            activity_dates(&database, &mut legacy, &request)
                .unwrap()
                .as_slice()
        )
        .unwrap(),
        json!({"candidate_count": 1, "counts": [0]})
    );
    drop(legacy);

    // A completeness marker without its promised row is corruption, not
    // an empty result.
    let mut corrupt = database.begin(7, 11).unwrap();
    let state = activity_candidate_state_key(&corrupt).unwrap();
    database
        .entity_put(&mut corrupt, state, ACTIVITY_CANDIDATE_STATE_MAGIC.to_vec())
        .unwrap();
    database.commit(corrupt).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    assert_eq!(
        activity_dates(&database, &mut read, &request)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn activity_candidate_backfill_is_bounded_resumable_and_tracks_foreground_moves() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&database, &mut seed, "a", 100);
    create_fixture(&database, &mut seed, "b", 200);
    create_fixture(&database, &mut seed, "c", 300);
    database.commit(seed).unwrap();

    let mut make_legacy = database.begin(7, 11).unwrap();
    let complete_state_key = activity_candidate_state_key(&make_legacy).unwrap();
    database
        .entity_delete(&mut make_legacy, complete_state_key)
        .unwrap();
    for (conversation_id, timestamp) in [("a", 100), ("b", 200), ("c", 300)] {
        database
            .entity_delete(
                &mut make_legacy,
                activity_candidate_key(7, 11, timestamp, conversation_id).unwrap(),
            )
            .unwrap();
    }
    database.commit(make_legacy).unwrap();

    // An uncommitted first batch leaves neither partial candidates nor a
    // building marker behind.
    let mut abandoned = database.begin(7, 11).unwrap();
    let abandoned_batch = backfill_activity_candidates(&database, &mut abandoned, 1).unwrap();
    assert_eq!(abandoned_batch.processed_rows, 1);
    drop(abandoned);
    let mut unchanged = database.begin(7, 11).unwrap();
    assert_eq!(
        activity_candidate_index_state(&database, &mut unchanged).unwrap(),
        ActivityCandidateIndexState::Absent
    );
    let (candidate_start, candidate_end) =
        EntityKey::prefix_range(7, 11, CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE, b"")
            .unwrap();
    assert!(database
        .entity_scan(&mut unchanged, &candidate_start, &candidate_end, 1)
        .unwrap()
        .is_empty());
    drop(unchanged);

    // A foreground mutation prepared against the absent state cannot
    // commit after the building marker is published without maintaining
    // the candidate index.
    let mut stale_foreground = database.begin(7, 11).unwrap();
    update_metadata(
        &database,
        &mut stale_foreground,
        &MetadataUpdateRequest {
            conversation_id: "a".to_owned(),
            title: Some("stale".to_owned()),
            expected_title: None,
            updated_at_ms: None,
            committed_at_ms: 325,
        },
    )
    .unwrap();
    let first = database
        .backfill_conversation_activity_candidates(7, 11, 1)
        .unwrap();
    assert_eq!(first.processed_rows, 1);
    assert!(!first.complete);
    assert!(first.committed);
    assert_eq!(
        database.commit(stale_foreground).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(database);
    let mut database = AuthorityDatabase::open(directory.path()).unwrap();
    let mut building_read = database.begin(7, 11).unwrap();
    let building_response = activity_dates(
        &database,
        &mut building_read,
        &ActivityDatesRequest {
            updated_at_gte: 0,
            created_at_lt: None,
            day_boundaries_ms: vec![0, 1_000],
            limit: 10,
        },
    )
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&building_response).unwrap(),
        json!({"candidate_count": 3, "counts": [0]})
    );
    drop(building_read);

    // The already-scanned row crosses behind the cursor, while a new row
    // crosses ahead of it. Building-state foreground maintenance keeps
    // both represented without restarting the scan.
    let mut move_scanned = database.begin(7, 11).unwrap();
    update_metadata(
        &database,
        &mut move_scanned,
        &MetadataUpdateRequest {
            conversation_id: "c".to_owned(),
            title: None,
            expected_title: None,
            updated_at_ms: Some(50),
            committed_at_ms: 350,
        },
    )
    .unwrap();
    database.commit(move_scanned).unwrap();

    let mut create_ahead = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&database, &mut create_ahead, "d", 400);
    database.commit(create_ahead).unwrap();

    let mut delete_unscanned = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    delete(
        &mut database,
        &mut delete_unscanned,
        &DeleteRequest {
            conversation_id: "b".to_owned(),
            deleted_at_ms: 500,
        },
    )
    .unwrap();
    database.commit(delete_unscanned).unwrap();
    let mut restore_unscanned = database.begin(7, 11).unwrap();
    restore(
        &mut database,
        &mut restore_unscanned,
        &RestoreRequest {
            conversation_id: "b".to_owned(),
            committed_at_ms: 600,
        },
    )
    .unwrap();
    database.commit(restore_unscanned).unwrap();

    let mut rounds = 1;
    loop {
        let progress = database
            .backfill_conversation_activity_candidates(7, 11, 1)
            .unwrap();
        rounds += 1;
        assert!(rounds < 10);
        if progress.complete {
            break;
        }
    }
    let mut inspect = database.begin(7, 11).unwrap();
    assert!(activity_candidate_index_is_complete(&database, &mut inspect).unwrap());
    let rows = database
        .entity_scan(&mut inspect, &candidate_start, &candidate_end, 10)
        .unwrap();
    assert_eq!(rows.len(), 4);
    let decoded = rows
        .iter()
        .map(|(_, value)| decode_activity_candidate(value).unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        decoded,
        [
            ("a".to_owned(), 100, 100),
            ("b".to_owned(), 200, 200),
            ("c".to_owned(), 300, 50),
            ("d".to_owned(), 400, 400),
        ]
        .into_iter()
        .collect()
    );
    drop(inspect);

    let finished = database
        .backfill_conversation_activity_candidates(7, 11, 1)
        .unwrap();
    assert!(finished.complete);
    assert!(!finished.committed);
    let repeated = database
        .backfill_conversation_activity_candidates(7, 11, 1)
        .unwrap();
    assert_eq!(repeated, finished);
    assert!(database
        .backfill_conversation_activity_candidates(7, 11, 0)
        .is_err());
    assert!(database
        .backfill_conversation_activity_candidates(
            7,
            11,
            MAX_ACTIVITY_CANDIDATE_BACKFILL_ROWS_PER_TRANSACTION + 1,
        )
        .is_err());
}

#[test]
fn activity_candidate_backfill_enforces_the_source_byte_budget() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let large_settings = serde_json::to_vec(&json!({
        "payload": "x".repeat(6 * 1024 * 1024)
    }))
    .unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for (conversation_id, timestamp) in [("large-a", 100), ("large-b", 200), ("large-c", 300)] {
        create(
            &database,
            &mut seed,
            &CreateRequest {
                conversation_id: conversation_id.to_owned(),
                title: "Large".to_owned(),
                settings_json: large_settings.clone(),
                created_at_ms: timestamp,
                updated_at_ms: timestamp,
                committed_at_ms: timestamp,
            },
        )
        .unwrap();
    }
    database.commit(seed).unwrap();
    let mut make_legacy = database.begin(7, 11).unwrap();
    let state_key = activity_candidate_state_key(&make_legacy).unwrap();
    database.entity_delete(&mut make_legacy, state_key).unwrap();
    for (conversation_id, timestamp) in [("large-a", 100), ("large-b", 200), ("large-c", 300)] {
        database
            .entity_delete(
                &mut make_legacy,
                activity_candidate_key(7, 11, timestamp, conversation_id).unwrap(),
            )
            .unwrap();
    }
    database.commit(make_legacy).unwrap();

    let first = database
        .backfill_conversation_activity_candidates(7, 11, 3)
        .unwrap();
    assert_eq!(first.processed_rows, 2);
    assert!(first.source_bytes <= MAX_ACTIVITY_CANDIDATE_BACKFILL_SOURCE_BYTES_PER_TRANSACTION);
    assert!(!first.complete);
    let second = database
        .backfill_conversation_activity_candidates(7, 11, 3)
        .unwrap();
    assert_eq!(second.processed_rows, 1);
    assert!(second.source_bytes <= MAX_ACTIVITY_CANDIDATE_BACKFILL_SOURCE_BYTES_PER_TRANSACTION);
    assert!(second.complete);
}

fn prepared_legacy_activity_vfs() -> Arc<DeterministicVfs> {
    let vfs = Arc::new(DeterministicVfs::new(None));
    vfs.create_dir(Path::new("/data")).unwrap();
    vfs.sync_directory(Path::new("/")).unwrap();
    let mut database =
        AuthorityDatabase::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let mut create_transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_fixture(&database, &mut create_transaction, "fault-backfill", 100);
    database.commit(create_transaction).unwrap();
    let mut make_legacy = database.begin(7, 11).unwrap();
    let state_key = activity_candidate_state_key(&make_legacy).unwrap();
    database.entity_delete(&mut make_legacy, state_key).unwrap();
    database
        .entity_delete(
            &mut make_legacy,
            activity_candidate_key(7, 11, 100, "fault-backfill").unwrap(),
        )
        .unwrap();
    database.commit(make_legacy).unwrap();
    drop(database);
    vfs.arm_fault(None).unwrap();
    vfs
}

fn assert_activity_backfill_recovery_converges(vfs: Arc<DeterministicVfs>, acknowledged: bool) {
    vfs.crash().unwrap();
    vfs.arm_fault(None).unwrap();
    let mut recovered = AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
    let mut inspect = recovered.begin(7, 11).unwrap();
    let state = activity_candidate_index_state(&recovered, &mut inspect).unwrap();
    let (start, end) =
        EntityKey::prefix_range(7, 11, CONVERSATION_ACTIVITY_CANDIDATE_INDEX_NAMESPACE, b"")
            .unwrap();
    let rows = recovered
        .entity_scan(&mut inspect, &start, &end, 2)
        .unwrap();
    if acknowledged {
        assert_eq!(state, ActivityCandidateIndexState::Complete);
    }
    match state {
        ActivityCandidateIndexState::Absent => assert!(rows.is_empty()),
        ActivityCandidateIndexState::Complete => {
            assert_eq!(rows.len(), 1);
            assert_eq!(
                decode_activity_candidate(&rows[0].1).unwrap(),
                ("fault-backfill".to_owned(), 100, 100)
            );
        }
        ActivityCandidateIndexState::Building(_) => {
            panic!("single-row backfill recovered a partial transaction")
        }
    }
    drop(inspect);
    let progress = recovered
        .backfill_conversation_activity_candidates(7, 11, 1)
        .unwrap();
    assert!(progress.complete);
    let mut final_read = recovered.begin(7, 11).unwrap();
    assert!(activity_candidate_index_is_complete(&recovered, &mut final_read).unwrap());
    assert_eq!(
        recovered
            .entity_scan(&mut final_read, &start, &end, 2)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn every_activity_backfill_commit_fault_recovers_one_complete_prefix() {
    let baseline_vfs = prepared_legacy_activity_vfs();
    let mut baseline =
        AuthorityDatabase::open_with_vfs(Path::new("/data"), baseline_vfs.clone()).unwrap();
    baseline_vfs.arm_fault(None).unwrap();
    baseline
        .backfill_conversation_activity_candidates(7, 11, 1)
        .unwrap();
    let trace = baseline_vfs.trace().unwrap();
    drop(baseline);

    for operation_number in 1..=trace.len() as u64 {
        let vfs = prepared_legacy_activity_vfs();
        let mut database =
            AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number,
            action: FaultAction::ErrorBefore(io::ErrorKind::Interrupted),
        }))
        .unwrap();
        let acknowledged = database
            .backfill_conversation_activity_candidates(7, 11, 1)
            .is_ok();
        drop(database);
        assert_activity_backfill_recovery_converges(vfs, acknowledged);
    }
    for (index, operation) in trace.iter().enumerate() {
        if operation != &Operation::Write {
            continue;
        }
        let vfs = prepared_legacy_activity_vfs();
        let mut database =
            AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::ShortWrite(7),
        }))
        .unwrap();
        let acknowledged = database
            .backfill_conversation_activity_candidates(7, 11, 1)
            .is_ok();
        drop(database);
        assert_activity_backfill_recovery_converges(vfs, acknowledged);
    }
    for (index, operation) in trace.iter().enumerate() {
        if !matches!(
            operation,
            Operation::SyncData | Operation::SyncAll | Operation::SyncDirectory
        ) {
            continue;
        }
        let vfs = prepared_legacy_activity_vfs();
        let mut database =
            AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        vfs.arm_fault(Some(FaultRule {
            operation_number: index as u64 + 1,
            action: FaultAction::DropSync,
        }))
        .unwrap();
        let acknowledged = database
            .backfill_conversation_activity_candidates(7, 11, 1)
            .is_ok();
        drop(database);
        assert_activity_backfill_recovery_converges(vfs, acknowledged);
    }
}

#[test]
fn catalog_page_shrinks_to_the_byte_budget_and_reports_more() {
    let maximum = crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
    // Each row encodes to just over a third of the budget: two fit, three do
    // not, so a limit-only page would previously fail the whole request.
    let filler = "x".repeat(maximum / 3 + 1024);
    let items = (0..5)
        .map(|index| json!({"metadata": {"id": format!("conv-{index}"), "blob": filler}}))
        .collect::<Vec<_>>();
    let response = encode_catalog_page(items, 12_345, false).unwrap();
    assert!(response.len() <= maximum, "page exceeds its byte budget");
    let page: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(page["total_count"], 12_345);
    assert_eq!(page["has_more"], true);
    let ids: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["conv-0", "conv-1"]);
}

#[test]
fn catalog_page_keeps_small_pages_unchanged() {
    let items = vec![
        json!({"metadata": {"id": "conv-a"}}),
        json!({"metadata": {"id": "conv-b"}}),
    ];
    let response = encode_catalog_page(items, 2, false).unwrap();
    let page: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["has_more"], false);
    assert_eq!(page["total_count"], 2);
}

#[test]
fn catalog_page_refuses_only_a_single_oversized_row() {
    let maximum = crate::generated_tofudb_ir::MAX_LEGACY_DOCUMENT_BYTES;
    let items = vec![json!({"metadata": {"blob": "x".repeat(maximum)}})];
    let error = encode_catalog_page(items, 1, false).unwrap_err();
    assert_eq!(
        error.to_string(),
        "conversation catalog response exceeds 8 MiB"
    );
}

fn create_foldered_fixture(
    database: &AuthorityDatabase,
    transaction: &mut AuthorityTransaction,
    conversation_id: &str,
    timestamp: u64,
    folder_id: Option<&str>,
) {
    let settings = match folder_id {
        Some(folder_id) => json!({"folderId": folder_id}),
        None => json!({}),
    };
    create(
        database,
        transaction,
        &CreateRequest {
            conversation_id: conversation_id.to_owned(),
            title: format!("Folder fixture {conversation_id}"),
            settings_json: serde_json::to_vec(&settings).unwrap(),
            created_at_ms: timestamp,
            updated_at_ms: timestamp,
            committed_at_ms: timestamp,
        },
    )
    .unwrap();
}

fn folder_catalog_request(folder_id: &str, limit: usize) -> CatalogPageRequest {
    CatalogPageRequest {
        folder_id: Some(folder_id.to_owned()),
        before_updated_at_ms: None,
        before_id: String::new(),
        limit,
        settings_keys: None,
        exclude_workers: false,
    }
}

#[test]
fn folder_catalog_page_uses_membership_index_and_falls_back_on_disagreement() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_foldered_fixture(&database, &mut seed, "a", 100, Some("folder-1"));
    create_foldered_fixture(&database, &mut seed, "b", 200, Some("folder-2"));
    create_foldered_fixture(&database, &mut seed, "c", 300, Some("folder-1"));
    create_foldered_fixture(&database, &mut seed, "d", 150, None);
    database.commit(seed).unwrap();

    let request = folder_catalog_request("folder-1", 10);
    let mut indexed = database.begin(7, 11).unwrap();
    assert!(matches!(
        folder_index_state(&database, &mut indexed).unwrap(),
        FolderIndexState::Complete
    ));
    let indexed_page = catalog_page(&database, &mut indexed, &request, &mut || false).unwrap();
    drop(indexed);
    let mut exact = database.begin(7, 11).unwrap();
    let exact_page = document_catalog_page(&database, &mut exact, &request, &mut || false).unwrap();
    assert_eq!(indexed_page, exact_page);
    let page: Value = serde_json::from_slice(&exact_page).unwrap();
    assert_eq!(page["total_count"], 2);
    assert_eq!(page["has_more"], false);
    let ids: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["c", "a"]);

    // A stale membership (header moved without maintaining the derived index)
    // makes the candidate plan fall back to the exact document plan.
    let mut stale = database.begin(7, 11).unwrap();
    let (mut header, version) = load_header(&database, &mut stale, "a").unwrap().unwrap();
    header["settings"]["folderId"] = Value::String("folder-2".to_owned());
    store_header(&database, &mut stale, "a", header, version, 400).unwrap();
    database.commit(stale).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    let page: Value = serde_json::from_slice(
        &catalog_page(&database, &mut read, &request, &mut || false).unwrap(),
    )
    .unwrap();
    assert_eq!(page["total_count"], 1);
    let ids: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["metadata"]["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["c"]);
}

#[test]
fn folder_index_backfills_lazily_and_tracks_moves_delete_and_restore() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut seed = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_foldered_fixture(&database, &mut seed, "a", 100, Some("folder-1"));
    create_foldered_fixture(&database, &mut seed, "b", 200, Some("folder-1"));
    database.commit(seed).unwrap();

    // Simulate an authority predating the additive folder index.
    let mut strip = database.begin(7, 11).unwrap();
    database
        .entity_delete(&mut strip, folder_index_key(7, 11, "a").unwrap())
        .unwrap();
    database
        .entity_delete(&mut strip, folder_index_key(7, 11, "b").unwrap())
        .unwrap();
    let folder_state_key = folder_index_state_key(&strip).unwrap();
    database
        .entity_delete(&mut strip, folder_state_key)
        .unwrap();
    database.commit(strip).unwrap();
    let request = folder_catalog_request("folder-1", 10);
    let mut fallback = database.begin(7, 11).unwrap();
    let fallback_page = catalog_page(&database, &mut fallback, &request, &mut || false).unwrap();
    let mut exact = database.begin(7, 11).unwrap();
    assert_eq!(
        fallback_page,
        document_catalog_page(&database, &mut exact, &request, &mut || false).unwrap()
    );
    drop(fallback);
    drop(exact);

    // Any header write drives one bounded backfill batch; both rows fit.
    let mut backfill = database.begin(7, 11).unwrap();
    update_metadata(
        &database,
        &mut backfill,
        &MetadataUpdateRequest {
            conversation_id: "a".to_owned(),
            title: Some("Renamed".to_owned()),
            expected_title: None,
            updated_at_ms: None,
            committed_at_ms: 300,
        },
    )
    .unwrap();
    database.commit(backfill).unwrap();
    let mut inspect = database.begin(7, 11).unwrap();
    assert!(matches!(
        folder_index_state(&database, &mut inspect).unwrap(),
        FolderIndexState::Complete
    ));
    assert_eq!(
        decode_folder_membership(
            &database
                .entity_get(&mut inspect, &folder_index_key(7, 11, "a").unwrap())
                .unwrap()
                .unwrap()
        )
        .unwrap(),
        Some("folder-1".to_owned())
    );
    drop(inspect);

    // Moving a conversation updates the index; removing it removes match status.
    let mut moved = database.begin(7, 11).unwrap();
    update_settings(
        &database,
        &mut moved,
        &SettingsUpdateRequest {
            conversation_id: "a".to_owned(),
            updates_json: br#"{"folderId":"folder-2"}"#.to_vec(),
            replace: false,
            expected_settings_json: None,
            expected_revision: None,
            committed_at_ms: 400,
        },
    )
    .unwrap();
    database.commit(moved).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    let page_one: Value = serde_json::from_slice(
        &catalog_page(&database, &mut read, &request, &mut || false).unwrap(),
    )
    .unwrap();
    assert_eq!(page_one["total_count"], 1);
    assert_eq!(
        page_one["items"][0]["metadata"]["id"],
        Value::String("b".to_owned())
    );
    let page_two: Value = serde_json::from_slice(
        &catalog_page(
            &database,
            &mut read,
            &folder_catalog_request("folder-2", 10),
            &mut || false,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(page_two["total_count"], 1);
    assert_eq!(
        page_two["items"][0]["metadata"]["id"],
        Value::String("a".to_owned())
    );
    drop(read);

    // Delete retires the membership; restore reconstructs it from the header.
    let mut delete_tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    delete(
        &mut database,
        &mut delete_tx,
        &DeleteRequest {
            conversation_id: "b".to_owned(),
            deleted_at_ms: 500,
        },
    )
    .unwrap();
    database.commit(delete_tx).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    let empty_page: Value = serde_json::from_slice(
        &catalog_page(&database, &mut read, &request, &mut || false).unwrap(),
    )
    .unwrap();
    assert_eq!(empty_page["total_count"], 0);
    drop(read);
    let mut restore_tx = database.begin(7, 11).unwrap();
    restore(
        &mut database,
        &mut restore_tx,
        &RestoreRequest {
            conversation_id: "b".to_owned(),
            committed_at_ms: 600,
        },
    )
    .unwrap();
    database.commit(restore_tx).unwrap();
    let mut read = database.begin(7, 11).unwrap();
    let restored_page: Value = serde_json::from_slice(
        &catalog_page(&database, &mut read, &request, &mut || false).unwrap(),
    )
    .unwrap();
    assert_eq!(restored_page["total_count"], 1);
    assert_eq!(
        restored_page["items"][0]["metadata"]["id"],
        Value::String("b".to_owned())
    );
}

#[test]
fn catalog_page_exclude_workers_matches_exact_plan_across_directory_candidate_and_folder_paths() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    // Seed small owner (<= 128) where directory_catalog_page serves directly.
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    create_foldered_fixture(&database, &mut tx, "conv-human-1", 100, None);
    create_foldered_fixture(&database, &mut tx, "conv-human-2", 200, Some("proj-a"));
    create_foldered_fixture(&database, &mut tx, "worker-0001", 300, Some("proj-a"));
    create_foldered_fixture(&database, &mut tx, "worker-0002", 400, None);
    database.commit(tx).unwrap();

    let mut read = database.begin(7, 11).unwrap();
    let req_small = CatalogPageRequest {
        folder_id: None,
        before_updated_at_ms: None,
        before_id: String::new(),
        limit: 10,
        settings_keys: None,
        exclude_workers: true,
    };
    let dir_bytes = directory_catalog_page(&database, &mut read, &req_small)
        .unwrap()
        .expect("small owner served by directory_catalog_page");
    let doc_bytes = document_catalog_page(&database, &mut read, &req_small, &mut || false).unwrap();
    assert_eq!(dir_bytes, doc_bytes);
    let page: Value = serde_json::from_slice(&dir_bytes).unwrap();
    assert_eq!(page["total_count"], 2);
    assert_eq!(page["has_more"], false);
    assert_eq!(page["items"][0]["metadata"]["id"], "conv-human-2");
    assert_eq!(page["items"][1]["metadata"]["id"], "conv-human-1");

    // Folder-scoped exclude_workers must exclude workers in the same folder.
    let req_folder = CatalogPageRequest {
        folder_id: Some("proj-a".to_owned()),
        before_updated_at_ms: None,
        before_id: String::new(),
        limit: 10,
        settings_keys: None,
        exclude_workers: true,
    };
    let folder_bytes = folder_catalog_page(&database, &mut read, &req_folder, &mut || false)
        .unwrap()
        .expect("folder_catalog_page serves foldered non-workers");
    let folder_doc_bytes =
        document_catalog_page(&database, &mut read, &req_folder, &mut || false).unwrap();
    assert_eq!(folder_bytes, folder_doc_bytes);
    let folder_page: Value = serde_json::from_slice(&folder_bytes).unwrap();
    assert_eq!(folder_page["total_count"], 1);
    assert_eq!(folder_page["items"][0]["metadata"]["id"], "conv-human-2");
    drop(read);

    // Flood with 140 newer worker-* conversations so the 128-entry recency
    // directory is 100% workers; exclude_workers must fall through to the
    // compact candidate index and still return the older human conversations.
    let mut flood = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for i in 0..140_u64 {
        create_foldered_fixture(
            &database,
            &mut flood,
            &format!("worker-flood-{i:04}"),
            1_000 + i,
            Some("proj-a"),
        );
    }
    database.commit(flood).unwrap();

    let mut read = database.begin(7, 11).unwrap();
    let req_page1 = CatalogPageRequest {
        folder_id: None,
        before_updated_at_ms: None,
        before_id: String::new(),
        limit: 1,
        settings_keys: None,
        exclude_workers: true,
    };
    assert!(
        directory_catalog_page(&database, &mut read, &req_page1)
            .unwrap()
            .is_none(),
        "truncated directory must delegate exclude_workers to candidate index"
    );
    let cand_bytes = candidate_catalog_page(&database, &mut read, &req_page1, &mut || false)
        .unwrap()
        .expect("candidate_catalog_page serves flooded owner");
    let exact_bytes =
        document_catalog_page(&database, &mut read, &req_page1, &mut || false).unwrap();
    assert_eq!(cand_bytes, exact_bytes);
    let page1: Value = serde_json::from_slice(&cand_bytes).unwrap();
    assert_eq!(page1["total_count"], 2);
    assert_eq!(page1["has_more"], true);
    assert_eq!(page1["items"][0]["metadata"]["id"], "conv-human-2");

    // Keyset page 2 reaches conv-human-1 cleanly.
    let req_page2 = CatalogPageRequest {
        folder_id: None,
        before_updated_at_ms: Some(200),
        before_id: "conv-human-2".to_owned(),
        limit: 10,
        settings_keys: None,
        exclude_workers: true,
    };
    let page2_bytes = catalog_page(&database, &mut read, &req_page2, &mut || false).unwrap();
    let page2_exact =
        document_catalog_page(&database, &mut read, &req_page2, &mut || false).unwrap();
    assert_eq!(page2_bytes, page2_exact);
    let page2: Value = serde_json::from_slice(&page2_bytes).unwrap();
    assert_eq!(page2["total_count"], 2);
    assert_eq!(page2["has_more"], false);
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["items"][0]["metadata"]["id"], "conv-human-1");
}
