#![forbid(unsafe_code)]

mod common;

use common::Harness;
use serde_json::{json, Value};
use tofu_sql_authority::ops::conversations::continuation_prefix;
use tofu_sql_authority::params;
use tofu_sql_authority::session::Session;

fn commit_value(result: &Value) -> &Value {
    if result.get("_storageCommitContract") == Some(&json!("storage.committed-events/v1")) {
        &result["value"]
    } else {
        result
    }
}

fn create_and_settle_turn(
    h: &Harness,
    conv_id: &str,
    user_id: i64,
    step: i64,
    user_text: &str,
    assistant_text: &str,
    now: i64,
) -> String {
    let created_raw = h.command(
        "turn.create_pair",
        json!({
            "conversation_id": conv_id,
            "user_id": user_id,
            "command_id": format!("cmd-create-{conv_id}-{step}"),
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": user_text},
            "conversation_defaults": {"allowCreate": true, "title": "Continuation test"},
            "now": now,
        }),
    );
    let created = commit_value(&created_raw);
    let turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("task-{conv_id}-{step}");
    h.command("turn.attempt.bind", json!({"attempt_id": attempt_id, "task_id": task_id, "user_id": user_id}));
    h.command("turn.attempt.start", json!({"attempt_id": attempt_id, "task_id": task_id, "user_id": user_id}));
    let settled_raw = h.command(
        "turn.event.record",
        json!({
            "attempt_id": attempt_id,
            "user_id": user_id,
            "task_id": task_id,
            "terminal": true,
            "status": "completed",
            "content": assistant_text,
            "projection": {"content": assistant_text},
            "settlement": {"outcome": "completed"},
            "event_type": "completed",
            "event_payload": {},
            "now": now + 10,
        }),
    );
    assert_eq!(commit_value(&settled_raw)["applied"], true);
    turn_id
}

fn record_count(h: &Harness, namespace: &str) -> i64 {
    h.backend
        .query(
            |s: &Session<'_>| {
                let row = s
                    .fetch_one("SELECT COUNT(*) AS cnt FROM storage_records WHERE namespace=?", &params![namespace])?
                    .unwrap();
                Ok(Value::from(row.int("cnt")?))
            },
            Harness::deadline(),
        )
        .expect("count records")
        .as_i64()
        .unwrap()
}

fn base_version_and_bytes(h: &Harness, key: &str) -> Option<(i64, usize)> {
    h.backend
        .query(
            |s: &Session<'_>| {
                let Some(row) = s.fetch_one(
                    "SELECT version, value_json FROM storage_records WHERE namespace='model.continuation.v1' AND record_key=?",
                    &params![key],
                )? else {
                    return Ok(Value::Null);
                };
                Ok(json!([row.int("version")?, row.text("value_json").len()]))
            },
            Harness::deadline(),
        )
        .expect("read base row")
        .as_array()
        .map(|arr| (arr[0].as_i64().unwrap(), arr[1].as_u64().unwrap() as usize))
}

fn witness_for(h: &Harness, conv_id: &str, user_id: i64, turn_id: &str) -> Value {
    let turn = h.query("turn.get", json!({"conversation_id": conv_id, "user_id": user_id, "turn_id": turn_id}));
    let mut projection = turn["projection"].as_object().cloned().unwrap_or_default();
    for display_key in [
        "timingTrace",
        "translation",
        "apiRounds",
        "usage",
        "cost",
        "lastRoundUsage",
        "activityTimeline",
        "modifiedFiles",
        "modifiedFileList",
        "fileChanges",
        "provenance",
        "translatedContent",
        "_showingTranslation",
        "_translateDone",
        "_translateFailed",
        "_translateModel",
    ] {
        projection.shift_remove(display_key);
    }
    let mut source = serde_json::Map::new();
    source.insert("actor".into(), turn["actor"].clone());
    source.insert("currentAttemptId".into(), turn["currentAttemptId"].clone());
    source.insert("laneId".into(), turn["laneId"].clone());
    let rev = turn.get("modelContextRevision").cloned().unwrap_or_else(|| turn["projectionRevision"].clone());
    source.insert("modelContextRevision".into(), rev);
    source.insert("parentTurnId".into(), turn["parentTurnId"].clone());
    source.insert("projection".into(), Value::Object(projection));
    source.insert("status".into(), turn["status"].clone());
    let mut canonical = Value::Object(source);
    canonical.sort_all_objects();
    let encoded = serde_json::to_string(&canonical).unwrap();
    json!([turn_id, Harness::sha256_hex(&encoded)])
}

