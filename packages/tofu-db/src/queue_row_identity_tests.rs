//! Queue-row instance identity storage specs (same-ms identical re-enqueue,
//! persisted identity across reopen, and legacy rows without the field).

use super::*;
use crate::generated_storage_operations::STORAGE_SCHEMA_VERSION;
use crate::protocol::{NegotiatedProtocol, Request, PROTOCOL_VERSION};
use crate::semantic::{admit_request, AuthenticatedScope};
use crate::semantic_executor::execute_admitted_request;

fn execute(
    database: &mut AuthorityDatabase,
    operation: &str,
    payload: Value,
    command: Option<&str>,
) -> Value {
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
    serde_json::from_slice(&execute_admitted_request(database, admitted, 1_000).unwrap()).unwrap()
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
    assert!(
        legacy.get("rowInstanceId").is_none(),
        "legacy rows must not fabricate a persisted identity: {legacy}"
    );
    let listed = execute(
        &mut reopened,
        "queue.list",
        json!({"conv_id": "row-instance-conv", "user_id": 11}),
        None,
    );
    for item in listed.as_array().unwrap() {
        assert!(
            item.get("rowInstanceId").is_none(),
            "row identity stays internal to queue.dequeue: {item}"
        );
    }
}
