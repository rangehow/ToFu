//! Durable queue-row instance identity: same-ms identical re-enqueue isolation,
//! persisted identity across reopen, legacy rows without identity, and the
//! schema upgrade path that adds the column.

mod common;

use common::Harness;
use rusqlite::Connection;
use serde_json::{json, Value};
use tofu_sql_authority::schema;
use tofu_sql_authority::session::{Session, SqlValue};

fn raw_write(harness: &Harness, sql: &str, params: &[SqlValue]) {
    harness
        .backend
        .command(
            "queue.dequeue",
            "raw-fixture-write",
            Some("raw-fixture-write"),
            &|session| {
                session.execute(sql, params)?;
                Ok(json!({"ok": true}))
            },
            Harness::deadline(),
            false,
            None,
        )
        .expect("raw fixture write");
}

fn enqueue_identical(harness: &Harness, queue_id: &str, created_at_ms: i64, command_id: &str) {
    harness.command_with_id(
        "queue.enqueue",
        command_id,
        json!({
            "conv_id": "conv-row-identity",
            "user_id": 7,
            "queue_id": queue_id,
            "kind": "peer_msg",
            "priority": 90,
            "message": {
                "text": "[Lead Inbox Wake] Review pending items",
                "timestamp": 1_700_000_000_000_i64,
            },
            "config": {},
            "created_at_ms": created_at_ms,
        }),
    );
}

fn dequeue(harness: &Harness, now_ms: i64, command_id: &str) -> Value {
    harness.command_with_id(
        "queue.dequeue",
        command_id,
        json!({
            "conv_id": "conv-row-identity",
            "user_id": 7,
            "now_ms": now_ms,
            "lease_ms": 60_000,
        }),
    )
}

#[test]
fn queue_row_instance_identity_is_unique_across_same_ms_identical_enqueue_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::at_dir(dir.path().to_path_buf());
    harness.command_with_id(
        "conversation.create",
        "row-id-create-conversation",
        json!({"conv_id": "conv-row-identity", "user_id": 7}),
    );

    enqueue_identical(&harness, "reused-wake-id", 1_000, "row-id-enqueue-1");
    let first = dequeue(&harness, 2_000, "row-id-dequeue-1");
    let first_id =
        first["rowInstanceId"].as_str().expect("queue.dequeue exposes the persisted row identity").to_owned();
    assert_eq!(first_id.len(), 32, "{first_id}");
    assert!(first_id.bytes().all(|b| b.is_ascii_hexdigit()), "{first_id}");
    assert_eq!(
        harness.command_with_id(
            "queue.finalize",
            "row-id-finalize-1",
            json!({
                "conv_id": "conv-row-identity",
                "user_id": 7,
                "queue_id": "reused-wake-id",
            }),
        )["finalized"],
        true
    );

    // Re-enqueue the same queue_id in the same millisecond with identical
    // message/config/priority fields.
    enqueue_identical(&harness, "reused-wake-id", 1_000, "row-id-enqueue-2");
    let second = dequeue(&harness, 3_000, "row-id-dequeue-2");
    let second_id =
        second["rowInstanceId"].as_str().expect("re-enqueued row exposes its own persisted identity").to_owned();
    assert_ne!(first_id, second_id, "same-ms identical queue rows must not share a row instance identity");
    harness.command_with_id(
        "queue.lease.release",
        "row-id-release-2",
        json!({"user_id": 7, "queue_id": "reused-wake-id"}),
    );
    harness.close();

    // The identity is part of the durable row, not a live lease value.
    let reopened = Harness::at_dir(dir.path().to_path_buf());
    let persisted = dequeue(&reopened, 4_000, "row-id-dequeue-reopen");
    assert_eq!(persisted["rowInstanceId"], json!(second_id));

    // Legacy rows (written before the column existed) keep an empty identity
    // and are returned without fabricating one.
    enqueue_identical(&reopened, "legacy-row-id", 5_000, "row-id-enqueue-legacy");
    raw_write(
        &reopened,
        "UPDATE storage_queue_items SET row_instance_id = '' WHERE id = ? AND user_id = ?",
        &[SqlValue::Text("legacy-row-id".into()), SqlValue::Integer(7)],
    );
    let legacy = dequeue(&reopened, 6_000, "row-id-dequeue-legacy");
    assert_eq!(legacy["queueId"], "legacy-row-id");
    assert!(legacy.get("rowInstanceId").is_none(), "legacy rows must not fabricate an identity: {legacy}");
    let listed = reopened.query("queue.list", json!({"conv_id": "conv-row-identity", "user_id": 7}));
    for item in listed.as_array().unwrap() {
        assert!(item.get("rowInstanceId").is_none(), "row identity stays internal to queue.dequeue: {item}");
    }
    reopened.close();
}

#[test]
fn schema_upgrade_adds_row_instance_identity_and_keeps_legacy_rows_identityless() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-authority.sqlite3");
    {
        let conn = Connection::open(&path).unwrap();
        let session = Session::new(&conn, "legacy-schema", None, true);
        schema::initialize_schema(&session).unwrap();
        session.execute("ALTER TABLE storage_queue_items DROP COLUMN row_instance_id", &[]).unwrap();
        session.execute("UPDATE storage_meta SET meta_value = '73' WHERE meta_key = 'schema_version'", &[]).unwrap();
        session
            .execute(
                "INSERT INTO storage_queue_items \
                 (id, user_id, conv_id, payload_json, config_json, position, kind, priority, created_at_ms) \
                 VALUES ('legacy-row', 7, 'legacy-conv', '{\"text\":\"legacy\"}', '{}', 1, 'peer_msg', 90, 1000)",
                &[],
            )
            .unwrap();
    }

    let conn = Connection::open(&path).unwrap();
    let session = Session::new(&conn, "upgraded-schema", None, true);
    schema::initialize_schema(&session).unwrap();
    let version = session
        .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = 'schema_version'", &[])
        .unwrap()
        .unwrap()
        .text("meta_value");
    assert_eq!(version, schema::contract().version.to_string());
    let columns = session.fetch_all("PRAGMA table_info(\"storage_queue_items\")", &[]).unwrap();
    assert!(columns.iter().any(|row| row.text("name") == "row_instance_id"), "schema upgrade must add row_instance_id");

    let spec = &tofu_sql_authority::ops::registry()["queue.dequeue"];
    let payload = json!({
        "conv_id": "legacy-conv",
        "user_id": 7,
        "now_ms": 2_000,
        "lease_ms": 60_000,
    });
    let item = (spec.handler)(&session, payload.as_object().unwrap())
        .map_err(|failure| tofu_sql_authority::error::map_failure(failure, false))
        .unwrap();
    assert_eq!(item["queueId"], "legacy-row");
    assert!(item.get("rowInstanceId").is_none(), "migrated legacy rows must stay identityless: {item}");
}
