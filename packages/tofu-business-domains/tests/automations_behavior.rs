//! Behavioral contracts for Automations: condition evaluation, JSON bounds & RFC 6901
//! pointers, DAG compilation, publication, event delivery cursors, DST-aware presentations,
//! approval authorization boundaries, and run state-machine transitions.

use serde_json::{json, Value};
use tofu_business_domains::automations::contract_and_conditions::{
    actions_catalog_doc, check_json_bounds, check_json_bounds_op, evaluate_condition,
    evaluate_condition_op, matches_small_context_schema, resolve_arguments, resolve_arguments_op,
    resolve_source, resolve_source_op, supports_small_context_schema,
    task_started_context_is_valid_op, validate_management_op, validate_storage_input,
};
use tofu_business_domains::automations::definitions_and_events::{
    action_contract_validate_doc_op, action_contract_validate_value_op, clock_job_id_op,
    completed_presentations_op, prepare_definition_op, presentation_prefix_op,
    presentation_validate_target_op, project_digest_op, project_id_for_root, project_payload_op,
    project_record_op, project_validate_binding_op, publication_request_digest_op,
    publication_validate_op, show_task_start_time_op, subscription_key_op,
    subscription_prefixes_op, task_started_job_op, validate_action_contract_doc,
    validate_delivery_advance_op, validate_event_job_op,
};
use tofu_business_domains::automations::transitions_and_approval::{
    approval_request_digest_op, bind_fence_op, canonical_digest_op, definition_view_op, new_run_op,
    occurrence_id_op, prepare_approval_op, prepare_step_op, record_failure_op, record_output_op,
    repo_decode_op, repo_key_op, repo_prefix_op, repo_prepare_put_op, request_cancel_op,
    run_view_op, trigger_digest_op, validate_approval_progress_op, validate_approved_dispatch_op,
    validate_trigger_op,
};
use tofu_business_domains::error::RpcError;
use tofu_business_domains::schema::{canonical_json_utf8, sha256_hex};

fn assert_auto_err(err: RpcError, expected_type: &str, expected_code: &str, msg_needle: &str) {
    let resp = err.to_response_map();
    assert_eq!(err.error_type, expected_type, "resp={resp:?}");
    assert_eq!(
        resp.get("code").and_then(Value::as_str),
        Some(expected_code),
        "resp={resp:?}"
    );
    assert!(
        err.message.contains(msg_needle),
        "expected message containing {msg_needle:?}, got {:?}",
        err.message
    );
}

