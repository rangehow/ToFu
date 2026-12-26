use super::*;

#[test]
fn fresh_recovery_retires_only_reasoning_compaction_and_origin_items() {
    let msgs = vec![
        json!({"role": "user", "content": "hi"}),
        json!({
            "role": "assistant",
            "content": "ok",
            "_responses_items": [
                {"type": "reasoning", "id": "r1"},
                {"type": "compaction", "id": "c1"},
                {"type": "tofu_state_origin", "id": "o1"},
                {"type": "function_call", "id": "f1"}
            ]
        }),
    ];
    let out = fresh_recovery_model_messages(&msgs, "tofu_state_origin");
    assert_eq!(out[1]["_responses_items"].as_array().unwrap().len(), 1);
    assert_eq!(out[1]["_responses_items"][0]["type"], "function_call");

    let props = json!({
        "maxTokens": {"minimum": 1, "maximum": 100000, "default": 40000},
        "maxToolCalls": {"minimum": 1, "maximum": 100, "default": 20},
        "durationSeconds": {"minimum": 1, "maximum": 600, "default": 120}
    });
    let preview = finalize_recovery_preview(
        "c1",
        "t1",
        3,
        json!({}).as_object().unwrap(),
        json!({}).as_object().unwrap(),
        props.as_object().unwrap(),
        Some(1000),
        2000,
        "not_applicable",
        json!({"maxTokens": 1}).as_object().unwrap(),
    );
    assert_eq!(preview["state"], "ready");
    assert_eq!(preview["reason"], "ready");
}

#[test]
fn fresh_recovery_removes_empty_responses_items_and_preserves_non_assistant() {
    let msgs = vec![
        Value::Null,
        json!({"role": "user", "_responses_items": [{"type": "reasoning"}]}),
        json!({
            "role": "assistant",
            "content": "only reasoning",
            "_responses_items": [
                {"type": "reasoning"},
                {"type": "compaction"},
                {"type": "origin_t"}
            ]
        }),
        json!({"role": "assistant", "content": "plain"}),
    ];
    let out = fresh_recovery_model_messages(&msgs, "origin_t");
    assert_eq!(out[0], Value::Null);
    assert_eq!(out[1]["_responses_items"], json!([{"type": "reasoning"}]));
    assert!(out[2].get("_responses_items").is_none());
    assert_eq!(out[3], msgs[3]);
}

#[test]
fn output_reserve_continuation_prompt_and_budget_limits() {
    assert_eq!(output_reserve(json!({}).as_object().unwrap()), 4096);
    assert_eq!(
        output_reserve(json!({"maxTokens": 0}).as_object().unwrap()),
        4096
    );
    assert_eq!(
        output_reserve(json!({"maxTokens": -5}).as_object().unwrap()),
        4096
    );
    assert_eq!(
        output_reserve(json!({"maxTokens": 8192.0}).as_object().unwrap()),
        4096
    );
    assert_eq!(
        output_reserve(json!({"maxTokens": 8192}).as_object().unwrap()),
        8192
    );

    let no_obj = continuation_prompt("");
    assert!(!no_obj.contains("原任务（已保存的用户要求"));
    let with_obj = continuation_prompt("finish migration");
    assert!(with_obj.contains("finish migration"));

    let props = json!({
        "maxTokens": {"default": 10000, "maximum": 50000},
        "maxToolCalls": {"default": 20},
        "durationSeconds": {"default": 300}
    });
    // Input sizing scales to 2*(input+reserve), clamped by maximum, then tightened by executionLimits.
    let cfg = json!({
        "maxTokens": 4000,
        "executionLimits": {
            "max_tokens": 18000,
            "max_tool_calls": 5,
            "deadline": 1050.2
        }
    });
    let attempt = json!({"createdAt": 1_000_000.0});
    let budget = compute_budget(
        cfg.as_object().unwrap(),
        attempt.as_object().unwrap(),
        props.as_object().unwrap(),
        10_000,
    );
    // 2*(10000+4000)=28000 -> capped by executionLimits.max_tokens=18000; deadline-created = 50.2 -> ceil=51.
    assert_eq!(budget["maxTokens"], 18000);
    assert_eq!(budget["maxToolCalls"], 5);
    assert_eq!(budget["durationSeconds"], 51);

    // Past deadline clamps durationSeconds to at least 1.
    let past_cfg = json!({"executionLimits": {"deadline": 500.0}});
    let past_budget = compute_budget(
        past_cfg.as_object().unwrap(),
        attempt.as_object().unwrap(),
        props.as_object().unwrap(),
        100,
    );
    assert_eq!(past_budget["durationSeconds"], 1);
}

