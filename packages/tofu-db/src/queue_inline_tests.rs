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
fn background_completion_outcome_matches_full_and_preview() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"outcome-conv","user_id":11}),
        Some("outcome-create"),
    );
    for (id, metadata) in [
        (
            "known",
            json!({"exitCode":7,"timedOut":false,"interrupted":true}),
        ),
        ("legacy", json!({})),
        (
            "invalid",
            json!({"exitCode":true,"timedOut":"false","interrupted":1}),
        ),
    ] {
        execute(
            &mut database,
            "queue.enqueue",
            json!({"conv_id":"outcome-conv","user_id":11,
                "queue_id":id,"kind":"background_receipt","priority":80,
                "message":{"text":"done","_backgroundCommand":id,
                    "_backgroundCommandCompletion":metadata},
                "config":{},"created_at_ms":2}),
            Some(&format!("outcome-enqueue-{id}")),
        );
    }
    let listed = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"outcome-conv","user_id":11}),
        None,
    );
    // The HTTP snapshot composes queue preview separately from Turn sync.
    let preview = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"outcome-conv","user_id":11,"mode":"preview"}),
        None,
    );
    for row in listed.as_array().unwrap() {
        let completion = &row["backgroundCommand"];
        assert_eq!(completion["status"], "completed");
        if row["queueId"] == "known" {
            assert_eq!(completion["exitCode"], 7);
            assert_eq!(completion["timedOut"], false);
            assert_eq!(completion["interrupted"], true);
        } else {
            for field in ["exitCode", "timedOut", "interrupted"] {
                assert!(completion.get(field).is_none());
            }
        }
        let public = preview
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["queueId"] == row["queueId"])
            .unwrap();
        assert_eq!(public["backgroundCommand"], *completion);
    }
}

#[test]
fn a_queued_turn_pair_runs_before_a_later_higher_priority_source() {
    // Watchdog coordinator-8301fd78, 2026-11-18: a salvaged fault signal
    // (priority 10, Turn created at dispatch) ran before the scheduled
    // review whose Turn pair already existed, stranding its checkpoint.
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"pair-conv","user_id":11}),
        Some("pair-create"),
    );
    execute(
        &mut database,
        "queue.enqueue",
        json!({"conv_id":"pair-conv","user_id":11,"queue_id":"signal","kind":"real",
            "priority":10,"message":{"text":"fault signal"},"config":{},"created_at_ms":1}),
        Some("enqueue-signal"),
    );
    {
        let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
        let mut message = Map::new();
        message.insert("text".into(), json!("scheduled review"));
        enqueue_item(
            &database,
            &mut tx,
            &EnqueueItemRequest {
                conversation_id: "pair-conv".into(),
                queue_id: "review".into(),
                kind: "real".into(),
                priority: 100,
                message,
                config: Map::new(),
                created_at_ms: 2,
                input_turn_id: "turn-198".into(),
                output_turn_id: "turn-199".into(),
                attempt_id: "attempt-199".into(),
                dedupe_by_kind: false,
                include_documents: false,
            },
        )
        .unwrap();
        database.commit(tx).unwrap();
    }
    let lease = json!({"conv_id":"pair-conv","user_id":11,"now_ms":2000,"lease_ms":10000});
    let first = execute(
        &mut database,
        "queue.dequeue",
        lease.clone(),
        Some("lease-1"),
    );
    assert_eq!(first["queueId"], "review");
    assert_eq!(first["attemptId"], "attempt-199");
    // While the pair's dispatch holds its lease, no later source jumps it.
    assert_eq!(
        execute(
            &mut database,
            "queue.dequeue",
            lease.clone(),
            Some("lease-2")
        ),
        Value::Null
    );
    execute(
        &mut database,
        "queue.finalize",
        json!({"conv_id":"pair-conv","queue_id":"review","user_id":11}),
        Some("finalize-review"),
    );
    assert_eq!(
        execute(&mut database, "queue.dequeue", lease, Some("lease-3"))["queueId"],
        "signal"
    );
}

