//! Queue-row instance identity storage specs (same-ms identical re-enqueue,
//! persisted identity across reopen, and legacy rows without the field).

use super::*;
use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
use crate::semantic::{admit_request, AuthenticatedScope};
use crate::semantic_executor::execute_admitted_request;

fn try_execute(
    database: &mut AuthorityDatabase,
    operation: &str,
    payload: Value,
    command: Option<&str>,
) -> Result<Value, crate::semantic_executor::SemanticExecutionError> {
    let request = Request {
        correlation_id: [3; 16],
        deadline_unix_ms: 10_000_000_000,
        owner_id: 11,
        tenant_id: Some(7),
        command_id: command.map(str::to_owned),
        schema_id: STORAGE_SCHEMA_VERSION,
        operation: operation.to_owned(),
        payload: serde_json::to_vec(&payload).unwrap(),
    };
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
    execute_admitted_request(database, admitted, 1_000)
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

fn execute(
    database: &mut AuthorityDatabase,
    operation: &str,
    payload: Value,
    command: Option<&str>,
) -> Value {
    try_execute(database, operation, payload, command).unwrap()
}

#[test]
fn queue_row_instance_identity_distinguishes_same_ms_field_reuse_and_defaults_empty_for_legacy_rows(
) {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id": "row-instance-conv", "user_id": 11}),
        Some("row-instance-create"),
    );
    let row = |created_at_ms: i64| {
        json!({
            "conv_id": "row-instance-conv",
            "user_id": 11,
            "queue_id": "reused-wake-id",
            "kind": "peer_msg",
            "priority": 90,
            "message": {
                "text": "[Lead Inbox Wake] Review pending items",
                "timestamp": 1_700_000_000_000_i64,
            },
            "config": {},
            "created_at_ms": created_at_ms,
        })
    };
    let dequeue = |database: &mut AuthorityDatabase, now_ms: i64, command: &str| {
        execute(
            database,
            "queue.dequeue",
            json!({
                "conv_id": "row-instance-conv",
                "user_id": 11,
                "now_ms": now_ms,
                "lease_ms": 60_000,
            }),
            Some(command),
        )
    };

    execute(
        &mut database,
        "queue.enqueue",
        row(1_000),
        Some("row-instance-enq-1"),
    );
    let first = dequeue(&mut database, 2_000, "row-instance-deq-1");
    let first_id = first["rowInstanceId"]
        .as_str()
        .expect("queue.dequeue must expose the persisted row identity")
        .to_owned();
    assert_eq!(first_id.len(), 32, "{first_id}");
    assert!(
        first_id.bytes().all(|b| b.is_ascii_hexdigit()),
        "{first_id}"
    );

    let finalized = execute(
        &mut database,
        "queue.finalize",
        json!({"conv_id": "row-instance-conv", "user_id": 11, "queue_id": "reused-wake-id"}),
        Some("row-instance-fin-1"),
    );
    assert_eq!(finalized["finalized"], true);

    // Same queue ID, same millisecond timestamp, byte-identical fields.
    execute(
        &mut database,
        "queue.enqueue",
        row(1_000),
        Some("row-instance-enq-2"),
    );
    let second = dequeue(&mut database, 3_000, "row-instance-deq-2");
    let second_id = second["rowInstanceId"]
        .as_str()
        .expect("re-enqueued row must also carry a persisted row identity")
        .to_owned();
    assert_ne!(
        first_id, second_id,
        "same-ms identical queue rows must not share a row instance identity"
    );
    execute(
        &mut database,
        "queue.lease.release",
        json!({"user_id": 11, "queue_id": "reused-wake-id"}),
        Some("row-instance-release"),
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let persisted = dequeue(&mut reopened, 4_000, "row-instance-deq-reopen");
    assert_eq!(persisted["rowInstanceId"], json!(second_id));

    // A row written by the previous build has no `row_instance_id` field;
    // decoding it must stay valid and expose no identity.
    execute(
        &mut reopened,
        "queue.enqueue",
        json!({
            "conv_id": "row-instance-conv",
            "user_id": 11,
            "queue_id": "legacy-row-id",
            "kind": "peer_msg",
            "priority": 90,
            "message": {"text": "legacy queued row"},
            "config": {},
            "created_at_ms": 5_000,
        }),
        Some("row-instance-enq-legacy"),
    );
    {
        let mut tx = reopened.begin_with_identity_claim_scopes(7, 11).unwrap();
        let identity = read_identity(&reopened, &mut tx, "legacy-row-id", 11)
            .unwrap()
            .unwrap();
        let legacy = json!({
            "id": identity.id.clone(),
            "owner": identity.owner,
            "conversation_id": identity.conversation_id.clone(),
            "kind": identity.kind.clone(),
            "priority": identity.priority,
            "created_at_ms": identity.created_at_ms,
            "position": identity.position,
        });
        let encoded = serde_json::to_vec(&legacy).unwrap();
        let claim = claim_key(&tx, "legacy-row-id").unwrap();
        let order = order_key(&tx, &identity).unwrap();
        reopened
            .entity_put(&mut tx, claim, encoded.clone())
            .unwrap();
        reopened.entity_put(&mut tx, order, encoded).unwrap();
        reopened.commit(tx).unwrap();
    }
    let legacy = execute(
        &mut reopened,
        "queue.dequeue",
        json!({
            "conv_id": "row-instance-conv",
            "user_id": 11,
            "now_ms": 6_000,
            "lease_ms": 60_000,
        }),
        Some("row-instance-deq-legacy"),
    );
    assert_eq!(legacy["queueId"], "legacy-row-id");
    let legacy_id = legacy["rowInstanceId"]
        .as_str()
        .expect("legacy dequeue must atomically assign and persist an identity");
    assert!(
        tofu_contracts::queue_row_identity::is_legacy_row_instance(legacy_id),
        "legacy assignment must keep durable provenance: {legacy}"
    );
    assert!(
        legacy["drainPresentationId"]
            .as_str()
            .is_some_and(|presentation| presentation.ends_with(":input")),
        "dequeue exposes the authoritative drain presentation: {legacy}"
    );
    let legacy_drain_presentation = legacy["drainPresentationId"].clone();
    execute(
        &mut reopened,
        "queue.lease.release",
        json!({"user_id": 11, "queue_id": "legacy-row-id"}),
        Some("row-instance-release-legacy"),
    );
    let legacy_retry = dequeue(&mut reopened, 7_000, "row-instance-deq-legacy-retry");
    assert_eq!(
        legacy_retry["rowInstanceId"],
        json!(legacy_id),
        "legacy assignment is persisted across retries: {legacy_retry}"
    );
    execute(
        &mut reopened,
        "queue.lease.release",
        json!({"user_id": 11, "queue_id": "legacy-row-id"}),
        Some("row-instance-release-legacy-retry"),
    );
    drop(reopened);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let legacy_reopened = dequeue(&mut reopened, 8_000, "row-instance-deq-legacy-reopened");
    assert_eq!(
        legacy_reopened["rowInstanceId"],
        json!(legacy_id),
        "legacy assignment survives authority reopen: {legacy_reopened}"
    );
    let listed = execute(
        &mut reopened,
        "queue.list",
        json!({"conv_id": "row-instance-conv", "user_id": 11}),
        None,
    );
    for item in listed.as_array().unwrap() {
        assert!(item["rowInstanceId"].as_str().is_some(), "{item}");
        assert!(item["drainPresentationId"].as_str().is_some(), "{item}");
    }
    let legacy_listed = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["queueId"] == "legacy-row-id")
        .expect("legacy row listed");
    assert_eq!(legacy_listed["rowInstanceId"], json!(legacy_id));
    assert_eq!(
        legacy_listed["drainPresentationId"],
        legacy_drain_presentation
    );
}

