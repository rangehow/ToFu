//! Pure-Rust Automations domain (`lib/automations/**`).
//!
//! Embeds the 4 canonical automation contracts directly (`automation_v1.schema.json`,
//! `automation_storage_v1.schema.json`, `automation_actions_v1.json`,
//! `automation_management_v1.schema.json`) and executes schema validation,
//! JSON bounds/pointers/conditions, DAG compilation, publication & event delivery,
//! IANA DST-aware presentation formatting, approval proofs, and run transitions.

pub mod contract_and_conditions;
pub mod definitions_and_events;
pub mod transitions_and_approval;

use serde_json::Value;

use crate::error::{RpcError, RpcResult};

#[derive(Default)]
pub struct AutomationsState;

pub const OPS: &[&str] = &[
    // Contract, management schema, JSON bounds, sources, conditions
    "auto_definition_schema",
    "auto_storage_schema",
    "auto_management_schema",
    "auto_validate_storage_input",
    "auto_task_started_context_is_valid",
    "auto_supports_small_context_schema",
    "auto_matches_small_context_schema",
    "auto_validate_management",
    "auto_check_json_bounds",
    "auto_resolve_source",
    "auto_resolve_arguments",
    "auto_evaluate_condition",
    // Registry, definitions, publication, events, presentation, projects
    "auto_action_contract_validate_doc",
    "auto_action_contract_validate_value",
    "auto_builtin_actions",
    "auto_prepare_definition",
    "auto_publication_validate",
    "auto_publication_request_digest",
    "auto_subscription_key",
    "auto_clock_job_id",
    "auto_subscription_prefixes",
    "auto_task_started_job",
    "auto_validate_event_job",
    "auto_validate_delivery_advance",
    "auto_show_task_start_time",
    "auto_presentation_prefix",
    "auto_presentation_validate_target",
    "auto_completed_presentations",
    "auto_project_id",
    "auto_project_payload",
    "auto_project_digest",
    "auto_project_record",
    "auto_project_validate_binding",
    // Approval, transitions, repository & management views
    "auto_canonical_digest",
    "auto_approval_request_digest",
    "auto_validate_approved_dispatch",
    "auto_prepare_approval",
    "auto_validate_approval_progress",
    "auto_validate_trigger",
    "auto_occurrence_id",
    "auto_trigger_digest",
    "auto_new_run",
    "auto_bind_fence",
    "auto_prepare_step",
    "auto_record_output",
    "auto_record_failure",
    "auto_request_cancel",
    "auto_repo_prefix",
    "auto_repo_key",
    "auto_repo_decode",
    "auto_repo_prepare_put",
    "auto_definition_view",
    "auto_run_view",
];

