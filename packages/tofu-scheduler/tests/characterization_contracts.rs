#![deny(warnings)]

use serde_json::{json, Value};
use tofu_scheduler::{
    authority::{
        attribution, creator_fields, encode, encode_json_value, evaluate_creator_state,
        json_truthy, owner_row_remedy, parse_tagged_json_node, parse_tools_config, project_grant,
        read_grant, require_control, resolve_actor, row_scope, validate_grant_value, ActorSummary,
        JsonNode,
    },
    calendar::{due_slot, latest_between, next_after, parse_calendar, validate_calendar_schedule},
    contract::{RpcError, CREATOR_ROLES, GRANT_VERSION},
    cron::{
        cron_matches_fields, describe_cron, next_cron_run_parts, previous_cron_run_parts,
        scheduled_occurrence_parts, validate_cron_expression,
    },
    manager::{
        builtin_task_spec, daily_report_result, format_code_output, format_python_sorted_json,
        format_reserve_reclaim, parse_stop_timeout, plan_run_task_now, prepare_ensure_keyed_task,
        prepare_run_record, service_task_metadata, sorted_json_result, validate_execution_lookup,
        validate_settle_execution,
    },
    proactive::{
        build_poll_system_prompt, build_proactive_poll_messages, build_status_report,
        finalize_poll_llm_response, finalize_proactive_execution, finalize_proactive_poll,
        predicate_status,
    },
};

#[test]
fn tagged_json_node_roundtrip_and_malformed_rejection() {
    let tagged = json!({
        "t": "obj",
        "v": [
            ["a", {"t": "null"}],
            ["b", {"t": "bool", "v": true}],
            ["c", {"t": "str", "v": "中文\n"}],
            ["d", {"t": "num", "v": "1e+20"}],
            ["e", {"t": "arr", "v": [{"t": "num", "v": "-0.0"}, {"t": "bool", "v": false}]}]
        ]
    });
    let node = parse_tagged_json_node(&tagged).unwrap();
    assert_eq!(
        encode(&node),
        "{\"a\":null,\"b\":true,\"c\":\"中文\\n\",\"d\":1e+20,\"e\":[-0.0,false]}"
    );

    // Unknown tag falls back to standard value_to_node with sorted keys.
    let passthrough = json!({"t": "custom", "a": 1});
    assert_eq!(
        encode(&parse_tagged_json_node(&passthrough).unwrap()),
        "{\"a\":1,\"t\":\"custom\"}"
    );
    assert_eq!(
        encode_json_value(&json!({"z": 2, "a": 1})),
        "{\"a\":1,\"z\":2}"
    );

    // Non-object JSON values convert cleanly without tag lookup.
    assert_eq!(
        parse_tagged_json_node(&json!(null)).unwrap(),
        JsonNode::Null
    );
    assert_eq!(
        parse_tagged_json_node(&json!("hi")).unwrap(),
        JsonNode::Text("hi".to_owned())
    );

    // Malformed tagged containers fail with exact RPC error types.
    assert_eq!(
        parse_tagged_json_node(&json!({"t": "arr", "v": "not-arr"})).unwrap_err(),
        RpcError::value("invalid arr node")
    );
    assert_eq!(
        parse_tagged_json_node(&json!({"t": "obj", "v": 123})).unwrap_err(),
        RpcError::value("invalid obj node")
    );
    assert_eq!(
        parse_tagged_json_node(&json!({"t": "obj", "v": [["only-key"]]})).unwrap_err(),
        RpcError::value("invalid obj pair")
    );
    assert_eq!(
        parse_tagged_json_node(&json!({"t": "obj", "v": [[42, {"t": "null"}]]})).unwrap_err(),
        RpcError::type_error("json object key must be string")
    );
}

