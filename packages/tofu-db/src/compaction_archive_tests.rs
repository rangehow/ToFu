use super::*;
use serde_json::json;

fn archive_request(index: usize) -> CreateRequest {
    let created_at_ms = 1_000 + index as u64;
    CreateRequest {
        archive_id: format!("archive-{index:04}"),
        conversation_id: "archive-ring".to_owned(),
        archive_scope: String::new(),
        messages_json: b"[]".to_vec(),
        summary: String::new(),
        receipt_json: b"{}".to_vec(),
        trigger: "checkpoint".to_owned(),
        task_id: "task".to_owned(),
        round_num: index as u64,
        model: "test-model".to_owned(),
        tokens_before: 0,
        tokens_after: 0,
        msgs_before: 0,
        msgs_after: 0,
        reason: "test".to_owned(),
        created_at_ms,
        committed_at_ms: created_at_ms,
    }
}

#[test]
fn full_collection_rotates_oldest_archive_and_replays_identical_create() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();

    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    crate::conversation_header::create(
        &database,
        &mut transaction,
        &crate::conversation_header::CreateRequest {
            conversation_id: "archive-ring".to_owned(),
            title: "Archive ring".to_owned(),
            settings_json: b"{}".to_vec(),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
            committed_at_ms: 1_000,
        },
    )
    .unwrap();
    database.commit(transaction).unwrap();

    let capacity = MAX_COMPACTION_ARCHIVES_PER_CONVERSATION;
    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    for index in 0..capacity {
        let encoded = create(&database, &mut transaction, &archive_request(index)).unwrap();
        let response: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(response["created"], true);
    }
    database.commit(transaction).unwrap();

    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let replay = create(&database, &mut transaction, &archive_request(0)).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&replay).unwrap(),
        json!({"created": false, "archiveId": "archive-0000"})
    );

    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let created = create(&database, &mut transaction, &archive_request(capacity)).unwrap();
    database.commit(transaction).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&created).unwrap(),
        json!({"created": true, "archiveId": "archive-1000"})
    );

    let mut transaction = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let rows = scan_index(&database, &mut transaction, "archive-ring", "").unwrap();
    let ids: Vec<String> = rows
        .iter()
        .map(|(_, value)| archive_id_from_index(value).unwrap())
        .collect();
    assert_eq!(ids.len(), capacity);
    assert_eq!(ids.first().unwrap(), "archive-0001");
    assert_eq!(ids.last().unwrap(), "archive-1000");
    let old_claim = global_claim_key(&transaction, "archive-0000").unwrap();
    let new_claim = global_claim_key(&transaction, "archive-1000").unwrap();
    assert!(database
        .entity_get(&mut transaction, &old_claim)
        .unwrap()
        .is_none());
    assert!(database
        .entity_get(&mut transaction, &new_claim)
        .unwrap()
        .is_some());
    assert!(load_value(
        &database,
        &mut transaction,
        COMPACTION_ARCHIVE_DOCUMENT_NAMESPACE,
        "archive-0000"
    )
    .unwrap()
    .is_none());
    assert!(load_value(
        &database,
        &mut transaction,
        COMPACTION_ARCHIVE_DOCUMENT_NAMESPACE,
        "archive-1000"
    )
    .unwrap()
    .is_some());
}
