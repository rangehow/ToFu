#![forbid(unsafe_code)]
//! Parity specs for `TurnProjectionStale` OCC rebase in `tofu-sql-authority`
//! (`turn.event.record` and `turn.event.record_batch`), matching
//! `packages/tofu-db/src/semantic_executor/mod.rs::rebase_stale_turn_event_ir`.

mod common;

use serde_json::{json, Value};

use common::Harness;

fn commit_value(result: &Value) -> &Value {
    if result.get("_storageCommitContract") == Some(&json!("storage.committed-events/v1")) {
        &result["value"]
    } else {
        result
    }
}

fn setup_live_attempt(harness: &Harness, conv_id: &str, task_id: &str, now: i64) -> (String, String, i64) {
    let created_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": conv_id,
            "user_id": 11,
            "command_id": format!("{conv_id}-pair"),
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "question"},
            "conversation_defaults": {"allowCreate": true, "title": conv_id, "settings": {}},
            "now": now,
        }),
    );
    let created = commit_value(&created_raw);
    let turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    harness.command("turn.attempt.bind", json!({"attempt_id": attempt_id, "task_id": task_id, "user_id": 11}));
    let turn = harness.query("turn.get", json!({"conversation_id": conv_id, "turn_id": turn_id, "user_id": 11}));
    let base = turn["projectionRevision"].as_i64().unwrap();
    (turn_id, attempt_id, base)
}

fn patch_event(attempt_id: &str, task_id: &str, sequence: i64, base: i64, operations: Value, now: i64) -> Value {
    json!({
        "attempt_id": attempt_id,
        "user_id": 11,
        "task_id": task_id,
        "event_type": "projection_updated",
        "event_payload": {"phase": "calling", "updateKind": "tool_start"},
        "projection_patch": {
            "version": 1,
            "baseRevision": base,
            "targetRevision": base + 1,
            "operations": operations,
        },
        "task_event": {
            "task_id": task_id,
            "sequence": sequence,
            "event": {"type": "tool_start", "roundNum": sequence},
        },
        "now": now,
    })
}

#[test]
fn stale_turn_event_record_rebases_for_live_attempt_and_rejects_already_committed_seq() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let (turn_id, attempt_id, base) = setup_live_attempt(&harness, "sql-rebase-single", "task-single", now);

    // Event 1 advances projectionRevision: base -> base + 1 (no steers present!).
    let first = harness.command(
        "turn.event.record",
        patch_event(
            &attempt_id,
            "task-single",
            1,
            base,
            json!([{"op": "set", "path": ["content"], "value": "base"}]),
            now + 10,
        ),
    );
    assert_eq!(commit_value(&first)["projection_revision"], base + 1);

    // Event 2 carries stale baseRevision == base with fresh uncommitted seq 2 -> must rebase!
    let second_payload = patch_event(
        &attempt_id,
        "task-single",
        2,
        base,
        json!([{"op": "append_text", "path": ["content"], "value": "!"}]),
        now + 20,
    );
    let rebased = harness.command("turn.event.record", second_payload.clone());
    assert_eq!(commit_value(&rebased)["applied"], true);
    assert_eq!(commit_value(&rebased)["projection_revision"], base + 2);

    let turn =
        harness.query("turn.get", json!({"conversation_id": "sql-rebase-single", "turn_id": turn_id, "user_id": 11}));
    assert_eq!(turn["projectionRevision"], base + 2);
    assert_eq!(turn["projection"]["content"], "base!");

    // Replaying exact event 2 (seq 2 is already committed!) MUST fail with turn_projection_stale.
    let replay_err = harness.command_err("turn.event.record", second_payload);
    assert_eq!(replay_err.code, "turn_projection_stale");

    // Stale patch carrying an already-committed sequence inside task_event.preceding_events
    // MUST also fail with turn_projection_stale (never double-apply).
    let mut with_committed_preceding = patch_event(
        &attempt_id,
        "task-single",
        3,
        base,
        json!([{"op": "append_text", "path": ["content"], "value": "?"}]),
        now + 30,
    );
    with_committed_preceding["task_event"]["preceding_events"] = json!([
        {"task_id": "task-single", "sequence": 2, "event": {"type": "delta", "content": "x"}}
    ]);
    let preceding_err = harness.command_err("turn.event.record", with_committed_preceding);
    assert_eq!(preceding_err.code, "turn_projection_stale");

    // Stale patch without any carried task_event MUST fail with turn_projection_stale.
    let no_task_event = json!({
        "attempt_id": attempt_id,
        "user_id": 11,
        "task_id": "task-single",
        "event_type": "projection_updated",
        "event_payload": {},
        "projection_patch": {
            "version": 1,
            "baseRevision": base,
            "targetRevision": base + 1,
            "operations": [{"op": "append_text", "path": ["content"], "value": "no-task"}],
        },
        "now": now + 40,
    });
    assert_eq!(harness.command_err("turn.event.record", no_task_event).code, "turn_projection_stale");

    // Future baseRevision (> live) MUST fail with turn_projection_stale.
    let future_err = harness.command_err(
        "turn.event.record",
        patch_event(
            &attempt_id,
            "task-single",
            4,
            base + 10,
            json!([{"op": "append_text", "path": ["content"], "value": "future"}]),
            now + 50,
        ),
    );
    assert_eq!(future_err.code, "turn_projection_stale");
}