#[test]
fn authority_actor_resolution_grant_lifecycle_and_refusals() {
    // json_truthy boundary values (Python semantics)
    for falsy in [
        json!(null),
        json!(false),
        json!(0),
        json!(0.0),
        json!(""),
        json!([]),
        json!({}),
    ] {
        assert!(!json_truthy(&falsy), "expected falsy: {falsy}");
    }
    for truthy in [
        json!(true),
        json!(1),
        json!(-1),
        json!(0.5),
        json!("0"),
        json!([0]),
        json!({"k": null}),
    ] {
        assert!(json_truthy(&truthy), "expected truthy: {truthy}");
    }

    // parse_tools_config handles empty string, object, malformed JSON, and non-object JSON
    assert_eq!(
        parse_tools_config(&json!({"tools_config": ""}))
            .unwrap()
            .len(),
        0
    );
    assert!(parse_tools_config(&json!({"tools_config": "{invalid"})).is_none());
    assert!(parse_tools_config(&json!({"tools_config": "[1,2]"})).is_none());
    assert!(parse_tools_config(&json!({"tools_config": 123})).is_none());

    // resolve_actor covers dispatch failures, project worker, coordinator, router, watchdog, and owner
    let err = resolve_actor(&json!({"is_dispatch": true, "dispatch_valid": false})).unwrap_err();
    assert_eq!(err.code(), Some("scheduler_grant_unavailable"));

    let err = resolve_actor(&json!({
        "is_dispatch": true,
        "dispatch_valid": true,
        "dispatch_mode": "subagent"
    }))
    .unwrap_err();
    assert_eq!(err.code(), Some("scheduler_role_unsupported"));

    let worker_actor = resolve_actor(&json!({
        "is_dispatch": true,
        "dispatch_valid": true,
        "dispatch_mode": "project",
        "dispatch_request": {
            "projectPath": "/repo/app",
            "coordinatorId": "coord-1",
            "delegation": {"attemptId": "req-att-9"}
        },
        "dispatch_grant": {"bindingRevision": 4},
        "dispatch_binding": {"assignmentId": "assign-7"},
        "dispatch_code_execution": true
    }))
    .unwrap();
    assert_eq!(worker_actor["role"], "worker");
    assert_eq!(worker_actor["assignment_id"], "assign-7");
    assert_eq!(worker_actor["request_attempt_id"], "req-att-9");
    assert_eq!(worker_actor["code_execution"], true);
    assert_eq!(worker_actor["keep_scope"], false);

    let owner_actor = resolve_actor(&json!({"manual_detect_valid": true})).unwrap();
    assert_eq!(owner_actor["role"], "owner");
    assert_eq!(owner_actor["keep_manual_detect"], true);

    let err = resolve_actor(&json!({
        "coordinator_scope": {"conversation_id": "wd-1", "project_path": "/repo"},
        "is_watchdog": true
    }))
    .unwrap_err();
    assert_eq!(err.code(), Some("scheduler_role_unsupported"));

    let coord_actor = resolve_actor(&json!({
        "is_dispatch": true,
        "dispatch_valid": true,
        "dispatch_mode": "coordinator",
        "coordinator_scope": {
            "conversation_id": "coord-1",
            "project_path": "/repo/app",
            "binding_revision": 2
        },
        "coordinator_code_execution": true
    }))
    .unwrap();
    assert_eq!(coord_actor["role"], "coordinator");
    assert_eq!(coord_actor["override_conversation_id"], "coord-1");
    assert_eq!(coord_actor["keep_scope"], true);

    let router_actor = resolve_actor(&json!({
        "coordinator_scope": {
            "conversation_id": "router-1",
            "project_path": "/router",
            "binding_revision": 1
        },
        "is_router": true
    }))
    .unwrap();
    assert_eq!(router_actor["role"], "router");

    // project_grant rejects owner and builds a valid grant for creator roles
    let owner_summary = ActorSummary {
        role: "owner".to_owned(),
        conversation_id: "c1".to_owned(),
        task_id: "t1".to_owned(),
        turn_id: None,
        attempt_id: None,
        project_path: Some("/repo/app".to_owned()),
        coordinator_id: Some("coord-1".to_owned()),
        binding_revision: Some(1),
        assignment_id: None,
        request_attempt_id: None,
    };
    assert_eq!(
        project_grant(&owner_summary, "test", None)
            .unwrap_err()
            .code(),
        Some("scheduler_role_unsupported")
    );

    let worker_summary = ActorSummary {
        role: "worker".to_owned(),
        assignment_id: Some("assign-7".to_owned()),
        ..owner_summary
    };
    let grant = project_grant(&worker_summary, "poll build", Some("/repo/wt")).unwrap();
    assert_eq!(grant["workspace"], "/repo/wt");
    assert!(validate_grant_value(&grant, GRANT_VERSION, &CREATOR_ROLES));

    // Worker grant without assignmentId is rejected; wrong version or missing reason rejected.
    let mut bad_worker = grant.clone();
    bad_worker["creator"]["assignmentId"] = Value::Null;
    assert!(!validate_grant_value(
        &bad_worker,
        GRANT_VERSION,
        &CREATOR_ROLES
    ));
    let mut bad_ver = grant.clone();
    bad_ver["version"] = json!(2);
    assert!(!validate_grant_value(
        &bad_ver,
        GRANT_VERSION,
        &CREATOR_ROLES
    ));

    // Attribution & creator_fields round-trip through tools_config on prompt row
    let prompt_row = json!({
        "id": "agent-1",
        "task_type": "prompt",
        "tools_config": json!({"creatorGrant": grant}).to_string()
    });
    assert_eq!(row_scope(&prompt_row).unwrap(), "project");
    let attr = attribution(&prompt_row).unwrap().unwrap();
    assert_eq!(attr["purpose"], "poll build");
    assert_eq!(attr["created_by"]["leadConversationId"], "coord-1");
    let fields = creator_fields(Some(&prompt_row)).unwrap();
    assert_eq!(fields["created_by_role"], "worker");
    assert_eq!(fields["created_by_assignment"], "assign-7");
    assert_eq!(creator_fields(None).unwrap(), json!({}));
    assert_eq!(creator_fields(Some(&Value::Null)).unwrap(), json!({}));

    // Scope refusals, malformed grants, and type errors
    let owner_row = json!({"id": "own-1", "task_type": "prompt", "tools_config": "{}"});
    assert_eq!(row_scope(&owner_row).unwrap(), "owner");
    assert_eq!(
        require_control("coordinator", Some("/repo/app"), None, &owner_row, None)
            .unwrap_err()
            .code(),
        Some("scheduler_owner_scope")
    );
    let service_row = json!({"id": "svc-1", "task_type": "router_watchdog_review"});
    assert_eq!(row_scope(&service_row).unwrap(), "service");
    assert_eq!(
        require_control("router", None, None, &service_row, None)
            .unwrap_err()
            .code(),
        Some("scheduler_service_scope")
    );
    let broken_wake = json!({"id": "wk-1", "task_type": "project_wake", "command": "{not json"});
    assert_eq!(row_scope(&broken_wake).unwrap(), "project");
    assert_eq!(read_grant(&broken_wake).unwrap(), None);
    assert_eq!(
        require_control("router", None, None, &broken_wake, None)
            .unwrap_err()
            .code(),
        Some("scheduler_grant_invalid")
    );

    assert_eq!(
        row_scope(&json!("not-an-object")).unwrap_err().error_type,
        "AttributeError"
    );
    assert_eq!(
        row_scope(&json!({"task_type": ["bad"]}))
            .unwrap_err()
            .error_type,
        "TypeError"
    );
    assert_eq!(
        read_grant(&json!({
            "task_type": "prompt",
            "tools_config": {"creatorGrant": {"creator": {"role": ["bad"]}}}
        }))
        .unwrap_err()
        .error_type,
        "TypeError"
    );

    // evaluate_creator_state covers worker revoked/reviewed/active and coordinator binding checks
    assert_eq!(
        evaluate_creator_state("worker", &json!({"grant": {"revoked": true}}), None),
        json!({"state": "ended", "reason": "grant_revoked"})
    );
    assert_eq!(
        evaluate_creator_state("worker", &json!({"review": {"decision": "accept"}}), None),
        json!({"state": "ended", "reason": "reviewed_accept"})
    );
    assert_eq!(
        evaluate_creator_state("worker", &json!({"review": {"decision": "rework"}}), None),
        json!({"state": "active"})
    );
    assert_eq!(
        evaluate_creator_state(
            "coordinator",
            &json!({"availability": "available", "conversationId": "coord-1"}),
            Some("coord-1")
        ),
        json!({"state": "active"})
    );
    assert_eq!(
        evaluate_creator_state(
            "coordinator",
            &json!({"availability": "available", "conversationId": "coord-2"}),
            Some("coord-1")
        ),
        json!({"state": "ended", "reason": "binding_changed"})
    );

    assert!(owner_row_remedy("worker").contains("Coordinator"));
    assert!(owner_row_remedy("coordinator").contains("Global Router"));
    assert!(owner_row_remedy("router").contains("owner_delegation"));
    assert_eq!(
        owner_row_remedy("unknown"),
        "Only the owner controls this task."
    );
}

