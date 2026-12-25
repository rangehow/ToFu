#![forbid(unsafe_code)]
//! Behavioral tests for `ops/turns/core.rs` (plus turn lifecycle),
//! `ops/timers.rs`, and `ops/automations/{definitions,runs,approval}.rs`
//! against the real SQLite authority.

mod common;

use serde_json::{json, Value};

use common::Harness;

fn commit_value(result: &Value) -> &Value {
    if result.get("_storageCommitContract") == Some(&json!("storage.committed-events/v1")) {
        assert!(
            result["events"].as_array().is_some_and(|events| !events.is_empty()),
            "committed-events envelope must include at least one event"
        );
        &result["value"]
    } else {
        result
    }
}

fn canonical_sorted(value: &Value) -> String {
    let mut cloned = value.clone();
    cloned.sort_all_objects();
    serde_json::to_string(&cloned).expect("serialize canonical JSON")
}

fn catalog_action(action_id: &str) -> Value {
    let catalog: Value =
        serde_json::from_str(include_str!("../../../contracts/automation_actions_v1.json")).expect("actions catalog");
    catalog["actions"]
        .as_array()
        .expect("actions array")
        .iter()
        .find(|entry| entry["id"] == action_id)
        .unwrap_or_else(|| panic!("missing catalog action {action_id}"))
        .clone()
}

fn owner_prefix(owner: i64, tenant: &str) -> String {
    format!("{owner}:{}:", &Harness::sha256_hex(tenant)[..32])
}

#[test]
fn terminal_event_payload_carries_settlement_and_turn_state_for_live_clients() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let created_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-settlement-live",
            "user_id": 11,
            "command_id": "cmd-settlement-live",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "hello"},
            "conversation_defaults": {"allowCreate": true, "title": "Settlement Live"},
            "now": now,
        }),
    );
    let created = commit_value(&created_raw);
    let turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();
    harness.command(
        "turn.attempt.bind",
        json!({"attempt_id": attempt_id, "task_id": "task-settlement-live", "user_id": 11}),
    );
    harness.command(
        "turn.attempt.start",
        json!({"attempt_id": attempt_id, "task_id": "task-settlement-live", "user_id": 11}),
    );
    let error = json!({
        "kind": "internal",
        "code": "internal",
        "message": "Provider request delivery is unknown.",
        "detail": "h2 response head failed: peer closed connection",
        "retryable": false,
        "source": "tofu-engine",
    });
    let settlement = json!({
        "outcome": "failed",
        "cause": "ingested",
        "evidence": "generation_error",
        "finishReason": "error",
        "error": error,
        "resumeOptions": [{"operation": "regenerate", "anchor": {"type": "turn_start"}}],
        "usage": {"inputTokens": 12, "outputTokens": 3, "totalTokens": 15},
    });
    let settled_raw = harness.command(
        "turn.event.record",
        json!({
            "attempt_id": attempt_id,
            "user_id": 11,
            "task_id": "task-settlement-live",
            "terminal": true,
            "status": "failed",
            "content": "",
            "projection": {"content": ""},
            "settlement": settlement.clone(),
            "error": error.clone(),
            "event_type": "failed",
            "event_payload": {},
            "now": now + 20,
        }),
    );
    let settled = commit_value(&settled_raw);
    assert_eq!(settled["applied"], true);
    let events =
        harness.query("turn.events.list", json!({"attempt_id": attempt_id, "user_id": 11, "after": 0, "limit": 100}));
    let last = events.as_array().unwrap().iter().rev().find(|event| event["type"] == "terminal_settlement").unwrap();
    assert_eq!(last["payload"]["settlement"], settlement);
    assert_eq!(last["payload"]["turnState"]["turnId"], turn_id.as_str());
    assert_eq!(last["payload"]["turnState"]["status"], "failed");
    assert_eq!(last["payload"]["turnState"]["currentAttemptId"], attempt_id.as_str());
    assert_eq!(last["payload"]["turnState"]["settlement"], settlement);
    assert_eq!(last["payload"]["turnState"]["updatedAt"], now + 20);
}

