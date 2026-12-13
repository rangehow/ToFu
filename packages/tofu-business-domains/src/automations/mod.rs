//! Pure-Rust Automations domain (`packages/tofu-business-domains/src/automations/**`).
//!
//! Embeds the 4 canonical automation contracts directly (`automation_v1.schema.json`,
//! `automation_storage_v1.schema.json`, `automation_actions_v1.json`,
//! `automation_management_v1.schema.json`) and executes schema validation,
//! JSON bounds/pointers/conditions, DAG compilation, publication & event delivery,
//! IANA DST-aware presentation formatting, approval proofs, and run transitions.

pub mod contract_and_conditions;
pub mod definitions_and_events;
pub mod transitions_and_approval;

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::contract_and_conditions::{evaluate_condition, resolve_arguments};
    use super::definitions_and_events::{
        builtin_actions_op, completed_presentations_op, prepare_definition_op, project_id_for_root,
        project_record_op, publication_validate_op, validate_actions_catalog,
        validate_delivery_advance_op, validate_event_job_op,
    };
    use super::transitions_and_approval::{
        bind_fence_op, definition_view_op, new_run_op, prepare_approval_op, prepare_step_op,
        record_failure_op, record_output_op, request_cancel_op, validate_approval_progress_op,
    };
    use crate::schema::sha256_hex;

    fn valid_trigger() -> Value {
        json!({
            "id": "evt-1",
            "kind": "manual",
            "occurredAt": 1_700_000_000.0,
            "origin": "human",
            "evidence": {},
            "automationChain": [],
        })
    }

    fn valid_fence() -> Value {
        json!({
            "jobId": "job-1",
            "workerId": "worker-1",
            "token": 1,
        })
    }

    fn valid_project_update(user_id: i64, tenant_id: &str, root: &str, now_ms: i64) -> Value {
        let prefix = format!("{user_id}:{}:", &sha256_hex(tenant_id.as_bytes())[..32]);
        let project_key = format!("{prefix}{}", project_id_for_root(root));
        json!({
            "user_id": user_id,
            "tenant_id": tenant_id,
            "project_key": project_key,
            "expected_version": 0,
            "root": root,
            "label": "Demo Project",
            "active": true,
            "now_ms": now_ms,
            "request_id": "req-1",
            "actor_subject_id": "user:1",
        })
    }

    fn assert_err_code(
        err: crate::error::RpcError,
        expected_type: &str,
        expected_code: &str,
        expected_path: Option<&str>,
        msg_needle: &str,
    ) {
        let resp = err.to_response_map();
        assert_eq!(
            err.error_type, expected_type,
            "unexpected error_type for: {resp:?}"
        );
        assert_eq!(
            resp.get("code").and_then(Value::as_str),
            Some(expected_code),
            "unexpected code for: {resp:?}"
        );
        assert_eq!(
            resp.get("path").and_then(Value::as_str),
            expected_path,
            "unexpected path for: {resp:?}"
        );
        assert!(
            err.message.contains(msg_needle),
            "expected message containing {msg_needle:?}, got {:?}",
            err.message
        );
    }

    fn assert_plain_err(err: crate::error::RpcError, expected_type: &str, msg_needle: &str) {
        let resp = err.to_response_map();
        assert_eq!(
            err.error_type, expected_type,
            "unexpected error_type for: {resp:?}"
        );
        assert_eq!(
            resp.get("code"),
            None,
            "expected plain error without code, got: {resp:?}"
        );
        assert!(
            err.message.contains(msg_needle),
            "expected message containing {msg_needle:?}, got {:?}",
            err.message
        );
    }

    #[test]
    fn malformed_actions_catalog_returns_typed_invalid_action_catalogue() {
        // Sanity check: embedded catalog contains the built-in task.show_time action.
        let builtin = builtin_actions_op(&json!({})).expect("builtin actions");
        let actions = builtin.as_array().expect("builtin actions array");
        assert!(
            actions.iter().any(|a| a["id"] == json!("task.show_time")),
            "builtin catalog must expose task.show_time"
        );

        // Missing `actions` field.
        let missing = validate_actions_catalog(&json!({
            "schemaVersion": 1,
            "contract": "tofu.automation-actions/v1",
        }))
        .unwrap_err();
        assert_err_code(
            missing,
            "AutomationError",
            "invalid_action_catalogue",
            None,
            "Unsupported automation action catalogue",
        );

        // Non-array `actions` field.
        let non_array = validate_actions_catalog(&json!({
            "schemaVersion": 1,
            "contract": "tofu.automation-actions/v1",
            "actions": "not-an-array",
        }))
        .unwrap_err();
        assert_err_code(
            non_array,
            "AutomationError",
            "invalid_action_catalogue",
            None,
            "Unsupported automation action catalogue",
        );
    }

    #[test]
    fn completed_presentations_rejects_malformed_and_partial_payloads() {
        // Missing `run.trigger`.
        let err = completed_presentations_op(&json!({
            "previous": {},
            "run": {},
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.trigger object required");

        // Non-array `run.snapshot.steps`.
        let err = completed_presentations_op(&json!({
            "previous": {"steps": {}},
            "run": {
                "trigger": {"id": "task-start:abc", "kind": "task.started"},
                "snapshot": {"steps": "not-an-array"},
                "steps": {},
            },
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.snapshot.steps array required");

        // Step missing string `id`.
        let err = completed_presentations_op(&json!({
            "previous": {"steps": {}},
            "run": {
                "trigger": {"id": "task-start:abc", "kind": "task.started"},
                "snapshot": {"steps": [{"action": "task.show_time"}]},
                "steps": {},
            },
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "step.id string required");

        // Missing `run.steps` or `previous.steps`.
        let err = completed_presentations_op(&json!({
            "previous": {},
            "run": {
                "trigger": {"id": "task-start:abc", "kind": "task.started"},
                "snapshot": {"steps": []},
            },
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.steps object required");

        // Missing `attemptId` in `trigger.evidence`.
        let err = completed_presentations_op(&json!({
            "previous": {
                "steps": {
                    "s1": {"status": "dispatching", "effectKey": "eff-1"}
                }
            },
            "run": {
                "id": "run-1",
                "ownerId": 1,
                "tenantId": null,
                "trigger": {
                    "id": "task-start:abc",
                    "kind": "task.started",
                    "evidence": {
                        "taskId": "task-1",
                        "turnId": "turn-1",
                        "conversationId": "conv-1",
                        "startedAt": 1_700_000_000.0
                    }
                },
                "snapshot": {
                    "steps": [{"id": "s1", "action": "task.show_time"}]
                },
                "steps": {
                    "s1": {"status": "succeeded", "effectKey": "eff-1"}
                }
            }
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "Presentation source identity is missing");
    }

    #[test]
    fn project_record_rejects_non_integer_and_missing_created_at() {
        let valid = valid_project_update(7, "tenant-a", "/workspace/demo", 1_700_000_000_000);
        let created = project_record_op(&json!({"payload": valid.clone()}))
            .expect("valid new project record");
        assert_eq!(created["createdAt"], json!(1_700_000_000_000i64));
        assert_eq!(created["updatedAt"], json!(1_700_000_000_000i64));

        // Non-integer `createdAt` (string, float, bool, null) must fail with identity-differs error.
        for bad_created_at in [json!("not-an-int"), json!(123.5), json!(true), Value::Null] {
            let mut old = created.clone();
            old["createdAt"] = bad_created_at;
            let err = project_record_op(&json!({
                "payload": valid.clone(),
                "current": {"value": old},
            }))
            .unwrap_err();
            assert_plain_err(
                err,
                "ValueError",
                "Stored project registration identity differs",
            );
        }

        // Missing `createdAt` key altogether.
        let mut old_missing = created.as_object().cloned().unwrap();
        old_missing.remove("createdAt");
        let err = project_record_op(&json!({
            "payload": valid,
            "current": {"value": Value::Object(old_missing)},
        }))
        .unwrap_err();
        assert_plain_err(
            err,
            "ValueError",
            "Stored project registration identity differs",
        );
    }

    #[test]
    fn definition_event_and_cursor_ops_reject_partial_json() {
        let err = prepare_definition_op(&json!({
            "value": {"steps": "not-an-array"},
            "registry_docs": {},
        }))
        .unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "invalid_definition",
            Some("/"),
            "schemaVersion",
        );

        let err = publication_validate_op(&json!({
            "record": {"definition": {}, "compiled": {}, "grant": {}},
            "definition_json": "{}",
            "actions_json": "{}",
        }))
        .unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "invalid_publication",
            None,
            "Invalid prepared publication binding",
        );

        let err = validate_event_job_op(&json!({
            "owner": 1,
            "tenant": "t",
            "job_id": "j",
            "payload": {"event": "not-an-object"},
        }))
        .unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "invalid_event_job",
            None,
            "Invalid event-delivery payload",
        );

        // `current` missing required cursor keys (`index`, `afterKey`, `processed`).
        let err = validate_delivery_advance_op(&json!({
            "prefixes": ["1:abcd:task.started:all:*:"],
            "current": {},
            "next_cursor": {"index": 0, "afterKey": "1:abcd:task.started:all:*:k1", "processed": 1},
        }))
        .unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "invalid_event_cursor",
            None,
            "Invalid event cursor",
        );
    }

    #[test]
    fn transitions_and_approval_ops_reject_malformed_runs_with_exact_errors() {
        // `prepare_approval_op`: missing step in run.steps.
        let err = prepare_approval_op(&json!({
            "run": {},
            "payload": {"step_id": "s1", "actor_principal": {}},
            "actor_subject_id": "u1",
            "actor_scopes": [],
        }))
        .unwrap_err();
        assert_err_code(
            err,
            "AutomationConflict",
            "automation_conflict",
            None,
            "Approval step does not exist",
        );

        // `validate_approval_progress_op`: missing `steps`, non-array `snapshot.steps`, and ghost step.
        let err = validate_approval_progress_op(&json!({
            "current": {},
            "updated": {},
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "current.steps object required");

        let err = validate_approval_progress_op(&json!({
            "current": {"steps": {"s1": {}}, "snapshot": {"steps": "bad"}},
            "updated": {"steps": {"s1": {}}},
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "current.snapshot.steps array required");

        let err = validate_approval_progress_op(&json!({
            "current": {"steps": {"ghost": {}}, "snapshot": {"steps": []}},
            "updated": {"steps": {"ghost": {}}},
        }))
        .unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "step_identity_changed",
            None,
            "Worker cannot add or remove frozen steps",
        );

        // `new_run_op`: missing `definition`, non-array `steps`.
        let err = new_run_op(&json!({
            "now": 1_700_000_000.0,
            "definition_id": "def-1",
            "definition_version": 1,
            "stored": {},
            "trigger": valid_trigger(),
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "stored.definition object required");

        let err = new_run_op(&json!({
            "now": 1_700_000_000.0,
            "definition_id": "def-1",
            "definition_version": 1,
            "stored": {
                "definition": {"enabled": true, "trigger": {"kind": "manual"}, "steps": "bad"},
                "compiled": {},
            },
            "trigger": valid_trigger(),
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "stored.definition.steps array required");

        // `request_cancel_op`: missing `steps`, non-object `steps`, and non-object step entry.
        let err = request_cancel_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running"},
            "reason": "user_cancelled",
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.steps object required");

        let cancelled = request_cancel_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "steps": {"s1": "not-an-object"}},
            "reason": "user_cancelled",
        }))
        .expect("non-cancellable non-object step cleanly ignored");
        assert_eq!(cancelled["status"], json!("cancelled"));
        assert_eq!(cancelled["cancelReason"], json!("user_cancelled"));
        assert_eq!(cancelled["completedAt"], json!(1_700_000_000.0));
        assert_eq!(cancelled["steps"]["s1"], json!("not-an-object"));

        let err = request_cancel_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "steps": "not-an-object"},
            "reason": "user_cancelled",
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.steps object required");

        // `bind_fence_op`: non-object `fence`, non-array `snapshot.steps`, non-object `steps`.
        let err = bind_fence_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "queued"},
            "fence": "not-an-object",
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "fence object required");

        let err = bind_fence_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "queued", "snapshot": {"steps": "not-an-array"}, "steps": {}},
            "fence": valid_fence(),
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.snapshot.steps array required");

        let err = bind_fence_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "queued", "snapshot": {"steps": []}, "steps": "not-an-object"},
            "fence": valid_fence(),
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.steps object required");

        // `prepare_step_op`: missing `steps`, non-array `after`, non-array `stepOrder`.
        let base_fence = valid_fence();
        let err = prepare_step_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "fence": base_fence, "deadlineAt": 1_800_000_000.0},
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.steps object required");

        let err = prepare_step_op(&json!({
            "now": 1_700_000_000.0,
            "run": {
                "status": "running",
                "fence": base_fence,
                "deadlineAt": 1_800_000_000.0,
                "steps": {"s1": {"status": "pending"}},
                "snapshot": {"steps": [{"id": "s1", "after": "not-an-array"}]},
                "stepOrder": ["s1"],
            },
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "snapshot step s1 missing after array");

        let err = prepare_step_op(&json!({
            "now": 1_700_000_000.0,
            "run": {
                "status": "running",
                "fence": base_fence,
                "deadlineAt": 1_800_000_000.0,
                "steps": {"s1": {"status": "pending"}},
                "snapshot": {"steps": [{"id": "s1", "after": []}]},
                "stepOrder": "not-an-array",
            },
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.stepOrder array required");

        // `record_output_op`: missing `steps`, non-array `snapshot.steps`.
        let err = record_output_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "fence": base_fence},
            "step_id": "s1",
            "output": {},
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "KeyError", "s1");

        let err = record_output_op(&json!({
            "now": 1_700_000_000.0,
            "run": {
                "status": "running",
                "fence": base_fence,
                "steps": {"s1": {"status": "dispatching"}},
                "snapshot": {"steps": "not-an-array"},
            },
            "step_id": "s1",
            "output": {},
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.snapshot.steps array required");

        // `record_failure_op`: missing `snapshot.steps` and missing `action`.
        let err = record_failure_op(&json!({
            "now": 1_700_000_000.0,
            "run": {
                "status": "running",
                "fence": base_fence,
                "steps": {"s1": {"status": "dispatching"}},
                "snapshot": {"steps": "not-an-array"},
            },
            "step_id": "s1",
            "error": {"code": "boom", "message": "failed"},
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "run.snapshot.steps array required");

        let err = record_failure_op(&json!({
            "now": 1_700_000_000.0,
            "run": {
                "status": "running",
                "fence": base_fence,
                "steps": {"s1": {"status": "dispatching"}},
                "snapshot": {"steps": [{"id": "s1"}]},
            },
            "step_id": "s1",
            "error": {"code": "boom", "message": "failed"},
            "fence": base_fence,
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "snapshot step action string required");

        // `definition_view_op`: missing `value.definition`.
        let err = definition_view_op(&json!({
            "id": "def-1",
            "version": 1,
            "value": {},
        }))
        .unwrap_err();
        assert_plain_err(err, "ValueError", "value.definition required");
    }

    #[test]
    fn condition_and_argument_resolution_return_evidence_missing_error() {
        let missing_src = json!({"$source": {"from": "event", "pointer": "/missing"}});
        let err = resolve_arguments(&missing_src, &json!({"event": {}})).unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "evidence_missing",
            None,
            "No evidence for event/missing",
        );

        let cond = json!({
            "operator": "eq",
            "source": {"from": "event", "pointer": "/missing"},
            "value": 1,
        });
        let err = evaluate_condition(&cond, &json!({"event": {}})).unwrap_err();
        assert_err_code(
            err,
            "AutomationError",
            "evidence_missing",
            None,
            "No evidence for event/missing",
        );
    }

    #[test]
    fn valid_definition_and_run_lifecycle_succeeds_end_to_end() {
        let catalog = super::contract_and_conditions::actions_catalog_doc();
        let show_time = catalog["actions"]
            .as_array()
            .expect("actions array")
            .iter()
            .find(|a| a["id"] == "task.show_time")
            .expect("task.show_time")
            .clone();
        let definition = json!({
            "schemaVersion": 1,
            "id": "demo-rule",
            "name": "Show Start Time",
            "enabled": true,
            "trigger": {"kind": "manual"},
            "steps": [{
                "id": "step-1",
                "action": "task.show_time",
                "arguments": {"timezone": "UTC"},
                "after": [],
            }],
            "policy": {
                "maxRuntimeSeconds": 60,
                "maxModelTokens": 0,
                "overlap": "serialize",
                "permissionMode": "auto",
            },
        });
        let prepared = prepare_definition_op(&json!({
            "value": definition,
            "registry_docs": {"task.show_time": show_time.clone()},
        }))
        .expect("prepare_definition");
        assert_eq!(prepared["ordered_step_ids"], json!(["step-1"]));

        let stored = json!({
            "definition": definition,
            "compiled": {
                "digest": prepared["digest"],
                "stepOrder": prepared["ordered_step_ids"],
                "actions": {"task.show_time": show_time},
            },
            "grant": {"principal": {"kind": "user"}, "approvedBy": "user:1"},
            "updatedAt": 1_700_000_000.0,
        });
        let view = definition_view_op(&json!({
            "id": "demo-rule",
            "version": 1,
            "value": stored,
        }))
        .expect("definition_view");
        assert_eq!(view["status"], json!("published"));

        let run = new_run_op(&json!({
            "now": 1_700_000_000.0,
            "definition_id": "demo-rule",
            "definition_version": 1,
            "stored": stored,
            "trigger": valid_trigger(),
        }))
        .expect("new_run");
        assert_eq!(run["status"], json!("queued"));

        let fence = valid_fence();
        let bound = bind_fence_op(&json!({
            "now": 1_700_000_001.0,
            "run": run,
            "fence": fence,
        }))
        .expect("bind_fence");
        assert_eq!(bound["status"], json!("running"));

        let prepped = prepare_step_op(&json!({
            "now": 1_700_000_002.0,
            "run": bound,
            "fence": fence,
        }))
        .expect("prepare_step");
        assert_eq!(prepped["step_id"], json!("step-1"));
        assert_eq!(
            prepped["run"]["steps"]["step-1"]["status"],
            json!("dispatching")
        );

        let recorded = record_output_op(&json!({
            "now": 1_700_000_003.0,
            "run": prepped["run"],
            "step_id": "step-1",
            "output": {
                "startedAt": 1_700_000_000.0,
                "timezone": "UTC",
                "text": "任务开始时间：2023-11-14T22:13:20.000+00:00 [UTC]",
            },
            "fence": fence,
        }))
        .expect("record_output");
        assert_eq!(recorded["steps"]["step-1"]["status"], json!("succeeded"));

        validate_approval_progress_op(&json!({
            "current": prepped["run"],
            "updated": recorded,
        }))
        .expect("validate_approval_progress");

        let settled = prepare_step_op(&json!({
            "now": 1_700_000_004.0,
            "run": recorded,
            "fence": fence,
        }))
        .expect("settle run");
        assert_eq!(settled["step_id"], Value::Null);
        assert_eq!(settled["run"]["status"], json!("succeeded"));
    }
}