#[test]
fn cron_boundary_validation_lookahead_and_description_contracts() {
    // Length boundary: exactly 160 chars passes, 161 chars rejected.
    let padded_160 = format!("* * * * *{}", " ".repeat(160 - 9));
    assert_eq!(padded_160.chars().count(), 160);
    assert!(validate_cron_expression(&padded_160).is_ok());
    let padded_161 = format!("{padded_160} ");
    assert!(validate_cron_expression(&padded_161).is_err());

    // Boundary rejections for field syntax and bounds
    for invalid in [
        "5/2 * * * *",   // step on scalar without range
        "1-2-3 * * * *", // triple hyphen
        "*/2/3 * * * *", // double slash
        "*/-1 * * * *",  // negative step
        "* * 0 * *",     // day-of-month below 1
        "* * 32 * *",    // day-of-month above 31
        "* * * 0 *",     // month below 1
        "* * * 13 *",    // month above 12
        "* * * * 7",     // dow above 6
        "* * * * * *",   // six fields
        "",              // empty
    ] {
        assert!(
            validate_cron_expression(invalid).is_err(),
            "expected cron validation failure for {invalid:?}"
        );
    }

    assert!(cron_matches_fields("0 0 * *", 0, 0, 1, 1, 0).is_err());

    // Lookahead=0 returns None; invalid calendar clock fails cleanly.
    assert_eq!(
        next_cron_run_parts("* * * * *", 2026, 6, 15, 12, 0, 0).unwrap(),
        None
    );
    assert!(next_cron_run_parts("* * * * *", 2026, 2, 30, 12, 0, 5).is_err());
    assert!(previous_cron_run_parts("* * * * *", 2026, 2, 30, 12, 0, 5).is_err());
    assert!(scheduled_occurrence_parts("* * * * *", 2026, 2, 30, 12, 0).is_err());

    // Exact match is excluded by next_cron_run_parts (strictly after) and included by previous_cron_run_parts.
    assert_eq!(
        next_cron_run_parts("0 9 * * *", 2026, 6, 15, 9, 0, 5).unwrap(),
        Some((2026, 6, 16, 9, 0))
    );
    assert_eq!(
        previous_cron_run_parts("0 9 * * *", 2026, 6, 15, 9, 0, 5).unwrap(),
        Some((2026, 6, 15, 9, 0))
    );

    // Impossible cron date falls back to claim timestamp in scheduled_occurrence_parts.
    assert_eq!(
        scheduled_occurrence_parts("0 0 31 2 *", 2026, 6, 15, 10, 30).unwrap(),
        "2026-06-15T10:30"
    );

    // describe_cron edge forms
    assert_eq!(describe_cron("not five fields"), "not five fields");
    assert_eq!(describe_cron("* * * * *"), "every minute");
    assert_eq!(
        describe_cron("* 9-11 * * *"),
        "every minute of hour(s) 9-11"
    );
    assert_eq!(
        describe_cron("*/10 9-17 * * *"),
        "every 10 minutes during hour(s) 9-17"
    );
    assert_eq!(describe_cron("15 * * * *"), "at minute 15 of every hour");
    assert_eq!(
        describe_cron("0,30 8-12 * * *"),
        "at 10 times daily (08:00…12:30), daily"
    );
    assert_eq!(
        describe_cron("0 9 15 3 *"),
        "at 09:00, on day 15 of month 3"
    );
    assert_eq!(describe_cron("0 9 * * 0,2,4"), "at 09:00, on Sun, Tue, Thu");
}

