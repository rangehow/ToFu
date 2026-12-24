//! Behavioral specification for the search projection's change detection
//! (R5-SP). The search worker diffs each conversation's `turns_by_updated`
//! rows (Turn ID -> projection revision) against its item records, so the
//! diff stays exact only while:
//! - every Turn-document creation indexes revision 1 in `turns_by_updated`,
//! - every mutation that changes what search reads moves the Turn's
//!   `turns_by_updated` row (deleting the previous timestamp row) and advances
//!   `projectionRevision` monotonically in both the document and index, and
//! - non-advancing rewrites (`compact` reparenting, `slim_conversation_turns`)
//!   preserve `projectionRevision` while keeping `turns_by_updated` exact.

use super::*;
use crate::generated_tofudb_ir::TURN_UPDATED_INDEX_NAMESPACE;

const TENANT: u64 = 7;
const OWNER: u64 = 11;

fn read_updated_index(
    database: &AuthorityDatabase,
    conversation_id: &str,
) -> BTreeMap<String, (u64, u64)> {
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    let prefix = conversation_prefix(conversation_id).unwrap();
    let (start, end) =
        EntityKey::prefix_range(TENANT, OWNER, TURN_UPDATED_INDEX_NAMESPACE, &prefix).unwrap();
    let rows = database
        .entity_scan(&mut tx, &start, &end, INDEX_PAGE_ROWS)
        .unwrap();
    let mut by_turn = BTreeMap::new();
    for (key, value) in rows {
        let suffix = &key.key_bytes()[prefix.len()..];
        let updated_at_ms = u64::from_be_bytes(suffix[..8].try_into().unwrap());
        let (turn_id, projection_revision) = decode_updated_index_value(&value).unwrap();
        let previous = by_turn.insert(turn_id.clone(), (updated_at_ms, projection_revision));
        assert!(
            previous.is_none(),
            "duplicate turns_by_updated row for {turn_id} in {conversation_id}: previous={previous:?}, next=({updated_at_ms}, {projection_revision})"
        );
    }
    let search_map = search_projection_revisions(database, &mut tx, conversation_id).unwrap();
    let indexed_revisions: BTreeMap<String, u64> = by_turn
        .iter()
        .map(|(id, (_, rev))| (id.clone(), *rev))
        .collect();
    assert_eq!(search_map, indexed_revisions);
    by_turn
}

fn read_turn(database: &AuthorityDatabase, conversation_id: &str, turn_id: &str) -> Value {
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    let bytes = get(database, &mut tx, conversation_id, turn_id)
        .unwrap()
        .unwrap_or_else(|| panic!("missing turn {turn_id} in {conversation_id}"));
    serde_json::from_slice(&bytes).unwrap()
}

fn assert_updated_index_matches_documents(
    database: &AuthorityDatabase,
    conversation_id: &str,
    expected_turn_ids: &[&str],
) {
    let index = read_updated_index(database, conversation_id);
    let expected: BTreeSet<String> = expected_turn_ids
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    let actual: BTreeSet<String> = index.keys().cloned().collect();
    assert_eq!(
        actual, expected,
        "turns_by_updated keys drifted from live Turn documents in {conversation_id}"
    );
    for (turn_id, (indexed_updated_at, indexed_revision)) in &index {
        let document = read_turn(database, conversation_id, turn_id);
        assert_eq!(
            document["updatedAt"].as_u64(),
            Some(*indexed_updated_at),
            "turns_by_updated timestamp drifted for {turn_id}"
        );
        assert_eq!(
            document["projectionRevision"].as_u64(),
            Some(*indexed_revision),
            "turns_by_updated projectionRevision drifted for {turn_id}"
        );
    }
}

fn settled_request(
    conversation_id: &str,
    turn_id: &str,
    actor: &str,
    content: &str,
    projection_extra: Option<Map<String, Value>>,
    ts_ms: u64,
) -> AppendSettledRequest {
    let mut projection = Map::new();
    projection.insert("content".to_owned(), json!(content));
    if let Some(extra) = projection_extra {
        projection.extend(extra);
    }
    AppendSettledRequest {
        conversation_id: conversation_id.to_owned(),
        actor: actor.to_owned(),
        status: "completed".to_owned(),
        projection_json: serde_json::to_vec(&Value::Object(projection)).unwrap(),
        projection_timestamp: None,
        settlement_json: serde_json::to_vec(&json!({"outcome": "completed"})).unwrap(),
        lane_id: "main".to_owned(),
        command_id: format!("cmd-{turn_id}"),
        kind: if actor == "human" {
            "input".to_owned()
        } else {
            "reply".to_owned()
        },
        run_id: String::new(),
        turn_id: turn_id.to_owned(),
        attempt_id: None,
        created_at_ms: ts_ms,
        committed_at_ms: ts_ms,
        defaults: TurnDefaults {
            allow_create: true,
            title: "Search revision test".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: ts_ms,
        },
    }
}