fn builtin_action(id: &str) -> Value {
    actions_catalog_doc()["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == id)
        .unwrap()
        .clone()
}

#[test]
fn takeover_distinguishes_cancelled_reads_from_unresolved_writes() {
    let mut run = json!({
        "status":"cancelling", "cancelCommand":{"id":"stop"}, "cancelReason":"owner",
        "fence":{"jobId":"j","workerId":"old","token":1},
        "snapshot":{"steps":[{"id":"a","action":"task.show_time"}]},
        "actions":{"task.show_time":builtin_action("task.show_time")},
        "steps":{"a":{"status":"dispatching","effectKey":"stable","attempts":1}}
    });
    let takeover = |run: &Value| {
        bind_fence_op(&json!({"now":22.0,"run":run,
        "fence":{"jobId":"j","workerId":"new","token":2}}))
        .unwrap()
    };
    for status in ["dispatching", "reconciliation_required"] {
        run["steps"]["a"]["status"] = json!(status);
        let next = takeover(&run);
        assert_eq!(next["status"], "cancelled");
        assert_eq!(next["steps"]["a"]["status"], "cancelled");
        assert_eq!(next["completedAt"], 22.0);
        assert_eq!(next["cancelCommand"], run["cancelCommand"]);
        assert_eq!(next["steps"]["a"]["effectKey"], "stable");
    }
    run["steps"]["a"]["status"] = json!("dispatching");
    let mut external = run.clone();
    external["snapshot"]["steps"][0]["action"] = json!("demo.notify");
    external["actions"]["demo.notify"] = custom_write_action();
    assert_eq!(takeover(&external)["status"], "cancelling");
    external["actions"]["demo.notify"]["recovery"] = json!("replay");
    assert_eq!(
        takeover(&external)["steps"]["a"]["status"],
        "reconciliation_required"
    );
    run["status"] = json!("running");
    run["cancelCommand"] = Value::Null;
    let resumed = takeover(&run);
    assert_eq!(resumed["steps"]["a"]["status"], "pending");
    assert_eq!(resumed["steps"]["a"]["attempts"], 1);
    external["status"] = json!("running");
    external["cancelCommand"] = Value::Null;
    assert_eq!(takeover(&external)["status"], "reconciliation_required");
}

#[test]
fn action_template_checks_literals_alongside_references() {
    use tofu_business_domains::automations::definitions_and_events::validate_action_template;
    let doc = builtin_action("condition.evaluate");
    let mut args =
        json!({"input":{"$source":{"from":"steps/show","pointer":"/timezone"}},"condition":false});
    validate_action_template(&doc, &args, "gate").unwrap();
    args["condition"] = json!("not code");
    assert!(validate_action_template(&doc, &args, "gate").is_err());
    args["input"] = json!(0);
    args["condition"] = json!(true);
    validate_action_template(&doc, &args, "gate").unwrap();
}

#[test]
fn comparison_values_cannot_hide_nested_dependencies() {
    let args = json!({"source":{"from":"event","pointer":""},"operator":"eq",
        "value":{"$source":{"from":"steps/other","pointer":"/passed"}}});
    let mut sources = Vec::new();
    tofu_business_domains::automations::definitions_and_events::collect_sources(
        &args,
        &mut sources,
    )
    .unwrap();
    assert_eq!(sources, vec![&args["source"], &args["value"]["$source"]]);
}

fn custom_write_action() -> Value {
    json!({
        "id": "demo.notify",
        "version": 1,
        "effect": "write",
        "recovery": "reconcile",
        "requiredScopes": ["demo:write"],
        "input": {
            "type": "object",
            "additionalProperties": false,
            "required": ["message"],
            "properties": {
                "message": {"type": "string", "minLength": 1}
            }
        },
        "output": {
            "type": "object",
            "additionalProperties": false,
            "required": ["delivered"],
            "properties": {
                "delivered": {"type": "boolean"}
            }
        }
    })
}

fn custom_agent_action() -> Value {
    json!({
        "id": "demo.agent_run",
        "version": 1,
        "effect": "agent",
        "recovery": "reconcile",
        "requiredScopes": ["demo:agent"],
        "input": {
            "type": "object",
            "additionalProperties": false,
            "required": ["prompt"],
            "properties": {
                "prompt": {"type": "string", "minLength": 1}
            }
        },
        "output": {
            "type": "object",
            "additionalProperties": false,
            "required": ["status"],
            "properties": {
                "status": {"type": "string"}
            }
        }
    })
}

#[test]
fn conditions_short_circuit_type_errors_pointers_arguments_and_json_bounds() {
    // JSON bounds: depth, node budget, and SAFE_INTEGER_MAX overflow.
    assert_eq!(
        check_json_bounds_op(&json!({"value": {"a": [1, 2]}, "max_depth": 5, "max_nodes": 10}))
            .expect("within bounds"),
        json!({"ok": true})
    );
    assert_auto_err(
        check_json_bounds(&json!({"a": {"b": {"c": 1}}}), 2, 100).unwrap_err(),
        "AutomationError",
        "automation_document_too_complex",
        "depth or node budget",
    );
    assert_auto_err(
        check_json_bounds(&json!([1, 2, 3, 4]), 10, 3).unwrap_err(),
        "AutomationError",
        "automation_document_too_complex",
        "depth or node budget",
    );
    assert_auto_err(
        check_json_bounds(&json!(9_007_199_254_740_992i64), 10, 10).unwrap_err(),
        "AutomationError",
        "invalid_json",
        "round-trip exactly",
    );

    // RFC 6901 JSON Pointer escapes (`~1` -> `/`, `~0` -> `~`, array index) and error controls.
    let evidence = json!({
        "event": {
            "a/b": {"c~d": ["zero", "one"]},
            "count": 10,
            "tags": ["alpha", "beta"],
            "flag": true,
            "title": "Rust Automation"
        },
        "steps": {
            "step_1": {"result": "ok", "score": 42}
        }
    });
    assert_eq!(
        resolve_source(
            &json!({"from": "event", "pointer": "/a~1b/c~0d/1"}),
            &evidence,
            false
        )
        .expect("escaped pointer"),
        Some(&json!("one"))
    );
    assert_eq!(
        resolve_source_op(&json!({
            "source": {"from": "steps/step_1", "pointer": "/score"},
            "evidence": evidence,
        }))
        .expect("step source"),
        json!({"found": true, "value": 42})
    );
    assert_eq!(
        resolve_source_op(&json!({
            "source": {"from": "event", "pointer": "/absent"},
            "evidence": evidence,
            "missing_ok": true,
        }))
        .expect("missing_ok"),
        json!({"found": false})
    );
    assert_auto_err(
        resolve_source(
            &json!({"from": "event", "pointer": "/bad~2escape"}),
            &evidence,
            true,
        )
        .unwrap_err(),
        "AutomationError",
        "invalid_source",
        "Invalid JSON Pointer escape",
    );
    assert_auto_err(
        resolve_source(
            &json!({"from": "unknown", "pointer": "/x"}),
            &evidence,
            true,
        )
        .unwrap_err(),
        "AutomationError",
        "invalid_source",
        "Invalid evidence source",
    );

    // Argument template resolution & mixed `$source` refusal.
    let resolved = resolve_arguments_op(&json!({
        "arguments": {
            "nested": [{"$source": {"from": "event", "pointer": "/a~1b/c~0d/0"}}, "lit"],
            "score": {"$source": {"from": "steps/step_1", "pointer": "/score"}}
        },
        "evidence": evidence,
    }))
    .expect("resolve arguments");
    assert_eq!(resolved, json!({"nested": ["zero", "lit"], "score": 42}));

    assert_auto_err(
        resolve_arguments(
            &json!({"$source": {"from": "event", "pointer": "/count"}, "extra": 1}),
            &evidence,
        )
        .unwrap_err(),
        "AutomationError",
        "invalid_source",
        "cannot also contain literal fields",
    );

    // Condition evaluation: all/any short-circuiting prevents missing-evidence errors on unreachable branch!
    assert!(!evaluate_condition(
        &json!({
            "all": [
                {"operator": "eq", "source": {"from": "event", "pointer": "/count"}, "value": 999},
                {"operator": "eq", "source": {"from": "event", "pointer": "/does_not_exist"}, "value": 1}
            ]
        }),
        &evidence
    )
    .expect("all short-circuits on false"));
    assert!(evaluate_condition(
        &json!({
            "any": [
                {"operator": "eq", "source": {"from": "event", "pointer": "/flag"}, "value": true},
                {"operator": "eq", "source": {"from": "event", "pointer": "/does_not_exist"}, "value": 1}
            ]
        }),
        &evidence
    )
    .expect("any short-circuits on true"));

    // All operators: not, exists, eq, ne (bool != int), contains (array & string), gt/gte/lt/lte.
    assert_eq!(
        evaluate_condition_op(&json!({
            "condition": {
                "all": [
                    {"not": {"operator": "exists", "source": {"from": "event", "pointer": "/missing"}}},
                    {"operator": "exists", "source": {"from": "event", "pointer": "/flag"}},
                    {"operator": "ne", "source": {"from": "event", "pointer": "/flag"}, "value": 1},
                    {"operator": "contains", "source": {"from": "event", "pointer": "/tags"}, "value": "beta"},
                    {"operator": "contains", "source": {"from": "event", "pointer": "/title"}, "value": "Auto"},
                    {"operator": "gt", "source": {"from": "event", "pointer": "/count"}, "value": 9},
                    {"operator": "gte", "source": {"from": "event", "pointer": "/count"}, "value": 10},
                    {"operator": "lt", "source": {"from": "event", "pointer": "/count"}, "value": 11},
                    {"operator": "lte", "source": {"from": "event", "pointer": "/count"}, "value": 10}
                ]
            },
            "evidence": evidence,
        }))
        .expect("all operators match"),
        json!(true)
    );

    // Type mismatch errors for contains and ordered comparisons.
    assert_auto_err(
        evaluate_condition(
            &json!({"operator": "contains", "source": {"from": "event", "pointer": "/count"}, "value": 1}),
            &evidence,
        )
        .unwrap_err(),
        "AutomationError",
        "condition_type_mismatch",
        "Contains requires an array or two strings",
    );
    assert_auto_err(
        evaluate_condition(
            &json!({"operator": "gt", "source": {"from": "event", "pointer": "/title"}, "value": 5}),
            &evidence,
        )
        .unwrap_err(),
        "AutomationError",
        "condition_type_mismatch",
        "Ordered comparisons require numbers",
    );

    // Small context schema matching & management validation (supports object/array/string only).
    let small_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["tenantId"],
        "properties": {
            "tenantId": {"type": "string", "minLength": 1},
            "tags": {"type": "array", "maxItems": 2, "items": {"type": "string", "enum": ["a", "b"]}}
        }
    });
    assert!(supports_small_context_schema(&small_schema));
    assert!(!supports_small_context_schema(&json!({"type": "integer"})));
    assert!(!supports_small_context_schema(
        &json!({"$ref": "#/$defs/x"})
    ));
    assert!(matches_small_context_schema(
        &json!({"tenantId": "t1", "tags": ["a"]}),
        &small_schema
    ));
    assert!(!matches_small_context_schema(
        &json!({"tenantId": "t1", "tags": ["c"]}),
        &small_schema
    ));
    assert_eq!(
        task_started_context_is_valid_op(&json!({
            "value": {"tenantId": "t1", "origin": "human", "automationChain": []}
        }))
        .expect("valid task_started context"),
        json!(true)
    );
    assert_auto_err(
        validate_management_op(&json!({"name": "createRequest", "value": {}})).unwrap_err(),
        "AutomationError",
        "invalid_management_request",
        "Invalid automation createRequest",
    );
    assert_eq!(
        validate_storage_input("unknown_kind", &json!({}))
            .unwrap_err()
            .message,
        "Unknown automation storage input"
    );
}