#[test]
fn admitted_queue_demand_beyond_former_quota_preserves_messages_dedupe_leases_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"demand-conv","user_id":11}),
        Some("demand-create"),
    );
    ORDER_ROWS_READ.with(|count| count.set(0));
    let started = std::time::Instant::now();
    for ordinal in 0..1100 {
        execute(
            &mut database,
            "queue.enqueue",
            json!({
                "conv_id":"demand-conv", "user_id":11, "queue_id":format!("demand-{ordinal:04}"),
                "kind":"real", "priority":100, "message":{"text":format!("完整消息-{ordinal}")},
                "config":{}, "created_at_ms":ordinal+1,
            }),
            Some(&format!("enqueue-{ordinal}")),
        );
    }
    let enqueue_us = started.elapsed().as_micros();
    ORDER_ROWS_READ.with(|count| {
        assert_eq!(
            count.get(),
            0,
            "ordinary append must not read earlier order rows"
        )
    });
    let listed = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"demand-conv","user_id":11}),
        None,
    );
    assert_eq!(listed.as_array().unwrap().len(), 1100);
    for (ordinal, item) in listed.as_array().unwrap().iter().enumerate() {
        assert_eq!(item["queueId"], format!("demand-{ordinal:04}"));
        assert_eq!(item["payload"]["text"], format!("完整消息-{ordinal}"));
    }
    let lease = json!({"conv_id":"demand-conv","user_id":11,"now_ms":2000,"lease_ms":10000});
    assert_eq!(
        execute(
            &mut database,
            "queue.dequeue",
            lease.clone(),
            Some("lease-first")
        )["queueId"],
        "demand-0000"
    );
    assert_eq!(
        execute(
            &mut database,
            "queue.dequeue",
            lease.clone(),
            Some("lease-second")
        )["queueId"],
        "demand-0001"
    );
    execute(
        &mut database,
        "queue.lease.release",
        json!({"queue_id":"demand-0000","user_id":11}),
        Some("release-first"),
    );
    assert_eq!(
        execute(&mut database, "queue.dequeue", lease, Some("lease-again"))["queueId"],
        "demand-0000"
    );
    execute(
        &mut database,
        "queue.finalize",
        json!({"conv_id":"demand-conv","queue_id":"demand-0000","user_id":11}),
        Some("finalize-first"),
    );
    for ordinal in 1..=2 {
        let result = execute(
            &mut database,
            "queue.enqueue",
            json!({
                "conv_id":"demand-conv", "user_id":11, "queue_id":format!("continuation-{ordinal}"),
                "kind":"goal_continuation", "priority":100, "message":{"text":"continue"},
                "config":{}, "created_at_ms":2000,
            }),
            Some(&format!("continuation-command-{ordinal}")),
        );
        assert_eq!(result["queueId"], "continuation-1");
        assert_eq!(result["deduped"], ordinal == 2);
    }
    execute(
        &mut database,
        "queue.enqueue",
        json!({"conv_id":"demand-conv","user_id":11,
        "queue_id":"after", "kind":"real","priority":100,"message":{"text":"最后消息"},"config":{},"created_at_ms":3000}),
        Some("enqueue-after"),
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let listed = execute(
        &mut reopened,
        "queue.list",
        json!({"conv_id":"demand-conv","user_id":11}),
        None,
    );
    let items = listed.as_array().unwrap();
    assert_eq!(items.len(), 1100);
    assert_eq!(items[0]["queueId"], "demand-0001");
    assert_eq!(items[0]["position"], 1);
    assert_eq!(items.last().unwrap()["queueId"], "after");
    assert!(items.iter().all(|item| item["kind"] == "real"));
    let mut other = reopened.begin_with_identity_claim_scopes(7, 12).unwrap();
    assert!(super::rows(&reopened, &mut other, "demand-conv")
        .unwrap()
        .is_empty());
    assert!(super::item_by_id(&reopened, &mut other, "demand-0001")
        .unwrap()
        .is_none());
    eprintln!("queue_demand messages=1100 leased=true deduped=true superseded=true reopened=true enqueue_us={} elapsed_ms={}", enqueue_us, started.elapsed().as_millis());
}

