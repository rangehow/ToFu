//! Pure-Rust `durable_worker` domain module.
//!
//! Owns runtime policy validation, active task projection verification,
//! claim parsing & principal canonicality validation, execution context
//! state transitions & authority gates, storage command ID / payload builders,
//! synchronous runner execution state-machine decisions, and demand service
//! scheduling, reaping, and lifecycle transitions.

mod context;
mod contracts;
mod runner;
mod service;
mod store;

use serde_json::Value;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::rpc::RpcState;

pub const OP_NAMES: &[&str] = &[
    // contracts & policy & activity
    "dw_load_runtime_policy",
    "dw_validate_runtime_policy",
    "dw_validate_activity_rows",
    "dw_validate_kind_safety",
    "dw_kind_safety_blockers",
    "dw_validate_job_outcome",
    "dw_validate_job_suspension",
    "dw_validate_kind_registration",
    "dw_parse_job_claim",
    "dw_is_process_bound_worker",
    // execution context
    "dw_context_advance_cursor",
    "dw_context_observe_state",
    "dw_context_observe_heartbeat",
    "dw_context_gate",
    // storage store requests & parsing
    "dw_storage_command_id",
    "dw_build_store_request",
    "dw_parse_claim_horizon",
    // synchronous runner state machine
    "dw_validate_runner_config",
    "dw_resolve_claimable_kinds",
    "dw_check_claimed_kind",
    "dw_build_failed_outcome",
    "dw_default_cancel_outcome",
    "dw_eval_defer_result",
    "dw_eval_terminal_result",
    "dw_eval_pre_execution_step",
    "dw_eval_post_execution_step",
    "dw_eval_final_release_plan",
    // demand service & runtime
    "dw_validate_service_config",
    "dw_service_next_probe",
    "dw_service_reap_outcomes",
    "dw_service_coordinator_step",
    "dw_service_lifecycle_transition",
    "dw_runtime_ensure_plan",
];