#[test]
fn action_contracts_dag_compilation_publication_events_cursors_presentations_and_projects() {
    // Action contract doc validation: rejects unsafe recovery ("replay" on "write") and $ref.
    let write_act = custom_write_action();
    let validated_act = action_contract_validate_doc_op(&json!({"value": write_act.clone()}))
        .expect("valid write action");
    assert_eq!(validated_act["effect"], json!("write"));
    assert_eq!(validated_act["required_scopes"], json!(["demo:write"]));

    let mut unsafe_write = write_act.clone();
    unsafe_write["recovery"] = json!("replay");
    assert_auto_err(
        validate_action_contract_doc(&unsafe_write).unwrap_err(),
        "AutomationError",
        "unsafe_action_recovery",
        "External effects must declare reconciliation",
    );

    let mut unsafe_ref = write_act.clone();
    unsafe_ref["input"] = json!({"$ref": "https://evil.test/schema"});
    assert_auto_err(
        validate_action_contract_doc(&unsafe_ref).unwrap_err(),
        "AutomationError",
        "invalid_action_contract",
        "Action schemas cannot fetch remote resources",
    );

    assert_eq!(
        action_contract_validate_value_op(&json!({
            "schema": write_act["input"],
            "value": {"message": "hi"},
            "output": false,
        }))
        .expect("valid action input"),
        json!({"ok": true})
    );

    // DAG compilation: topological sort, cycle refusal, unbound step source, missing agent token budget.
    let show_time = builtin_action("task.show_time");
    let agent_act = custom_agent_action();
    let dag_def = json!({
        "schemaVersion": 1,
        "id": "dag-rule",
        "name": "DAG Rule",
        "enabled": true,
        "trigger": {"kind": "event", "event": "task.started", "scope": "human"},
        "steps": [
            {
                "id": "step_b",
                "action": "demo.notify",
                "after": ["step_a"],
                "arguments": {"message": {"$source": {"from": "steps/step_a", "pointer": "/text"}}}
            },
            {
                "id": "step_a",
                "action": "task.show_time",
                "after": [],
                "arguments": {"timezone": "UTC"}
            }
        ],
        "policy": {
            "maxRuntimeSeconds": 60,
            "maxModelTokens": 0,
            "overlap": "serialize",
            "permissionMode": "manual",
        }
    });
    let registry = json!({
        "task.show_time": show_time.clone(),
        "demo.notify": write_act.clone(),
        "demo.agent_run": agent_act.clone(),
    });
    let prep = prepare_definition_op(&json!({"value": dag_def.clone(), "registry_docs": registry}))
        .expect("compile valid DAG");
    assert_eq!(prep["ordered_step_ids"], json!(["step_a", "step_b"]));

    // Cycle detection.
    let mut cyclic = dag_def.clone();
    cyclic["steps"][1]["after"] = json!(["step_b"]);
    assert_auto_err(
        prepare_definition_op(&json!({"value": cyclic, "registry_docs": registry})).unwrap_err(),
        "AutomationError",
        "dependency_cycle",
        "acyclic graph",
    );

    // Step referencing another step that is not in its `after` chain.
    let mut unbound = dag_def.clone();
    unbound["steps"][0]["after"] = json!([]);
    assert_auto_err(
        prepare_definition_op(&json!({"value": unbound, "registry_docs": registry})).unwrap_err(),
        "AutomationError",
        "unbound_source",
        "references a step outside its dependencies",
    );

    // Agent action requires maxModelTokens > 0.
    let agent_def = json!({
        "schemaVersion": 1,
        "id": "agent-rule",
        "name": "Agent Rule",
        "enabled": true,
        "trigger": {"kind": "manual"},
        "steps": [{"id": "a1", "action": "demo.agent_run", "after": [], "arguments": {"prompt": "go"}}],
        "policy": {"maxRuntimeSeconds": 60, "maxModelTokens": 0, "overlap": "serialize", "permissionMode": "auto"}
    });
    assert_auto_err(
        prepare_definition_op(&json!({"value": agent_def, "registry_docs": registry})).unwrap_err(),
        "AutomationError",
        "agent_budget_missing",
        "positive token budget",
    );

    // Publication validation accepts embedded catalog actions & rejects uncataloged actions.
    let pub_def = json!({
        "schemaVersion": 1,
        "id": "pub-rule",
        "name": "Pub Rule",
        "enabled": true,
        "trigger": {"kind": "event", "event": "task.started", "scope": "human"},
        "steps": [{
            "id": "step_a",
            "action": "task.show_time",
            "after": [],
            "arguments": {"timezone": "UTC"}
        }],
        "policy": {
            "maxRuntimeSeconds": 60,
            "maxModelTokens": 0,
            "overlap": "serialize",
            "permissionMode": "auto"
        }
    });
    let pub_prep = prepare_definition_op(&json!({
        "value": pub_def.clone(),
        "registry_docs": {"task.show_time": show_time.clone()}
    }))
    .expect("prepare pub_def");
    let pub_actions = json!({"task.show_time": show_time});
    let pub_record = json!({
        "definition": pub_def,
        "compiled": {
            "digest": pub_prep["digest"],
            "stepOrder": pub_prep["ordered_step_ids"],
            "actions": pub_actions,
        },
        "grant": {"principal": {"kind": "user"}, "approvedBy": "user:7"}
    });
    let def_json = canonical_json_utf8(&pub_def).unwrap();
    let act_json = canonical_json_utf8(&pub_actions).unwrap();
    let pub_ok = publication_validate_op(&json!({
        "record": pub_record,
        "definition_json": def_json,
        "actions_json": act_json,
    }))
    .expect("valid publication");
    assert_eq!(pub_ok["entity_id"], json!("pub-rule"));
    assert_eq!(
        pub_ok["required_scopes"],
        json!(["automations:execute", "automations:read"])
    );

    // Uncataloged action (`demo.notify`) fails publication validation.
    let uncataloged_actions = json!({"task.show_time": show_time, "demo.notify": write_act});
    let uncat_record = json!({
        "definition": dag_def,
        "compiled": {
            "digest": prep["digest"],
            "stepOrder": prep["ordered_step_ids"],
            "actions": uncataloged_actions,
        },
        "grant": {"principal": {"kind": "user"}, "approvedBy": "user:7"}
    });
    assert_auto_err(
        publication_validate_op(&json!({
            "record": uncat_record,
            "definition_json": canonical_json_utf8(&dag_def).unwrap(),
            "actions_json": canonical_json_utf8(&uncataloged_actions).unwrap(),
        }))
        .unwrap_err(),
        "AutomationError",
        "invalid_publication",
        "Invalid prepared publication binding",
    );

    let pub_dig = publication_request_digest_op(&json!({
        "payload": {
            "definition_key": "7:t:dag-rule",
            "expected_version": 0,
            "mode": "publish",
            "actor_subject_id": "user:7",
            "definition_json": def_json,
            "actions_json": act_json,
            "record": pub_record,
        }
    }))
    .expect("publication digest");
    assert_eq!(pub_dig.as_str().unwrap().len(), 64);

    // Subscription keys, clock job ID, and event job roundtrip + cursor advancement.
    let sub_key = subscription_key_op(&json!({"prefix": "7:th:", "definition": dag_def}))
        .expect("subscription key");
    assert_eq!(sub_key, json!("7:th:task.started:human:*:dag-rule"));
    let mut disabled_def = dag_def.clone();
    disabled_def["enabled"] = json!(false);
    assert_eq!(
        subscription_key_op(&json!({"prefix": "7:th:", "definition": disabled_def}))
            .expect("disabled returns null"),
        Value::Null
    );
    assert!(clock_job_id_op(&json!({"key": "k", "revision": 2}))
        .expect("clock job id")
        .as_str()
        .unwrap()
        .starts_with("automation-clock:"));

    let ctx = json!({"tenantId": "tenant-1", "origin": "human", "automationChain": [], "projectId": "proj-1"});
    let prefixes = subscription_prefixes_op(&json!({"owner": 7, "context": ctx}))
        .expect("subscription prefixes");
    assert_eq!(prefixes.as_array().unwrap().len(), 4);

    let job = task_started_job_op(&json!({
        "owner": 7,
        "context": ctx,
        "attempt_id": "att-1",
        "task_id": "task-1",
        "conversation_id": "conv-1",
        "turn_id": "turn-1",
        "started_at_ms": 1_700_000_000_000i64,
    }))
    .expect("build task_started job");
    let validated_prefixes = validate_event_job_op(&json!({
        "owner": 7,
        "tenant": "tenant-1",
        "job_id": job["job_id"],
        "payload": job["document"],
    }))
    .expect("validate event job");
    assert_eq!(validated_prefixes, prefixes);

    // Tampered job_id fails closed.
    assert_auto_err(
        validate_event_job_op(&json!({
            "owner": 7,
            "tenant": "tenant-1",
            "job_id": "automation-event:tampered",
            "payload": job["document"],
        }))
        .unwrap_err(),
        "AutomationError",
        "invalid_event_job",
        "escaped its immutable producer identity",
    );

    // Cursor monotonicity: valid same-prefix advance, valid next-prefix advance, regression rejected.
    let p0 = prefixes[0].as_str().unwrap();
    assert_eq!(
        validate_delivery_advance_op(&json!({
            "prefixes": prefixes,
            "current": {"index": 0, "afterKey": format!("{p0}a"), "processed": 2},
            "next_cursor": {"index": 0, "afterKey": format!("{p0}b"), "processed": 5},
        }))
        .expect("same-prefix advance"),
        json!({"ok": true})
    );
    assert_eq!(
        validate_delivery_advance_op(&json!({
            "prefixes": prefixes,
            "current": {"index": 0, "afterKey": format!("{p0}b"), "processed": 5},
            "next_cursor": {"index": 1, "afterKey": "", "processed": 5},
        }))
        .expect("next-prefix advance"),
        json!({"ok": true})
    );
    assert_auto_err(
        validate_delivery_advance_op(&json!({
            "prefixes": prefixes,
            "current": {"index": 0, "afterKey": format!("{p0}b"), "processed": 5},
            "next_cursor": {"index": 0, "afterKey": format!("{p0}a"), "processed": 6},
        }))
        .unwrap_err(),
        "AutomationError",
        "invalid_event_cursor",
        "bounded indexed batch",
    );

    // DST-aware IANA timezone formatting in show_task_start_time_op.
    // 2024-01-15T12:00:00Z = 1705320000 (EST -05:00 -> 07:00:00.000-05:00)
    // 2024-07-15T12:00:00Z = 1721044800 (EDT -04:00 -> 08:00:00.000-04:00)
    let winter = show_task_start_time_op(&json!({
        "arguments": {"timezone": "America/New_York"},
        "event": {"kind": "task.started", "occurredAt": 1_705_320_000.0, "evidence": {"startedAt": 1_705_320_000.0}}
    }))
    .expect("winter EST");
    assert_eq!(
        winter["text"],
        json!("任务开始时间：2024-01-15T07:00:00.000-05:00 [America/New_York]")
    );
    let summer = show_task_start_time_op(&json!({
        "arguments": {"timezone": "America/New_York"},
        "event": {"kind": "task.started", "occurredAt": 1_721_044_800.0, "evidence": {"startedAt": 1_721_044_800.0}}
    }))
    .expect("summer EDT");
    assert_eq!(
        summer["text"],
        json!("任务开始时间：2024-07-15T08:00:00.000-04:00 [America/New_York]")
    );
    assert_auto_err(
        show_task_start_time_op(&json!({
            "arguments": {"timezone": "Mars/Olympus"},
            "event": {"kind": "task.started", "occurredAt": 1_705_320_000.0, "evidence": {"startedAt": 1_705_320_000.0}}
        }))
        .unwrap_err(),
        "AutomationError",
        "invalid_action_timezone",
        "IANA timezone",
    );
    assert_auto_err(
        show_task_start_time_op(&json!({
            "arguments": {"timezone": "UTC"},
            "event": {"kind": "task.started", "occurredAt": 1_705_320_001.0, "evidence": {"startedAt": 1_705_320_000.0}}
        }))
        .unwrap_err(),
        "AutomationError",
        "invalid_task_start_evidence",
        "differs from frozen producer evidence",
    );

    // Presentation prefix, target validation, and completed presentations immutability.
    let p_pref = presentation_prefix_op(&json!({
        "owner_prefix": "7:t:", "conversation_id": "conv-1", "attempt_id": "att-1"
    }))
    .expect("presentation prefix");
    assert!(p_pref.as_str().unwrap().starts_with("7:t:"));

    let ev = &job["document"]["event"];
    assert_eq!(
        presentation_validate_target_op(&json!({
            "event": ev,
            "attempt": {
                "attemptId": "att-1", "taskId": "task-1", "turnId": "turn-1",
                "conversationId": "conv-1", "startedAt": 1_700_000_000_000i64
            }
        }))
        .expect("valid presentation target"),
        json!({"ok": true})
    );

    let valid_pres_output = show_task_start_time_op(&json!({
        "arguments": {"timezone": "UTC"},
        "event": ev,
    }))
    .expect("show time for presentation");
    let prev_run = json!({
        "steps": {"s1": {"status": "dispatching", "effectKey": "run-1:s1"}}
    });
    let curr_run = json!({
        "id": "run-1",
        "ownerId": 7,
        "tenantId": "tenant-1",
        "trigger": ev,
        "snapshot": {"steps": [{"id": "s1", "action": "task.show_time"}]},
        "steps": {
            "s1": {
                "status": "succeeded",
                "effectKey": "run-1:s1",
                "arguments": {"timezone": "UTC"},
                "output": valid_pres_output,
            }
        }
    });
    let emitted = completed_presentations_op(&json!({"previous": prev_run, "run": curr_run}))
        .expect("emit presentation");
    assert_eq!(emitted.as_array().unwrap().len(), 1);
    assert_eq!(emitted[0]["stepId"], json!("s1"));

    // Mutating an already-succeeded presentation step is rejected as immutable.
    let mut mutated_run = curr_run.clone();
    mutated_run["steps"]["s1"]["output"]["text"] = json!("tampered");
    let immut_err =
        completed_presentations_op(&json!({"previous": curr_run, "run": mutated_run})).unwrap_err();
    assert_eq!(immut_err.error_type, "ValueError");
    assert_eq!(immut_err.message, "Published time output is immutable");

    // Owned project payload, digest (ignores now_ms), record update, and binding validation.
    let root_path = "/workspace/demo";
    let pid = project_id_for_root(root_path);
    let prefix = format!("7:{}:", &sha256_hex(b"tenant-1")[..32]);
    let proj_payload_1 = json!({
        "user_id": 7,
        "tenant_id": "tenant-1",
        "project_key": format!("{prefix}{pid}"),
        "expected_version": 0,
        "root": root_path,
        "label": "Demo",
        "active": true,
        "now_ms": 1_700_000_000_000i64,
        "request_id": "req-1",
        "actor_subject_id": "user:7",
    });
    let mut proj_payload_2 = proj_payload_1.clone();
    proj_payload_2["now_ms"] = json!(1_700_000_099_000i64);
    assert_eq!(
        project_payload_op(&json!({"payload": proj_payload_1})).expect("valid payload"),
        json!(pid)
    );
    assert_eq!(
        project_digest_op(&json!({"payload": proj_payload_1})).expect("digest 1"),
        project_digest_op(&json!({"payload": proj_payload_2})).expect("digest 2")
    );
    let created_rec = project_record_op(&json!({"payload": proj_payload_1})).expect("create rec");
    let updated_rec = project_record_op(&json!({
        "payload": proj_payload_2,
        "current": {"value": created_rec}
    }))
    .expect("update rec");
    assert_eq!(updated_rec["createdAt"], json!(1_700_000_000_000i64));
    assert_eq!(updated_rec["updatedAt"], json!(1_700_000_099_000i64));
    assert_eq!(
        project_validate_binding_op(&json!({"entity_id": pid, "version": 2, "value": updated_rec}))
            .expect("valid project binding"),
        json!({"ok": true})
    );
}