#[test]
fn queue_remove_atomically_validates_expected_row_instance() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id": "remove-instance-conv", "user_id": 11}),
        Some("remove-instance-create"),
    );
    let mut command_seq = 0usize;
    let mut enqueue = |database: &mut AuthorityDatabase| {
        command_seq += 1;
        execute(
            database,
            "queue.enqueue",
            json!({
                "conv_id": "remove-instance-conv",
                "user_id": 11,
                "queue_id": "remove-instance-row",
                "kind": "peer_msg",
                "priority": 90,
                "message": {"text": "remove me"},
                "config": {},
                "created_at_ms": 1_000,
            }),
            Some(&format!("remove-instance-enqueue-{command_seq}")),
        );
        let listed = execute(
            database,
            "queue.list",
            json!({"conv_id": "remove-instance-conv", "user_id": 11}),
            None,
        );
        listed[0]["rowInstanceId"].as_str().unwrap().to_owned()
    };
    let first = enqueue(&mut database);
    let stale = try_execute(
        &mut database,
        "queue.remove",
        json!({
            "conv_id": "remove-instance-conv",
            "user_id": 11,
            "queue_id": "remove-instance-row",
            "expected_row_instance_id": "stale-instance",
        }),
        Some("remove-instance-stale-1"),
    )
    .expect_err("stale remove expectation must refuse");
    assert_eq!(stale.code(), "database_conflict");
    let listed = execute(
        &mut database,
        "queue.list",
        json!({"conv_id": "remove-instance-conv", "user_id": 11}),
        None,
    );
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let removed = execute(
        &mut database,
        "queue.remove",
        json!({
            "conv_id": "remove-instance-conv",
            "user_id": 11,
            "queue_id": "remove-instance-row",
            "expected_row_instance_id": first,
        }),
        Some("remove-instance-match-1"),
    );
    assert_eq!(removed["removed"], true);
    let second = enqueue(&mut database);
    assert_ne!(first, second);
    let stale = try_execute(
        &mut database,
        "queue.remove",
        json!({
            "conv_id": "remove-instance-conv",
            "user_id": 11,
            "queue_id": "remove-instance-row",
            "expected_row_instance_id": first,
        }),
        Some("remove-instance-stale-2"),
    )
    .expect_err("old remove expectation must refuse the replacement row");
    assert_eq!(stale.code(), "database_conflict");
    let listed = execute(
        &mut database,
        "queue.list",
        json!({"conv_id": "remove-instance-conv", "user_id": 11}),
        None,
    );
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let removed = execute(
        &mut database,
        "queue.remove",
        json!({
            "conv_id": "remove-instance-conv",
            "user_id": 11,
            "queue_id": "remove-instance-row",
            "expected_row_instance_id": second,
        }),
        Some("remove-instance-match-2"),
    );
    assert_eq!(removed["removed"], true);
}
