use super::*;
use crate::engine::serve::bootstrap_turn::mock_storage_tests::{MockReply, MockStorage};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn sample_claim() -> WorkerClaim {
    WorkerClaim {
        worker_id: "serve-test-worker".into(),
        fencing_token: 4,
    }
}

fn sample_job(attempt_id: &str) -> Value {
    json!({
        "taskId": format!("conversation-attempt:{attempt_id}"),
        "taskKind": CONVERSATION_JOB_KIND,
        "status": "running",
        "claimOwner": "serve-test-worker",
        "fencingToken": 4,
        "replayCursor": 0,
        "cancelSequence": 0,
        "wakeSequence": 0,
        "payload": {
            "contract": CONVERSATION_JOB_CONTRACT,
            "conversationId": "conv-1",
            "turnId": "turn-1",
            "attemptId": attempt_id,
        }
    })
}

fn sample_identity(attempt_id: &str) -> StorageIdentity {
    StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        attempt_id: attempt_id.into(),
        task_id: format!("conversation-attempt:{attempt_id}"),
    }
}

#[test]
fn settle_attempt_refusal_uses_authoritative_next_sequence_and_routes_pending_turn() {
    // 1. Running Turn with 2 existing events must record sequence == 3 (never 1).
    let seen_seq = Arc::new(Mutex::new(Option::<i64>::None));
    let seen_seq_w = Arc::clone(&seen_seq);
    let mock = MockStorage::start("refusal-authoritative-seq", move |req, _| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-seq",
                "status": "running",
                "projectionRevision": 5,
                "projection": {"content": "partial"},
            })),
            "event.list" => MockReply::Ok(json!([
                {"sequence": 1, "event": {"type": "round_start", "roundNum": 1}},
                {"sequence": 2, "event": {"type": "delta", "delta": "hi"}},
            ])),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "turn.event.record" => {
                *seen_seq_w.lock().unwrap() = req.payload["task_event"]["sequence"].as_i64();
                MockReply::Ok(json!({"applied": true}))
            }
            "worker_job.complete" => {
                MockReply::Ok(json!({"ok": true, "job": {"status": "failed"}}))
            }
            "turn.attempt.get" => MockReply::Ok(json!({"attemptId": "att-seq", "config": {}})),
            "queue.list" | "queue.dequeue" => MockReply::Ok(json!([])),
            other => panic!("unexpected op: {other}"),
        }
    });
    let job = sample_job("att-seq");
    let res = settle_attempt_refusal(
        mock.ctx(),
        Some(&job),
        &sample_identity("att-seq"),
        &sample_claim(),
        "error",
        "execution_thread_panicked",
        "boom",
        "execution_thread_panicked",
        true,
    );
    assert_eq!(res.settlement, JobSettlement::Completed);
    assert!(res.settled_terminally);
    assert_eq!(*seen_seq.lock().unwrap(), Some(3));

    // 2. Pending Turn routes cleanly to `settle_pending_interruption_for_job`
    //    instead of failing `worker_job` while leaving Turn pending.
    let retired_pending = Arc::new(Mutex::new(false));
    let retired_pending_w = Arc::clone(&retired_pending);
    let pending_mock = MockStorage::start("refusal-pending-turn", move |req, _| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-pend",
                "status": "pending",
                "projectionRevision": 1,
                "projection": {},
            })),
            "turn.event.record" => {
                assert_eq!(req.payload["status"], "interrupted");
                *retired_pending_w.lock().unwrap() = true;
                MockReply::Ok(json!({"applied": true}))
            }
            "worker_job.complete" => {
                assert_eq!(req.payload["terminal_status"], "cancelled");
                MockReply::Ok(json!({"ok": true, "job": {"status": "cancelled"}}))
            }
            "turn.attempt.get" => MockReply::Ok(json!({"attemptId": "att-pend", "config": {}})),
            "queue.list" | "queue.dequeue" => MockReply::Ok(json!([])),
            other => panic!("unexpected op for pending turn refusal: {other}"),
        }
    });
    let pending_job = sample_job("att-pend");
    let res = settle_attempt_refusal(
        pending_mock.ctx(),
        Some(&pending_job),
        &sample_identity("att-pend"),
        &sample_claim(),
        "error",
        "provider_config_invalid",
        "bad cfg",
        "provider_config_invalid",
        true,
    );
    assert_eq!(res.settlement, JobSettlement::Completed);
    assert!(*retired_pending.lock().unwrap());
}