#[test]
fn scan_operations_confirmed_distinguishes_confirmed_inspection_and_unconfirmed() {
    let schemas = json!({
        "ToolExecutionEffect": {
            "type": "object",
            "required": ["state"],
            "properties": {"state": {"type": "string"}}
        }
    });
    let set = CompiledSchemaSet::compile(schemas.as_object().unwrap());

    // Safe confirmed projection: read_only effect, returned effect, done tool, completed program, not_started spawn.
    let safe = json!({
        "toolRounds": [
            {"toolName": "read_files", "toolCallId": "c1", "status": "done"},
            {"toolName": "write_file", "toolCallId": "c2", "status": "done", "executionEffect": {"state": "returned"}},
            {"toolName": "search", "toolCallId": "c3", "status": "error", "executionEffect": {"state": "running", "recovery": "read_only"}},
            {"toolName": "spawn_agents", "toolCallId": "c4", "status": "rejected", "executionEffect": {"state": "not_started"}}
        ],
        "programRuns": [
            {"_programSynthetic": true, "programStatus": "completed"}
        ]
    });
    assert_eq!(
        scan_operations_confirmed(safe.as_object().unwrap(), Some(&set)),
        json!({"status": "confirmed"})
    );

    // Uncertain effect WITH operationId yields needs_inspection with pendingOperationIds.
    let inspect = json!({
        "toolRounds": [{
            "toolName": "write_file",
            "toolCallId": "c1",
            "status": "running",
            "executionEffect": {"state": "dispatched", "operationId": "op-42"}
        }]
    });
    let res = scan_operations_confirmed(inspect.as_object().unwrap(), Some(&set));
    assert_eq!(res["status"], "needs_inspection");
    assert_eq!(res["pendingOperationIds"], json!(["op-42"]));
    assert_eq!(res["effectRows"].as_array().unwrap().len(), 1);

    // Error round with inspection flag also yields needs_inspection.
    let err_inspect = json!({
        "toolRounds": [{
            "toolName": "write_file",
            "toolCallId": "c1",
            "status": "error",
            "executionEffect": {"state": "returned", "inspection": true, "operationId": "op-99"}
        }]
    });
    let res2 = scan_operations_confirmed(err_inspect.as_object().unwrap(), Some(&set));
    assert_eq!(res2["status"], "needs_inspection");
    assert_eq!(res2["pendingOperationIds"], json!(["op-99"]));

    // Every unsafe condition fails closed as unconfirmed.
    for bad_proj in [
        // Invalid schema on executionEffect.
        json!({"toolRounds": [{"toolName": "write_file", "executionEffect": {"state": 123}}]}),
        // Uncertain effect without operationId.
        json!({"toolRounds": [{"toolName": "write_file", "executionEffect": {"state": "dispatched"}}]}),
        // Occurrence without effect and non-terminal status.
        json!({"toolRounds": [{"toolName": "read_files", "toolCallId": "c1", "status": "running"}]}),
        // Synthetic program still running.
        json!({"programRuns": [{"_programSynthetic": true, "programStatus": "running"}]}),
        // Background command exitCode.
        json!({"toolRounds": [{"exitCode": "background"}]}),
        // Spawn tool that already started (even nested under children).
        json!({"toolRounds": [{"children": [{"toolName": "spawn_agents", "executionEffect": {"state": "returned"}}]}]}),
        // Swarm snapshot present.
        json!({"_programRuns": [{"_swarmSnapshot": {"members": []}}]}),
    ] {
        assert_eq!(
            scan_operations_confirmed(bad_proj.as_object().unwrap(), Some(&set)),
            json!({"status": "unconfirmed"}),
            "expected unconfirmed for {bad_proj}"
        );
    }
}

