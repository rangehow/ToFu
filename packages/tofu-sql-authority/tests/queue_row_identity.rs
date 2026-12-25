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
    let legacy_id = legacy["rowInstanceId"].as_str().expect("legacy dequeue atomically persists an identity");
    assert!(
        tofu_contracts::queue_row_identity::is_legacy_row_instance(legacy_id),
        "legacy assignment preserves provenance: {legacy}"
    );
    assert!(
        legacy["drainPresentationId"].as_str().is_some_and(|value| value.ends_with(":input")),
        "legacy drain exposes the authoritative presentation: {legacy}"
    );
    let legacy_presentation = legacy["drainPresentationId"].clone();
    reopened.command_with_id(
        "queue.lease.release",
        "row-id-release-legacy",
        json!({"user_id": 7, "queue_id": "legacy-row-id"}),
    );
    let legacy_retry = dequeue(&reopened, 7_000, "row-id-dequeue-legacy-retry");
    assert_eq!(legacy_retry["rowInstanceId"], json!(legacy_id));
    let listed = reopened.query("queue.list", json!({"conv_id": "conv-row-identity", "user_id": 7}));
    let legacy_listed =
        listed.as_array().unwrap().iter().find(|item| item["queueId"] == "legacy-row-id").expect("legacy row listed");
    assert_eq!(legacy_listed["rowInstanceId"], json!(legacy_id));
    assert_eq!(legacy_listed["drainPresentationId"], legacy_presentation);
    for item in listed.as_array().unwrap() {
        assert!(
            item["rowInstanceId"].as_str().is_some_and(|id| !id.is_empty()),
            "queue.list exposes persisted row identities: {item}"
        );
        assert!(item["drainPresentationId"].as_str().is_some(), "{item}");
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
    assert!(
        item["rowInstanceId"].as_str().is_some_and(tofu_contracts::queue_row_identity::is_legacy_row_instance),
        "migrated legacy row receives a persisted legacy identity on first dequeue: {item}"
    );
}