#[test]
fn admitted_queue_catalogs_and_autopilot_markers_beyond_former_quota_survive_clear_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    for ordinal in 0..1101 {
        let conv = format!("catalog-{ordinal:04}");
        execute(
            &mut database,
            "conversation.create",
            json!({"conv_id":conv,"user_id":11}),
            Some(&format!("create-{ordinal}")),
        );
        execute(
            &mut database,
            "queue.enqueue",
            json!({"conv_id":conv,"user_id":11,
            "queue_id":format!("message-{ordinal}"),"kind":"real","priority":100,
            "message":{"text":format!("保留消息-{ordinal}")},"config":{},"created_at_ms":ordinal+1}),
            Some(&format!("message-command-{ordinal}")),
        );
        execute(
            &mut database,
            "queue.autopilot.arm",
            json!({"conv_id":conv,"user_id":11,
            "queue_id":format!("autopilot-{ordinal}"),"config":{},"created_at_ms":ordinal+1}),
            Some(&format!("arm-{ordinal}")),
        );
    }
    let markers = execute(&mut database, "queue.autopilot.list_all", json!({}), None);
    assert_eq!(markers.as_array().unwrap().len(), 1101);
    let conversations = execute(
        &mut database,
        "queue.conversations.list_all",
        json!({}),
        None,
    );
    assert_eq!(conversations.as_array().unwrap().len(), 1101);
    for ordinal in 0..1101 {
        let conv = format!("catalog-{ordinal:04}");
        assert!(markers
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["convId"] == conv && item["userId"] == 11));
        assert!(conversations
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["convId"] == conv && item["userId"] == 11));
    }
    execute(
        &mut database,
        "queue.autopilot.clear",
        json!({"conv_id":"catalog-1100","user_id":11}),
        Some("clear-marker"),
    );
    execute(
        &mut database,
        "queue.clear",
        json!({"conv_id":"catalog-1100","user_id":11}),
        Some("clear-queue"),
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    for operation in ["queue.autopilot.list_all", "queue.conversations.list_all"] {
        let result = execute(&mut reopened, operation, json!({}), None);
        assert_eq!(result.as_array().unwrap().len(), 1100);
        assert!(result
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["convId"] != "catalog-1100"));
    }
}

