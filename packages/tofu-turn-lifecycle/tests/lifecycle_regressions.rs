//! Regression tests for W2D `tofu-turn-lifecycle` fixes.

use std::cell::RefCell;
use std::collections::HashMap;

use serde_json::{json, Value};
use tofu_turn_lifecycle::commitments::due_ms;
use tofu_turn_lifecycle::continuation;
use tofu_turn_lifecycle::progress::{
    board_from_plan, check_board_patch_conflict, generic_action, STATUS_CLEARED_FIELDS,
};
use tofu_turn_lifecycle::project_mailbox_write::{append, MailboxStore};
use tofu_turn_lifecycle::review_loops::{
    reviewer_label, select_reviewers_for_rework_round, validate_spec,
};
use tofu_turn_lifecycle::structured_projection::enrich_turn_projection;
use tofu_turn_lifecycle::supervision::extract_turn_error;

#[test]
fn generic_action_is_deduplicated_with_correct_empty_and_cjk_polarity() {
    for fn_impl in [generic_action, continuation::generic_action] {
        assert!(fn_impl(""), "empty string must be generic");
        assert!(fn_impl("   \t\n "), "whitespace must be generic");
        assert!(fn_impl("..."), "punctuation-only must be generic");
        assert!(fn_impl("wait and monitor more"));
        assert!(!fn_impl("运行 cargo test 并检查结果"));
        assert!(!fn_impl("修复登录接口"));
        assert!(!fn_impl("run cargo test -p tofu-project"));
    }
}

#[test]
fn review_loops_stamps_stable_labels_and_rejects_duplicate_custom_focus() {
    let dup = validate_spec(&json!({
        "reviewers": [
            {"role": "custom", "focus": "security audit"},
            {"role": "custom", "focus": "  security audit  "}
        ]
    }));
    assert!(dup.is_err(), "duplicate (custom, focus) must be rejected");

    let spec = validate_spec(&json!({
        "subject": "Audit API",
        "reviewers": [
            {"role": "correctness", "scopePaths": ["src/a.rs"]},
            {"role": "custom", "focus": "memory safety", "scopePaths": ["src/b.rs"]},
            {"role": "custom", "focus": "wire protocol", "scopePaths": ["src/c.rs"]}
        ]
    }))
    .unwrap();
    let reviewers = spec["reviewers"].as_array().unwrap();
    assert_eq!(reviewers[0]["label"], "correctness");
    assert_eq!(reviewers[1]["label"], "custom2");
    assert_eq!(reviewers[2]["label"], "custom3");

    // Rework only touched `src/c.rs`: passing `correctness` and `custom2` skip,
    // and `custom3` keeps its stable label even at index 0 of the selected slice!
    let prior_round = json!({
        "reviewers": [
            {"label": "correctness", "verdict": "pass"},
            {"label": "custom2", "verdict": "pass"},
            {"label": "custom3", "verdict": "fail"}
        ]
    });
    let selected = select_reviewers_for_rework_round(
        reviewers,
        Some(&prior_round),
        Some(&["src/c.rs".to_owned()]),
    );
    assert_eq!(selected.len(), 1);
    assert_eq!(reviewer_label(&selected[0], 0), "custom3");
}

#[test]
fn extract_turn_error_prefers_settlement_error_and_settlement_cause() {
    let with_settlement_error = json!({
        "status": "failed",
        "error": {"code": "legacy_err", "detail": "stale"},
        "settlement": {
            "error": {"code": "provider_403", "detail": "forbidden", "retryable": false},
            "cause": "provider_error"
        }
    });
    assert_eq!(
        extract_turn_error(&with_settlement_error),
        Some(json!({"code": "provider_403", "detail": "forbidden", "retryable": false}))
    );

    let with_settlement_cause_only = json!({
        "status": "failed",
        "settlement": {
            "cause": "worker_lease_lost"
        }
    });
    assert_eq!(
        extract_turn_error(&with_settlement_cause_only),
        Some(json!({"code": "turn_failed", "detail": "worker_lease_lost"}))
    );
}