#[test]
fn stale_turn_event_record_batch_rebases_contiguous_fresh_entries_and_rejects_invalid_shapes() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let (turn_id, attempt_id, base) = setup_live_attempt(&harness, "sql-rebase-batch", "task-batch", now);

    // Advance revision twice: once via event 1, once via concurrent steer commit -> live = base + 2.
    harness.command(
        "turn.event.record",
        patch_event(
            &attempt_id,
            "task-batch",
            1,
            base,
            json!([{"op": "set", "path": ["content"], "value": "start"}]),
            now + 10,
        ),
    );
    harness.command(
        "turn.steer.commit",
        json!({
            "conversation_id": "sql-rebase-batch",
            "user_id": 11,
            "attempt_id": attempt_id,
            "command_id": "steer-batch-1",
            "text": "check edge cases",
            "author": {"actor": "human", "text": "check edge cases"},
            "now": now + 15,
        }),
    );

    // 3-entry batch prepared at stale `base` (2 behind live `base + 2`, exceeding steer_count=1!)
    // with contiguous +1 patches and fresh seqs 2, 3, 4 -> must rebase cleanly to base+2..base+5!
    let batch_payload = json!({
        "user_id": 11,
        "entries": [
            patch_event(&attempt_id, "task-batch", 2, base, json!([{"op": "append_text", "path": ["content"], "value": "-a"}]), now + 20),
            patch_event(&attempt_id, "task-batch", 3, base + 1, json!([{"op": "append_text", "path": ["content"], "value": "-b"}]), now + 21),
            patch_event(&attempt_id, "task-batch", 4, base + 2, json!([{"op": "append_text", "path": ["content"], "value": "-c"}]), now + 22),
        ],
    });
    let batch_res = harness.command("turn.event.record_batch", batch_payload.clone());
    let items = commit_value(&batch_res).as_array().unwrap();
    assert_eq!(items.len(), 3);
    for (idx, item) in items.iter().enumerate() {
        assert_eq!(item["applied"], true);
        assert_eq!(item["projection_revision"], base + 3 + idx as i64);
    }

    let turn =
        harness.query("turn.get", json!({"conversation_id": "sql-rebase-batch", "turn_id": turn_id, "user_id": 11}));
    assert_eq!(turn["projectionRevision"], base + 5);
    assert_eq!(turn["projection"]["content"], "start-a-b-c");
    let steers = turn["projection"]["_userSteerInjects"].as_array().unwrap();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["commandId"], "steer-batch-1");

    // Replaying the committed batch (seqs 2..=4 exist) MUST fail with turn_projection_stale.
    assert_eq!(harness.command_err("turn.event.record_batch", batch_payload).code, "turn_projection_stale");

    // Batch where only the LAST entry has an already-committed seq (entry 0 fresh seq 5, entry 1 committed seq 4)
    // is impossible due to ascending seq validation; test entry 0 committed seq 4 + entry 1 fresh seq 5:
    let partial_committed = json!({
        "user_id": 11,
        "entries": [
            patch_event(&attempt_id, "task-batch", 4, base, json!([{"op": "append_text", "path": ["content"], "value": "-dup"}]), now + 30),
            patch_event(&attempt_id, "task-batch", 5, base + 1, json!([{"op": "append_text", "path": ["content"], "value": "-fresh"}]), now + 31),
        ],
    });
    assert_eq!(harness.command_err("turn.event.record_batch", partial_committed).code, "turn_projection_stale");

    // Non-contiguous batch (entry 0 at live base+5, entry 1 resets back to base+5 instead of base+6)
    // MUST fail with turn_projection_stale and roll back entry 0 completely!
    let non_contiguous = json!({
        "user_id": 11,
        "entries": [
            patch_event(&attempt_id, "task-batch", 6, base + 5, json!([{"op": "append_text", "path": ["content"], "value": "-x"}]), now + 40),
            patch_event(&attempt_id, "task-batch", 7, base + 5, json!([{"op": "append_text", "path": ["content"], "value": "-y"}]), now + 41),
        ],
    });
    assert_eq!(harness.command_err("turn.event.record_batch", non_contiguous).code, "turn_projection_stale");
    let turn_after =
        harness.query("turn.get", json!({"conversation_id": "sql-rebase-batch", "turn_id": turn_id, "user_id": 11}));
    assert_eq!(turn_after["projectionRevision"], base + 5);
    assert_eq!(turn_after["projection"]["content"], "start-a-b-c");
}

