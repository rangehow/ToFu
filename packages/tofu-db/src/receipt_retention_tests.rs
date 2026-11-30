//! Command receipt retention: age locator publication, cutoff deletion,
//! orphan self-healing and idempotent replay through real transactions.
use super::*;
use crate::authority::AuthorityDatabase;
use crate::entity::EntityKey;
use crate::generated_tofudb_ir::COMMAND_RECEIPT_RETENTION_INDEX_NAMESPACE;
use crate::receipt::{
    command_receipt_key, encode_receipt_response, receipt_retention_index_key, ReceiptSnapshot,
};
use serde_json::{json, Value};

fn insert(db: &mut AuthorityDatabase, command_id: &str, committed_at_ms: u64) {
    let mut transaction = db.begin(3, 7).unwrap();
    db.receipt_insert(
        &mut transaction,
        command_id,
        "record.put",
        [9; 32],
        br#"{"ok":true}"#,
        committed_at_ms,
    )
    .unwrap();
    db.commit(transaction).unwrap();
}

fn restore(db: &mut AuthorityDatabase, command_id: &str, committed_at_ms: u64) {
    let mut transaction = db.begin(3, 7).unwrap();
    db.receipt_restore_snapshot(
        &mut transaction,
        command_receipt_key(command_id).unwrap(),
        ReceiptSnapshot {
            operation: "record.put".to_owned(),
            request_digest: [4; 32],
            encoded_response: encode_receipt_response(br#"{"migrated":true}"#).unwrap(),
            committed_at_ms,
        },
    )
    .unwrap();
    db.commit(transaction).unwrap();
}

fn invoke(database: &mut AuthorityDatabase, operation: &str, payload: Value) -> Value {
    use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
    use crate::semantic::{admit_request, AuthenticatedScope};
    let request = Request {
        correlation_id: [3; 16],
        deadline_unix_ms: 10_000_000_000,
        owner_id: 7,
        tenant_id: Some(3),
        command_id: Some(format!("{operation}:test")),
        schema_id: crate::generated_storage_operations::STORAGE_SCHEMA_VERSION,
        operation: operation.into(),
        payload: serde_json::to_vec(&payload).unwrap(),
    };
    let admitted = admit_request(
        &request,
        NegotiatedProtocol {
            protocol_version: PROTOCOL_VERSION,
            schema_id: request.schema_id,
        },
        AuthenticatedScope {
            owner_id: 7,
            tenant_id: Some(3),
        },
        1_000,
    )
    .unwrap();
    serde_json::from_slice(
        &crate::semantic_executor::execute_admitted_request(database, admitted, 1_000)
            .unwrap_or_else(|error| panic!("{operation}: {error:?}")),
    )
    .unwrap()
}

fn retention_rows(db: &mut AuthorityDatabase) -> Vec<([u8; 40], Vec<u8>)> {
    let mut transaction = db.begin(3, 7).unwrap();
    let (start, end) = EntityKey::prefix_range(
        3,
        7,
        COMMAND_RECEIPT_RETENTION_INDEX_NAMESPACE,
        &[],
    )
    .unwrap();
    db.entity_scan(&mut transaction, &start, &end, 100)
        .unwrap()
        .into_iter()
        .map(|(key, value)| (key.key_bytes().try_into().unwrap(), value))
        .collect()
}

fn receipt_present(db: &mut AuthorityDatabase, command_id: &str) -> bool {
    let mut transaction = db.begin(3, 7).unwrap();
    db.receipt_snapshot(&mut transaction, &command_receipt_key(command_id).unwrap())
        .unwrap()
        .is_some()
}

#[test]
fn publication_writes_the_age_locator_atomically_for_live_and_restored_receipts() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
    insert(&mut db, "live", 1_000);
    restore(&mut db, "restored", 2_000);
    let rows = retention_rows(&mut db);
    assert_eq!(rows.len(), 2);
    for (raw, value) in rows {
        let committed = u64::from_be_bytes(raw[..8].try_into().unwrap());
        assert_eq!(value, committed.to_be_bytes());
        assert!(committed == 1_000 || committed == 2_000);
        let expected = receipt_retention_index_key(3, 7, committed, &raw[8..].try_into().unwrap())
            .unwrap();
        assert_eq!(expected.key_bytes(), raw);
    }
}