pub fn dispatch(_state: &mut AutomationsState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "auto_definition_schema" => contract_and_conditions::definition_schema_op(payload),
        "auto_storage_schema" => contract_and_conditions::storage_schema_op(payload),
        "auto_management_schema" => contract_and_conditions::management_schema_op(payload),
        "auto_validate_storage_input" => {
            contract_and_conditions::validate_storage_input_op(payload)
        }
        "auto_task_started_context_is_valid" => {
            contract_and_conditions::task_started_context_is_valid_op(payload)
        }
        "auto_supports_small_context_schema" => {
            contract_and_conditions::supports_small_context_schema_op(payload)
        }
        "auto_matches_small_context_schema" => {
            contract_and_conditions::matches_small_context_schema_op(payload)
        }
        "auto_validate_management" => contract_and_conditions::validate_management_op(payload),
        "auto_check_json_bounds" => contract_and_conditions::check_json_bounds_op(payload),
        "auto_resolve_source" => contract_and_conditions::resolve_source_op(payload),
        "auto_resolve_arguments" => contract_and_conditions::resolve_arguments_op(payload),
        "auto_evaluate_condition" => contract_and_conditions::evaluate_condition_op(payload),

        "auto_action_contract_validate_doc" => {
            definitions_and_events::action_contract_validate_doc_op(payload)
        }
        "auto_action_contract_validate_value" => {
            definitions_and_events::action_contract_validate_value_op(payload)
        }
        "auto_builtin_actions" => definitions_and_events::builtin_actions_op(payload),
        "auto_prepare_definition" => definitions_and_events::prepare_definition_op(payload),
        "auto_publication_validate" => definitions_and_events::publication_validate_op(payload),
        "auto_publication_request_digest" => {
            definitions_and_events::publication_request_digest_op(payload)
        }
        "auto_subscription_key" => definitions_and_events::subscription_key_op(payload),
        "auto_clock_job_id" => definitions_and_events::clock_job_id_op(payload),
        "auto_subscription_prefixes" => definitions_and_events::subscription_prefixes_op(payload),
        "auto_task_started_job" => definitions_and_events::task_started_job_op(payload),
        "auto_validate_event_job" => definitions_and_events::validate_event_job_op(payload),
        "auto_validate_delivery_advance" => {
            definitions_and_events::validate_delivery_advance_op(payload)
        }
        "auto_show_task_start_time" => definitions_and_events::show_task_start_time_op(payload),
        "auto_presentation_prefix" => definitions_and_events::presentation_prefix_op(payload),
        "auto_presentation_validate_target" => {
            definitions_and_events::presentation_validate_target_op(payload)
        }
        "auto_completed_presentations" => {
            definitions_and_events::completed_presentations_op(payload)
        }
        "auto_project_id" => definitions_and_events::project_id_op(payload),
        "auto_project_payload" => definitions_and_events::project_payload_op(payload),
        "auto_project_digest" => definitions_and_events::project_digest_op(payload),
        "auto_project_record" => definitions_and_events::project_record_op(payload),
        "auto_project_validate_binding" => {
            definitions_and_events::project_validate_binding_op(payload)
        }

        "auto_canonical_digest" => transitions_and_approval::canonical_digest_op(payload),
        "auto_approval_request_digest" => {
            transitions_and_approval::approval_request_digest_op(payload)
        }
        "auto_validate_approved_dispatch" => {
            transitions_and_approval::validate_approved_dispatch_op(payload)
        }
        "auto_prepare_approval" => transitions_and_approval::prepare_approval_op(payload),
        "auto_validate_approval_progress" => {
            transitions_and_approval::validate_approval_progress_op(payload)
        }
        "auto_validate_trigger" => transitions_and_approval::validate_trigger_op(payload),
        "auto_occurrence_id" => transitions_and_approval::occurrence_id_op(payload),
        "auto_trigger_digest" => transitions_and_approval::trigger_digest_op(payload),
        "auto_new_run" => transitions_and_approval::new_run_op(payload),
        "auto_bind_fence" => transitions_and_approval::bind_fence_op(payload),
        "auto_prepare_step" => transitions_and_approval::prepare_step_op(payload),
        "auto_record_output" => transitions_and_approval::record_output_op(payload),
        "auto_record_failure" => transitions_and_approval::record_failure_op(payload),
        "auto_request_cancel" => transitions_and_approval::request_cancel_op(payload),
        "auto_repo_prefix" => transitions_and_approval::repo_prefix_op(payload),
        "auto_repo_key" => transitions_and_approval::repo_key_op(payload),
        "auto_repo_decode" => transitions_and_approval::repo_decode_op(payload),
        "auto_repo_prepare_put" => transitions_and_approval::repo_prepare_put_op(payload),
        "auto_definition_view" => transitions_and_approval::definition_view_op(payload),
        "auto_run_view" => transitions_and_approval::run_view_op(payload),

        _ => Err(RpcError::value_error(format!(
            "unknown automations operation: {op}"
        ))),
    }
}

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

    #[test]
    fn malformed_actions_catalog_returns_err_instead_of_panicking() {
        // Sanity check: embedded catalog still succeeds.
        let builtin = builtin_actions_op(&json!({})).expect("builtin actions");
        assert!(builtin.as_array().is_some_and(|a| !a.is_empty()));

        // Missing `actions` field.
        let missing = validate_actions_catalog(&json!({
            "schemaVersion": 1,
            "contract": "tofu.automation-actions/v1",
        }));
        assert!(missing.is_err());

        // Non-array `actions` field.
        let non_array = validate_actions_catalog(&json!({
            "schemaVersion": 1,
            "contract": "tofu.automation-actions/v1",
            "actions": "not-an-array",
        }));
        assert!(non_array.is_err());
    }

    #[test]
    fn completed_presentations_rejects_malformed_and_partial_payloads() {
        // Missing `run.trigger`.
        assert!(completed_presentations_op(&json!({
            "previous": {},
            "run": {},
        }))
        .is_err());

        // Non-array `run.snapshot.steps`.
        assert!(completed_presentations_op(&json!({
            "previous": {"steps": {}},
            "run": {
                "trigger": {"id": "task-start:abc", "kind": "task.started"},
                "snapshot": {"steps": "not-an-array"},
                "steps": {},
            },
        }))
        .is_err());

        // Step missing string `id`.
        assert!(completed_presentations_op(&json!({
            "previous": {"steps": {}},
            "run": {
                "trigger": {"id": "task-start:abc", "kind": "task.started"},
                "snapshot": {"steps": [{"action": "task.show_time"}]},
                "steps": {},
            },
        }))
        .is_err());

        // Missing `run.steps` or `previous.steps`.
        assert!(completed_presentations_op(&json!({
            "previous": {},
            "run": {
                "trigger": {"id": "task-start:abc", "kind": "task.started"},
                "snapshot": {"steps": []},
            },
        }))
        .is_err());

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
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn project_record_rejects_non_integer_and_missing_created_at() {
        let valid = valid_project_update(7, "tenant-a", "/workspace/demo", 1_700_000_000_000);
        let created = project_record_op(&json!({"payload": valid.clone()}))
            .expect("valid new project record");
        assert_eq!(created["createdAt"], json!(1_700_000_000_000i64));

        // Non-integer `createdAt` (string, float, bool, missing) must return Err cleanly.
        for bad_created_at in [json!("not-an-int"), json!(123.5), json!(true), Value::Null] {
            let mut old = created.clone();
            old["createdAt"] = bad_created_at;
            assert!(project_record_op(&json!({
                "payload": valid.clone(),
                "current": {"value": old},
            }))
            .is_err());
        }

        // Missing `createdAt` key altogether.
        let mut old_missing = created.as_object().cloned().unwrap();
        old_missing.remove("createdAt");
        assert!(project_record_op(&json!({
            "payload": valid,
            "current": {"value": Value::Object(old_missing)},
        }))
        .is_err());
    }

    #[test]
    fn definition_event_and_cursor_ops_reject_partial_json() {
        assert!(prepare_definition_op(&json!({
            "value": {"steps": "not-an-array"},
            "registry_docs": {},
        }))
        .is_err());

        assert!(publication_validate_op(&json!({
            "record": {"definition": {}, "compiled": {}, "grant": {}},
            "definition_json": "{}",
            "actions_json": "{}",
        }))
        .is_err());

        assert!(validate_event_job_op(&json!({
            "owner": 1,
            "tenant": "t",
            "job_id": "j",
            "payload": {"event": "not-an-object"},
        }))
        .is_err());

        // `current` missing required cursor keys (`index`, `afterKey`, `processed`).
        assert!(validate_delivery_advance_op(&json!({
            "prefixes": ["1:abcd:task.started:all:*:"],
            "current": {},
            "next_cursor": {"index": 0, "afterKey": "1:abcd:task.started:all:*:k1", "processed": 1},
        }))
        .is_err());
    }

    #[test]
    fn transitions_and_approval_ops_reject_malformed_runs_without_panicking() {
        // `prepare_approval_op`: missing snapshot/steps/now_ms/request_id.
        assert!(prepare_approval_op(&json!({
            "run": {},
            "payload": {"step_id": "s1", "actor_principal": {}},
            "actor_subject_id": "u1",
            "actor_scopes": [],
        }))
        .is_err());

        // `validate_approval_progress_op`: missing `steps` and non-array `snapshot.steps`.
        assert!(validate_approval_progress_op(&json!({
            "current": {},
            "updated": {},
        }))
        .is_err());
        assert!(validate_approval_progress_op(&json!({
            "current": {"steps": {"s1": {}}, "snapshot": {"steps": "bad"}},
            "updated": {"steps": {"s1": {}}},
        }))
        .is_err());
        assert!(validate_approval_progress_op(&json!({
            "current": {"steps": {"ghost": {}}, "snapshot": {"steps": []}},
            "updated": {"steps": {"ghost": {}}},
        }))
        .is_err());

        // `new_run_op`: missing `definition`, `trigger`, `steps`, `compiled`.
        assert!(new_run_op(&json!({
            "now": 1_700_000_000.0,
            "definition_id": "def-1",
            "definition_version": 1,
            "stored": {},
            "trigger": valid_trigger(),
        }))
        .is_err());
        assert!(new_run_op(&json!({
            "now": 1_700_000_000.0,
            "definition_id": "def-1",
            "definition_version": 1,
            "stored": {
                "definition": {"enabled": true, "trigger": {"kind": "manual"}, "steps": "bad"},
                "compiled": {},
            },
            "trigger": valid_trigger(),
        }))
        .is_err());

        // `request_cancel_op`: missing `steps` and non-object step state.
        assert!(request_cancel_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running"},
            "reason": "user_cancelled",
        }))
        .is_err());
        assert!(request_cancel_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "steps": {"s1": "not-an-object"}},
            "reason": "user_cancelled",
        }))
        .is_ok()); // non-cancellable non-object step cleanly ignored, no panic.
        assert!(request_cancel_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "steps": "not-an-object"},
            "reason": "user_cancelled",
        }))
        .is_err());

        // `bind_fence_op`: non-object `fence`, non-array `snapshot.steps`, missing `steps`.
        assert!(bind_fence_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "queued"},
            "fence": "not-an-object",
        }))
        .is_err());
        assert!(bind_fence_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "queued", "snapshot": {"steps": "not-an-array"}, "steps": {}},
            "fence": valid_fence(),
        }))
        .is_err());
        assert!(bind_fence_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "queued", "snapshot": {"steps": []}, "steps": "not-an-object"},
            "fence": valid_fence(),
        }))
        .is_err());

        // `prepare_step_op`: missing `steps`, non-array `snapshot.steps`, non-array `stepOrder`,
        // missing `after` array, missing `action`.
        let base_fence = valid_fence();
        assert!(prepare_step_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "fence": base_fence, "deadlineAt": 1_800_000_000.0},
            "fence": base_fence,
        }))
        .is_err());
        assert!(prepare_step_op(&json!({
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
        .is_err());
        assert!(prepare_step_op(&json!({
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
        .is_err());

        // `record_output_op`: missing `steps`, non-array `snapshot.steps`, missing `action`.
        assert!(record_output_op(&json!({
            "now": 1_700_000_000.0,
            "run": {"status": "running", "fence": base_fence},
            "step_id": "s1",
            "output": {},
            "fence": base_fence,
        }))
        .is_err());
        assert!(record_output_op(&json!({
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
        .is_err());

        // `record_failure_op`: missing `snapshot.steps` and missing `action`.
        assert!(record_failure_op(&json!({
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
        .is_err());
        assert!(record_failure_op(&json!({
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
        .is_err());

        // `definition_view_op`: missing `value.definition`.
        assert!(definition_view_op(&json!({
            "id": "def-1",
            "version": 1,
            "value": {},
        }))
        .is_err());
    }

    #[test]
    fn condition_and_argument_resolution_return_err_on_missing_evidence() {
        let missing_src = json!({"$source": {"from": "event", "pointer": "/missing"}});
        assert!(resolve_arguments(&missing_src, &json!({"event": {}})).is_err());

        let cond = json!({
            "operator": "eq",
            "source": {"from": "event", "pointer": "/missing"},
            "value": 1,
        });
        assert!(evaluate_condition(&cond, &json!({"event": {}})).is_err());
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
        assert_eq!(prepped["run"]["steps"]["step-1"]["status"], json!("dispatching"));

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