#[test]
fn turns_lifecycle_terminal_fence_and_contradictory_settlement_normalization() {
    let harness = Harness::new();
    let now = Harness::now_ms();

    assert_eq!(harness.query("turn.exists", json!({"conversation_id": "conv-turn-1", "user_id": 11})), false);

    // 1. Create input/output turn pair and verify commit-event capture + read roundtrip.
    let created_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-turn-1",
            "user_id": 11,
            "command_id": "cmd-pair-1",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "hello turns"},
            "conversation_defaults": {"allowCreate": true, "title": "Turns Spec"},
            "now": now,
        }),
    );
    assert_eq!(created_raw["_storageCommitContract"], "storage.committed-events/v1");
    let created = commit_value(&created_raw);
    let input_turn_id = created["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let output_turn_id = created["turn"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = created["attempt"]["attemptId"].as_str().unwrap().to_owned();

    assert_eq!(harness.query("turn.exists", json!({"conversation_id": "conv-turn-1", "user_id": 11})), true);
    let listed = harness.query("turn.list", json!({"conversation_id": "conv-turn-1", "user_id": 11}));
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["turnId"], input_turn_id);
    assert_eq!(listed[0]["projection"]["content"], "hello turns");
    assert_eq!(listed[1]["turnId"], output_turn_id);
    assert_eq!(listed[1]["status"], "pending");

    // 2. Bind -> start -> stream delta -> settle terminally.
    let bound_raw = harness
        .command("turn.attempt.bind", json!({"attempt_id": attempt_id, "task_id": "task-turn-1", "user_id": 11}));
    assert_eq!(commit_value(&bound_raw)["taskId"], "task-turn-1");

    let started_raw = harness
        .command("turn.attempt.start", json!({"attempt_id": attempt_id, "task_id": "task-turn-1", "user_id": 11}));
    assert_eq!(commit_value(&started_raw)["status"], "running");

    let delta_raw = harness.command(
        "turn.event.record",
        json!({
            "attempt_id": attempt_id,
            "user_id": 11,
            "task_id": "task-turn-1",
            "terminal": false,
            "status": "running",
            "content": "partial reply",
            "projection": {"content": "partial reply"},
            "event_type": "delta",
            "event_payload": {},
            "now": now + 10,
        }),
    );
    let delta = commit_value(&delta_raw);
    assert_eq!(delta["applied"], true);
    let rev_after_delta = delta["projection_revision"].as_i64().unwrap();
    assert!(rev_after_delta >= 3);

    let settled_raw = harness.command(
        "turn.event.record",
        json!({
            "attempt_id": attempt_id,
            "user_id": 11,
            "task_id": "task-turn-1",
            "terminal": true,
            "status": "completed",
            "content": "final reply",
            "projection": {"content": "final reply"},
            "settlement": {
                "outcome": "completed",
                "cause": "provider_finished",
                "streamState": "provider_finished",
                "providerFinishReason": "stop",
            },
            "event_type": "completed",
            "event_payload": {},
            "now": now + 20,
        }),
    );
    let settled = commit_value(&settled_raw);
    assert_eq!(settled["applied"], true);
    assert_eq!(settled["status"], "completed");
    let settled_rev = settled["projection_revision"].as_i64().unwrap();
    assert_eq!(settled_rev, rev_after_delta + 1);

    // 3. Terminal fence: post-terminal events MUST return applied: false and MUST NOT mutate the turn.
    let late = harness.command(
        "turn.event.record",
        json!({
            "attempt_id": attempt_id,
            "user_id": 11,
            "task_id": "task-turn-1",
            "terminal": false,
            "status": "running",
            "content": "late overwrite must be refused",
            "projection": {"content": "late overwrite must be refused"},
            "event_type": "delta",
            "event_payload": {},
            "now": now + 30,
        }),
    );
    assert_eq!(late["applied"], false);
    let fetched =
        harness.query("turn.get", json!({"conversation_id": "conv-turn-1", "user_id": 11, "turn_id": output_turn_id}));
    assert_eq!(fetched["projection"]["content"], "final reply");
    assert_eq!(fetched["projectionRevision"], settled_rev);

    // 4. Contradictory settlement normalization (`ops/turns/core.rs::normalize_turn_settlement`):
    //    a settled turn claiming "completed" alongside `providerFinishReason: "premature_close"`
    //    must normalize to `status == "failed"` with `provider_stream_error` evidence & error envelope.
    let ingested_raw = harness.command(
        "turn.append_settled",
        json!({
            "conversation_id": "conv-turn-1",
            "user_id": 11,
            "actor": "assistant",
            "status": "completed",
            "command_id": "cmd-contradictory-1",
            "turn_id": "turn-contradictory",
            "projection": {"content": "truncated mid-sentence"},
            "settlement": {
                "outcome": "completed",
                "cause": "ingested",
                "providerFinishReason": "premature_close",
            },
            "now": now + 40,
        }),
    );
    let ingested = commit_value(&ingested_raw);
    assert_eq!(ingested["turn"]["status"], "failed");
    assert_eq!(ingested["turn"]["settlement"]["outcome"], "failed");
    assert_eq!(ingested["turn"]["settlement"]["cause"], "provider_stream_error");
    assert_eq!(ingested["turn"]["settlement"]["evidence"], "provider_stream_failure");
    assert_eq!(ingested["turn"]["settlement"]["error"]["kind"], "premature_close");

    let reloaded = harness
        .query("turn.get", json!({"conversation_id": "conv-turn-1", "user_id": 11, "turn_id": "turn-contradictory"}));
    assert_eq!(reloaded["status"], "failed");
    assert_eq!(reloaded["settlement"]["outcome"], "failed");

    harness.close();
}