#[test]
fn calendar_timezone_dateline_due_slot_and_error_boundaries() {
    assert!(parse_calendar("* * * *").is_err());

    // Unsupported catch_up policy and regressed intervals fail deterministically.
    let t1 = (2026, 6, 15, 10, 0, 0, 0);
    let t2 = (2026, 6, 15, 10, 10, 0, 0);
    assert_eq!(
        due_slot("*/5 * * * *", "UTC", t1, t2, "all").unwrap_err(),
        "Unsupported automation catch-up policy"
    );
    assert_eq!(
        due_slot("*/5 * * * *", "UTC", t2, t1, "latest").unwrap_err(),
        "Calendar interval regressed"
    );
    assert_eq!(
        latest_between("*/5 * * * *", "UTC", t2, t1).unwrap_err(),
        "Calendar interval regressed"
    );
    assert_eq!(latest_between("*/5 * * * *", "UTC", t1, t1).unwrap(), None);

    // Invalid UtcParts date/time rejected cleanly.
    assert_eq!(
        next_after("* * * * *", "UTC", 2026, 2, 29, 0, 0, 0, 0).unwrap_err(),
        "invalid UTC date"
    );
    assert_eq!(
        next_after("* * * * *", "UTC", 2026, 3, 1, 25, 0, 0, 0).unwrap_err(),
        "invalid UTC time"
    );

    // Catch-up "skip" matches only when slot falls in the same UTC minute bucket as `now`.
    let after = (2026, 6, 15, 9, 59, 0, 0);
    let same_min = (2026, 6, 15, 10, 5, 42, 0);
    let next_min = (2026, 6, 15, 10, 6, 0, 0);
    assert_eq!(
        due_slot("5 10 * * *", "UTC", after, same_min, "skip").unwrap(),
        Some((2026, 6, 15, 10, 5, 0, 0))
    );
    assert_eq!(
        due_slot("5 10 * * *", "UTC", after, next_min, "skip").unwrap(),
        None
    );
    assert_eq!(
        due_slot("5 10 * * *", "UTC", after, next_min, "latest").unwrap(),
        Some((2026, 6, 15, 10, 5, 0, 0))
    );

    // Extreme UTC+14 and UTC-11 date-line timezone shifts resolve exact UTC slots.
    // 2026-06-15 00:30 in Pacific/Kiritimati (+14:00) == 2026-06-14 10:30Z
    assert_eq!(
        next_after(
            "30 0 15 6 *",
            "Pacific/Kiritimati",
            2026,
            6,
            14,
            10,
            0,
            0,
            0
        )
        .unwrap(),
        Some((2026, 6, 14, 10, 30, 0, 0))
    );
    // 2026-06-14 23:30 in Pacific/Niue (-11:00) == 2026-06-15 10:30Z
    assert_eq!(
        next_after("30 23 14 6 *", "Pacific/Niue", 2026, 6, 15, 10, 0, 0, 0).unwrap(),
        Some((2026, 6, 15, 10, 30, 0, 0))
    );
    assert!(validate_calendar_schedule("0 0 30 2 *", "UTC").is_err());
}