#[test]
fn approval_authorization_fences_step_transitions_cancel_and_repo_invariants() {
    let write_act = custom_write_action();
    let agent_act = custom_agent_action();
    let show_time = builtin_action("task.show_time");

    // Trigger validation, occurrence determinism, and canonical digest.
    let trig = json!({
        "id": "evt-100",
        "kind": "manual",
        "occurredAt": 1_700_000_000.0,
        "origin": "human",
        "evidence": {"flag": false},
        "automationChain": [],
    });
    assert_eq!(
        validate_trigger_op(&json!({"trigger": trig})).expect("valid trigger"),
        json!({"ok": true})
    );
    let mut deep_trig = trig.clone();
    deep_trig["automationChain"] = json!((0..16).map(|i| format!("rule-{i}")).collect::<Vec<_>>());
    assert_auto_err(
        validate_trigger_op(&json!({"trigger": deep_trig})).unwrap_err(),
        "AutomationError",
        "trigger_depth_exceeded",
        "Trigger lineage exceeds its bound",
    );
    let occ1 = occurrence_id_op(&json!({"definition_id": "d1", "trigger": trig})).expect("occ 1");
    let occ2 = occurrence_id_op(&json!({"definition_id": "d1", "trigger": trig})).expect("occ 2");
    assert_eq!(occ1, occ2);
    assert!(occ1.as_str().unwrap().starts_with("ar_"));
    assert_eq!(
        trigger_digest_op(&json!({"trigger": trig})).expect("trigger digest"),
        canonical_digest_op(&json!({"value": trig})).expect("canon digest")["digest"]
    );

    // Build a manual-approval definition with 2 steps:
    // s1: write action (needs manual approval), s2: conditional step that will be skipped.
    let definition = json!({
        "schemaVersion": 1,
        "id": "approval-rule",
        "name": "Approval Rule",
        "enabled": true,
        "trigger": {"kind": "manual"},
        "steps": [
            {
                "id": "s1",
                "action": "demo.notify",
                "after": [],
                "arguments": {"message": "Deploy"}
            },
            {
                "id": "s2",
                "action": "task.show_time",
                "after": ["s1"],
                "when": {"operator": "eq", "source": {"from": "event", "pointer": "/flag"}, "value": true},
                "arguments": {"timezone": "UTC"}
            }
        ],
        "policy": {
            "maxRuntimeSeconds": 300,
            "maxModelTokens": 0,
            "maxStepAttempts": 2,
            "overlap": "serialize",
            "permissionMode": "manual"
        }
    });
    let registry = json!({
        "demo.notify": write_act.clone(),
        "task.show_time": show_time.clone(),
        "demo.agent_run": agent_act.clone(),
    });
    let prep =
        prepare_definition_op(&json!({"value": definition, "registry_docs": registry})).unwrap();
    let stored = json!({
        "definition": definition,
        "compiled": {
            "digest": prep["digest"],
            "stepOrder": prep["ordered_step_ids"],
            "actions": {"demo.notify": write_act.clone(), "task.show_time": show_time},
        },
        "grant": {"principal": {"kind": "user"}, "approvedBy": "user:1"},
        "updatedAt": 1_700_000_000.0,
    });

    // Recursive trigger (automationChain already contains definition_id) fails closed.
    let mut rec_trig = trig.clone();
    rec_trig["automationChain"] = json!(["approval-rule"]);
    assert_auto_err(
        new_run_op(&json!({
            "now": 1_700_000_000.0,
            "definition_id": "approval-rule",
            "definition_version": 1,
            "stored": stored,
            "trigger": rec_trig,
        }))
        .unwrap_err(),
        "AutomationError",
        "recursive_trigger",
        "cannot consume its own causal event",
    );

    // Start valid run & bind fence 1.
    let run0 = new_run_op(&json!({
        "now": 1_700_000_000.0,
        "definition_id": "approval-rule",
        "definition_version": 1,
        "stored": stored,
        "trigger": trig,
    }))
    .expect("new_run");
    let fence1 = json!({"jobId": "j1", "workerId": "w1", "token": 1});
    let run1 = bind_fence_op(&json!({"now": 1_700_000_001.0, "run": run0, "fence": fence1}))
        .expect("bind fence 1");

    // Fence regression and worker collision fail closed.
    assert_auto_err(
        bind_fence_op(&json!({
            "now": 1_700_000_002.0,
            "run": run1,
            "fence": {"jobId": "j1", "workerId": "w2", "token": 1}
        }))
        .unwrap_err(),
        "AutomationConflict",
        "automation_conflict",
        "One fence cannot belong to two workers",
    );
    assert_auto_err(
        bind_fence_op(&json!({
            "now": 1_700_000_002.0,
            "run": run1,
            "fence": {"jobId": "j2", "workerId": "w1", "token": 2}
        }))
        .unwrap_err(),
        "AutomationConflict",
        "automation_conflict",
        "regressed or changed job identity",
    );

    // prepare_step pauses at waiting_permission for manual write step.
    let paused = prepare_step_op(&json!({
        "now": 1_700_000_002.0,
        "run": run1,
        "fence": fence1,
    }))
    .expect("pause for permission");
    assert_eq!(paused["step_id"], Value::Null);
    assert_eq!(paused["run"]["status"], json!("waiting_permission"));
    assert_eq!(
        paused["run"]["steps"]["s1"]["status"],
        json!("waiting_permission")
    );

    let args_json = canonical_json_utf8(&json!({"message": "Deploy"})).unwrap();
    let act_json = canonical_json_utf8(&write_act).unwrap();
    let approval_payload = json!({
        "step_id": "s1",
        "actor_principal": {"kind": "user", "id": "user:1"},
        "arguments_json": args_json,
        "action_json": act_json,
        "now_ms": 1_700_000_010_000.0,
        "request_id": "app-req-1",
    });

    // Approval request digest ignores now_ms.
    let mut app_p2 = approval_payload.clone();
    app_p2["now_ms"] = json!(1_700_000_099_000.0);
    assert_eq!(
        approval_request_digest_op(&json!({"payload": approval_payload})).unwrap(),
        approval_request_digest_op(&json!({"payload": app_p2})).unwrap()
    );

    // Missing required scope (`demo:write`) fails with PermissionError.
    let perm_err = prepare_approval_op(&json!({
        "run": paused["run"],
        "payload": approval_payload,
        "actor_subject_id": "user:1",
        "actor_scopes": ["automations:read"],
    }))
    .unwrap_err();
    assert_eq!(perm_err.error_type, "PermissionError");
    assert_eq!(perm_err.message, "Missing required scope: demo:write");

    // Tampered arguments_json fails with AutomationConflict.
    let mut tampered_app = approval_payload.clone();
    tampered_app["arguments_json"] = json!("{\"message\":\"Delete\"}");
    assert_auto_err(
        prepare_approval_op(&json!({
            "run": paused["run"],
            "payload": tampered_app,
            "actor_subject_id": "user:1",
            "actor_scopes": ["demo:write"],
        }))
        .unwrap_err(),
        "AutomationConflict",
        "automation_conflict",
        "Reviewed arguments or action changed",
    );

    // Valid approval transitions run back to running & step to pending with approval proof.
    let approved_run = prepare_approval_op(&json!({
        "run": paused["run"],
        "payload": approval_payload,
        "actor_subject_id": "user:1",
        "actor_scopes": ["demo:write"],
    }))
    .expect("approve step");
    assert_eq!(approved_run["status"], json!("running"));
    assert_eq!(approved_run["steps"]["s1"]["status"], json!("pending"));

    // validate_approved_dispatch accepts exact args & rejects tampered args.
    assert_eq!(
        validate_approved_dispatch_op(&json!({
            "state": approved_run["steps"]["s1"],
            "action": write_act,
            "arguments": {"message": "Deploy"},
        }))
        .expect("approved dispatch valid"),
        json!({"ok": true})
    );
    assert_auto_err(
        validate_approved_dispatch_op(&json!({
            "state": approved_run["steps"]["s1"],
            "action": write_act,
            "arguments": {"message": "Tampered"},
        }))
        .unwrap_err(),
        "AutomationError",
        "approval_evidence_changed",
        "Approved action or arguments changed",
    );

    // Dispatch approved step -> s1 becomes dispatching.
    let dispatching = prepare_step_op(&json!({
        "now": 1_700_000_011.0,
        "run": approved_run,
        "fence": fence1,
    }))
    .expect("dispatch approved step");
    assert_eq!(dispatching["step_id"], json!("s1"));
    assert_eq!(
        dispatching["run"]["steps"]["s1"]["status"],
        json!("dispatching")
    );

    // Failover to fence 2 while a write/reconcile step is dispatching moves run to reconciliation_required!
    let fence2 = json!({"jobId": "j1", "workerId": "w2", "token": 2});
    let recon = bind_fence_op(&json!({
        "now": 1_700_000_012.0,
        "run": dispatching["run"],
        "fence": fence2,
    }))
    .expect("reconcile failover");
    assert_eq!(recon["status"], json!("reconciliation_required"));
    assert_eq!(
        recon["steps"]["s1"]["status"],
        json!("reconciliation_required")
    );

    // validate_approval_progress rejects write-step regression back to pending.
    let mut regressed = dispatching["run"].clone();
    regressed["steps"]["s1"]["status"] = json!("pending");
    assert_auto_err(
        validate_approval_progress_op(&json!({
            "current": dispatching["run"],
            "updated": regressed,
        }))
        .unwrap_err(),
        "AutomationError",
        "effect_intent_regressed",
        "cannot become dispatchable again",
    );

    // Record s1 output -> succeeded; next prepare_step evaluates s2's condition (false -> skipped) and settles run!
    let after_s1 = record_output_op(&json!({
        "now": 1_700_000_013.0,
        "run": dispatching["run"],
        "step_id": "s1",
        "output": {"delivered": true},
        "fence": fence1,
    }))
    .expect("record s1 output");
    assert_eq!(after_s1["steps"]["s1"]["status"], json!("succeeded"));

    let settled = prepare_step_op(&json!({
        "now": 1_700_000_014.0,
        "run": after_s1,
        "fence": fence1,
    }))
    .expect("skip s2 and settle");
    assert_eq!(settled["step_id"], Value::Null);
    assert_eq!(settled["run"]["steps"]["s2"]["status"], json!("skipped"));
    assert_eq!(settled["run"]["status"], json!("succeeded"));

    // Record failure on dispatching step: uncertain -> reconciliation_required; non-retryable -> failed.
    let uncertain_fail = record_failure_op(&json!({
        "now": 1_700_000_015.0,
        "run": dispatching["run"],
        "step_id": "s1",
        "error": {"code": "timeout", "message": "network drop"},
        "retryable": true,
        "uncertain": true,
        "fence": fence1,
    }))
    .expect("uncertain failure");
    assert_eq!(uncertain_fail["status"], json!("reconciliation_required"));
    assert_eq!(
        uncertain_fail["steps"]["s1"]["status"],
        json!("reconciliation_required")
    );

    let hard_fail = record_failure_op(&json!({
        "now": 1_700_000_015.0,
        "run": dispatching["run"],
        "step_id": "s1",
        "error": {"code": "rejected", "message": "bad payload"},
        "retryable": false,
        "uncertain": false,
        "fence": fence1,
    }))
    .expect("terminal failure");
    assert_eq!(hard_fail["status"], json!("failed"));
    assert_eq!(hard_fail["steps"]["s1"]["status"], json!("failed"));

    // Cancel while s1 is dispatching moves run to cancelling and cancels pending s2; empty reason rejected.
    assert_auto_err(
        request_cancel_op(&json!({
            "now": 1_700_000_016.0,
            "run": dispatching["run"],
            "reason": "",
        }))
        .unwrap_err(),
        "AutomationError",
        "invalid_cancel_reason",
        "bounded reason",
    );
    let cancelling = request_cancel_op(&json!({
        "now": 1_700_000_016.0,
        "run": dispatching["run"],
        "reason": "owner_stop",
    }))
    .expect("request cancel");
    assert_eq!(cancelling["status"], json!("cancelling"));
    assert_eq!(cancelling["steps"]["s2"]["status"], json!("cancelled"));

    // Finishing the active step on a cancelling run settles the run to cancelled.
    let cancelled = record_output_op(&json!({
        "now": 1_700_000_017.0,
        "run": cancelling,
        "step_id": "s1",
        "output": {"delivered": true},
        "fence": fence1,
    }))
    .expect("settle cancelling run");
    assert_eq!(cancelled["status"], json!("cancelled"));

    // Deadline exceeded in prepare_step cancels the run automatically.
    let expired = prepare_step_op(&json!({
        "now": 1_700_001_000.0,
        "run": approved_run,
        "fence": fence1,
    }))
    .expect("deadline cancel");
    assert_eq!(expired["step_id"], Value::Null);
    assert_eq!(expired["run"]["status"], json!("cancelled"));
    assert_eq!(expired["run"]["cancelReason"], json!("deadline_exceeded"));

    // Repo helpers & views (definition_view_op + run_view_op).
    let pref = repo_prefix_op(&json!({"owner_id": 7, "tenant": "t1"})).expect("repo prefix");
    let key = repo_key_op(&json!({"prefix": pref, "entity_id": "run-1"})).expect("repo key");
    assert!(key.as_str().unwrap().starts_with(pref.as_str().unwrap()));
    assert_auto_err(
        repo_key_op(&json!({"prefix": pref, "entity_id": "../escape"})).unwrap_err(),
        "AutomationError",
        "invalid_entity_id",
        "Invalid automation entity id",
    );
    let put = repo_prepare_put_op(&json!({
        "kind": "run",
        "prefix": pref,
        "owner_id": 7,
        "tenant_id": "t1",
        "entity_id": "run-1",
        "expected_version": 0,
        "value": {"status": "queued"},
    }))
    .expect("repo prepare put");
    assert_eq!(put["key"], key);
    assert!(put["command_id"]
        .as_str()
        .unwrap()
        .starts_with("automation:"));
    let decoded = repo_decode_op(&json!({
        "owner_id": 7,
        "tenant_id": "t1",
        "entity_id": "run-1",
        "row": {"version": 1, "value": put["document"]},
    }))
    .expect("repo decode");
    assert_eq!(decoded["id"], json!("run-1"));
    assert_eq!(decoded["version"], json!(1));
    assert_eq!(
        repo_decode_op(
            &json!({"owner_id": 7, "tenant_id": "t1", "entity_id": "run-1", "row": null})
        )
        .expect("null row returns null"),
        Value::Null
    );

    // Wrong owner during decode fails with automation_storage_integrity.
    assert_auto_err(
        repo_decode_op(&json!({
            "owner_id": 8,
            "tenant_id": "t1",
            "entity_id": "run-1",
            "row": {"version": 1, "value": put["document"]},
        }))
        .unwrap_err(),
        "AutomationError",
        "automation_storage_integrity",
        "Invalid automation record identity",
    );

    let mut retired_stored = stored.clone();
    retired_stored["deleted"] = json!(true);
    assert_eq!(
        definition_view_op(&json!({"id": "approval-rule", "version": 2, "value": retired_stored}))
            .expect("retired view")["status"],
        json!("retired")
    );
    let mut draft_stored = stored.clone();
    draft_stored.as_object_mut().unwrap().remove("grant");
    assert_eq!(
        definition_view_op(&json!({"id": "approval-rule", "version": 2, "value": draft_stored}))
            .expect("draft view")["status"],
        json!("draft")
    );
    let mut paused_stored = stored;
    paused_stored["definition"]["enabled"] = json!(false);
    assert_eq!(
        definition_view_op(&json!({"id": "approval-rule", "version": 2, "value": paused_stored}))
            .expect("paused view")["status"],
        json!("paused")
    );
    let rview = run_view_op(&json!({"id": "r-1", "version": 3, "value": settled["run"]}))
        .expect("run view");
    assert_eq!(rview["status"], json!("succeeded"));
    assert_eq!(rview["revision"], json!(3));
}