#[test]
fn settled_superseded_and_wrong_claim_attempts_never_rebase() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let (turn_id, attempt_1, base) = setup_live_attempt(&harness, "sql-rebase-dead", "task-dead-1", now);

    // Advance revision once while live.
    harness.command(
        "turn.event.record",
        patch_event(
            &attempt_1,
            "task-dead-1",
            1,
            base,
            json!([{"op": "set", "path": ["content"], "value": "v1"}]),
            now + 10,
        ),
    );

    // Settle attempt_1 terminally.
    let settled = harness.command(
        "turn.event.record",
        json!({
            "attempt_id": attempt_1,
            "user_id": 11,
            "task_id": "task-dead-1",
            "terminal": true,
            "status": "completed",
            "projection": {"content": "v1-final"},
            "settlement": {
                "outcome": "completed",
                "cause": "fixture",
                "resumeOptions": [{"operation": "regenerate", "anchor": {"type": "turn_start"}}],
            },
            "event_type": "terminal_settlement",
            "event_payload": {},
            "now": now + 20,
        }),
    );
    assert_eq!(commit_value(&settled)["applied"], true);

    // Stale event against settled attempt_1 with fresh seq 99 MUST NOT rebase or apply.
    let after_settled = harness.command(
        "turn.event.record",
        patch_event(
            &attempt_1,
            "task-dead-1",
            99,
            base,
            json!([{"op": "append_text", "path": ["content"], "value": "-zombie"}]),
            now + 30,
        ),
    );
    assert_eq!(commit_value(&after_settled)["applied"], false);

    // Stale `turn.projection.update` with stale expected_projection_revision MUST STILL fail with turn_projection_stale.
    let stale_update = harness.command_err(
        "turn.projection.update",
        json!({
            "conversation_id": "sql-rebase-dead",
            "user_id": 11,
            "turn_id": turn_id,
            "expected_projection_revision": base,
            "projection": {"content": "stale-overwrite"},
            "now": now + 35,
        }),
    );
    assert_eq!(stale_update.code, "turn_projection_stale");

    // Supersede attempt_1 with attempt_2 via regenerate.
    let live_rev = harness
        .query("turn.get", json!({"conversation_id": "sql-rebase-dead", "turn_id": turn_id, "user_id": 11}))
        ["projectionRevision"]
        .as_i64()
        .unwrap();
    let regen = harness.command(
        "turn.attempt.create",
        json!({
            "conversation_id": "sql-rebase-dead",
            "turn_id": turn_id,
            "user_id": 11,
            "command_id": "regen-dead-2",
            "operation": "regenerate",
            "dispatch_mode": "conversation_executor",
            "target_actor": "assistant",
            "target_kind": "reply",
            "expected_projection_revision": live_rev,
            "config": {},
            "resume_anchor": {"type": "turn_start"},
            "now": now + 40,
        }),
    );
    let attempt_2 = commit_value(&regen)["attempt"]["attemptId"].as_str().unwrap().to_owned();
    assert_ne!(attempt_1, attempt_2);

    // Stale batch against superseded attempt_1 MUST NOT rebase or apply.
    let superseded_batch = harness.command(
        "turn.event.record_batch",
        json!({
            "user_id": 11,
            "entries": [
                patch_event(&attempt_1, "task-dead-1", 100, base, json!([{"op": "append_text", "path": ["content"], "value": "-superseded"}]), now + 50),
            ],
        }),
    );
    assert_eq!(commit_value(&superseded_batch)[0]["applied"], false);

    // Verify attempt_1's zombie events never polluted the turn.
    let turn_final =
        harness.query("turn.get", json!({"conversation_id": "sql-rebase-dead", "turn_id": turn_id, "user_id": 11}));
    assert_eq!(turn_final["currentAttemptId"], attempt_2);
    assert_ne!(turn_final["projection"]["content"], "v1-final-zombie");
}