#[test]
fn progress_status_cleared_fields_prune_conflicts_and_board_from_plan_evidence() {
    assert!(STATUS_CLEARED_FIELDS.contains(&"evidence"));

    // Concurrent evidence update conflicts when a status change would clear evidence.
    let before = json!({
        "tasks": [{"title": "T1", "status": "completed", "evidence": "passed-1"}]
    });
    let current = json!({
        "tasks": [{"title": "T1", "status": "completed", "evidence": "passed-2"}]
    });
    let status_patch = json!({
        "changes": [{"title": "T1", "status": "in_progress"}]
    });
    assert!(check_board_patch_conflict(&before, &current, &status_patch).is_err());

    // Explicit `evidence: null` succeeds when current already cleared evidence.
    let cleared = json!({"tasks": [{"title": "T1", "status": "completed"}]});
    assert!(check_board_patch_conflict(
        &before,
        &cleared,
        &json!({"changes": [{"title": "T1", "evidence": null}]})
    )
    .is_ok());

    // Concurrent change to a terminal row conflicts with `prune_terminal: true`.
    let before_prune = json!({
        "tasks": [
            {"title": "Open", "status": "in_progress"},
            {"title": "Done", "status": "completed", "evidence": "ok"}
        ]
    });
    let current_prune = json!({
        "tasks": [
            {"title": "Open", "status": "in_progress"},
            {"title": "Done", "status": "completed", "evidence": "ok"},
            {"title": "NewDone", "status": "completed", "evidence": "ok2"}
        ]
    });
    assert!(check_board_patch_conflict(
        &before_prune,
        &current_prune,
        &json!({"prune_terminal": true})
    )
    .is_err());

    // Concurrent change to an open active_dispatch conflicts with `prune_orphaned_dispatches`.
    let before_orphan = json!({
        "tasks": [{"title": "W1", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "a1"}}]
    });
    let current_orphan = json!({
        "tasks": [{"title": "W1", "status": "pending", "blocker": {"kind": "active_dispatch", "assignmentId": "a2"}}]
    });
    assert!(check_board_patch_conflict(
        &before_orphan,
        &current_orphan,
        &json!({"prune_orphaned_dispatches": true})
    )
    .is_err());

    // Concurrent change to an open terminal limit conflicts with `prune_limits`.
    let before_lim = json!({
        "tasks": [{"title": "L1", "status": "pending", "blocker": {"kind": "needs_external_resource", "unavailable": true, "limit": "no gpu"}}]
    });
    let current_lim = json!({
        "tasks": [{"title": "L1", "status": "pending", "blocker": {"kind": "needs_external_resource", "unavailable": true, "limit": "no token"}}]
    });
    assert!(
        check_board_patch_conflict(&before_lim, &current_lim, &json!({"prune_limits": true}))
            .is_err()
    );

    // `board_from_plan` enforces completion evidence when transitioning open -> completed.
    let prev_open =
        json!({"summary": "Goal", "tasks": [{"title": "Build", "status": "in_progress"}]});
    let no_evidence = board_from_plan(
        &prev_open,
        &[json!({"content": "Build", "status": "completed"})],
        "done",
    );
    assert!(
        no_evidence.is_err(),
        "board_from_plan must not bypass completion evidence validation"
    );
}

struct MockMailbox {
    rows: RefCell<HashMap<String, Value>>,
    ticket_seq: RefCell<u64>,
    fail_void_once: RefCell<bool>,
    corrupt_locator_version: bool,
    force_cas_race_once: RefCell<bool>,
}

#[derive(Debug)]
struct MockErr {
    code: String,
    retryable: bool,
}

impl MailboxStore for MockMailbox {
    type Error = MockErr;

    fn get(&self, _ns: &str, key: &str) -> Result<Value, Self::Error> {
        if self.corrupt_locator_version && key.contains(":message:") {
            return Ok(json!({"version": "corrupt", "value": {"ticket": 1}}));
        }
        Ok(self.rows.borrow().get(key).cloned().unwrap_or(Value::Null))
    }