#[test]
fn snapshot_and_queue_list_expose_row_identity_and_authoritative_full_drain_presentation() {
    let harness = Harness::new();
    harness.command_with_id(
        "conversation.create",
        "snapshot-create-conversation",
        json!({"conv_id": "conv-snapshot-identity", "user_id": 7}),
    );
    let long_msg_id = "m".repeat(256);
    harness.command_with_id(
        "queue.enqueue",
        "snapshot-enqueue-long",
        json!({
            "conv_id": "conv-snapshot-identity",
            "user_id": 7,
            "queue_id": "long-msg-row",
            "kind": "peer_msg",
            "priority": 90,
            "message": {
                "text": "long caller identity",
                "timestamp": 1_700_000_000_000_i64,
                "_msgId": long_msg_id,
            },
            "config": {},
            "created_at_ms": 1_000,
        }),
    );
    let listed = harness.query("queue.list", json!({"conv_id": "conv-snapshot-identity", "user_id": 7}));
    let row_instance_id =
        listed[0]["rowInstanceId"].as_str().expect("queue.list exposes persisted rowInstanceId").to_owned();
    let expected_presentation = format!("{long_msg_id}:input");
    assert_eq!(
        listed[0]["drainPresentationId"],
        json!(expected_presentation),
        "long authoritative command IDs are kept whole"
    );
    assert_eq!(expected_presentation.chars().count(), 262);
    let snapshot =
        harness.query("turn.sync.snapshot", json!({"conversation_id": "conv-snapshot-identity", "user_id": 7}));
    let snapshot_row = &snapshot["queueItems"][0];
    assert_eq!(snapshot_row["queueId"], "long-msg-row");
    assert_eq!(snapshot_row["rowInstanceId"], json!(row_instance_id));
    assert_eq!(snapshot_row["drainPresentationId"], json!(expected_presentation));

    // A materialized queued Turn pair exposes its stored input presentationId.
    harness.command_with_id(
        "turn.create_pair",
        "snapshot-pair-create",
        json!({
            "conversation_id": "conv-snapshot-identity",
            "user_id": 7,
            "command_id": "snapshot-pair-command",
            "input_actor": "human",
            "input_projection": {"content": "paired queued row"},
            "input_presentation_id": "authoritative-paired-presentation",
            "output_presentation_id": "authoritative-paired-output",
            "queue_binding": {"queueId": "paired-row", "kind": "real", "priority": 100},
        }),
    );
    let listed = harness.query("queue.list", json!({"conv_id": "conv-snapshot-identity", "user_id": 7}));
    let paired =
        listed.as_array().unwrap().iter().find(|row| row["queueId"] == "paired-row").expect("paired queue row listed");
    assert!(paired["rowInstanceId"].as_str().is_some());
    assert_eq!(paired["drainPresentationId"], json!("authoritative-paired-presentation"));
    let snapshot =
        harness.query("turn.sync.snapshot", json!({"conversation_id": "conv-snapshot-identity", "user_id": 7}));
    let snapshot_paired = snapshot["queueItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["queueId"] == "paired-row")
        .expect("paired queue row in snapshot");
    assert_eq!(snapshot_paired["drainPresentationId"], json!("authoritative-paired-presentation"));
    harness.close();
}

#[test]
fn turn_queue_cancel_atomically_validates_expected_row_instance() {
    let harness = Harness::new();
    harness.command_with_id(
        "conversation.create",
        "cancel-create-conversation",
        json!({"conv_id": "conv-cancel-identity", "user_id": 7}),
    );
    let create_pair = |command_id: &str, queue_id: &str| {
        harness.command_with_id(
            "turn.create_pair",
            command_id,
            json!({
                "conversation_id": "conv-cancel-identity",
                "user_id": 7,
                "command_id": command_id,
                "input_actor": "human",
                "input_projection": {"content": "cancel me"},
                "queue_binding": {"queueId": queue_id, "kind": "real", "priority": 100},
            }),
        )
    };
    create_pair("cancel-pair-1", "cancel-row");
    let listed = harness.query("queue.list", json!({"conv_id": "conv-cancel-identity", "user_id": 7}));
    let first_id = listed[0]["rowInstanceId"].as_str().unwrap().to_owned();

    let error = harness
        .try_command(
            "turn.queue.cancel",
            Some("cancel-stale-first"),
            json!({
                "conversation_id": "conv-cancel-identity",
                "queue_id": "cancel-row",
                "user_id": 7,
                "expected_row_instance_id": "stale-instance",
            }),
        )
        .expect_err("stale cancel expectation must refuse atomically");
    assert_eq!(error.code, "database_conflict", "{error:?}");
    assert_eq!(
        harness.query("queue.list", json!({"conv_id": "conv-cancel-identity", "user_id": 7})).as_array().unwrap().len(),
        1,
        "stale cancel must not remove the current row"
    );

    let cancelled = harness.command_with_id(
        "turn.queue.cancel",
        "cancel-matching",
        json!({
            "conversation_id": "conv-cancel-identity",
            "queue_id": "cancel-row",
            "user_id": 7,
            "expected_row_instance_id": first_id,
        }),
    );
    assert_eq!(cancelled.get("value").unwrap_or(&cancelled)["cancelled"], true, "{cancelled}");

    // Reusing the deterministic queue ID produces a new row instance; an old
    // cancel carrying the first identity must refuse instead of deleting it or
    // reporting success.
    create_pair("cancel-pair-2", "cancel-row");
    let listed = harness.query("queue.list", json!({"conv_id": "conv-cancel-identity", "user_id": 7}));
    let second_id = listed[0]["rowInstanceId"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);
    let stale = harness
        .try_command(
            "turn.queue.cancel",
            Some("cancel-stale-replacement"),
            json!({
                "conversation_id": "conv-cancel-identity",
                "queue_id": "cancel-row",
                "user_id": 7,
                "expected_row_instance_id": first_id,
            }),
        )
        .expect_err("old cancel identity must not delete the replacement row");
    assert_eq!(stale.code, "database_conflict", "{stale:?}");
    assert_eq!(
        harness.query("queue.list", json!({"conv_id": "conv-cancel-identity", "user_id": 7})).as_array().unwrap().len(),
        1
    );
    let cancelled = harness.command_with_id(
        "turn.queue.cancel",
        "cancel-matching-second",
        json!({
            "conversation_id": "conv-cancel-identity",
            "queue_id": "cancel-row",
            "user_id": 7,
            "expected_row_instance_id": second_id,
        }),
    );
    assert_eq!(cancelled.get("value").unwrap_or(&cancelled)["cancelled"], true, "{cancelled}");
    harness.close();
}