#[test]
fn prune_deletes_only_receipts_before_the_cutoff_and_replays_idempotently() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
    insert(&mut db, "old-1", 1_000);
    insert(&mut db, "old-2", 2_000);
    insert(&mut db, "new", 5_000);
    assert_eq!(
        invoke(
            &mut db,
            "command.receipt.prune",
            json!({"user_id": 7, "created_before_ms": 3_000, "limit": 100})
        ),
        json!({"deleted": 2, "has_more": false})
    );
    assert!(!receipt_present(&mut db, "old-1"));
    assert!(!receipt_present(&mut db, "old-2"));
    assert!(receipt_present(&mut db, "new"));
    assert_eq!(retention_rows(&mut db).len(), 1);
    assert_eq!(
        invoke(
            &mut db,
            "command.receipt.prune",
            json!({"user_id": 7, "created_before_ms": 3_000, "limit": 100})
        ),
        json!({"deleted": 0, "has_more": false})
    );
}

#[test]
fn prune_reports_has_more_and_finishes_on_the_next_call() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
    insert(&mut db, "old-1", 1_000);
    insert(&mut db, "old-2", 2_000);
    assert_eq!(
        invoke(
            &mut db,
            "command.receipt.prune",
            json!({"user_id": 7, "created_before_ms": 3_000, "limit": 1})
        ),
        json!({"deleted": 1, "has_more": true})
    );
    assert_eq!(
        invoke(
            &mut db,
            "command.receipt.prune",
            json!({"user_id": 7, "created_before_ms": 3_000, "limit": 1})
        ),
        json!({"deleted": 1, "has_more": false})
    );
    assert!(retention_rows(&mut db).is_empty());
}

#[test]
fn an_age_locator_without_its_receipt_is_dropped_without_counting_a_deletion() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
    let mut transaction = db.begin(3, 7).unwrap();
    db.entity_put(
        &mut transaction,
        receipt_retention_index_key(3, 7, 1_000, &[5; 32]).unwrap(),
        1_000_u64.to_be_bytes().to_vec(),
    )
    .unwrap();
    db.commit(transaction).unwrap();
    assert_eq!(retention_rows(&mut db).len(), 1);
    assert_eq!(
        invoke(
            &mut db,
            "command.receipt.prune",
            json!({"user_id": 7, "created_before_ms": 3_000, "limit": 100})
        ),
        json!({"deleted": 0, "has_more": false})
    );
    assert!(retention_rows(&mut db).is_empty());
}

#[test]
fn retention_survives_reopen_with_no_residual_locator() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
        insert(&mut db, "old", 1_000);
        insert(&mut db, "new", 5_000);
        invoke(
            &mut db,
            "command.receipt.prune",
            json!({"user_id": 7, "created_before_ms": 3_000, "limit": 100}),
        );
    }
    let mut db = AuthorityDatabase::open(directory.path()).unwrap();
    assert!(!receipt_present(&mut db, "old"));
    assert!(receipt_present(&mut db, "new"));
    assert_eq!(retention_rows(&mut db).len(), 1);
}

#[test]
fn malformed_bounds_are_rejected_before_any_write() {
    let directory = tempfile::tempdir().unwrap();
    let mut db = AuthorityDatabase::initialize(directory.path()).unwrap();
    insert(&mut db, "old", 1_000);
    for payload in [json!({"created_before_ms": 0}), json!({"created_before_ms": 2_000, "limit": 0})] {
        let mut transaction = db.begin(3, 7).unwrap();
        assert!(super::prune(
            &db,
            &mut transaction,
            payload
                .get("created_before_ms")
                .and_then(Value::as_u64)
                .unwrap(),
            payload
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(100, |value| value as usize),
        )
        .is_err());
        drop(transaction);
    }
    assert!(receipt_present(&mut db, "old"));
}