fn pair_request(
    conversation_id: &str,
    input_turn_id: &str,
    output_turn_id: &str,
    attempt_id: &str,
    ts_ms: u64,
) -> CreatePairRequest {
    CreatePairRequest {
        automation_agent: None,
        require_new_conversation: false,
        dispatch_worker: false,
        dispatch_principal: None,
        project_birth: None,
        conversation_id: conversation_id.to_owned(),
        command_id: format!("pair-{attempt_id}"),
        dispatch_mode: "conversation_executor".to_owned(),
        lane_id: "main".to_owned(),
        input_actor: "human".to_owned(),
        output_actor: "assistant".to_owned(),
        input_projection: json!({"content": "question"}).as_object().unwrap().clone(),
        input_presentation_id: String::new(),
        output_presentation_id: String::new(),
        input_kind: "input".to_owned(),
        output_kind: "reply".to_owned(),
        run_id: String::new(),
        config: Map::new(),
        parent_turn_id: None,
        require_lane_idle: false,
        require_parent_is_lane_tail: false,
        expected_parent_projection_revision: None,
        expected_conversation_revision: None,
        require_parent_not_stopped: false,
        reject_if_human_queued: false,
        input_turn_id: input_turn_id.to_owned(),
        output_turn_id: output_turn_id.to_owned(),
        input_attempt_id: None,
        output_attempt_id: attempt_id.to_owned(),
        queue_binding: None,
        created_at_ms: ts_ms,
        committed_at_ms: ts_ms,
        defaults: TurnDefaults {
            allow_create: true,
            title: "Search revision pair".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: ts_ms,
        },
    }
}

#[test]
fn created_turns_index_at_revision_one_across_append_pair_and_clone() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    // 1. append_settled creates a settled Turn at projectionRevision = 1.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    append_settled(
        &database,
        &mut tx,
        &settled_request("src-conv", "t-settled", "human", "hello", None, 1_000),
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, "src-conv", &["t-settled"]);
    assert_eq!(
        read_updated_index(&database, "src-conv")["t-settled"],
        (1_000, 1)
    );

    // 2. create_pair (`stage_created_turn`) creates both Turns at revision 1.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    create_pair(
        &database,
        &mut tx,
        &pair_request("src-conv", "t-in", "t-out", "att-1", 2_000),
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, "src-conv", &["t-settled", "t-in", "t-out"]);
    let index = read_updated_index(&database, "src-conv");
    assert_eq!(index["t-in"], (2_000, 1));
    assert_eq!(index["t-out"], (2_000, 1));

    // Advance t-settled to revision 2 before cloning so clone must reset to 1.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    update_projection(
        &database,
        &mut tx,
        &ProjectionUpdateRequest {
            preserve_activity: false,
            conversation_id: "src-conv".to_owned(),
            turn_id: "t-settled".to_owned(),
            projection_json: serde_json::to_vec(&json!({"content": "edited"})).unwrap(),
            expected_projection_revision: 1,
            updated_at_ms: 2_500,
            committed_at_ms: 2_500,
        },
        None,
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_eq!(
        read_updated_index(&database, "src-conv")["t-settled"],
        (2_500, 2)
    );

    // 3. clone_conversation_turns indexes every cloned Turn at revision 1.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    crate::conversation_header::create(
        &database,
        &mut tx,
        &crate::conversation_header::CreateRequest {
            conversation_id: "dst-conv".to_owned(),
            title: "Cloned".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: 3_000,
            updated_at_ms: 3_000,
            committed_at_ms: 3_000,
        },
    )
    .unwrap();
    let summary = clone_conversation_turns(
        &database, &mut tx, "src-conv", "dst-conv", [9_u8; 32], 3_000,
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_eq!(summary.turn_count, 3);
    let cloned_index = read_updated_index(&database, "dst-conv");
    assert_eq!(cloned_index.len(), 3);
    for (cloned_id, (indexed_ts, indexed_rev)) in &cloned_index {
        assert_eq!(
            *indexed_rev, 1,
            "cloned turn {cloned_id} must start at rev 1"
        );
        let doc = read_turn(&database, "dst-conv", cloned_id);
        assert_eq!(doc["projectionRevision"], 1);
        assert_eq!(doc["updatedAt"].as_u64(), Some(*indexed_ts));
    }
}