#[test]
fn approval_canonical_digest_top_level_source_and_grant_principal_hardening() {
    let show_time = builtin_action("task.show_time");

    // 1. Float representation mismatch (`0.00001` vs `1e-05`) MUST NOT wedge approval dispatch.
    let action_doc = json!({
        "id": "demo.tune",
        "version": 1,
        "effect": "write",
        "recovery": "reconcile",
        "requiredScopes": ["demo:write"],
        "input": {
            "type": "object",
            "additionalProperties": false,
            "required": ["lr"],
            "properties": {"lr": {"type": "number"}}
        },
        "output": {
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }
    });
    let args = json!({"lr": 0.00001});
    let run = json!({
        "status": "waiting_permission",
        "deadlineAt": 9_999_999_999.0,
        "snapshot": {
            "policy": {"permissionMode": "manual"},
            "steps": [{"id": "s1", "action": "demo.tune"}]
        },
        "actions": {"demo.tune": action_doc},
        "steps": {
            "s1": {
                "status": "waiting_permission",
                "arguments": args,
                "effectKey": "eff-1"
            }
        }
    });
    let approved = prepare_approval_op(&json!({
        "run": run,
        "actor_subject_id": "user:1",
        "actor_scopes": ["demo:write"],
        "payload": {
            "request_id": "req-1",
            "step_id": "s1",
            "now_ms": 1_000_000,
            "actor_principal": {"kind": "user"},
            // Non-canonical float syntax (1e-05 vs 0.00001) & extra whitespace.
            "arguments_json": "{ \"lr\" : 0.00001 }",
            "action_json": serde_json::to_string(&action_doc).unwrap()
        }
    }))
    .expect("prepare approval with non-canonical float string");
    validate_approved_dispatch_op(&json!({
        "state": approved["steps"]["s1"],
        "action": action_doc,
        "arguments": args
    }))
    .expect("approved dispatch must validate against canonical digest");

    // 2. Top-level `$source` in step.arguments cannot bypass action input schema validation.
    let top_level_source_def = json!({
        "schemaVersion": 1,
        "id": "bypass-attempt",
        "name": "Bypass Attempt",
        "enabled": true,
        "trigger": {"kind": "event", "event": "task.started", "scope": "human"},
        "policy": {
            "maxRuntimeSeconds": 60,
            "maxModelTokens": 0,
            "overlap": "serialize",
            "permissionMode": "manual"
        },
        "steps": [{
            "id": "s1",
            "action": "demo.tune",
            "after": [],
            "arguments": {"$source": {"from": "event", "pointer": "/payload"}}
        }]
    });
    let err = prepare_definition_op(&json!({
        "value": top_level_source_def,
        "registry_docs": {"demo.tune": action_doc}
    }))
    .unwrap_err();
    assert_eq!(err.code(), Some("invalid_action_arguments"));

    // 3. publication_validate_op rejects null / empty / under-scoped grant.principal.
    let pub_def = json!({
        "schemaVersion": 1,
        "id": "pub-guard",
        "name": "Pub Guard",
        "enabled": true,
        "trigger": {"kind": "event", "event": "task.started", "scope": "human"},
        "policy": {
            "maxRuntimeSeconds": 60,
            "maxModelTokens": 0,
            "overlap": "serialize",
            "permissionMode": "manual"
        },
        "steps": [{"id": "s1", "action": "task.show_time", "after": [], "arguments": {}}]
    });
    let pub_prep = prepare_definition_op(&json!({
        "value": pub_def,
        "registry_docs": {"task.show_time": show_time}
    }))
    .unwrap();
    let pub_actions = json!({"task.show_time": show_time});
    for bad_principal in [
        json!(null),
        json!({}),
        json!("user:1"),
        json!({"kind": "user", "scopes": ["automations:read"]}),
    ] {
        let bad_rec = json!({
            "definition": pub_def,
            "compiled": {
                "digest": pub_prep["digest"],
                "stepOrder": pub_prep["ordered_step_ids"],
                "actions": pub_actions,
            },
            "grant": {"principal": bad_principal, "approvedBy": "user:7"}
        });
        assert!(
            publication_validate_op(&json!({
                "record": bad_rec,
                "definition_json": canonical_json_utf8(&pub_def).unwrap(),
                "actions_json": canonical_json_utf8(&pub_actions).unwrap(),
            }))
            .is_err(),
            "expected invalid_publication for principal={bad_principal}"
        );
    }
}