#[test]
fn refusal_fallback_and_transient_read_or_start_attempt_errors_defer_while_turn_live() {
    // 1. settle_attempt_refusal conflict while Turn is still running -> MUST defer, NEVER fail job.
    let saw_defer = Arc::new(Mutex::new(false));
    let saw_defer_w = Arc::clone(&saw_defer);
    let mock = MockStorage::start("refusal-conflict-defers", move |req, _| {
        match req.operation.as_str() {
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "currentAttemptId": "att-live",
                "status": "running",
                "projectionRevision": 2,
                "projection": {},
            })),
            "event.list" => MockReply::Ok(json!([])),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "turn.event.record" => MockReply::Err("database_conflict", "stale revision"),
            "worker_job.defer" => {
                *saw_defer_w.lock().unwrap() = true;
                MockReply::Ok(json!({"ok": true}))
            }
            "worker_job.complete" => {
                panic!("must NEVER mark worker_job failed while Turn is still running")
            }
            other => panic!("unexpected op: {other}"),
        }
    });
    let job = sample_job("att-live");
    let res = settle_attempt_refusal(
        mock.ctx(),
        Some(&job),
        &sample_identity("att-live"),
        &sample_claim(),
        "error",
        "internal",
        "conflict",
        "internal",
        true,
    );
    assert_eq!(res.settlement, JobSettlement::Deferred);
    assert!(!res.settled_terminally);
    assert!(*saw_defer.lock().unwrap());

    // 2. Transient `read_attempt` Err -> MUST defer, NEVER fail worker_job.
    let read_deferred = Arc::new(Mutex::new(false));
    let read_deferred_w = Arc::clone(&read_deferred);
    let read_mock = MockStorage::start("read-attempt-transient-defers", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Err("database_unavailable", "storage restarting"),
            "worker_job.defer" => {
                *read_deferred_w.lock().unwrap() = true;
                MockReply::Ok(json!({"ok": true}))
            }
            "worker_job.complete" => {
                panic!("must NEVER fail worker_job on transient read_attempt error")
            }
            other => panic!("unexpected op: {other}"),
        }
    });
    let settlement = execute_claimed_job_settled(read_mock.ctx(), sample_job("att-read-err"));
    assert_eq!(settlement, JobSettlement::Deferred);
    assert!(*read_deferred.lock().unwrap());

    // 3. `start_attempt` Err while Attempt is still pending -> MUST defer, NEVER fail worker_job.
    let start_deferred = Arc::new(Mutex::new(false));
    let start_deferred_w = Arc::clone(&start_deferred);
    let start_mock = MockStorage::start("start-attempt-err-defers", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-start-err",
                "status": "pending",
                "config": {"model": "gpt-4.1"},
            })),
            "turn.attempt.start" => MockReply::Err("database_timeout", "storage timeout"),
            "worker_job.claim_state" => MockReply::Ok(json!({"ok": true})),
            "worker_job.defer" => {
                *start_deferred_w.lock().unwrap() = true;
                MockReply::Ok(json!({"ok": true}))
            }
            "worker_job.complete" => {
                panic!("must NEVER fail worker_job while pending Attempt failed start_attempt")
            }
            other => panic!("unexpected op: {other}"),
        }
    });
    let settlement = execute_claimed_job_settled(start_mock.ctx(), sample_job("att-start-err"));
    assert_eq!(settlement, JobSettlement::Deferred);
    assert!(*start_deferred.lock().unwrap());
}

#[test]
fn refused_by_planned_restart_defers_job_without_failing_attempt() {
    let saw_defer = Arc::new(Mutex::new(false));
    let saw_defer_w = Arc::clone(&saw_defer);
    let mock = MockStorage::start("quiesce-defers-claimed-turn", move |req, _| {
        match req.operation.as_str() {
            "turn.attempt.get" => MockReply::Ok(json!({
                "attemptId": "att-quiesce",
                "status": "pending",
                "operation": "generate",
                "config": {"model": "gpt-4.1"},
            })),
            "turn.attempt.start" => MockReply::Ok(json!({
                "attemptId": "att-quiesce",
                "status": "running",
                "startedAt": 1_700_000_000_000u64,
            })),
            "turn.get" => MockReply::Ok(json!({
                "turnId": "turn-1",
                "laneId": "main",
                "currentAttemptId": "att-quiesce",
                "status": "running",
                "projectionRevision": 1,
                "projection": {},
            })),
            "worker_job.defer" => {
                *saw_defer_w.lock().unwrap() = true;
                MockReply::Ok(json!({"ok": true}))
            }
            "turn.event.record" | "worker_job.complete" => {
                panic!(
                    "REFUSED_BY_PLANNED_RESTART must defer without failing the Attempt or closing the job (got {})",
                    req.operation
                )
            }
            other => panic!("unexpected op during planned-restart deferral: {other}"),
        }
    });
    mock.ctx().registry.begin_quiesce();
    let settlement = execute_claimed_job_settled(mock.ctx(), sample_job("att-quiesce"));
    assert_eq!(settlement, JobSettlement::Deferred);
    assert!(*saw_defer.lock().unwrap());
    assert!(mock.ctx().registry.is_deferred_attempt("att-quiesce"));
}

#[test]
fn list_active_conversation_job_ids_queries_both_kinds_contract_fields_only_and_fails_closed() {
    let seen_kinds = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_kinds_w = Arc::clone(&seen_kinds);
    let mock = MockStorage::start("active-jobs-contract", move |req, _| {
        assert_eq!(req.operation, "worker_job.active.list");
        *seen_kinds_w.lock().unwrap() = req.payload["task_kinds"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        MockReply::Ok(json!([
            {"conversationId": "conv-contract", "taskKind": CONVERSATION_JOB_KIND},
            {"convId": "legacy-ignored", "payload": {"conversationId": "nested-ignored"}},
        ]))
    });
    let ids = list_active_conversation_job_ids(&mock.ctx().client, 7).unwrap();
    assert_eq!(
        *seen_kinds.lock().unwrap(),
        vec![
            CONVERSATION_JOB_KIND.to_owned(),
            PLANNER_JOB_KIND.to_owned()
        ]
    );
    assert!(ids.contains("conv-contract"));
    assert!(!ids.contains("legacy-ignored"));
    assert!(!ids.contains("nested-ignored"));

    // Fail closed on query error.
    let err_mock = MockStorage::start("active-jobs-fail-closed", move |_req, _| {
        MockReply::Err("database_unavailable", "down")
    });
    assert!(list_active_conversation_job_ids(&err_mock.ctx().client, 7).is_err());
}