#[test]
fn turns_cas_rollback_and_cross_owner_denial() {
    let harness = Harness::new();
    let now = Harness::now_ms();

    // Seed two settled turns plus one live pending turn for owner 11.
    let t1_raw = harness.command(
        "turn.append_settled",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "actor": "human",
            "status": "completed",
            "command_id": "cmd-t1",
            "turn_id": "t-1",
            "projection": {"content": "first"},
            "conversation_defaults": {"allowCreate": true, "title": "CAS Conv"},
            "now": now,
        }),
    );
    assert_eq!(commit_value(&t1_raw)["turn"]["projectionRevision"], 1);
    let t2_raw = harness.command(
        "turn.append_settled",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "actor": "assistant",
            "status": "completed",
            "command_id": "cmd-t2",
            "turn_id": "t-2",
            "projection": {"content": "second"},
            "now": now + 10,
        }),
    );
    assert_eq!(commit_value(&t2_raw)["turn"]["projectionRevision"], 1);

    // Projection update with exact expected revision succeeds; stale revision fails & does not mutate.
    let updated_raw = harness.command(
        "turn.projection.update",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "turn_id": "t-1",
            "expected_projection_revision": 1,
            "projection": {"content": "first-edited"},
            "now": now + 20,
        }),
    );
    assert_eq!(commit_value(&updated_raw)["turn"]["projectionRevision"], 2);
    let stale_err = harness.command_err(
        "turn.projection.update",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "turn_id": "t-1",
            "expected_projection_revision": 1,
            "projection": {"content": "stale-overwrite"},
            "now": now + 30,
        }),
    );
    assert_eq!(stale_err.code, "turn_projection_stale");
    assert_eq!(
        harness.query("turn.get", json!({"conversation_id": "conv-cas-1", "user_id": 11, "turn_id": "t-1"}))
            ["projection"]["content"],
        "first-edited"
    );

    // Invalid compaction marker is rejected with zero mutations; stale conversation revision returns applied: false.
    let bad_compact = harness.command_err(
        "turn.compact",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "expected_conversation_revision": 3,
            "summary_turn_id": "t-sum",
            "summary_projection": {"content": "missing marker"},
            "delete_turn_ids": ["t-1"],
            "insert_before_turn_id": "t-2",
        }),
    );
    assert_eq!(bad_compact.code, "database_protocol_error");

    let stale_compact = harness.command(
        "turn.compact",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "expected_conversation_revision": 999,
            "summary_turn_id": "t-sum",
            "summary_projection": {"content": "summary", "compaction": {"blockId": "compaction", "trigger": "auto"}},
            "delete_turn_ids": ["t-1"],
            "insert_before_turn_id": "t-2",
        }),
    );
    assert_eq!(stale_compact["applied"], false);
    assert_eq!(
        harness.query("turn.list", json!({"conversation_id": "conv-cas-1", "user_id": 11})).as_array().unwrap().len(),
        2
    );

    // Add a live pending turn and verify `turn.delete` refuses deleting a running/pending turn cleanly.
    let live_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 11,
            "command_id": "cmd-live-pair",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "live q"},
            "now": now + 40,
        }),
    );
    let live_turn_id = commit_value(&live_raw)["turn"]["turnId"].as_str().unwrap().to_owned();
    let live_attempt_id = commit_value(&live_raw)["attempt"]["attemptId"].as_str().unwrap().to_owned();

    let del_live = harness.command_err(
        "turn.delete",
        json!({"conversation_id": "conv-cas-1", "user_id": 11, "turn_ids": ["t-1", live_turn_id]}),
    );
    assert_eq!(del_live.code, "database_conflict");
    // Atomic rollback: t-1 must still exist because deleting the live turn failed!
    assert_eq!(
        harness.query("turn.get", json!({"conversation_id": "conv-cas-1", "user_id": 11, "turn_id": "t-1"}))["turnId"],
        "t-1"
    );

    // Cross-owner denial: owner 12 cannot observe, update, emit events for, or delete owner 11's turns.
    assert_eq!(harness.query("turn.exists", json!({"conversation_id": "conv-cas-1", "user_id": 12})), false);
    assert_eq!(
        harness.query("turn.get", json!({"conversation_id": "conv-cas-1", "user_id": 12, "turn_id": "t-1"})),
        Value::Null
    );
    assert_eq!(harness.query("turn.list", json!({"conversation_id": "conv-cas-1", "user_id": 12})), json!([]));
    let foreign_update = harness.command_err(
        "turn.projection.update",
        json!({
            "conversation_id": "conv-cas-1",
            "user_id": 12,
            "turn_id": "t-1",
            "expected_projection_revision": 2,
            "projection": {"content": "hijacked"},
        }),
    );
    assert_eq!(foreign_update.code, "database_not_found");
    let foreign_delete = harness
        .command_err("turn.delete", json!({"conversation_id": "conv-cas-1", "user_id": 12, "turn_ids": ["t-1"]}));
    assert_eq!(foreign_delete.code, "database_not_found");
    let foreign_event = harness.command(
        "turn.event.record",
        json!({
            "attempt_id": live_attempt_id,
            "user_id": 12,
            "terminal": false,
            "status": "running",
            "content": "hijacked stream",
            "projection": {"content": "hijacked stream"},
            "event_type": "delta",
            "event_payload": {},
            "now": now + 50,
        }),
    );
    assert_eq!(foreign_event["applied"], false);

    // Deleting only settled turn t-1 as owner 11 succeeds.
    let del_ok =
        harness.command("turn.delete", json!({"conversation_id": "conv-cas-1", "user_id": 11, "turn_ids": ["t-1"]}));
    assert_eq!(commit_value(&del_ok)["deletedTurnIds"], json!(["t-1"]));
    assert_eq!(
        harness.query("turn.get", json!({"conversation_id": "conv-cas-1", "user_id": 11, "turn_id": "t-1"})),
        Value::Null
    );

    harness.close();
}