#[test]
fn manager_builtins_sorted_json_truncation_and_validation_contracts() {
    // Every documented built-in task spec exists and uses a valid cron expression.
    let known_keys = [
        "storage-backup",
        "storage-reclaim",
        "daily-provider-probe",
        "model-intelligence-update",
        "daily-report-backfill",
        "proactive-digest",
        "proactive-quiet-release",
        "billing-reserve-reclaim",
    ];
    for key in known_keys {
        let spec = builtin_task_spec(key).unwrap_or_else(|| panic!("missing builtin {key}"));
        let sched = spec["schedule"].as_str().unwrap();
        assert!(
            validate_cron_expression(sched).is_ok(),
            "builtin {key} schedule {sched:?} must be valid cron"
        );
    }
    assert!(builtin_task_spec("nonexistent-builtin").is_none());

    // service_task_metadata has matching keys between failures and log_messages.
    let meta = service_task_metadata();
    let fail_keys: Vec<&String> = meta["failures"].as_object().unwrap().keys().collect();
    let log_keys: Vec<&String> = meta["log_messages"].as_object().unwrap().keys().collect();
    assert_eq!(fail_keys, log_keys);
    assert!(fail_keys.len() >= 6);

    // format_python_sorted_json deterministic sorting and ensure_ascii surrogate-pair escaping.
    let sample = json!({"b": "é🦀\x01\t", "a": [1, true, null]});
    assert_eq!(
        format_python_sorted_json(&sample, true),
        "{\"a\": [1, true, null], \"b\": \"\\u00e9\\ud83e\\udd80\\u0001\\t\"}"
    );
    assert_eq!(
        format_python_sorted_json(&sample, false),
        "{\"a\": [1, true, null], \"b\": \"é🦀\\u0001\\t\"}"
    );
    assert_eq!(
        sorted_json_result(&json!({"z": "中", "a": 1})),
        "{\"a\": 1, \"z\": \"\\u4e2d\"}"
    );
    let (ok, report_json) = daily_report_result(&json!({"ok": true, "date": "2026-12-01"}));
    assert!(ok);
    assert_eq!(report_json, "{\"date\": \"2026-12-01\", \"ok\": true}");

    // prepare_ensure_keyed_task builds exact command envelope and deterministic task_id
    let ensured = prepare_ensure_keyed_task(
        7,
        "proactive-digest",
        "Proactive Digest",
        "0 21 * * *",
        "cmd",
        "proactive_digest",
        "desc",
        300,
        true,
        false,
        "2026-12-01T00:00:00",
        "boot-1",
    );
    assert_eq!(ensured["operation"], "scheduler.task.ensure");
    assert_eq!(ensured["payload"]["task_id"], "system-7-proactive-digest");
    {
        use sha2::{Digest, Sha256};

        let canonical = format_python_sorted_json(
            &json!({
                "operation": "scheduler.task.ensure",
                "owner_user_id": 7,
                "payload": ensured["payload"],
            }),
            true,
        );
        let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        let cmd_id = ensured["command_id"].as_str().unwrap();
        let suffix = cmd_id
            .strip_prefix("scheduler.ensure:proactive-digest:boot-1:")
            .unwrap();
        assert!(
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert_eq!(suffix, &digest[..16]);
        assert!(cmd_id.len() <= 200 && !cmd_id.bytes().any(|b| b.is_ascii_control()));
        let ensured_retry = prepare_ensure_keyed_task(
            7,
            "proactive-digest",
            "Proactive Digest",
            "0 21 * * *",
            "cmd",
            "proactive_digest",
            "desc",
            300,
            true,
            false,
            "2026-12-01T00:00:00",
            "boot-1",
        );
        assert_eq!(ensured_retry["command_id"], cmd_id);
    }

    // prepare_run_record truncates preview to 200 Unicode chars and log result to 2000 chars
    let long_utf8 = "好".repeat(2500);
    let record = prepare_run_record(
        &json!({"id": "t-9", "user_id": 5, "name": "Demo"}),
        true,
        &long_utf8,
        "2026-12-01T08:00:00",
    )
    .unwrap();
    assert_eq!(record["preview"].as_str().unwrap().chars().count(), 200);
    assert_eq!(
        record["log_entry"]["result"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        2000
    );
    {
        use sha2::{Digest, Sha256};

        let canonical = format_python_sorted_json(
            &json!({
                "operation": "scheduler.task.record_result",
                "owner_user_id": 5,
                "payload": record["payload"],
            }),
            true,
        );
        let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));
        let cmd_id = record["command_id"].as_str().unwrap();
        let suffix = cmd_id
            .strip_prefix("scheduler.result:t-9:2026-12-01T08:00:00:")
            .unwrap();
        assert!(
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert_eq!(suffix, &digest[..16]);
        assert!(cmd_id.len() <= 200 && !cmd_id.bytes().any(|b| b.is_ascii_control()));
        let record_retry = prepare_run_record(
            &json!({"id": "t-9", "user_id": 5, "name": "Demo"}),
            true,
            &long_utf8,
            "2026-12-01T08:00:00",
        )
        .unwrap();
        assert_eq!(record_retry["command_id"], cmd_id);
    }

    // format_code_output error precedence, stderr concatenation, and whitespace exit-code fallback
    assert_eq!(
        format_code_output("command", "ok", "", 0, Some("timed out")),
        (false, "timed out".to_owned())
    );
    assert_eq!(
        format_code_output("command", "   \n ", "", 2, None),
        (false, "(exit code: 2)".to_owned())
    );
    assert_eq!(
        format_code_output("command", "out", "err", 0, None),
        (true, "out\n[stderr] err".to_owned())
    );
    assert_eq!(
        format_reserve_reclaim(
            &json!({"reclaimed": 2, "candidates": 5, "reclaimed_micro": 400, "errors": 0})
        ),
        "reclaimed 2/5 hold(s), 400µ (errors=0)"
    );

    // parse_stop_timeout clamping and fallback
    assert_eq!(parse_stop_timeout(Some(&json!(-5))), (0.0, false));
    assert_eq!(parse_stop_timeout(Some(&json!(" 3.5 "))), (3.5, false));
    assert_eq!(parse_stop_timeout(Some(&json!(true))), (1.0, false));
    assert_eq!(parse_stop_timeout(Some(&json!("bad"))), (2.0, true));
    assert_eq!(parse_stop_timeout(None), (2.0, true));

    // plan_run_task_now enforces detect_only guard
    let probe_task =
        json!({"task_type": "provider_probe_daily", "system_key": "daily-provider-probe"});
    assert_eq!(
        plan_run_task_now(&probe_task, true, "2026-12-01T09:00:00"),
        json!({"found": true, "detect": true, "occurrence": "manual:2026-12-01T09:00:00"})
    );
    assert_eq!(
        plan_run_task_now(&json!({"task_type": "prompt"}), true, "2026-12-01T09:00:00"),
        json!({"found": false})
    );

    // validate_execution_lookup & validate_settle_execution exact boundaries
    assert_eq!(
        validate_execution_lookup(&json!({"indexed": true, "matched": false})),
        Ok(true)
    );
    assert_eq!(
        validate_execution_lookup(&json!({"indexed": true, "matched": true})),
        Ok(false)
    );
    assert!(validate_execution_lookup(&json!({"indexed": false, "matched": true})).is_err());
    assert!(
        validate_execution_lookup(&json!({"indexed": true, "matched": false, "extra": 1})).is_err()
    );
    assert!(validate_settle_execution("ok", &json!("x".repeat(64))).is_ok());
    assert!(validate_settle_execution("ok", &json!("x".repeat(65))).is_err());
    assert!(validate_settle_execution("ok", &json!("")).is_err());
    assert!(validate_settle_execution("pending", &json!("2026-12-01")).is_err());
}

#[test]
fn proactive_prompts_status_report_and_finalization_contracts() {
    let with_tools = build_poll_system_prompt("ready", true, "\n- extra");
    assert!(with_tools.contains("You have access to tools"));
    assert!(with_tools.contains("\"ready\": true/false"));
    assert!(with_tools.ends_with("- extra"));

    let without_tools = build_poll_system_prompt("act", false, "");
    assert!(!without_tools.contains("You have access to tools"));

    // Untrusted backtick sequences inside status escalate the fence length cleanly.
    let msgs = build_proactive_poll_messages("Check deploys", "log ```nested``` end");
    let user_msg = msgs[1]["content"].as_str().unwrap();
    assert!(user_msg.contains("````STATUS\nlog ```nested``` end\n````"));

    // build_status_report renders running tasks, last 2 messages, multimodal marker, missing conv, and errors
    let report = build_status_report(
        &json!({
            "name": "Watch CI",
            "poll_count": 4,
            "last_poll_at": "2026-12-01T09:00:00",
            "last_poll_decision": "skip",
            "execution_count": 1,
            "max_executions": 5
        }),
        &[json!({"task_id": "run-1", "conv_id": "conv-1", "elapsed": 42})],
        "conv-target-123456",
        Some(&json!({
            "title": "",
            "msg_count": 3,
            "messages": [
                {"role": "user", "content": "oldest skipped"},
                {"role": "assistant", "content": ["image-part"]},
                {"role": "user", "content": "latest text"}
            ]
        })),
        false,
        "2026-12-01 09:05:00",
    );
    assert!(report.contains("Poll #5"));
    assert!(report.contains("Active tasks (1 running):"));
    assert!(report.contains("\"(untitled)\" (3 messages)"));
    assert!(!report.contains("oldest skipped"));
    assert!(report.contains("[assistant] [multimodal]"));
    assert!(report.contains("[user] latest text"));
    assert!(report.contains("Max executions: 5"));

    let missing_conv = build_status_report(
        &json!({"name": "Watch"}),
        &[],
        "conv-very-long-identifier",
        None,
        false,
        "2026-12-01",
    );
    assert!(missing_conv.contains("Target conversation conv-very-lo not found."));

    let errored_conv = build_status_report(
        &json!({"name": "Watch"}),
        &[],
        "conv-1",
        None,
        true,
        "2026-12-01",
    );
    assert!(errored_conv.contains("Target conversation status unavailable."));

    // predicate_status fences backtick-containing output safely
    let pstat = predicate_status(Some(false), 1, "note", "body ``` code");
    assert!(pstat.contains("Condition predicate: no match (exit=1)"));
    assert!(pstat.contains("Predicate note: note"));
    assert!(pstat.contains("````PREDICATE OUTPUT\nbody ``` code\n````"));

    // finalize_poll_llm_response handles valid JSON and parse errors with token extraction
    let ok_resp = finalize_poll_llm_response(
        Some("```json\n{\"act\": true, \"reason\": \"deploy ready\"}\n```"),
        &json!({"total_tokens": 128}),
        "act",
    );
    assert_eq!(ok_resp["ok"], true);
    assert_eq!(ok_resp["flag"], true);
    assert_eq!(ok_resp["tokens_used"], 128);

    let err_resp = finalize_poll_llm_response(Some("not-json"), &Value::Null, "act");
    assert_eq!(err_resp["ok"], false);
    assert_eq!(err_resp["flag"], false);
    assert_eq!(err_resp["tokens_used"], 0);
    assert!(err_resp["reason"]
        .as_str()
        .unwrap()
        .starts_with("Parse error:"));

    // finalize_proactive_poll builds skip_record only when should_act == false
    let skipped = finalize_proactive_poll(
        "agent-1",
        7,
        "llm",
        None,
        false,
        "quiet",
        42,
        "snap",
        "2026-12-01T10:00:00",
        3,
    );
    assert_eq!(skipped["decision"], "skip");
    assert_eq!(skipped["poll_fields"]["poll_count"], 4);
    assert_eq!(skipped["skip_record"][0], "scheduler.poll.append");
    assert_eq!(skipped["skip_record"][1]["decision"], "skip");

    let acted = finalize_proactive_poll(
        "agent-1",
        7,
        "hybrid",
        Some(
            &json!({"authoritative_ready": true, "note": "agreed", "tier": "llm", "predicate_matched": 1, "llm_agreed": 1}),
        ),
        true,
        "trigger",
        42,
        "snap",
        "2026-12-01T10:00:00",
        3,
    );
    assert_eq!(acted["decision"], "act");
    assert_eq!(acted["reason"], "trigger [agreed]");
    assert!(acted["skip_record"].is_null());

    // finalize_proactive_execution covers both started and act_failed paths
    let started = finalize_proactive_execution(
        "agent-1",
        7,
        Some("exec-9"),
        "go",
        10,
        "snap",
        "code",
        1,
        -1,
        "2026-12-01T10:00:00",
        2,
    );
    assert_eq!(started["started"], true);
    assert_eq!(started["exec_fields"]["execution_count"], 3);
    assert_eq!(started["record"][1]["decision"], "act");

    let failed = finalize_proactive_execution(
        "agent-1",
        7,
        Some(""),
        &"r".repeat(250),
        10,
        "snap",
        "code",
        1,
        -1,
        "2026-12-01T10:00:00",
        2,
    );
    assert_eq!(failed["started"], false);
    assert!(failed["exec_fields"].is_null());
    assert_eq!(failed["record"][1]["decision"], "act_failed");
    assert_eq!(
        failed["audit_reason"].as_str().unwrap().chars().count(),
        200
    );
}