#[test]
fn append_metadata_bootstraps_legacy_queue_tracks_oldest_and_survives_rollback() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"metadata-conv","user_id":11}),
        Some("metadata-create"),
    );
    for (id, time) in [("first", 100), ("second", 200)] {
        execute(
            &mut database,
            "queue.enqueue",
            json!({"conv_id":"metadata-conv","user_id":11,
            "queue_id":id,"kind":"real","priority":100,"message":{"text":id},"config":{},"created_at_ms":time}),
            Some(id),
        );
    }
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    append_metadata::remove(&database, &mut tx, "metadata-conv").unwrap();
    database.commit(tx).unwrap();
    ORDER_ROWS_READ.with(|count| count.set(0));
    execute(
        &mut database,
        "queue.enqueue",
        json!({"conv_id":"metadata-conv","user_id":11,
        "queue_id":"backdated","kind":"real","priority":50,"message":{"text":"backdated"},"config":{},"created_at_ms":50}),
        Some("backdated"),
    );
    ORDER_ROWS_READ.with(|count| {
        assert_eq!(
            count.get(),
            2,
            "legacy bootstrap must read the complete existing index"
        )
    });
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let header = append_metadata::eligible(&database, &mut tx, "metadata-conv")
        .unwrap()
        .unwrap();
    assert_eq!(header.item_count, 3);
    assert_eq!(
        summary_oldest(&rows(&database, &mut tx, "metadata-conv").unwrap())[&None],
        50
    );
    let item = EnqueueItemRequest {
        conversation_id: "metadata-conv".into(),
        queue_id: "rolled-back".into(),
        kind: "real".into(),
        priority: 100,
        message: serde_json::from_value(json!({"text":"rollback"})).unwrap(),
        config: Map::new(),
        created_at_ms: 1,
        input_turn_id: String::new(),
        output_turn_id: String::new(),
        attempt_id: String::new(),
        dedupe_by_kind: true,
        include_documents: true,
    };
    enqueue_item(&database, &mut tx, &item).unwrap();
    drop(tx); // staged message and metadata disappear together
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let mut tx = reopened.begin_with_identity_claim_scopes(7, 11).unwrap();
    assert_eq!(
        append_metadata::eligible(&reopened, &mut tx, "metadata-conv")
            .unwrap()
            .unwrap()
            .item_count,
        3
    );
    assert!(item_by_id(&reopened, &mut tx, "rolled-back")
        .unwrap()
        .is_none());
    drop(tx);
    ORDER_ROWS_READ.with(|count| count.set(0));
    execute(
        &mut reopened,
        "queue.enqueue",
        json!({"conv_id":"metadata-conv","user_id":11,
        "queue_id":"new-earliest","kind":"real","priority":100,"message":{"text":"new"},"config":{},"created_at_ms":25}),
        Some("new-earliest"),
    );
    ORDER_ROWS_READ.with(|count| assert_eq!(count.get(), 0));
    let summaries = execute(
        &mut reopened,
        "queue.conversations.list_all",
        json!({}),
        None,
    );
    assert_eq!(
        summaries.as_array().unwrap().len(),
        1,
        "backdated fast append must replace the prior summary key"
    );
    execute(
        &mut reopened,
        "queue.clear",
        json!({"conv_id":"metadata-conv","user_id":11}),
        Some("metadata-clear"),
    );
    let mut tx = reopened.begin_with_identity_claim_scopes(7, 11).unwrap();
    assert!(
        append_metadata::eligible(&reopened, &mut tx, "metadata-conv")
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_append_metadata_cannot_publish_duplicate_position_or_stale_count() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"cas-conv","user_id":11}),
        Some("cas-create"),
    );
    execute(
        &mut database,
        "queue.enqueue",
        json!({"conv_id":"cas-conv","user_id":11,
        "queue_id":"base","kind":"real","priority":100,"message":{"text":"base"},"config":{},"created_at_ms":10}),
        Some("cas-base"),
    );
    let request = |id: &str| EnqueueItemRequest {
        conversation_id: "cas-conv".into(),
        queue_id: id.into(),
        kind: "real".into(),
        priority: 100,
        message: serde_json::from_value(json!({"text":id})).unwrap(),
        config: Map::new(),
        created_at_ms: 20,
        input_turn_id: String::new(),
        output_turn_id: String::new(),
        attempt_id: String::new(),
        dedupe_by_kind: true,
        include_documents: true,
    };
    let mut first = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    let mut second = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    enqueue_item(&database, &mut first, &request("first")).unwrap();
    enqueue_item(&database, &mut second, &request("second")).unwrap();
    database.commit(first).unwrap();
    assert!(database.commit(second).is_err());
    let mut tx = database.begin_with_identity_claim_scopes(7, 11).unwrap();
    assert_eq!(
        append_metadata::eligible(&database, &mut tx, "cas-conv")
            .unwrap()
            .unwrap()
            .item_count,
        2
    );
    assert!(item_by_id(&database, &mut tx, "second").unwrap().is_none());
    assert_eq!(
        item_by_id(&database, &mut tx, "first").unwrap().unwrap()["position"],
        2
    );
    let mut foreign = database.begin_with_identity_claim_scopes(7, 12).unwrap();
    assert!(
        append_metadata::eligible(&database, &mut foreign, "cas-conv")
            .unwrap()
            .is_none()
    );
}