#[test]
fn timers_crud_poll_idempotency_cas_pagination_and_owner_fencing() {
    let harness = Harness::new();

    // Missing readiness condition is rejected at the protocol boundary.
    let missing_cond = harness.command_err(
        "timer.create",
        json!({
            "timer_id": "tmr-bad",
            "user_id": 11,
            "conv_id": "conv-t",
            "continuation_message": "continue",
            "check_instruction": "   ",
            "condition_command": "   ",
        }),
    );
    assert_eq!(missing_cond.code, "database_protocol_error");

    // Create two timers for owner 11 and one for owner 12.
    let t_a = harness.command(
        "timer.create",
        json!({
            "timer_id": "tmr-a",
            "user_id": 11,
            "conv_id": "conv-11",
            "check_instruction": "check build status",
            "continuation_message": "resume after build",
            "poll_interval": 30,
            "max_polls": 10,
            "created_at": "2026-12-01T00:00:01Z",
            "updated_at": "2026-12-01T00:00:01Z",
        }),
    );
    assert_eq!(t_a["applied"], true);
    assert_eq!(t_a["timer"]["status"], "active");

    let t_b = harness.command(
        "timer.create",
        json!({
            "timer_id": "tmr-b",
            "user_id": 11,
            "conv_id": "conv-11",
            "check_instruction": "check deploy status",
            "continuation_message": "resume after deploy",
            "poll_interval": 60,
            "max_polls": 5,
            "created_at": "2026-12-01T00:00:02Z",
            "updated_at": "2026-12-01T00:00:02Z",
        }),
    );
    assert_eq!(t_b["applied"], true);

    let t_foreign = harness.command(
        "timer.create",
        json!({
            "timer_id": "tmr-foreign",
            "user_id": 12,
            "conv_id": "conv-12",
            "check_instruction": "foreign check",
            "continuation_message": "foreign continue",
            "created_at": "2026-12-01T00:00:03Z",
            "updated_at": "2026-12-01T00:00:03Z",
        }),
    );
    assert_eq!(t_foreign["applied"], true);

    // Duplicate timer_id conflicts.
    let dup = harness.command_err(
        "timer.create",
        json!({
            "timer_id": "tmr-a",
            "user_id": 11,
            "conv_id": "conv-11",
            "check_instruction": "dup",
            "continuation_message": "dup",
        }),
    );
    assert_eq!(dup.code, "database_conflict");

    // Counts, history, and recovery_page cursor pagination.
    assert_eq!(harness.query("timer.active.count", json!({"user_id": 11})), 2);
    assert_eq!(harness.query("timer.active.count", json!({"user_id": 12})), 1);
    assert_eq!(harness.query("timer.history", json!({"user_id": 11})), true);
    assert_eq!(harness.query("timer.history", json!({"user_id": 99})), false);

    let page1 = harness.query("timer.list", json!({"user_id": 11, "recovery_page": true, "limit": 1}));
    assert_eq!(page1.as_array().unwrap().len(), 1);
    assert_eq!(page1[0]["id"], "tmr-b");
    let page2 = harness.query(
        "timer.list",
        json!({
            "user_id": 11,
            "recovery_page": true,
            "limit": 1,
            "before": {"created_at": page1[0]["created_at"], "timer_id": page1[0]["id"]},
        }),
    );
    assert_eq!(page2.as_array().unwrap().len(), 1);
    assert_eq!(page2[0]["id"], "tmr-a");

    // Poll commit idempotency: first commit inserts & advances; duplicate poll_id is a no-op.
    let poll1 = harness.command(
        "timer.poll.commit",
        json!({
            "timer_id": "tmr-a",
            "user_id": 11,
            "poll_id": "poll-001",
            "poll_time": "2026-12-01T00:01:00Z",
            "decision": "wait",
            "reason": "still building",
            "tier": "code",
            "predicate_matched": 0,
        }),
    );
    assert_eq!(poll1["inserted"], true);
    assert_eq!(poll1["advanced"], true);
    assert_eq!(harness.query("timer.get", json!({"timer_id": "tmr-a", "user_id": 11}))["poll_count"], 1);

    let poll1_dup = harness.command(
        "timer.poll.commit",
        json!({
            "timer_id": "tmr-a",
            "user_id": 11,
            "poll_id": "poll-001",
            "poll_time": "2026-12-01T00:01:00Z",
            "decision": "wait",
            "reason": "still building",
        }),
    );
    assert_eq!(poll1_dup["inserted"], false);
    assert_eq!(poll1_dup["advanced"], false);
    assert_eq!(harness.query("timer.get", json!({"timer_id": "tmr-a", "user_id": 11}))["poll_count"], 1);
    assert_eq!(
        harness.query("timer.poll.log", json!({"timer_id": "tmr-a", "user_id": 11})).as_array().unwrap().len(),
        1
    );

    // timer.progress advances active timer poll_count.
    let prog = harness.command(
        "timer.progress",
        json!({"timer_id": "tmr-a", "user_id": 11, "poll_time": "2026-12-01T00:02:00Z", "decision": "skipped", "reason": "paused"}),
    );
    assert_eq!(prog["changed"], true);
    assert_eq!(harness.query("timer.get", json!({"timer_id": "tmr-a", "user_id": 11}))["poll_count"], 2);

    // timer.update CAS on expected_status + empty update refusal.
    let empty_upd = harness.command_err("timer.update", json!({"timer_id": "tmr-a", "user_id": 11}));
    assert_eq!(empty_upd.code, "database_protocol_error");
    assert_eq!(
        harness.command(
            "timer.update",
            json!({"timer_id": "tmr-a", "user_id": 11, "expected_status": "triggered", "last_poll_reason": "wrong"}),
        )["changed"],
        false
    );
    assert_eq!(
        harness.command(
            "timer.update",
            json!({"timer_id": "tmr-a", "user_id": 11, "expected_status": "active", "last_poll_reason": "ok-cas"}),
        )["changed"],
        true
    );

    // Owner fencing: owner 12 cannot read, poll, update, or cancel owner 11's timer.
    assert_eq!(harness.query("timer.get", json!({"timer_id": "tmr-a", "user_id": 12})), Value::Null);
    assert_eq!(harness.query("timer.poll.log", json!({"timer_id": "tmr-a", "user_id": 12})), json!([]));
    let foreign_poll = harness.command_err(
        "timer.poll.commit",
        json!({"timer_id": "tmr-a", "user_id": 12, "poll_id": "p-x", "poll_time": "2026-12-01T00:03:00Z"}),
    );
    assert_eq!(foreign_poll.code, "database_not_found");
    assert_eq!(
        harness.command("timer.update", json!({"timer_id": "tmr-a", "user_id": 12, "last_poll_reason": "hijack"}))
            ["changed"],
        false
    );
    assert_eq!(harness.command("timer.cancel", json!({"timer_id": "tmr-a", "user_id": 12}))["changed"], false);

    // Cancel idempotency + post-cancel poll refusal.
    assert_eq!(
        harness.command("timer.cancel", json!({"timer_id": "tmr-a", "user_id": 11, "now": "2026-12-01T00:04:00Z"}))
            ["changed"],
        true
    );
    assert_eq!(
        harness.command("timer.cancel", json!({"timer_id": "tmr-a", "user_id": 11, "now": "2026-12-01T00:05:00Z"}))
            ["changed"],
        false
    );
    let post_cancel = harness.command(
        "timer.poll.commit",
        json!({"timer_id": "tmr-a", "user_id": 11, "poll_id": "poll-002", "poll_time": "2026-12-01T00:06:00Z"}),
    );
    assert_eq!(post_cancel["inserted"], false);
    assert_eq!(post_cancel["advanced"], false);
    assert_eq!(post_cancel["status"], "cancelled");
    assert_eq!(
        harness.command(
            "timer.progress",
            json!({"timer_id": "tmr-a", "user_id": 11, "poll_time": "2026-12-01T00:07:00Z"})
        )["changed"],
        false
    );

    harness.close();
}