#[test]
fn segmented_v2_appends_deltas_without_rewriting_base_compacts_and_cleans_up() {
    let h = Harness::new();
    let user_id = 7_i64;
    let conv_id = "conv-segmented-r5";
    let key = continuation_prefix(user_id, conv_id) + &Harness::sha256_hex("main");
    let now = Harness::now_ms();

    let mut messages = vec![
        json!({"role": "user", "content": "x".repeat(64 * 1024)}),
        json!({"role": "assistant", "content": "base-reply-0"}),
    ];
    let mut turns = Vec::new();

    // Turn 0: initial v2 write creates base + head (0 deltas).
    let t0 = create_and_settle_turn(&h, conv_id, user_id, 0, "seed-0", "base-reply-0", now);
    turns.push(witness_for(&h, conv_id, user_id, &t0));
    let proj0 = json!({"messages": messages, "turns": turns});
    assert_eq!(
        h.command(
            "model_continuation.put",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": proj0})
        ),
        Value::Bool(true)
    );
    let (base_ver_after_0, base_bytes_after_0) = base_version_and_bytes(&h, &key).expect("base exists");
    assert!(base_bytes_after_0 > 64 * 1024);
    assert_eq!(record_count(&h, "model.continuation.v1.head"), 1);
    assert_eq!(record_count(&h, "model.continuation.v1.delta"), 0);

    // Turns 1..=5: pure tail appends write ONLY tiny deltas + tiny head;
    // base row version & bytes in `model.continuation.v1` stay completely untouched!
    for idx in 1..=5_i64 {
        let reply = format!("reply-{idx}");
        let tid = create_and_settle_turn(&h, conv_id, user_id, idx, &format!("prompt-{idx}"), &reply, now + idx * 100);
        messages.push(json!({"role": "user", "content": format!("prompt-{idx}")}));
        messages.push(json!({"role": "assistant", "content": reply}));
        turns.push(witness_for(&h, conv_id, user_id, &tid));
        let proj = json!({"messages": messages, "turns": turns});
        assert_eq!(
            h.command(
                "model_continuation.put",
                json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": proj})
            ),
            Value::Bool(true)
        );
        assert_eq!(
            base_version_and_bytes(&h, &key),
            Some((base_ver_after_0, base_bytes_after_0)),
            "tail append {idx} must NOT rewrite the base row"
        );
        assert_eq!(record_count(&h, "model.continuation.v1.delta"), idx);

        let loaded = h.query(
            "model_continuation.get",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main"}),
        );
        assert_eq!(loaded["messages"], Value::Array(messages.clone()));
        assert_eq!(loaded["turns"], Value::Array(turns.clone()));
    }

    // Equal-frontier replay succeeds for exact match and rejects divergence without touching base.
    let same_proj = json!({"messages": messages, "turns": turns});
    assert_eq!(
        h.command(
            "model_continuation.put",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": same_proj})
        ),
        Value::Bool(true)
    );
    let mut diverged = messages.clone();
    diverged[0] = json!({"role": "user", "content": "tampered"});
    assert_eq!(
        h.command(
            "model_continuation.put",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": {"messages": diverged, "turns": turns}})
        ),
        Value::Bool(false)
    );
    assert_eq!(record_count(&h, "model.continuation.v1.delta"), 5);

    // Turn 6: compaction (prefix rewrite) resets base and clears all 5 old deltas.
    let t6 = create_and_settle_turn(&h, conv_id, user_id, 6, "compact", "compacted-reply", now + 700);
    let compacted_messages = vec![
        json!({"role": "user", "content": "compacted summary"}),
        json!({"role": "assistant", "content": "compacted-reply"}),
    ];
    let compacted_turns = vec![witness_for(&h, conv_id, user_id, &t6)];
    let compacted_proj = json!({"messages": compacted_messages, "turns": compacted_turns});
    assert_eq!(
        h.command(
            "model_continuation.put",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": compacted_proj})
        ),
        Value::Bool(true)
    );
    assert_eq!(record_count(&h, "model.continuation.v1.delta"), 0);
    let (new_base_ver, _) = base_version_and_bytes(&h, &key).expect("new base exists");
    assert!(new_base_ver > base_ver_after_0);
    let loaded =
        h.query("model_continuation.get", json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main"}));
    assert_eq!(loaded["messages"], Value::Array(compacted_messages));

    // Delete removes base, head, and all deltas cleanly.
    let t7 = create_and_settle_turn(&h, conv_id, user_id, 7, "next", "after-compact", now + 800);
    let after_compact_msgs = vec![
        json!({"role": "user", "content": "compacted summary"}),
        json!({"role": "assistant", "content": "compacted-reply"}),
        json!({"role": "user", "content": "next"}),
        json!({"role": "assistant", "content": "after-compact"}),
    ];
    let after_compact_turns = vec![witness_for(&h, conv_id, user_id, &t6), witness_for(&h, conv_id, user_id, &t7)];
    assert_eq!(
        h.command(
            "model_continuation.put",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": {"messages": after_compact_msgs, "turns": after_compact_turns}})
        ),
        Value::Bool(true)
    );
    assert_eq!(record_count(&h, "model.continuation.v1.delta"), 1);
    assert_eq!(
        h.command(
            "model_continuation.delete",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main"})
        ),
        Value::Bool(true)
    );
    assert_eq!(record_count(&h, "model.continuation.v1"), 0);
    assert_eq!(record_count(&h, "model.continuation.v1.head"), 0);
    assert_eq!(record_count(&h, "model.continuation.v1.delta"), 0);
    h.close();
}

#[test]
fn legacy_v1_continuation_reads_transparently_and_upgrades_on_advance() {
    let h = Harness::new();
    let user_id = 9_i64;
    let conv_id = "conv-legacy-v1";
    let key = continuation_prefix(user_id, conv_id) + &Harness::sha256_hex("main");
    let now = Harness::now_ms();
    let t0 = create_and_settle_turn(&h, conv_id, user_id, 0, "hi", "legacy-0", now);
    let w0 = witness_for(&h, conv_id, user_id, &t0);
    let legacy_proj = json!({
        "messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "legacy-0"}],
        "turns": [w0],
    });
    // Manually insert a legacy v1 row (no `.head` row).
    h.backend
        .command(
            "test.seed_legacy",
            "",
            None,
            &|s: &Session<'_>| {
                s.execute(
                    "INSERT INTO storage_records(namespace,record_key,value_json,version,updated_at_ms) VALUES ('model.continuation.v1',?,?,2,?)",
                    &params![key.as_str(), legacy_proj.to_string(), now],
                )?;
                Ok(Value::Null)
            },
            Harness::deadline(),
            false,
            None,
        )
        .unwrap();
    assert_eq!(record_count(&h, "model.continuation.v1.head"), 0);

    let loaded =
        h.query("model_continuation.get", json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main"}));
    assert_eq!(loaded, legacy_proj);

    let t1 = create_and_settle_turn(&h, conv_id, user_id, 1, "more", "upgraded-1", now + 100);
    let w1 = witness_for(&h, conv_id, user_id, &t1);
    let next_proj = json!({
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "legacy-0"},
            {"role": "user", "content": "more"},
            {"role": "assistant", "content": "upgraded-1"}
        ],
        "turns": [w0, w1],
    });
    assert_eq!(
        h.command(
            "model_continuation.put",
            json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main", "projection": next_proj})
        ),
        Value::Bool(true)
    );
    assert_eq!(record_count(&h, "model.continuation.v1.head"), 1);
    let after =
        h.query("model_continuation.get", json!({"user_id": user_id, "conversation_id": conv_id, "lane_id": "main"}));
    assert_eq!(after, next_proj);
    h.close();
}