#[test]
fn admitted_large_queue_core_preserves_escaped_message_config_and_blob_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"large-core","user_id":11}),
        Some("large-create"),
    );
    let text = "一\n".repeat(350_000);
    let setting = "\\\"".repeat(250_000);
    let message = json!({"text":text,"_msgId":"source-large"});
    let config = json!({"retainedSetting":setting});
    let request = super::Request::Enqueue {
        conversation_id: "large-core".into(),
        queue_id: "large-intent".into(),
        kind: "real".into(),
        priority: 100,
        message: message.as_object().unwrap().clone(),
        config: config.as_object().unwrap().clone(),
        created_at_ms: 1,
    };
    let measured = request.validate().unwrap();
    assert!(measured > 1024 * 1024);
    assert_eq!(measured, serde_json::to_vec(&request).unwrap().len());
    let started = std::time::Instant::now();
    execute(
        &mut database,
        "queue.enqueue",
        json!({"conv_id":"large-core","user_id":11,
        "queue_id":"large-intent","kind":"real","priority":100,"message":message,"config":config,"created_at_ms":1}),
        Some("large-enqueue"),
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    let listed = execute(
        &mut reopened,
        "queue.list",
        json!({"conv_id":"large-core","user_id":11}),
        None,
    );
    let item = &listed.as_array().unwrap()[0];
    assert_eq!(item["payload"], message);
    assert_eq!(item["config"], config);
    assert_eq!(item["sourceMessageId"], "source-large");
    let mut tx = reopened.begin_with_identity_claim_scopes(7, 11).unwrap();
    let identity = read_identity(&reopened, &mut tx, "large-intent", 11)
        .unwrap()
        .unwrap();
    let key = core_key(&tx, &identity.id).unwrap();
    let row = versioned_document::get_value_with_blob_owner_bounded(
        &reopened,
        &mut tx,
        &key,
        CORE_LOGICAL_NAMESPACE,
        &identity.id,
        TENANT_GLOBAL_OWNER_ID,
        usize::MAX,
    )
    .unwrap()
    .unwrap();
    assert!(row.len() > 1024 * 1024);
    assert!(reopened.entity_get(&mut tx, &key).unwrap().unwrap().len() < row.len());
    let mut foreign = reopened.begin_with_identity_claim_scopes(7, 12).unwrap();
    assert!(super::item_by_id(&reopened, &mut foreign, "large-intent")
        .unwrap()
        .is_none());
    drop(tx);
    drop(foreign);
    eprintln!("large_queue_core measured_request_bytes={} retained_core_bytes={} reopened=true elapsed_ms={}", measured, row.len(), started.elapsed().as_millis());
}

#[test]
fn admitted_large_injection_ack_keeps_protected_intent_and_exact_replay() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"large-ack","user_id":11}),
        Some("ack-create"),
    );
    let ids = (0..1025)
        .map(|ordinal| format!("peer-{ordinal:04}"))
        .collect::<Vec<_>>();
    for id in &ids {
        execute(
            &mut database,
            "queue.enqueue",
            json!({"conv_id":"large-ack","user_id":11,
            "queue_id":id,"kind":"peer_msg","priority":40,"message":{"text":id,"_peerMessage":true},
            "config":{},"created_at_ms":1}),
            Some(&format!("enqueue-{id}")),
        );
    }
    execute(
        &mut database,
        "queue.enqueue",
        json!({"conv_id":"large-ack","user_id":11,
        "queue_id":"protected","kind":"real","priority":10,"message":{"text":"keep"},"config":{},"created_at_ms":2}),
        Some("enqueue-protected"),
    );
    let mut wanted = ids.clone();
    wanted.push("protected".into());
    let payload = json!({"conv_id":"large-ack","user_id":11,"queue_ids":wanted});
    let acknowledged = execute(
        &mut database,
        "queue.injection.ack",
        payload.clone(),
        Some("large-ack-command"),
    );
    assert_eq!(acknowledged["removed"], 1025);
    assert_eq!(acknowledged["removedQueueIds"], json!(ids));
    assert_eq!(
        execute(
            &mut database,
            "queue.injection.ack",
            payload.clone(),
            Some("large-ack-command")
        ),
        acknowledged
    );
    drop(database);
    let mut reopened = AuthorityDatabase::open(directory.path()).unwrap();
    assert_eq!(
        execute(
            &mut reopened,
            "queue.injection.ack",
            payload,
            Some("ack-after-reopen")
        )["removed"],
        0
    );
    let listed = execute(
        &mut reopened,
        "queue.list",
        json!({"conv_id":"large-ack","user_id":11}),
        None,
    );
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["queueId"], "protected");
}