#[test]
fn automations_definition_run_advance_approval_and_cancel_atomicity() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let now_s = (now as f64) / 1000.0;
    let owner = 11i64;
    let tenant = "";
    let prefix = owner_prefix(owner, tenant);

    let activate_action = catalog_action("skills.activate");
    let actions = json!({"skills.activate": activate_action});
    let actions_json = canonical_sorted(&actions);
    let def_id = "def-manual-1";
    let def_key = format!("{prefix}{def_id}");
    let definition = json!({
        "id": def_id,
        "enabled": true,
        "projectId": null,
        "trigger": {"kind": "manual"},
        "policy": {"permissionMode": "manual"},
        "steps": [
            {"id": "step-activate", "action": "skills.activate", "after": []}
        ],
    });
    let definition_json = canonical_sorted(&definition);
    let def_digest = Harness::sha256_hex(&format!("{definition_json}\n{actions_json}"));
    let sys_principal = json!({
        "kind": "system",
        "subject_id": format!("automation:{owner}:{def_id}"),
        "owner_user_id": owner,
        "tenant_id": null,
        "scopes": ["automations:execute", "automations:read", "skills:install"],
    });
    let record_val = json!({
        "definition": definition,
        "compiled": {
            "digest": def_digest,
            "stepOrder": ["step-activate"],
            "actions": actions,
        },
        "grant": {
            "principal": sys_principal,
            "approvedBy": "user:11",
        },
    });

    // 1. Publish definition (v0 -> v1), verify idempotent replay & evidence-change conflict.
    let pub_req = json!({
        "user_id": owner,
        "tenant_id": tenant,
        "definition_key": def_key,
        "expected_version": 0,
        "request_id": "pub-req-1",
        "mode": "publish",
        "record": record_val,
        "first_due_ms": null,
        "now_ms": now,
        "definition_json": definition_json,
        "actions_json": actions_json,
        "actor_subject_id": "user:11",
    });
    let published = harness.command("automation.definition.update", pub_req.clone());
    assert_eq!(published["version"], 1);
    assert_eq!(published["value"]["compiled"]["digest"], def_digest);

    // Exact replay with same request_id returns version 1 idempotently.
    let replayed = harness.command("automation.definition.update", pub_req.clone());
    assert_eq!(replayed["version"], 1);

    // Same request_id with altered payload conflicts; new request_id with stale expected_version=0 conflicts.
    let mut tampered_req = pub_req.clone();
    tampered_req["actor_subject_id"] = json!("user:11");
    tampered_req["expected_version"] = json!(1);
    let evidence_conflict = harness.command_err("automation.definition.update", tampered_req);
    assert_eq!(evidence_conflict.code, "database_conflict");

    let mut stale_pub = pub_req;
    stale_pub["request_id"] = json!("pub-req-2");
    let stale_conflict = harness.command_err("automation.definition.update", stale_pub);
    assert_eq!(stale_conflict.code, "database_conflict");

    // 2. Schedule definition creates an atomic clock worker job; pausing deletes it atomically.
    let sched_id = "def-sched-1";
    let sched_key = format!("{prefix}{sched_id}");
    let sched_def = json!({
        "id": sched_id,
        "enabled": true,
        "projectId": null,
        "trigger": {"kind": "schedule", "cron": "0 * * * *"},
        "policy": {"permissionMode": "manual"},
        "steps": [{"id": "step-activate", "action": "skills.activate", "after": []}],
    });
    let sched_def_json = canonical_sorted(&sched_def);
    let sched_digest = Harness::sha256_hex(&format!("{sched_def_json}\n{actions_json}"));
    let sched_principal = json!({
        "kind": "system",
        "subject_id": format!("automation:{owner}:{sched_id}"),
        "owner_user_id": owner,
        "tenant_id": null,
        "scopes": ["automations:execute", "automations:read", "skills:install"],
    });
    let sched_pub = harness.command(
        "automation.definition.update",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "definition_key": sched_key,
            "expected_version": 0,
            "request_id": "sched-pub-1",
            "mode": "publish",
            "record": {
                "definition": sched_def,
                "compiled": {"digest": sched_digest, "stepOrder": ["step-activate"], "actions": actions},
                "grant": {"principal": sched_principal, "approvedBy": "user:11"},
            },
            "first_due_ms": now + 60_000,
            "now_ms": now,
            "definition_json": sched_def_json,
            "actions_json": actions_json,
            "actor_subject_id": "user:11",
        }),
    );
    let clock_job_id = sched_pub["value"]["triggerState"]["clockJobId"].as_str().unwrap().to_owned();
    assert_eq!(
        harness.query("worker_job.get", json!({"task_id": clock_job_id, "user_id": owner}))["taskKind"],
        "automation-clock"
    );

    let mut paused_sched_def = sched_def;
    paused_sched_def["enabled"] = json!(false);
    let paused_sched = harness.command(
        "automation.definition.update",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "definition_key": sched_key,
            "expected_version": 1,
            "request_id": "sched-pause-1",
            "mode": "pause",
            "record": null,
            "first_due_ms": null,
            "now_ms": now + 10,
            "definition_json": canonical_sorted(&paused_sched_def),
            "actions_json": actions_json,
            "actor_subject_id": "user:11",
        }),
    );
    assert_eq!(paused_sched["version"], 2);
    assert_eq!(harness.query("worker_job.get", json!({"task_id": clock_job_id, "user_id": owner})), Value::Null);

    // 3. Admit an automation run atomically (run record + worker job).
    let run_id = "run-manual-1";
    let run_key = format!("{prefix}{run_id}");
    let run_job_id = format!("automation-run:{}", Harness::sha256_hex(&run_key));
    let trigger_digest = Harness::sha256_hex("manual-occurrence-1");
    let effect_key = format!("effect:{run_id}:step-activate");
    let step_args = json!({"snapshotId": "snap-42"});
    let initial_run = json!({
        "contract": "tofu.automation-run/v1",
        "id": run_id,
        "ownerId": owner,
        "tenantId": null,
        "definitionId": def_id,
        "definitionRevision": 1,
        "definitionDigest": def_digest,
        "status": "queued",
        "snapshot": definition,
        "actions": actions,
        "steps": {
            "step-activate": {
                "status": "pending",
                "effectKey": effect_key,
            }
        },
        "stepOrder": ["step-activate"],
        "principal": sys_principal,
        "trigger": {"kind": "manual", "id": "manual-1"},
        "triggerDigest": trigger_digest,
        "automationChain": [],
        "jobId": run_job_id,
        "fence": null,
        "cancelCommand": null,
        "cancelReason": "",
        "createdAt": now_s,
        "updatedAt": now_s,
        "deadlineAt": now_s + 3600.0,
    });

    // Definition revision mismatch fails & rolls back (no worker job created!).
    let mut bad_admit_run = initial_run.clone();
    bad_admit_run["definitionRevision"] = json!(2);
    let rev_mismatch = harness.command_err(
        "automation.run.admit",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "run": bad_admit_run,
            "now_ms": now,
            "definition_key": def_key,
            "definition_revision": 2,
            "definition_digest": def_digest,
        }),
    );
    assert_eq!(rev_mismatch.code, "database_conflict");
    assert_eq!(harness.query("worker_job.get", json!({"task_id": run_job_id, "user_id": owner})), Value::Null);

    // Valid admit creates both run and worker job atomically.
    let admit_req = json!({
        "user_id": owner,
        "tenant_id": tenant,
        "run_key": run_key,
        "run": initial_run,
        "now_ms": now,
        "definition_key": def_key,
        "definition_revision": 1,
        "definition_digest": def_digest,
    });
    let admitted = harness.command("automation.run.admit", admit_req.clone());
    assert_eq!(admitted["created"], true);
    assert_eq!(admitted["run"]["version"], 1);
    assert_eq!(admitted["job"]["taskId"], run_job_id);
    assert_eq!(admitted["job"]["status"], "queued");

    // Idempotent admit replay returns created: false; mutated triggerDigest conflicts.
    assert_eq!(harness.command("automation.run.admit", admit_req)["created"], false);
    let mut diff_trigger = initial_run.clone();
    diff_trigger["triggerDigest"] = json!(Harness::sha256_hex("manual-occurrence-different"));
    let trigger_conflict = harness.command_err(
        "automation.run.admit",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "run": diff_trigger,
            "now_ms": now,
            "definition_key": def_key,
            "definition_revision": 1,
            "definition_digest": def_digest,
        }),
    );
    assert_eq!(trigger_conflict.code, "database_conflict");

    // 4. Claim worker job and test advance constraints + manual permission approval atomicity.
    let claimed = harness.command(
        "worker_job.claim_next",
        json!({
            "worker_id": "auto-worker-1",
            "user_id": owner,
            "task_kinds": ["automation-run"],
            "now_ms": now,
            "lease_ms": 60_000,
        }),
    );
    assert_eq!(claimed["taskId"], run_job_id);
    let fence_token = claimed["fencingToken"].as_i64().unwrap();

    // Unapproved dispatch of a write action in manual permissionMode is refused & rolled back.
    let mut illegal_dispatch = initial_run.clone();
    illegal_dispatch["status"] = json!("running");
    illegal_dispatch["fence"] = json!({"jobId": run_job_id, "workerId": "auto-worker-1", "token": fence_token});
    illegal_dispatch["steps"]["step-activate"]["status"] = json!("dispatching");
    illegal_dispatch["steps"]["step-activate"]["arguments"] = step_args.clone();
    let unapproved_err = harness.command_err(
        "automation.run.advance",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "run": illegal_dispatch,
            "now_ms": now + 10,
            "expected_version": 1,
            "worker_id": "auto-worker-1",
            "fencing_token": fence_token,
        }),
    );
    assert_eq!(unapproved_err.code, "database_protocol_error");

    // Mutating immutable field (triggerDigest) is refused & rolled back.
    let mut waiting_run = initial_run.clone();
    waiting_run["status"] = json!("waiting_permission");
    waiting_run["fence"] = json!({"jobId": run_job_id, "workerId": "auto-worker-1", "token": fence_token});
    waiting_run["steps"]["step-activate"]["status"] = json!("waiting_permission");
    waiting_run["steps"]["step-activate"]["arguments"] = step_args.clone();
    waiting_run["updatedAt"] = json!(now_s + 1.0);

    let mut mutated_immutable = waiting_run.clone();
    mutated_immutable["triggerDigest"] = json!(Harness::sha256_hex("tampered"));
    let immut_err = harness.command_err(
        "automation.run.advance",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "run": mutated_immutable,
            "now_ms": now + 10,
            "expected_version": 1,
            "worker_id": "auto-worker-1",
            "fencing_token": fence_token,
        }),
    );
    assert_eq!(immut_err.code, "database_protocol_error");

    // Stale fencing token fails with database_conflict.
    let stale_adv = harness.command_err(
        "automation.run.advance",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "run": waiting_run,
            "now_ms": now + 10,
            "expected_version": 1,
            "worker_id": "auto-worker-1",
            "fencing_token": fence_token + 99,
        }),
    );
    assert_eq!(stale_adv.code, "database_conflict");

    // Valid transition to waiting_permission advances version 1 -> 2.
    let advanced = harness.command(
        "automation.run.advance",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "run": waiting_run,
            "now_ms": now + 10,
            "expected_version": 1,
            "worker_id": "auto-worker-1",
            "fencing_token": fence_token,
        }),
    );
    assert_eq!(advanced["version"], 2);
    assert_eq!(advanced["value"]["status"], "waiting_permission");

    // 5. Approval atomicity: mismatched arguments rejected; valid approval advances to v3 & wakes job;
    //    exact replay returns alreadyApproved: true; mismatched replay conflicts.
    let actor_principal = json!({
        "kind": "user",
        "subject_id": "user:11",
        "owner_user_id": owner,
        "tenant_id": null,
        "scopes": ["automations:execute", "automations:manage", "automations:read", "skills:install"],
    });
    let action_json = canonical_sorted(&activate_action);

    let wrong_args = harness.command_err(
        "automation.run.approve",
        json!({
            "user_id": owner,
            "tenant_id": tenant,
            "run_key": run_key,
            "now_ms": now + 20,
            "request_id": "appr-bad",
            "expected_version": 2,
            "step_id": "step-activate",
            "actor_principal": actor_principal,
            "arguments_json": canonical_sorted(&json!({"snapshotId": "snap-OTHER"})),
            "action_json": action_json,
        }),
    );
    assert_eq!(wrong_args.code, "database_conflict");

    let approve_req = json!({
        "user_id": owner,
        "tenant_id": tenant,
        "run_key": run_key,
        "now_ms": now + 20,
        "request_id": "appr-1",
        "expected_version": 2,
        "step_id": "step-activate",
        "actor_principal": actor_principal,
        "arguments_json": canonical_sorted(&step_args),
        "action_json": action_json,
    });
    let approved = harness.command("automation.run.approve", approve_req.clone());
    assert_eq!(approved["accepted"], true);
    assert_eq!(approved["alreadyApproved"], false);
    assert_eq!(approved["run"]["version"], 3);
    assert_eq!(approved["run"]["value"]["status"], "running");
    assert_eq!(approved["run"]["value"]["steps"]["step-activate"]["status"], "pending");
    assert_eq!(approved["run"]["value"]["steps"]["step-activate"]["approval"]["requestId"], "appr-1");

    // Replay returns alreadyApproved: true; different request_id conflicts.
    let approved_replay = harness.command("automation.run.approve", approve_req.clone());
    assert_eq!(approved_replay["accepted"], true);
    assert_eq!(approved_replay["alreadyApproved"], true);

    let mut diff_approve = approve_req;
    diff_approve["request_id"] = json!("appr-2");
    let diff_approve_err = harness.command_err("automation.run.approve", diff_approve);
    assert_eq!(diff_approve_err.code, "database_conflict");

    // 6. Cancel run: foreign owner rejected at protocol boundary; owner cancels atomically & idempotently.
    let foreign_cancel = harness.command_err(
        "automation.run.cancel",
        json!({
            "user_id": 12,
            "tenant_id": tenant,
            "run_key": run_key,
            "now_ms": now + 30,
            "request_id": "cancel-foreign",
            "reason": "hijack",
        }),
    );
    assert_eq!(foreign_cancel.code, "database_protocol_error");

    let cancel_req = json!({
        "user_id": owner,
        "tenant_id": tenant,
        "run_key": run_key,
        "now_ms": now + 30,
        "request_id": "cancel-1",
        "reason": "operator_stop",
    });
    let cancelled = harness.command("automation.run.cancel", cancel_req.clone());
    assert_eq!(cancelled["run"]["version"], 4);
    assert_eq!(cancelled["run"]["value"]["cancelReason"], "operator_stop");
    assert_eq!(harness.query("worker_job.get", json!({"task_id": run_job_id, "user_id": owner}))["cancelSequence"], 1);
    let cancelled_replay = harness.command("automation.run.cancel", cancel_req);
    assert_eq!(cancelled_replay["run"]["version"], 4);

    harness.close();
}