    fn put(
        &self,
        _ns: &str,
        key: &str,
        value: &Value,
        expected: Option<u64>,
        _command: Option<&str>,
    ) -> Result<Option<Value>, Self::Error> {
        if key.ends_with(":tickets") {
            let mut seq = self.ticket_seq.borrow_mut();
            *seq += 1;
            let row = json!({"version": *seq, "value": value});
            return Ok(Some(row));
        }
        if key.contains(":arrival:") && value == &json!({"void": true}) {
            let mut fail = self.fail_void_once.borrow_mut();
            if *fail {
                *fail = false;
                return Err(MockErr {
                    code: "transient".into(),
                    retryable: true,
                });
            }
        }
        if key.contains(":message:") && expected == Some(0) {
            let mut race = self.force_cas_race_once.borrow_mut();
            if *race {
                *race = false;
                // Simulate winner inserting a different ticket concurrently.
                self.rows.borrow_mut().insert(
                    key.to_owned(),
                    json!({"version": 1, "value": {"ticket": 99}}),
                );
                self.rows.borrow_mut().insert(
                    "mb:arrival:99".to_owned(),
                    json!({"version": 1, "value": {"id": "m1", "body": "hello"}}),
                );
                return Ok(None);
            }
        }
        let mut rows = self.rows.borrow_mut();
        let next_ver = rows
            .get(key)
            .and_then(|r| r["version"].as_u64())
            .unwrap_or(0)
            + 1;
        let row = json!({"version": next_ver, "value": value});
        rows.insert(key.to_owned(), row.clone());
        Ok(Some(row))
    }

    fn retryable(error: &Self::Error) -> bool {
        error.retryable
    }

    fn error(&self, code: &str, _detail: &str) -> Self::Error {
        MockErr {
            code: code.to_owned(),
            retryable: false,
        }
    }
}

#[test]
fn mailbox_append_fails_closed_on_corrupt_locator_version_and_retries_void_fill() {
    let prepared = json!({
        "message_id": "m1",
        "body": "hello",
        "message": {"id": "m1", "body": "hello"}
    });
    let corrupt_store = MockMailbox {
        rows: RefCell::new(HashMap::new()),
        ticket_seq: RefCell::new(0),
        fail_void_once: RefCell::new(false),
        corrupt_locator_version: true,
        force_cas_race_once: RefCell::new(false),
    };
    let err = append(&corrupt_store, "mb", &json!({}), &prepared).unwrap_err();
    assert_eq!(err.code, "database_integrity");

    let retry_void_store = MockMailbox {
        rows: RefCell::new(HashMap::new()),
        ticket_seq: RefCell::new(0),
        fail_void_once: RefCell::new(true),
        corrupt_locator_version: false,
        force_cas_race_once: RefCell::new(true),
    };
    let receipt = append(&retry_void_store, "mb", &json!({}), &prepared).unwrap();
    assert_eq!(receipt["id"], "m1");
    // Lost ticket 1 must have been voided after retrying the transient failure.
    assert_eq!(
        retry_void_store.rows.borrow().get("mb:arrival:1").unwrap()["value"],
        json!({"void": true})
    );
}

#[test]
fn commitments_due_ms_evaluates_naive_timestamps_in_utc() {
    assert_eq!(
        due_ms(&json!("2026-12-01T10:15:00")).unwrap(),
        due_ms(&json!("2026-12-01T10:15:00Z")).unwrap()
    );
    assert_eq!(
        due_ms(&json!("2026-12-01")).unwrap(),
        due_ms(&json!("2026-12-01T00:00:00Z")).unwrap()
    );
}

#[test]
fn structured_projection_covers_multi_edit_apply_patch_and_partial_control_outcome() {
    let mut turn = json!({
        "actor": "assistant",
        "conversationId": "coordinator-1",
        "projection": {
            "content": "Workers are running. No action needed right now.",
            "controlOutcome": {
                "silent": false,
                "endTurnReason": "waiting"
            },
            "translation": {
                "skippedReason": "coordinator_idle_wait"
            },
            "toolRounds": [
                {
                    "toolName": "multi_edit",
                    "toolContent": "[1] FAIL path=src/a.rs op=replace kind=match-not-found: target not found"
                },
                {
                    "toolName": "apply_patch",
                    "toolContent": "[1] FAIL path=src/b.rs op=patch kind=invalid-edit: bad hunk"
                }
            ]
        }
    });
    enrich_turn_projection(&mut turn);
    assert_eq!(
        turn["projection"]["controlOutcome"]["idleWait"],
        json!(true)
    );
    assert_eq!(
        turn["projection"]["controlOutcome"]["endTurnReason"],
        json!("waiting")
    );
    assert!(turn["projection"]["toolRounds"][0]["editOutcomes"].is_array());
    assert!(turn["projection"]["toolRounds"][1]["editOutcomes"].is_array());
}