#[test]
fn advancing_turn_mutations_move_updated_index_and_advance_revision_monotonically() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let conv = "advance-conv";

    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    create_pair(
        &database,
        &mut tx,
        &pair_request(conv, "t-in", "t-out", "att-1", 1_000),
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_eq!(read_updated_index(&database, conv)["t-out"], (1_000, 1));

    // 1. update_attempt_turn_lifecycle via attempt_bind (pending -> bound).
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    attempt_bind(&database, &mut tx, "att-1", "task-1", "", 2_000).unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (2_000, 2));

    // 2. update_attempt_turn_lifecycle via attempt_start (pending -> running).
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    attempt_start(&database, &mut tx, "att-1", "task-1", 3_000).unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (3_000, 3));

    // 3. event_record_with_projection via event_record (non-terminal delta).
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    event_record(
        &database,
        &mut tx,
        &EventRecordRequest {
            worker_claim: None,
            steer_delivery: None,
            model_continuation: Value::Null,
            attempt_id: "att-1".to_owned(),
            task_id: "task-1".to_owned(),
            terminal: false,
            status: "running".to_owned(),
            slim: false,
            content: "streaming draft".to_owned(),
            thinking: String::new(),
            projection: json!({"content": "streaming draft"}),
            projection_patch: None,
            projection_segments_stable: false,
            settlement: Map::new(),
            error: Map::new(),
            event_type: "delta".to_owned(),
            event_payload: Map::new(),
            background_command_ack: None,
            task_event: None,
            preceding_task_events: Vec::new(),
            flow_root_attempt_id: String::new(),
            now_ms: 4_000,
        },
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (4_000, 4));

    // 4. replace_visible_root via visible_sync.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    visible_sync(
        &database,
        &mut tx,
        &VisibleSyncRequest {
            worker_claim: None,
            conversation_id: conv.to_owned(),
            attempt_id: "att-1".to_owned(),
            root_turn_id: "t-out".to_owned(),
            messages: vec![json!({
                "role": "assistant",
                "content": "visible root phase 0"
            })
            .as_object()
            .unwrap()
            .clone()],
            default_kind: "reply".to_owned(),
            run_id: String::new(),
            live: true,
            start_index: 0,
            updated_at_ms: 5_000,
            committed_at_ms: 5_000,
        },
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (5_000, 5));

    // 5. recover settles the live attempt and advances the Turn's revision.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    let recovered: Value = serde_json::from_slice(
        &recover(
            &database,
            &mut tx,
            &RecoverRequest {
                max_rows: 16,
                max_bytes: 1024 * 1024,
                created_before_ms: None,
                exclude_task_ids: BTreeSet::new(),
                now_ms: 6_000,
            },
        )
        .unwrap(),
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_eq!(recovered["recovered"], 1);
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (6_000, 6));

    // 6. stage_projection_update via update_projection on the settled Turn.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    update_projection(
        &database,
        &mut tx,
        &ProjectionUpdateRequest {
            preserve_activity: false,
            conversation_id: conv.to_owned(),
            turn_id: "t-out".to_owned(),
            projection_json: serde_json::to_vec(&json!({"content": "post-recovery edit"})).unwrap(),
            expected_projection_revision: 6,
            updated_at_ms: 7_000,
            committed_at_ms: 7_000,
        },
        None,
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (7_000, 7));

    // 7. stage_attempt_turn_transition via attempt_create (regenerate settled Turn).
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    attempt_create(
        &database,
        &mut tx,
        &AttemptCreateRequest {
            attended_dispatch: None,
            conversation_id: conv.to_owned(),
            turn_id: "t-out".to_owned(),
            attempt_id: "att-2".to_owned(),
            command_id: "regen-att-2".to_owned(),
            operation: "regenerate".to_owned(),
            dispatch_mode: "conversation_executor".to_owned(),
            expected_projection_revision: 7,
            resume_anchor: None,
            config: json!({}),
            input_update: None,
            expected_input_projection_revision: None,
            target_actor: Some("assistant".to_owned()),
            target_kind: Some("reply".to_owned()),
            discard_later_turn_ids: None,
            created_at_ms: 8_000,
            committed_at_ms: 8_000,
        },
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-in", "t-out"]);
    assert_eq!(read_updated_index(&database, conv)["t-out"], (8_000, 8));

    // Delta reads observe the moved row and updated projectionRevision.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    let delta: Value = serde_json::from_slice(
        &list_delta(
            &database,
            &mut tx,
            conv,
            7_500,
            &BTreeMap::from([("t-in".to_owned(), 1), ("t-out".to_owned(), 7)]),
            8_001,
        )
        .unwrap(),
    )
    .unwrap();
    let turns = delta["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["turnId"], "t-out");
    assert_eq!(turns[0]["projectionRevision"], 8);
}