#[test]
fn turn_create_pair_chains_parent_turn_id_to_lane_tail_when_omitted_and_enforces_guards() {
    let harness = Harness::new();
    let now = Harness::now_ms();

    let r1_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-sql-chain-lineage",
            "user_id": 11,
            "command_id": "cmd-sql-r1",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "round 1 user"},
            "conversation_defaults": {"allowCreate": true, "title": "SQL Chain"},
            "now": now,
        }),
    );
    let r1 = commit_value(&r1_raw);
    let r1_input_id = r1["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    let r1_output_id = r1["turn"]["turnId"].as_str().unwrap().to_owned();
    let r1_attempt_id = r1["attempt"]["attemptId"].as_str().unwrap().to_owned();
    assert_eq!(r1["submittedTurn"]["ordinal"], 0);
    assert_eq!(r1["submittedTurn"]["parentTurnId"], Value::Null);
    assert_eq!(r1["turn"]["ordinal"], 1);
    assert_eq!(r1["turn"]["parentTurnId"], json!(r1_input_id));

    harness.command("turn.attempt.bind", json!({"attempt_id": r1_attempt_id, "task_id": "task-sql-r1", "user_id": 11}));
    harness
        .command("turn.attempt.start", json!({"attempt_id": r1_attempt_id, "task_id": "task-sql-r1", "user_id": 11}));
    harness.command(
        "turn.event.record",
        json!({
            "attempt_id": r1_attempt_id,
            "user_id": 11,
            "task_id": "task-sql-r1",
            "terminal": true,
            "status": "completed",
            "content": "round 1 answer",
            "projection": {"content": "round 1 answer"},
            "settlement": {"outcome": "completed", "cause": "ingested", "resumeOptions": []},
            "event_type": "done",
            "event_payload": {},
            "now": now + 10,
        }),
    );

    // Omitted parent_turn_id with require_parent_is_lane_tail=true on a non-empty lane must still reject.
    let guard_err = harness.command_err(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-sql-chain-lineage",
            "user_id": 11,
            "command_id": "cmd-sql-guard-miss",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "guarded"},
            "require_parent_is_lane_tail": true,
            "now": now + 15,
        }),
    );
    assert_eq!(guard_err.code, "turn_lane_advanced");

    // Round 2 omits parent_turn_id and must automatically chain onto Round 1's output tail.
    let r2_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-sql-chain-lineage",
            "user_id": 11,
            "command_id": "cmd-sql-r2",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "round 2 user"},
            "now": now + 20,
        }),
    );
    let r2 = commit_value(&r2_raw);
    let r2_input_id = r2["submittedTurn"]["turnId"].as_str().unwrap().to_owned();
    assert_eq!(r2["submittedTurn"]["ordinal"], 2);
    assert_eq!(
        r2["submittedTurn"]["parentTurnId"],
        json!(r1_output_id),
        "SQL authority must chain omitted parent_turn_id to lane tail on turn.create_pair"
    );
    assert_eq!(r2["turn"]["ordinal"], 3);
    assert_eq!(r2["turn"]["parentTurnId"], json!(r2_input_id));

    // Explicit parent_turn_id on a new branch lane must stay pinned to the requested anchor.
    let b1_raw = harness.command(
        "turn.create_pair",
        json!({
            "conversation_id": "conv-sql-chain-lineage",
            "user_id": 11,
            "lane_id": "branch-1",
            "parent_turn_id": r1_output_id,
            "command_id": "cmd-sql-b1",
            "dispatch_mode": "conversation_executor",
            "input_projection": {"content": "branch question"},
            "now": now + 30,
        }),
    );
    let b1 = commit_value(&b1_raw);
    assert_eq!(b1["submittedTurn"]["parentTurnId"], json!(r1_output_id));

    harness.close();
}