#[test]
fn stale_event_with_wrong_worker_claim_still_fails_with_conflict() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let created_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "sql-rebase-claim",
            "user_id": 11,
            "command_id": "sql-rebase-claim-pair",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "question"},
            "conversation_defaults": {"allowCreate": true, "title": "sql-rebase-claim", "settings": {}},
            "now": now,
        }),
    );
    let created = commit_value(&created_raw);
    let turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("conversation-attempt:{attempt_id}");
    harness.command("turn.attempt.bind", json!({"attempt_id": attempt_id, "task_id": task_id, "user_id": 11}));
    let base = harness
        .query("turn.get", json!({"conversation_id": "sql-rebase-claim", "turn_id": turn_id, "user_id": 11}))
        ["projectionRevision"]
        .as_i64()
        .unwrap();

    // Enqueue and claim the durable worker job bound to this attempt so Publication::Turn enforces fencing_token.
    harness.command(
        "worker_job.enqueue",
        json!({
            "task_id": task_id,
            "user_id": 11,
            "task_kind": "conversation-attempt",
            "idempotency_key": "idem-claim-1",
            "now_ms": now,
            "payload": {"attemptId": attempt_id},
        }),
    );
    let claimed = harness.command(
        "worker_job.claim_next",
        json!({
            "worker_id": "worker-1",
            "user_id": 11,
            "task_kinds": ["conversation-attempt"],
            "lease_ms": 60_000,
            "now_ms": now + 5,
        }),
    );
    let fencing_token = claimed["fencingToken"].as_i64().unwrap();

    // Valid event 1 advances revision base -> base + 1.
    let mut ev1 = patch_event(
        &attempt_id,
        &task_id,
        1,
        base,
        json!([{"op": "set", "path": ["content"], "value": "claimed"}]),
        now + 10,
    );
    ev1["worker_claim"] = json!({
        "worker_id": "worker-1",
        "fencing_token": fencing_token,
    });
    harness.command("turn.event.record", ev1);

    // Stale event 2 with WRONG fencing_token MUST fail with conflict (never bypass claim check via rebase!).
    let mut bad_ev2 = patch_event(
        &attempt_id,
        &task_id,
        2,
        base,
        json!([{"op": "append_text", "path": ["content"], "value": "-bad-claim"}]),
        now + 20,
    );
    bad_ev2["worker_claim"] = json!({
        "worker_id": "worker-1",
        "fencing_token": fencing_token + 999,
    });
    let err = harness.command_err("turn.event.record", bad_ev2.clone());
    assert_eq!(err.code, "database_conflict");

    // Same wrong fencing_token in a stale batch MUST ALSO fail with conflict!
    let batch_err = harness.command_err("turn.event.record_batch", json!({"user_id": 11, "entries": [bad_ev2]}));
    assert_eq!(batch_err.code, "database_conflict");

    // Valid fencing_token with stale baseRevision rebases cleanly and succeeds!
    let mut good_ev2 = patch_event(
        &attempt_id,
        &task_id,
        2,
        base,
        json!([{"op": "append_text", "path": ["content"], "value": "-ok-claim"}]),
        now + 30,
    );
    good_ev2["worker_claim"] = json!({
        "worker_id": "worker-1",
        "fencing_token": fencing_token,
    });
    let rebased = harness.command("turn.event.record", good_ev2);
    assert_eq!(commit_value(&rebased)["applied"], true);
    assert_eq!(commit_value(&rebased)["projection_revision"], base + 2);
}