#[test]
fn background_pending_and_explicit_page_beyond_former_count_gate_remain_complete() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"pending-all","user_id":11}),
        Some("pending-create"),
    );
    for ordinal in 0..113 {
        execute(
            &mut database,
            "queue.enqueue",
            json!({"conv_id":"pending-all","user_id":11,
            "queue_id":format!("bg-{ordinal:03}"),"kind":"background_receipt","priority":80,
            "message":{"text":"complete","_backgroundCommand":format!("cmd-{ordinal}")},
            "config":{},"created_at_ms":ordinal+1}),
            Some(&format!("pending-{ordinal}")),
        );
    }
    let pending = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"pending-all","user_id":11,"mode":"background_pending"}),
        None,
    );
    assert_eq!(pending.as_array().unwrap().len(), 113);
    let first = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"pending-all","user_id":11,"mode":"background_page","page_size":100}),
        None,
    );
    assert_eq!(first["items"].as_array().unwrap().len(), 100);
    let second = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"pending-all","user_id":11,"mode":"background_page","page_size":100,"cursor":first["nextCursor"]}),
        None,
    );
    assert_eq!(second["items"].as_array().unwrap().len(), 13);
    assert_eq!(second["nextCursor"], Value::Null);
    assert_eq!(second["items"][12]["queueId"], "bg-112");
}

#[test]
fn oversized_complete_receipt_pages_progress_and_full_result_exceeds_former_response_quota() {
    let directory = tempfile::tempdir().unwrap();
    let mut database = AuthorityDatabase::initialize(directory.path()).unwrap();
    execute(
        &mut database,
        "conversation.create",
        json!({"conv_id":"response-demand","user_id":11}),
        Some("response-create"),
    );
    let text = "x".repeat(4 * 1024 * 1024 + 512 * 1024);
    for ordinal in 0..2 {
        execute(
            &mut database,
            "queue.enqueue",
            json!({"conv_id":"response-demand","user_id":11,
            "queue_id":format!("response-{ordinal}"),"kind":"background_receipt","priority":80,
            "message":{"text":text,"_backgroundCommand":format!("cmd-{ordinal}")},
            "config":{},"created_at_ms":ordinal+1}),
            Some(&format!("response-enqueue-{ordinal}")),
        );
    }
    let first = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"response-demand","user_id":11,"mode":"background_page","max_bytes":1}),
        None,
    );
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    assert_eq!(first["items"][0]["payload"]["text"].as_str().unwrap(), text);
    assert!(!first["nextCursor"].is_null());
    let second = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"response-demand","user_id":11,"mode":"background_page","max_bytes":1,"cursor":first["nextCursor"]}),
        None,
    );
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_eq!(second["items"][0]["queueId"], "response-1");
    assert_eq!(second["nextCursor"], Value::Null);
    let complete = execute(
        &mut database,
        "queue.list",
        json!({"conv_id":"response-demand","user_id":11}),
        None,
    );
    assert_eq!(complete.as_array().unwrap().len(), 2);
    assert!(serde_json::to_vec(&complete).unwrap().len() > 8 * 1024 * 1024);
    for item in complete.as_array().unwrap() {
        assert_eq!(item["payload"]["text"].as_str().unwrap(), text);
    }
}