#[test]
fn turn_compact_and_turn_delete_atomically_reset_context_ledger_frame_zero() {
    let harness = Harness::new();
    let now = Harness::now_ms();
    let conv_id = "conv-ledger-reset-parity";

    harness.command(
        "conversation.create",
        json!({"conv_id": conv_id, "user_id": 11, "title": "Ledger Reset", "created_at": now, "settings": {}}),
    );
    for (id, actor, content) in [
        ("t-1", "human", "first prompt"),
        ("t-2", "assistant", "first reply"),
        ("t-3", "human", "second prompt"),
        ("t-4", "assistant", "second reply"),
    ] {
        harness.command(
            "turn.append_settled",
            json!({
                "conversation_id": conv_id,
                "user_id": 11,
                "turn_id": id,
                "actor": actor,
                "command_id": format!("cmd-ledger-reset-{id}"),
                "status": "completed",
                "projection": {"content": content},
                "now": now,
            }),
        );
    }

    let seed_ledger = |tag: &str| {
        harness.command(
            "turn.ledger.append_group",
            json!({
                "owner_user_id": 11,
                "conversation_id": conv_id,
                "frame_id": 0,
                "created_at_ms": now,
                "spans": [
                    {"role": "user", "content_text": format!("seeded-before-{tag}")},
                ],
                "b_hist_tokens": 20_000,
            }),
        );
        let view = harness.query(
            "turn.ledger.compile_view",
            json!({
                "owner_user_id": 11,
                "conversation_id": conv_id,
                "frame_id": 0,
                "system_prompt": "Sys.",
            }),
        );
        assert!(view["messages"].as_array().unwrap().len() >= 2, "ledger should hold seeded span before {tag}: {view}");
    };

    // 1. `turn.compact` must atomically reset context ledger frame 0.
    seed_ledger("compact");
    let rev = harness.query("turn.list", json!({"conversation_id": conv_id, "user_id": 11})).as_array().unwrap().len();
    assert_eq!(rev, 4);
    let compact_raw = harness.command(
        "turn.compact",
        json!({
            "conversation_id": conv_id,
            "user_id": 11,
            "expected_conversation_revision": 4,
            "summary_turn_id": "t-sum-1",
            "summary_projection": {"content": "compacted summary", "compaction": {"blockId": "compaction", "trigger": "auto"}},
            "delete_turn_ids": ["t-1", "t-2"],
            "insert_before_turn_id": "t-3",
        }),
    );
    assert_eq!(commit_value(&compact_raw)["applied"], true);
    let after_compact = harness.query(
        "turn.ledger.compile_view",
        json!({
            "owner_user_id": 11,
            "conversation_id": conv_id,
            "frame_id": 0,
            "system_prompt": "Sys.",
        }),
    );
    assert_eq!(
        after_compact["messages"].as_array().unwrap().len(),
        1,
        "turn.compact must reset context ledger frame 0 to system prompt only: {after_compact}"
    );

    // 2. `turn.delete` must atomically reset context ledger frame 0.
    seed_ledger("delete");
    let del_raw =
        harness.command("turn.delete", json!({"conversation_id": conv_id, "user_id": 11, "turn_ids": ["t-4"]}));
    assert_eq!(commit_value(&del_raw)["deletedTurnIds"], json!(["t-4"]));
    let after_delete = harness.query(
        "turn.ledger.compile_view",
        json!({
            "owner_user_id": 11,
            "conversation_id": conv_id,
            "frame_id": 0,
            "system_prompt": "Sys.",
        }),
    );
    assert_eq!(
        after_delete["messages"].as_array().unwrap().len(),
        1,
        "turn.delete must reset context ledger frame 0 to system prompt only: {after_delete}"
    );

    harness.close();
}