#[test]
fn non_advancing_mutations_preserve_revision_while_keeping_updated_index_exact() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    let conv = "preserve-conv";

    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    append_settled(
        &database,
        &mut tx,
        &settled_request(conv, "t-1", "human", "first", None, 1_000),
    )
    .unwrap();
    append_settled(
        &database,
        &mut tx,
        &settled_request(conv, "t-2", "assistant", "second", None, 2_000),
    )
    .unwrap();
    append_settled(
        &database,
        &mut tx,
        &settled_request(conv, "t-3", "assistant", "retained", None, 3_000),
    )
    .unwrap();
    database.commit(tx).unwrap();

    // Advance t-3 to revision 2 with provider-replay bloat so slimming rewrites it.
    let bloat = json!({
        "content": "retained edited",
        "toolRounds": [{
            "toolCallId": "call-1",
            "toolArgs": {"k": "v"},
            "toolContent": "output",
            "_responsesItems": [{"blob": "r".repeat(2048)}],
            "thinkingSignature": "sig-secret-replay"
        }],
        "segments": [{
            "type": "tool_use",
            "id": "call-1",
            "signature": "seg-sig",
            "input": {"k": "v"},
            "result": {"content": "output", "ok": true}
        }],
        "timingTrace": {
            "clientObservations": [{"t": 1, "note": "x".repeat(512)}],
            "statusHistory": [{"status": "running", "at": 1}],
            "spans": [{"kind": "tool", "ms": 5}]
        }
    });
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    update_projection(
        &database,
        &mut tx,
        &ProjectionUpdateRequest {
            preserve_activity: false,
            conversation_id: conv.to_owned(),
            turn_id: "t-3".to_owned(),
            projection_json: serde_json::to_vec(&bloat).unwrap(),
            expected_projection_revision: 1,
            updated_at_ms: 4_000,
            committed_at_ms: 4_000,
        },
        None,
    )
    .unwrap();
    let header_rev =
        crate::conversation_header::get(&database, &mut tx, conv, false, 0, None, &mut || false)
            .unwrap()
            .unwrap();
    let expected_conv_rev = serde_json::from_slice::<Value>(&header_rev).unwrap()["metadata"]
        ["rev"]
        .as_u64()
        .unwrap();
    database.commit(tx).unwrap();
    assert_eq!(read_updated_index(&database, conv)["t-3"], (4_000, 2));

    // 1. compact deletes t-1/t-2, inserts summary at rev 1, and reparents t-3
    //    moving its updated_at to 5_000 while preserving projectionRevision = 2.
    let mut tx = database
        .begin_with_identity_claim_scopes(TENANT, OWNER)
        .unwrap();
    compact(
        &database,
        &mut tx,
        &CompactRequest {
            conversation_id: conv.to_owned(),
            expected_conversation_revision: expected_conv_rev,
            summary_turn_id: "t-summary".to_owned(),
            summary_projection_json: serde_json::to_vec(&json!({
                "content": "summary",
                "compaction": {"blockId": "compaction", "trigger": "auto"}
            }))
            .unwrap(),
            manual_archive_json: None,
            delete_turn_ids: vec!["t-1".to_owned(), "t-2".to_owned()],
            projection_updates: Vec::new(),
            insert_after_turn_id: None,
            insert_before_turn_id: Some("t-3".to_owned()),
            now_ms: 5_000,
        },
    )
    .unwrap();
    database.commit(tx).unwrap();
    assert_updated_index_matches_documents(&database, conv, &["t-summary", "t-3"]);
    let after_compact = read_updated_index(&database, conv);
    assert_eq!(after_compact["t-summary"], (5_000, 1));
    assert_eq!(
        after_compact["t-3"],
        (5_000, 2),
        "compact reparenting must move updatedAt while preserving projectionRevision"
    );

    // 2. slim_conversation_turns rewrites t-3 in place, preserving both
    //    updatedAt and projectionRevision in the document and turns_by_updated.
    let report =
        projection_slim::slim_conversation_turns(&mut database, TENANT, OWNER, conv, true).unwrap();
    assert_eq!(report.turns_slimmed, 1);
    assert!(report.bytes_reclaimed > 0);
    assert_updated_index_matches_documents(&database, conv, &["t-summary", "t-3"]);
    let after_slim = read_updated_index(&database, conv);
    assert_eq!(after_slim["t-3"], (5_000, 2));
    let slimmed_doc = read_turn(&database, conv, "t-3");
    assert_eq!(slimmed_doc["projectionRevision"], 2);
    assert_eq!(slimmed_doc["updatedAt"], 5_000);
    assert!(slimmed_doc["projection"]["toolRounds"][0]
        .get("_responsesItems")
        .is_none());
}