#[test]
fn prepare_recovery_base_finalize_and_confirmed_recovery_enforce_gates() {
    let props = json!({
        "maxTokens": {"default": 20000, "maximum": 100000},
        "maxToolCalls": {"default": 15},
        "durationSeconds": {"default": 90}
    });
    let source = json!({
        "turnId": "t1",
        "actor": "assistant",
        "status": "interrupted",
        "projectionRevision": 5,
        "projection": {"usageComplete": false}
    });
    let attempt = json!({
        "turnId": "t1",
        "conversationId": "c1",
        "status": "interrupted",
        "config": {
            "modelRef": {"model_id": "claude-sonnet"},
            "temperature": 0.2,
            "autopilot": true,
            "activeFlow": "goal",
            "planMode": true,
            "_secretKey": "must-not-forward",
            "_goalObjective": "complete task"
        }
    });
    let base = prepare_recovery_base(
        source.as_object().unwrap(),
        attempt.as_object().unwrap(),
        "c1",
        "t1",
        props.as_object().unwrap(),
    );
    assert_eq!(base["preliminaryReason"], "check_operations");
    assert_eq!(base["model"], "claude-sonnet");
    assert_eq!(base["forward"]["autopilot"], false);
    assert_eq!(base["forward"]["activeFlow"], "");
    assert_eq!(base["forward"]["planMode"], false);
    assert_eq!(base["forward"]["temperature"], 0.2);
    assert!(base["forward"].get("_secretKey").is_none());

    // Not applicable when usageComplete is true or actor is human.
    let mut complete_src = source.clone();
    complete_src["projection"]["usageComplete"] = json!(true);
    assert_eq!(
        prepare_recovery_base(
            complete_src.as_object().unwrap(),
            attempt.as_object().unwrap(),
            "c1",
            "t1",
            props.as_object().unwrap()
        )["preliminaryReason"],
        "not_applicable"
    );

    // Configuration unavailable when model missing or attempt turnId mismatches.
    let mut wrong_turn_att = attempt.clone();
    wrong_turn_att["turnId"] = json!("t-other");
    assert_eq!(
        prepare_recovery_base(
            source.as_object().unwrap(),
            wrong_turn_att.as_object().unwrap(),
            "c1",
            "t1",
            props.as_object().unwrap()
        )["preliminaryReason"],
        "configuration_unavailable"
    );

    // finalize_recovery_preview detects budget_insufficient and None fallback.
    let tight_props = json!({"maxTokens": {"default": 100, "maximum": 100}});
    let insuf = finalize_recovery_preview(
        "c1",
        "t1",
        5,
        json!({}).as_object().unwrap(),
        json!({}).as_object().unwrap(),
        tight_props.as_object().unwrap(),
        Some(500),
        4096,
        "unconfirmed",
        json!({"maxTokens": 0}).as_object().unwrap(),
    );
    assert_eq!(insuf["state"], "blocked");
    assert_eq!(insuf["reason"], "budget_insufficient");

    let fallback = finalize_recovery_preview(
        "c1",
        "t1",
        5,
        json!({}).as_object().unwrap(),
        json!({}).as_object().unwrap(),
        props.as_object().unwrap(),
        None,
        4096,
        "operations_unconfirmed",
        json!({"maxTokens": 0}).as_object().unwrap(),
    );
    assert_eq!(fallback["state"], "blocked");
    assert_eq!(fallback["reason"], "operations_unconfirmed");
    assert_eq!(fallback["budget"]["maxTokens"], 1);

    // build_confirmed_recovery enforces revision CAS, ready state, and budget match.
    let ready_preview = finalize_recovery_preview(
        "c1",
        "t1",
        5,
        json!({}).as_object().unwrap(),
        json!({}).as_object().unwrap(),
        props.as_object().unwrap(),
        Some(1000),
        4096,
        "not_applicable",
        json!({}).as_object().unwrap(),
    );
    let plan_cfg = base["forward"].as_object().unwrap();

    assert_eq!(
        build_confirmed_recovery(
            source.as_object().unwrap(),
            ready_preview.as_object().unwrap(),
            plan_cfg,
            "complete task",
            json!({"expectedProjectionRevision": 4, "budget": ready_preview["budget"]})
                .as_object()
                .unwrap(),
            1000.0
        ),
        Err((
            "projection_conflict".to_owned(),
            "Saved progress changed. Check recovery again.".to_owned()
        ))
    );
    assert_eq!(
        build_confirmed_recovery(
            source.as_object().unwrap(),
            fallback.as_object().unwrap(),
            plan_cfg,
            "complete task",
            json!({"expectedProjectionRevision": 5, "budget": fallback["budget"]})
                .as_object()
                .unwrap(),
            1000.0
        ),
        Err((
            "usage_recovery_blocked".to_owned(),
            "operations_unconfirmed".to_owned()
        ))
    );
    assert_eq!(
        build_confirmed_recovery(
            source.as_object().unwrap(),
            ready_preview.as_object().unwrap(),
            plan_cfg,
            "complete task",
            json!({"expectedProjectionRevision": 5, "budget": {"maxTokens": 1}})
                .as_object()
                .unwrap(),
            1000.0
        ),
        Err((
            "usage_recovery_budget_changed".to_owned(),
            "Check the new budget again.".to_owned()
        ))
    );

    let confirmed = build_confirmed_recovery(
        source.as_object().unwrap(),
        ready_preview.as_object().unwrap(),
        plan_cfg,
        "complete task",
        json!({"expectedProjectionRevision": 5, "budget": ready_preview["budget"]})
            .as_object()
            .unwrap(),
        1000.0,
    )
    .unwrap();
    assert_eq!(confirmed["config"]["executionLimits"]["max_tokens"], 20000);
    assert_eq!(confirmed["config"]["executionLimits"]["max_tool_calls"], 15);
    assert_eq!(confirmed["config"]["executionLimits"]["deadline"], 1090.0);
    assert_eq!(
        confirmed["projection"]["usageRecovery"]["sourceTurnId"],
        "t1"
    );
    assert_eq!(
        confirmed["projection"]["usageRecovery"]["sourceProjectionRevision"],
        5
    );
    assert!(confirmed["projection"]["content"]
        .as_str()
        .unwrap()
        .contains("complete task"));
}

#[test]
fn spawn_subagent_and_delegate_project_work_require_operation_confirmation() {
    for tool_name in ["spawn_subagent", "delegate_project_work"] {
        let proj = json!({
            "toolRounds": [{
                "toolCallId": "tc-1",
                "toolName": tool_name,
                "status": "done"
            }]
        });
        let scan = scan_operations_confirmed(proj.as_object().unwrap(), None);
        assert_eq!(
            scan["status"], "unconfirmed",
            "{tool_name} must be treated as a spawn tool requiring operation confirmation"
        );
    }
}
