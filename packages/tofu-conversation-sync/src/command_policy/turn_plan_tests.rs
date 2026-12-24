use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use super::*;

#[test]
fn steer_quotes_and_title_strip_match_python() {
    assert_eq!(
        steer_text_with_reply_quotes("go", Some(&json!(["line1\nline2", "   ", "q2"]))),
        "> line1\n> line2\n\n> q2\n\ngo"
    );
    let defs = prepare_create_turn_defaults(
        Some(&json!({"settings": {"theme": "dark", "_secret": 1}})),
        &json!({"autopilot": true}).as_object().unwrap().clone(),
        Some(&json!({"text": "<nt>Hello</nt> <NOTRANSLATE>World</NOTRANSLATE>"})),
        false,
        &["_secret".to_owned()].into_iter().collect(),
    )
    .unwrap();
    assert_eq!(defs["title"], "Hello World");
    assert!(defs["settings"].get("_secret").is_none());
    assert_eq!(defs["settings"]["autopilotEnabled"], true);
}

#[test]
fn phase2_planners_and_preserved_plan_fields() {
    let p2 = plan_create_turn_phase2(
        json!({
            "data": {"laneId": "main", "actor": "assistant", "kind": "reply"},
            "config": {"autopilot": true},
            "command_id": "cmd-2",
            "request_started_at": 100.0,
            "input_has_goal_continuation": true,
            "trusted_goal_objective": "ship it",
            "trusted_goal_recovery_source": "run-1",
            "trusted_goal_recovery_abort_after": 80.0,
            "raw_defaults": {"settings": {"theme": "dark", "_secret": 1}},
            "private_setting_keys": ["_secret"],
            "output_actor_override": "planner",
            "output_kind_override": "plan",
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(p2["guards"]["cancellationStartedAt"], 80.0);
    assert_eq!(p2["guards"]["strictLane"], true);
    assert_eq!(p2["outputActor"], "planner");
    assert_eq!(p2["outputKind"], "plan");
    assert_eq!(p2["pairKwargs"]["command_id"], "cmd-2");
    assert_eq!(p2["pairKwargs"]["require_lane_idle"], true);
    assert!(p2["conversationDefaults"]["settings"]
        .get("_secret")
        .is_none());

    let qd = plan_queued_delivery(
        json!({
            "data": {"laneId": "branch-1"},
            "raw_message": {"text": "next"},
            "input_projection": {"content": "next", "_goalContinuation": true},
            "steer_fallback_reason": "inbox_tombstoned",
            "trusted_goal_objective": true,
            "kind_goal": "goal_continuation",
            "kind_real": "real",
            "queue_id": "q-1",
            "now_ms": 1234,
            "command_id": "cmd-q",
            "output_actor": "assistant",
            "output_kind": "reply",
            "request_started_at": 10.0,
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(qd["kwargs"]["queue_binding"]["kind"], "goal_continuation");
    assert_eq!(
        qd["kwargs"]["queue_binding"]["message"]["_steerFallback"],
        true
    );

    let ctx = plan_task_start_context("c1", Some(&json!("t1")), Some(&json!("a1")), 7);
    assert_eq!(ctx["timingIdentity"]["user_id"], 7);
    assert_eq!(ctx["readTask"]["id"], "conversation-context:a1");

    let preserved = extract_preserved_plan_fields(Some(&json!({
        "proposedPlan": {"id": "p1"},
        "planExecution": {"status": "ok"},
        "other": 1
    })));
    assert_eq!(preserved.len(), 2);
    assert!(preserved.contains_key("proposedPlan"));
    assert!(preserved.contains_key("planExecution"));
}

#[test]
fn owner_discard_routing_envelopes_scrubbing_and_create_turn_validation() {
    // durable_dispatch_config clamps negative timestamps to 0.
    let dur_neg = durable_dispatch_config(&Map::new(), -5.0);
    assert_eq!(
        dur_neg[ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY],
        0
    );
    let dur_pos = durable_dispatch_config(&Map::new(), 12.345);
    assert_eq!(
        dur_pos[ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY],
        12345
    );

    // owner_discard_acknowledgement enforces ownership and nonempty string Turn ids.
    assert_eq!(owner_discard_acknowledgement(&Map::new(), false), Ok(None));
    assert_eq!(
        owner_discard_acknowledgement(
            json!({"discardLaterTurnIds": ["t2"]}).as_object().unwrap(),
            false
        ),
        Err((
            "discardLaterTurnIds".to_owned(),
            "Only the owner's own request can discard later Turns".to_owned()
        ))
    );
    for bad in [
        json!({"discardLaterTurnIds": "t2"}),
        json!({"discardLaterTurnIds": [""]}),
        json!({"discardLaterTurnIds": [42]}),
    ] {
        assert_eq!(
            owner_discard_acknowledgement(bad.as_object().unwrap(), true),
            Err((
                "discardLaterTurnIds".to_owned(),
                "discardLaterTurnIds must list Turn ids".to_owned()
            ))
        );
    }
    assert_eq!(
        owner_discard_acknowledgement(
            json!({"discardLaterTurnIds": ["t2", "t3"]})
                .as_object()
                .unwrap(),
            true
        ),
        Ok(Some(vec!["t2".to_owned(), "t3".to_owned()]))
    );

    // model_routing_error_envelope_spec covers all 4 routing kinds + fallback and prefers modelRef.model_id.
    let cfg = json!({"model": "fallback-m", "modelRef": {"model_id": "pinned-m"}});
    for kind in [
        "model_route_unavailable",
        "model_registration_incomplete",
        "model_identity_pending",
        "model_not_found",
    ] {
        let env = model_routing_error_envelope_spec(kind, "raw-detail", cfg.as_object().unwrap());
        assert_eq!(env["kind"], "envelope");
        assert_eq!(env["errorType"], "task_start_failed");
        assert_eq!(env["kwargs"]["model"], "pinned-m");
        assert!(env["kwargs"]["detail"].as_str().unwrap().starts_with(kind));
    }
    assert_eq!(
        model_routing_error_envelope_spec(
            "other",
            "raw",
            json!({"model": "m1"}).as_object().unwrap()
        ),
        json!({"kind": "fallback", "model": "m1"})
    );

    // scrub_create_turn_config strips internal goal/dispatch/translation keys while keeping user keys.
    let scrubbed = scrub_create_turn_config(
        json!({
            "model": "m1",
            "_dispatchRequestStartedAtMs": 100,
            "_goalObjective": "x",
            "_goalRunId": "r1",
            "_goalRecoverySourceRunId": "r0",
            "_deferredInputTranslation": true
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(Value::Object(scrubbed), json!({"model": "m1"}));

    // validate_create_turn_input checks commandId, config object, and config.model string.
    assert_eq!(
        validate_create_turn_input(json!({}).as_object().unwrap()),
        Err(("commandId".to_owned(), "commandId required".to_owned()))
    );
    assert_eq!(
        validate_create_turn_input(
            json!({"commandId": "c1", "config": "bad"})
                .as_object()
                .unwrap()
        ),
        Err(("config".to_owned(), "config object required".to_owned()))
    );
    assert_eq!(
        validate_create_turn_input(
            json!({"commandId": "c1", "config": {"model": {"id": "x"}}})
                .as_object()
                .unwrap()
        ),
        Err((
            "config.model".to_owned(),
            "config.model must be a model ID string; pass a structured reference as config.modelRef".to_owned()
        ))
    );
    assert_eq!(
        validate_create_turn_input(
            json!({"commandId": "c1", "config": {"model": null}})
                .as_object()
                .unwrap()
        ),
        Ok("c1".to_owned())
    );

    // Long titles truncate at 60 chars with ellipsis; existing title is preserved.
    let long_text = "a".repeat(80);
    let defs = prepare_create_turn_defaults(
        Some(&json!({})),
        &Map::new(),
        Some(&json!({"text": long_text})),
        true,
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(defs["title"], format!("{}...", "a".repeat(60)));
    assert_eq!(defs["settings"]["planMode"], true);
    assert!(
        prepare_create_turn_defaults(None, &Map::new(), None, false, &BTreeSet::new()).is_none()
    );
}

#[test]
fn append_settled_turn_and_execute_plan_enforce_authority_and_cas() {
    let reserved: BTreeSet<String> = ["_internal"].into_iter().map(str::to_owned).collect();
    let private: BTreeSet<String> = ["_secret"].into_iter().map(str::to_owned).collect();

    // normalize_append_settled_turn rejects missing fields and bad shapes.
    assert_eq!(
        normalize_append_settled_turn(json!({}).as_object().unwrap(), &reserved, &private),
        Err(("commandId".to_owned(), "commandId required".to_owned()))
    );
    assert_eq!(
        normalize_append_settled_turn(
            json!({"commandId": "c1"}).as_object().unwrap(),
            &reserved,
            &private
        ),
        Err(("actor".to_owned(), "actor required".to_owned()))
    );
    assert_eq!(
        normalize_append_settled_turn(
            json!({"commandId": "c1", "actor": "human", "projection": 5})
                .as_object()
                .unwrap(),
            &reserved,
            &private
        ),
        Err((
            "projection".to_owned(),
            "projection object required".to_owned()
        ))
    );
    assert_eq!(
        normalize_append_settled_turn(
            json!({"commandId": "c1", "actor": "human", "projection": {}, "settlement": 1})
                .as_object()
                .unwrap(),
            &reserved,
            &private
        ),
        Err((
            "settlement".to_owned(),
            "settlement object required".to_owned()
        ))
    );
    assert_eq!(
        normalize_append_settled_turn(
            json!({"commandId": "c1", "actor": "human", "projection": {}, "conversation": []})
                .as_object()
                .unwrap(),
            &reserved,
            &private
        ),
        Err((
            "conversation".to_owned(),
            "conversation object required".to_owned()
        ))
    );

    // Human turns strip both proposedPlan and planExecution; assistant turns keep proposedPlan only.
    let human_norm = normalize_append_settled_turn(
        json!({
            "commandId": "c1",
            "actor": "human",
            "projection": {"content": "hi", "proposedPlan": {"planId": "p1"}, "planExecution": {"x": 1}, "_internal": true},
            "conversation": {"settings": {"theme": "dark", "_secret": 1}}
        })
        .as_object()
        .unwrap(),
        &reserved,
        &private,
    )
    .unwrap();
    assert_eq!(human_norm["projection"], json!({"content": "hi"}));
    assert_eq!(
        human_norm["conversationDefaults"],
        json!({"settings": {"theme": "dark"}})
    );
    assert_eq!(human_norm["kind"], "ingested");
    assert_eq!(human_norm["status"], "completed");
    assert_eq!(human_norm["laneId"], "main");

    let asst_norm = normalize_append_settled_turn(
        json!({
            "commandId": "c2",
            "actor": "assistant",
            "projection": {"content": "plan", "proposedPlan": {"planId": "p1"}, "planExecution": {"x": 1}}
        })
        .as_object()
        .unwrap(),
        &reserved,
        &private,
    )
    .unwrap();
    assert_eq!(
        asst_norm["projection"]["proposedPlan"],
        json!({"planId": "p1"})
    );
    assert!(asst_norm["projection"].get("planExecution").is_none());

    // execute_plan request + source validation + config scrubbing + turn args.
    assert_eq!(
        validate_execute_plan_request(json!({}).as_object().unwrap()),
        Err(("commandId".to_owned(), "commandId required".to_owned()))
    );
    assert_eq!(
        validate_execute_plan_request(json!({"commandId": "c1"}).as_object().unwrap()),
        Err((
            "expectedProjectionRevision".to_owned(),
            "expectedProjectionRevision required".to_owned()
        ))
    );
    assert_eq!(
        validate_execute_plan_request(
            json!({"commandId": "c1", "expectedProjectionRevision": 2})
                .as_object()
                .unwrap()
        ),
        Err(("planId".to_owned(), "planId required".to_owned()))
    );
    assert_eq!(
        validate_execute_plan_request(
            json!({"commandId": "c1", "expectedProjectionRevision": 2, "planId": "p1", "contextMode": "bogus"})
                .as_object()
                .unwrap()
        ),
        Err((
            "contextMode".to_owned(),
            "contextMode must be current or fresh".to_owned()
        ))
    );
    assert_eq!(
        validate_execute_plan_request(
            json!({"commandId": "c1", "expectedProjectionRevision": 2, "planId": "p1", "contextMode": "fresh", "config": 9})
                .as_object()
                .unwrap()
        ),
        Err(("config".to_owned(), "config object required".to_owned()))
    );
    let req_ok = validate_execute_plan_request(
        json!({"commandId": "c1", "expectedProjectionRevision": 2, "planId": "p1", "contextMode": "current"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(req_ok["contextMode"], "current");

    let good_src = json!({
        "projectionRevision": 3,
        "actor": "planner",
        "status": "completed",
        "laneId": "lane-2",
        "projection": {"proposedPlan": {"planId": "p1", "text": "step 1"}}
    });
    assert_eq!(
        validate_execute_plan_source(good_src.as_object().unwrap(), 2, "p1"),
        Err((
            "conflict:stale_projection".to_owned(),
            "The proposed plan changed before execution was accepted.".to_owned()
        ))
    );
    assert_eq!(
        validate_execute_plan_source(good_src.as_object().unwrap(), 3, "p-other"),
        Err((
            "conflict:stale_projection".to_owned(),
            "The selected plan no longer matches the source turn.".to_owned()
        ))
    );
    let mut bad_actor = good_src.clone();
    bad_actor["actor"] = json!("human");
    assert_eq!(
        validate_execute_plan_source(bad_actor.as_object().unwrap(), 3, "p1"),
        Err((
            "bad_request".to_owned(),
            "plan source must be an assistant or planner turn".to_owned()
        ))
    );
    let mut running_src = good_src.clone();
    running_src["status"] = json!("running");
    assert_eq!(
        validate_execute_plan_source(running_src.as_object().unwrap(), 3, "p1"),
        Err((
            "bad_request".to_owned(),
            "plan source must be completed".to_owned()
        ))
    );
    let mut no_plan = good_src.clone();
    no_plan["projection"] = json!({});
    assert_eq!(
        validate_execute_plan_source(no_plan.as_object().unwrap(), 3, "p1"),
        Err((
            "bad_request".to_owned(),
            "turn has no authoritative proposed plan".to_owned()
        ))
    );
    let src_ok = validate_execute_plan_source(good_src.as_object().unwrap(), 3, "p1").unwrap();
    assert_eq!(src_ok["planText"], "step 1");

    let exec_cfg = prepare_execute_plan_config(
        json!({
            "model": "m1",
            "planMode": true,
            "autopilot": true,
            "flowId": "f1",
            "_goalRecoverySourceRunId": "r1"
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(exec_cfg["planMode"], false);
    assert_eq!(exec_cfg["humanGuidanceEnabled"], true);
    assert_eq!(exec_cfg["autopilot"], false);
    assert!(exec_cfg.get("flowId").is_none());
    assert!(exec_cfg.get("_goalRecoverySourceRunId").is_none());

    let turn_args = plan_execute_plan_turn_args(
        good_src.as_object().unwrap(),
        "cmd-ep",
        "t-plan",
        &json!({"planId": "p1"}),
        25.0,
    );
    assert_eq!(turn_args["kwargs"]["lane_id"], "lane-2");
    assert_eq!(turn_args["kwargs"]["require_parent_is_lane_tail"], true);
    assert_eq!(
        turn_args["dispatchPatch"][ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY],
        25000
    );
}