pub fn dispatch(_state: &mut RpcState, op: &str, payload: &Value) -> CoreUtilsResult<Value> {
    match op {
        "dw_load_runtime_policy" => contracts::op_load_runtime_policy(payload),
        "dw_validate_runtime_policy" => contracts::op_validate_runtime_policy(payload),
        "dw_validate_activity_rows" => contracts::op_validate_activity_rows(payload),
        "dw_validate_kind_safety" => contracts::op_validate_kind_safety(payload),
        "dw_kind_safety_blockers" => contracts::op_kind_safety_blockers(payload),
        "dw_validate_job_outcome" => contracts::op_validate_job_outcome(payload),
        "dw_validate_job_suspension" => contracts::op_validate_job_suspension(payload),
        "dw_validate_kind_registration" => contracts::op_validate_kind_registration(payload),
        "dw_parse_job_claim" => contracts::op_parse_job_claim(payload),
        "dw_is_process_bound_worker" => contracts::op_is_process_bound_worker(payload),
        "dw_context_advance_cursor" => context::op_context_advance_cursor(payload),
        "dw_context_observe_state" => context::op_context_observe_state(payload),
        "dw_context_observe_heartbeat" => context::op_context_observe_heartbeat(payload),
        "dw_context_gate" => context::op_context_gate(payload),
        "dw_storage_command_id" => store::op_storage_command_id(payload),
        "dw_build_store_request" => store::op_build_store_request(payload),
        "dw_parse_claim_horizon" => store::op_parse_claim_horizon(payload),
        "dw_validate_runner_config" => runner::op_validate_runner_config(payload),
        "dw_resolve_claimable_kinds" => runner::op_resolve_claimable_kinds(payload),
        "dw_check_claimed_kind" => runner::op_check_claimed_kind(payload),
        "dw_build_failed_outcome" => runner::op_build_failed_outcome(payload),
        "dw_default_cancel_outcome" => runner::op_default_cancel_outcome(payload),
        "dw_eval_defer_result" => runner::op_eval_defer_result(payload),
        "dw_eval_terminal_result" => runner::op_eval_terminal_result(payload),
        "dw_eval_pre_execution_step" => runner::op_eval_pre_execution_step(payload),
        "dw_eval_post_execution_step" => runner::op_eval_post_execution_step(payload),
        "dw_eval_final_release_plan" => runner::op_eval_final_release_plan(payload),
        "dw_validate_service_config" => service::op_validate_service_config(payload),
        "dw_service_next_probe" => service::op_service_next_probe(payload),
        "dw_service_reap_outcomes" => service::op_service_reap_outcomes(payload),
        "dw_service_coordinator_step" => service::op_service_coordinator_step(payload),
        "dw_service_lifecycle_transition" => service::op_service_lifecycle_transition(payload),
        "dw_runtime_ensure_plan" => service::op_runtime_ensure_plan(payload),
        _ => Err(CoreUtilsError::value_error(format!(
            "unknown durable_worker op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(op: &str, payload: Value) -> CoreUtilsResult<Value> {
        let mut state = RpcState::new();
        dispatch(&mut state, op, &payload)
    }

    fn valid_claim_doc() -> Value {
        json!({
            "taskId": "runner-job",
            "userId": 81,
            "tenantId": "tenant-runner",
            "taskKind": "conversation-attempt",
            "payload": {
                "contract": "tofu.conversation-attempt-job/v1",
                "attemptId": "runner-attempt",
                "principal": {
                    "kind": "user",
                    "subject_id": "runner-owner",
                    "owner_user_id": 81,
                    "tenant_id": "tenant-runner",
                    "scopes": ["conversation.execute"],
                },
            },
            "status": "running",
            "claimOwner": "replica-a/worker-1",
            "fencingToken": 7,
            "leaseDeadlineMs": 61_000,
            "replayCursor": 3,
            "cancelSequence": 0,
            "cancelReason": "",
        })
    }

    #[test]
    fn all_op_names_prefixed_and_unknown_rejected() {
        for &op in OP_NAMES {
            assert!(op.starts_with("dw_"), "op must start with dw_: {op}");
        }
        let err = call("dw_does_not_exist", json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn runtime_policy_validation() {
        let good = json!({
            "contract": "tofu.durable-worker-runtime/v1",
            "workerLeaseMilliseconds": 60_000,
            "heartbeatIntervalMilliseconds": 20_000,
            "failureBackoffMilliseconds": 1_000,
            "actionWaitMilliseconds": 1_000,
            "horizonReanchorMilliseconds": 60_000,
            "claimWakeOperations": ["worker_job.enqueue", "worker_job.defer"],
        });
        assert!(call("dw_validate_runtime_policy", json!({"policy": good})).is_ok());

        let bad_heartbeat = json!({
            "contract": "tofu.durable-worker-runtime/v1",
            "workerLeaseMilliseconds": 10_000,
            "heartbeatIntervalMilliseconds": 10_000,
            "failureBackoffMilliseconds": 1_000,
            "actionWaitMilliseconds": 1_000,
            "horizonReanchorMilliseconds": 60_000,
            "claimWakeOperations": ["worker_job.enqueue"],
        });
        let err = call(
            "dw_validate_runtime_policy",
            json!({"policy": bad_heartbeat}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("heartbeat must precede lease"));

        let dup_ops = json!({
            "contract": "tofu.durable-worker-runtime/v1",
            "workerLeaseMilliseconds": 60_000,
            "heartbeatIntervalMilliseconds": 20_000,
            "failureBackoffMilliseconds": 1_000,
            "actionWaitMilliseconds": 1_000,
            "horizonReanchorMilliseconds": 60_000,
            "claimWakeOperations": ["a", "a"],
        });
        assert!(call("dw_validate_runtime_policy", json!({"policy": dup_ops})).is_err());
    }

    #[test]
    fn activity_rows_validation() {
        let row = json!({
            "taskId": "durable",
            "userId": 7,
            "taskKind": "conversation-attempt",
            "conversationId": "conv-1",
            "status": "running",
            "createdAtMs": 1000,
        });
        let ok = call(
            "dw_validate_activity_rows",
            json!({"rows": [row], "owner": 7, "kind": "conversation-attempt"}),
        )
        .unwrap();
        assert_eq!(ok.as_array().unwrap().len(), 1);

        // Foreign owner rejected with StorageError protocol code
        let foreign = json!({
            "taskId": "durable",
            "userId": 8,
            "taskKind": "conversation-attempt",
            "conversationId": "conv-1",
            "status": "running",
            "createdAtMs": 1000,
        });
        let err = call(
            "dw_validate_activity_rows",
            json!({"rows": [foreign], "owner": 7, "kind": "conversation-attempt"}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "DurableWorkerStorageProtocolError");
        assert_eq!(err.code.as_deref(), Some("database_protocol_error"));
    }

    #[test]
    fn safety_outcome_suspension_and_claim_parsing() {
        let err = call(
            "dw_validate_kind_safety",
            json!({
                "durable_event_replay": "yes",
                "terminal_accounting_settlement": true,
                "cooperative_cancellation": true,
                "externally_visible_side_effect_fencing": true,
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "TypeError");
        assert!(err.message.contains("must be boolean"));

        let parsed = call(
            "dw_parse_job_claim",
            json!({
                "document": valid_claim_doc(),
                "expected_worker_id": "replica-a/worker-1",
            }),
        )
        .unwrap();
        assert_eq!(parsed["wake_sequence"], json!(0));
        assert_eq!(parsed["fencing_token"], json!(7));

        // Reject malformed wakeSequence values (None, True, '1', -1, 1.0)
        for bad in [json!(null), json!(true), json!("1"), json!(-1), json!(1.0)] {
            let mut doc = valid_claim_doc();
            doc["wakeSequence"] = bad;
            let err = call(
                "dw_parse_job_claim",
                json!({"document": doc, "expected_worker_id": "replica-a/worker-1"}),
            )
            .unwrap_err();
            assert_eq!(err.error_type, "WorkerProtocolError");
        }

        // Reject non-canonical principal scopes string
        let mut non_canon = valid_claim_doc();
        non_canon["payload"]["principal"]["scopes"] = json!("conversation.execute");
        let err = call(
            "dw_parse_job_claim",
            json!({"document": non_canon, "expected_worker_id": "replica-a/worker-1"}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "WorkerProtocolError");
        assert!(err.message.contains("not canonical"));
    }

    #[test]
    fn process_bound_worker_id_parsing() {
        let good = "tofu.worker-process/v1:01234567-89ab-cdef-0123-456789abcdef:4026531836:12345:987654:0123456789abcdef0123456789abcdef";
        assert_eq!(
            call("dw_is_process_bound_worker", json!({"worker_id": good})).unwrap(),
            json!(true)
        );
        assert_eq!(
            call(
                "dw_is_process_bound_worker",
                json!({"worker_id": "replica-a/worker-1"})
            )
            .unwrap(),
            json!(false)
        );
        // Overflow pid > i32::MAX rejected
        let bad_pid = "tofu.worker-process/v1:01234567-89ab-cdef-0123-456789abcdef:4026531836:2147483648:987654:0123456789abcdef0123456789abcdef";
        assert_eq!(
            call("dw_is_process_bound_worker", json!({"worker_id": bad_pid})).unwrap(),
            json!(false)
        );
    }

    #[test]
    fn context_gates_and_observations() {
        // Shutdown blocks non-settling publication_claim, permits terminal/draining
        let err = call(
            "dw_context_gate",
            json!({
                "mode": "publication_claim",
                "task_id": "job-1",
                "worker_id": "w1",
                "fencing_token": 7,
                "local_authority_lost": false,
                "shutdown_set": true,
                "cancel_requested": false,
                "cancel_reason": "",
                "terminal": false,
                "draining": false,
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "WorkerLeaseLost");

        let ok = call(
            "dw_context_gate",
            json!({
                "mode": "publication_claim",
                "task_id": "job-1",
                "worker_id": "w1",
                "fencing_token": 7,
                "local_authority_lost": false,
                "shutdown_set": true,
                "cancel_requested": false,
                "cancel_reason": "",
                "terminal": true,
                "draining": false,
            }),
        )
        .unwrap();
        assert_eq!(ok, json!({"worker_id": "w1", "fencing_token": 7}));

        // Heartbeat with ok=false revokes authority
        let obs = call(
            "dw_context_observe_heartbeat",
            json!({
                "payload": {"ok": false, "error": "stale_fence"},
                "replay_cursor": 3,
                "cancel_sequence": 0,
                "cancel_reason": "",
            }),
        )
        .unwrap();
        assert_eq!(obs["authority_lost"], json!(true));
    }

    #[test]
    fn store_command_id_and_horizon() {
        let cid1 = call(
            "dw_storage_command_id",
            json!({"label": "claim", "parts": ["w1", "abc"]}),
        )
        .unwrap();
        let cid2 = call(
            "dw_storage_command_id",
            json!({"label": "claim", "parts": ["w1", "abc"]}),
        )
        .unwrap();
        assert_eq!(cid1, cid2);
        let s = cid1.as_str().unwrap();
        assert!(s.starts_with("durable-worker:claim:"));
        assert_eq!(s.len(), "durable-worker:claim:".len() + 32);

        assert_eq!(
            call(
                "dw_parse_claim_horizon",
                json!({"answer": {"claimableInMs": null}})
            )
            .unwrap(),
            Value::Null
        );
        assert_eq!(
            call(
                "dw_parse_claim_horizon",
                json!({"answer": {"claimableInMs": 0}})
            )
            .unwrap(),
            json!(0)
        );
        assert_eq!(
            call(
                "dw_parse_claim_horizon",
                json!({"answer": {"claimableInMs": true}})
            )
            .unwrap_err()
            .error_type,
            "WorkerProtocolError"
        );
    }

    #[test]
    fn runner_and_service_state_machines() {
        // Runner resolve claimable kinds raises WorkerConfigurationError with blockers
        let err = call(
            "dw_resolve_claimable_kinds",
            json!({
                "require": true,
                "registrations": [{
                    "task_kind": "conversation-attempt",
                    "safety": {
                        "durable_event_replay": true,
                        "terminal_accounting_settlement": false,
                        "cooperative_cancellation": false,
                        "externally_visible_side_effect_fencing": false,
                    }
                }]
            }),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "WorkerConfigurationError");
        assert!(err.message.contains("terminal_accounting_settlement"));

        // Service reap: settlement_unconfirmed does NOT advance backoff; lease_lost DOES
        let r1 = call(
            "dw_service_reap_outcomes",
            json!({
                "now": 100.0,
                "failure_backoff_ms": 1000,
                "items": [{"ok": true, "claimed": true, "state": "settlement_unconfirmed", "task_id": "t1", "detail": ""}]
            }),
        )
        .unwrap();
        assert_eq!(r1["backoff_until"], json!(100.0));
        assert_eq!(r1["settled"], json!(true));

        let r2 = call(
            "dw_service_reap_outcomes",
            json!({
                "now": 100.0,
                "failure_backoff_ms": 1000,
                "items": [{"ok": true, "claimed": true, "state": "lease_lost", "task_id": "t1", "detail": "stale"}]
            }),
        )
        .unwrap();
        assert_eq!(r2["backoff_until"], json!(101.0));
        assert_eq!(r2["settled"], json!(true));

        // Coordinator step submits when admitted, no pending, and due <= now
        let step = call(
            "dw_service_coordinator_step",
            json!({
                "now": 50.0,
                "backoff_until": 0.0,
                "reaped_until": 50.0,
                "settled": false,
                "due": 0.0,
                "has_pending": false,
                "pending_resolved": false,
                "admitted": true,
                "claim_hint_set": false,
                "failure_backoff_ms": 1000,
                "horizon_reanchor_ms": 60000,
            }),
        )
        .unwrap();
        assert_eq!(step["should_submit"], json!(true));
        assert_eq!(step["wait_deadline"], Value::Null);

        // Runtime ensure plan
        assert_eq!(
            call(
                "dw_runtime_ensure_plan",
                json!({"shutdown_requested": false, "current_state": "stopped"})
            )
            .unwrap()["need_create"],
            json!(true)
        );
        assert_eq!(
            call(
                "dw_runtime_ensure_plan",
                json!({"shutdown_requested": true, "current_state": null})
            )
            .unwrap_err()
            .error_type,
            "RuntimeError"
        );

        // Pre/post execution & final release plans
        let pre = call(
            "dw_eval_pre_execution_step",
            json!({
                "shutdown_set": false, "authority_lost": true,
                "task_id": "t1", "task_kind": "k1", "fencing_token": 2,
                "replay_cursor": 0, "cancel_sequence": 0,
            }),
        )
        .unwrap();
        assert_eq!(pre["action"], json!("return_result"));
        assert_eq!(pre["result"]["state"], json!("lease_lost"));

        let post = call(
            "dw_eval_post_execution_step",
            json!({
                "released": false, "shutdown_set": false, "authority_lost": false,
                "settlement_unknown": "", "outcome_kind": "outcome", "outcome_status": "succeeded",
                "cancel_requested": true, "replay_cursor": 1, "cancel_sequence": 1,
                "task_id": "t1", "task_kind": "k1", "fencing_token": 2,
            }),
        )
        .unwrap();
        assert_eq!(post["action"], json!("late_cancel_cleanup"));

        let proc_worker = "tofu.worker-process/v1:01234567-89ab-cdef-0123-456789abcdef:4026531836:12345:987654:0123456789abcdef0123456789abcdef";
        let release = call(
            "dw_eval_final_release_plan",
            json!({
                "worker_id": proc_worker, "result_state": "settlement_unconfirmed",
                "now_ms": 1_000_000, "lease_ms": 45_000, "replay_cursor": 3,
            }),
        )
        .unwrap();
        assert_eq!(release["should_release"], json!(true));
        assert_eq!(release["delay_ms"], json!(45_000));
        assert_eq!(release["available_at_ms"], json!(1_045_000));

        // Service config & lifecycle transitions
        assert_eq!(
            call(
                "dw_validate_service_config",
                json!({
                    "principal_is_context": true,
                    "principal": {"kind": "user", "subject_id": "u", "owner_user_id": 1, "tenant_id": null, "scopes": ["automations:work"]},
                    "control_scope": "automations:work",
                    "max_workers": 2,
                })
            )
            .unwrap_err()
            .error_type,
            "PermissionError"
        );
        assert_eq!(
            call(
                "dw_service_lifecycle_transition",
                json!({"action": "start_begin", "state": "stopped"})
            )
            .unwrap_err()
            .error_type,
            "RuntimeError"
        );
        let req = call(
            "dw_build_store_request",
            json!({"action": "claim_horizon", "task_kinds": ["conversation-attempt"]}),
        )
        .unwrap();
        assert_eq!(req["operation"], json!("worker_job.claim_horizon"));
        assert_eq!(req["write"], json!(false));
    }
}
