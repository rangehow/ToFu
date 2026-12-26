use super::*;

#[test]
fn claim_column_follows_the_task_lane() {
    assert_eq!(claim_column(Some("agent")), "last_poll_at");
    assert_eq!(claim_column(Some("prompt")), "last_run");
    assert_eq!(claim_column(None), "last_run");
}

#[test]
fn owner_and_command_validation_enforce_positive_numeric_owners_and_agent_instructions() {
    assert_eq!(owner_user_id(" 7 "), Ok(7));
    assert_eq!(
        owner_user_id("0"),
        Err("scheduled task owner must be positive".to_owned())
    );
    assert_eq!(
        owner_user_id("-3"),
        Err("scheduled task owner must be positive".to_owned())
    );
    assert_eq!(
        owner_user_id("x"),
        Err("scheduled task is missing a numeric owner".to_owned())
    );
    assert_eq!(require_agent_command("do work"), Ok(()));
    let blank_err = require_agent_command("  \t\n ").unwrap_err();
    assert!(
        blank_err.contains("task_type='agent' requires a non-empty command"),
        "unexpected error: {blank_err}"
    );

    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": 12})),
        Ok(12)
    );
    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": " 9 "})),
        Ok(9)
    );
    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": true})),
        Ok(1)
    );
    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": false})),
        Err(RpcError::value("scheduled task owner must be positive"))
    );
    assert_eq!(
        task_owner_user_id_from_value(&json!({})),
        Err(RpcError::value("scheduled task is missing a numeric owner"))
    );
    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": null})),
        Err(RpcError::value("scheduled task is missing a numeric owner"))
    );
}

#[test]
fn type_changes_require_schedulable_types_and_code_permission() {
    assert_eq!(
        require_schedulable_type_change("prompt", "agent", false),
        Ok(())
    );
    assert_eq!(
        require_schedulable_type_change("prompt", "command", true),
        Ok(())
    );

    let code_exec_err = require_schedulable_type_change("prompt", "command", false).unwrap_err();
    assert!(
        code_exec_err.contains("SCHEDULER_ALLOW_CODE_EXEC is off"),
        "expected code-exec refusal, got: {code_exec_err}"
    );

    for (from, to, allow_code) in [
        ("command", "python", false),
        ("command", "python", true),
        ("project_wake", "prompt", true),
        ("storage_backup", "prompt", true),
    ] {
        let err = require_schedulable_type_change(from, to, allow_code).unwrap_err();
        assert!(
            err.contains(&format!("task_type cannot change from '{from}' to '{to}'"))
                && err.contains("only command, prompt, agent are interchangeable"),
            "unexpected error for {from}->{to}: {err}"
        );
    }
}

#[test]
fn cron_and_once_validation_report_exact_reasons() {
    assert_eq!(
        validate_cron_schedule("*/5 * * * *", 2026, 11, 30, 9, 0),
        Ok(())
    );
    let impossible = validate_cron_schedule("0 0 31 2 *", 2026, 1, 1, 0, 0).unwrap_err();
    assert!(
        impossible.contains("does not match any date in the next 4 years"),
        "unexpected error: {impossible}"
    );

    let too_few = validate_cron_schedule("* * * *", 2026, 1, 1, 0, 0).unwrap_err();
    assert_eq!(too_few, "Invalid cron expression (need 5 fields): * * * *");

    assert_eq!(
        validate_schedule("once:2026-12-01 09:00", "2026-11-30T09:00:00"),
        Ok(())
    );
    let past_err = validate_schedule("once:2026-11-29 09:00", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        past_err.contains("is in the past"),
        "unexpected past-schedule error: {past_err}"
    );
    let equal_now_err =
        validate_schedule("once:2026-11-30 09:00", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        equal_now_err.contains("is in the past"),
        "exact current timestamp must be rejected as non-future: {equal_now_err}"
    );
    let malformed_once =
        validate_schedule("once:not-a-timestamp", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        malformed_once.contains("Invalid one-time schedule 'not-a-timestamp'"),
        "unexpected malformed once error: {malformed_once}"
    );
    let bad_clock = validate_schedule("*/5 * * * *", "not-a-clock").unwrap_err();
    assert_eq!(bad_clock, "invalid clock: not-a-clock");
    let wrapped_cron = validate_schedule("*/0 * * * *", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        wrapped_cron.starts_with("Invalid schedule: "),
        "expected wrapped cron error, got: {wrapped_cron}"
    );
    let impossible_minute = validate_schedule("60 * * * *", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        impossible_minute.contains("Cron field must stay within 0..59"),
        "expected out-of-bounds minute error, got: {impossible_minute}"
    );
    let oom_range = validate_schedule("0-2147483647 * * * *", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        oom_range.contains("Cron field must stay within 0..59"),
        "expected OOM range rejection, got: {oom_range}"
    );
    let neg_step = validate_schedule("2147483647-0/-1 * * * *", "2026-11-30T09:00:00").unwrap_err();
    assert!(
        neg_step.contains("Cron step must be a positive integer"),
        "expected negative step rejection, got: {neg_step}"
    );
}

#[test]
fn due_task_batch_evaluator_enforces_startup_priority_duplicate_exclusion_and_fault_isolation() {
    let tasks = vec![
        json!({"id": "bad-once", "schedule": "once:garbage", "run_count": 0, "task_type": "command"}),
        json!({"id": "due-once", "schedule": "once:2026-01-01T00:00:00", "run_count": 0, "task_type": "command"}),
        json!({"id": "already-ran", "schedule": "once:2026-01-01T00:00:00", "run_count": 1, "task_type": "command"}),
        json!({"id": "already-claimed-run", "schedule": "once:2026-01-01T00:00:00", "run_count": 0, "last_run": "2026-11-30T08:59:00", "task_type": "prompt"}),
        json!({"id": "already-claimed-poll", "schedule": "once:2026-01-01T00:00:00", "run_count": 0, "last_poll_at": "2026-11-30T08:59:00", "task_type": "agent"}),
        json!({"id": "future-once", "schedule": "once:2026-12-01T00:00:00", "run_count": 0, "task_type": "prompt"}),
        json!({"id": "startup-1", "schedule": "0 0 1 1 *", "run_count": 0, "task_type": "prompt"}),
        json!({"id": "bad-cron", "schedule": "bad * * * *", "run_count": 0, "task_type": "prompt"}),
        // 2026-11-30 is Monday (cron weekday 1); 09:00 matches
        json!({"id": "cron-match", "schedule": "0 9 * * 1", "run_count": 0, "task_type": "prompt"}),
        // cron weekday 0 = Sunday; must not match Monday
        json!({"id": "cron-sunday-only", "schedule": "0 9 * * 0", "run_count": 0, "task_type": "prompt"}),
    ];
    let actions =
        evaluate_due_tasks(&tasks, &["startup-1".to_owned()], "2026-11-30T09:00:00").unwrap();
    assert_eq!(actions.len(), 5);
    assert_eq!(actions[0]["index"], 0);
    assert_eq!(actions[0]["kind"], "once_invalid");
    assert_eq!(actions[1]["index"], 1);
    assert_eq!(actions[1]["kind"], "once_due");
    assert_eq!(actions[2]["index"], 6);
    assert_eq!(actions[2]["kind"], "startup_claim");
    assert_eq!(actions[3]["index"], 7);
    assert_eq!(actions[3]["kind"], "cron_invalid");
    assert!(actions[3]["error"].as_str().unwrap().contains("0..59"));
    assert_eq!(actions[4]["index"], 8);
    assert_eq!(actions[4]["kind"], "cron_due");
    assert_eq!(actions[4]["occurrence"], "2026-11-30T09:00");

    let bad_clock = evaluate_due_tasks(&tasks, &[], "not-a-date").unwrap_err();
    assert_eq!(bad_clock, RpcError::value("invalid clock"));
}

#[test]
fn prepare_create_task_enforces_reserved_keys_grants_agent_rules_and_code_exec() {
    let valid_agent = prepare_create_task(
        7,
        "task-agent-1",
        "Build Watcher",
        "*/15 * * * *",
        "Inspect failing builds",
        "agent",
        "Watch CI",
        true,
        false,
        120,
        "conv-target",
        "conv-source",
        &json!({"model": "fast"}),
        5,
        "2026-12-31T00:00:00",
        "git status",
        "^modified:",
        None,
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap();
    assert_eq!(valid_agent["condition_kind"], "code");
    assert_eq!(valid_agent["enabled"], true);
    assert_eq!(valid_agent["tools_config"], json!({"model": "fast"}));

    // Reserved tools_config keys are rejected with deterministic sorted key names.
    let reserved_err = prepare_create_task(
        7,
        "t-res",
        "Bad",
        "*/5 * * * *",
        "prompt body",
        "prompt",
        "",
        true,
        false,
        60,
        "",
        "",
        &json!({"ownerPaused": true, "creatorGrant": {}}),
        0,
        "",
        "",
        "",
        None,
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap_err();
    assert_eq!(reserved_err.error_type, "ValueError");
    assert!(
        reserved_err
            .message
            .contains("tools_config cannot set creatorGrant, ownerPaused"),
        "unexpected reserved key error: {}",
        reserved_err.message
    );

    // Code-exec refusal when disabled.
    let code_err = prepare_create_task(
        7,
        "t-cmd",
        "Shell",
        "*/5 * * * *",
        "echo hi",
        "command",
        "",
        true,
        false,
        60,
        "",
        "",
        &json!({}),
        0,
        "",
        "",
        "",
        None,
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap_err();
    assert_eq!(code_err.error_type, "ValueError");
    assert!(code_err
        .message
        .contains("SCHEDULER_ALLOW_CODE_EXEC is off"));

    // Creator grant is allowed on prompt and attached under creatorGrant,
    // but refused on project_wake and agent.
    let grant = json!({"version": 1, "scope": "project"});
    let prompt_with_grant = prepare_create_task(
        7,
        "t-grant",
        "Prompt",
        "*/5 * * * *",
        "Summarize",
        "prompt",
        "",
        true,
        false,
        60,
        "",
        "",
        &json!({}),
        0,
        "",
        "",
        "",
        Some(&grant),
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap();
    assert_eq!(prompt_with_grant["tools_config"][CREATOR_GRANT_KEY], grant);

    for disallowed_type in ["project_wake", "agent"] {
        let grant_err = prepare_create_task(
            7,
            "t-bad-grant",
            "BadGrant",
            "*/5 * * * *",
            "do work",
            disallowed_type,
            "",
            true,
            false,
            60,
            "",
            "",
            &json!({}),
            0,
            "",
            "",
            "",
            Some(&grant),
            true,
            "2026-11-30T09:00:00",
        )
        .unwrap_err();
        assert_eq!(grant_err.error_type, "ValueError");
        assert!(grant_err
            .message
            .contains(&format!("not '{disallowed_type}'")));
    }

    // Agent task rejects invalid condition_regex and blank command.
    let regex_err = prepare_create_task(
        7,
        "t-bad-rx",
        "BadRegex",
        "*/5 * * * *",
        "act",
        "agent",
        "",
        true,
        false,
        60,
        "",
        "",
        &json!({}),
        0,
        "",
        "echo ok",
        "[unclosed",
        None,
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap_err();
    assert_eq!(regex_err.error_type, "ValueError");
    assert!(regex_err.message.contains("invalid condition_regex"));
}

#[test]
fn prepare_update_and_control_task_enforce_lifecycle_transitions() {
    // Non-object or unknown-only kwargs produce None (no-op update).
    assert_eq!(
        prepare_update_task("t1", 7, &json!("bad"), None, false, "2026-11-30T09:00:00").unwrap(),
        None
    );
    assert_eq!(
        prepare_update_task(
            "t1",
            7,
            &json!({"unknown_field": 123, "system_key": "hack"}),
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap(),
        None
    );
    // Changing task_type without current row returns None.
    assert_eq!(
        prepare_update_task(
            "t1",
            7,
            &json!({"task_type": "agent"}),
            None,
            false,
            "2026-11-30T09:00:00",
        )
        .unwrap(),
        None
    );

    let current_prompt = json!({
        "task_type": "prompt",
        "command": "check repo",
        "condition_command": "git status --short",
    });
    // Upgrading prompt -> agent recomputes condition_kind and parses stringified tools_config.
    let updated = prepare_update_task(
        "t1",
        7,
        &json!({
            "task_type": "agent",
            "tools_config": "{\"model\":\"fast\"}",
            "ignored": true,
        }),
        Some(&current_prompt),
        false,
        "2026-11-30T09:05:00",
    )
    .unwrap()
    .unwrap();
    assert_eq!(updated["task_type"], "agent");
    assert_eq!(updated["condition_kind"], "code");
    assert_eq!(updated["tools_config"], json!({"model": "fast"}));
    assert_eq!(updated["updated_at"], "2026-11-30T09:05:00");
    assert!(updated.get("ignored").is_none());

    // Blank command on agent update is refused.
    let blank_err = prepare_update_task(
        "t1",
        7,
        &json!({"task_type": "agent", "command": "   "}),
        Some(&current_prompt),
        false,
        "2026-11-30T09:05:00",
    )
    .unwrap_err();
    assert_eq!(blank_err.error_type, "ValueError");
    assert!(blank_err.message.contains("requires a non-empty command"));

    // Owner control lifecycle: pause/resume on project-scoped prompt toggles ownerPaused.
    let project_prompt = json!({
        "id": "p1",
        "task_type": "prompt",
        "tools_config": serde_json::to_string(&json!({
            "creatorGrant": {
                "version": 1,
                "scope": "project",
                "projectPath": "/work/proj",
                "coordinatorId": "c1",
                "bindingRevision": 1,
                "creator": {
                    "role": "worker",
                    "conversationId": "c",
                    "taskId": "t",
                    "turnId": "turn-1",
                    "attemptId": "att-1",
                    "assignmentId": "assign-1",
                    "requestAttemptId": null
                },
                "reason": "check"
            }
        })).unwrap()
    });
    let paused = prepare_control_task("disable", &project_prompt).unwrap();
    assert_eq!(paused["mode"], "update_with_config");
    assert_eq!(paused["scope"], "project");
    assert_eq!(paused["enabled"], false);
    assert_eq!(paused["tools_config"][OWNER_PAUSE_KEY], true);

    let paused_row = json!({
        "id": "p1",
        "task_type": "prompt",
        "tools_config": paused["tools_config"],
    });
    let resumed = prepare_control_task("enable", &paused_row).unwrap();
    assert_eq!(resumed["mode"], "update_with_config");
    assert_eq!(resumed["enabled"], true);
    assert!(resumed["tools_config"].get(OWNER_PAUSE_KEY).is_none());

    // Delete returns delete mode without mutating tools_config.
    assert_eq!(
        prepare_control_task("delete", &paused_row).unwrap(),
        json!({"mode": "delete", "scope": "project"})
    );

    // User-scoped task uses plain update mode.
    let user_row = json!({"id": "u1", "task_type": "prompt", "tools_config": "{}"});
    assert_eq!(
        prepare_control_task("disable", &user_row).unwrap(),
        json!({"mode": "update", "scope": "owner", "enabled": false})
    );

    // Unknown action returns ValueError.
    assert_eq!(
        prepare_control_task("purge", &user_row).unwrap_err(),
        RpcError::value("unknown owner control: 'purge'")
    );
}

#[test]
fn claim_leasing_settlement_log_filtering_and_preflight_enforce_contracts() {
    let agent_task = json!({"id": "t-agent", "user_id": 4, "task_type": "agent", "name": "Watch"});
    let (op, payload, cmd_id) =
        claim_request(&agent_task, "2026-11-30T09:00:00", "node-1", &json!(55)).unwrap();
    assert_eq!(op, "scheduler.task.claim_due");
    assert_eq!(payload["lane"], "poll");
    assert_eq!(payload["user_id"], 4);
    let expected_claim_digest = expected_envelope_digest(&json!({
        "operation": "scheduler.task.claim_due",
        "owner_user_id": 4,
        "claimant": "node-1",
        "payload": payload,
    }));
    assert_eq!(
        cmd_id,
        format!(
            "scheduler.claim:t-agent:2026-11-30T09:00:00:node-1:{}",
            &expected_claim_digest[..16]
        )
    );
    assert_command_id_hygiene(&cmd_id);
    assert_eq!(run_claimed_kind("agent"), "proactive");
    assert_eq!(run_claimed_kind("prompt"), "record");
    assert_eq!(thread_name("t-agent"), "tofu-scheduled-t-agent");
    assert!(claim_outcome(&json!({"claimed": true})));
    assert!(!claim_outcome(&json!({"claimed": false})));
    assert!(!claim_outcome(&json!({})));

    let missing_id = claim_request(
        &json!({"user_id": 4}),
        "2026-11-30T09:00:00",
        "n",
        &json!(55),
    )
    .unwrap_err();
    assert_eq!(missing_id, RpcError::key_error("id"));

    // Settlement validation and lookup short-circuiting.
    assert_eq!(
        validate_settle_execution("ok", &json!("2026-11-30T09:00:00")),
        Ok(())
    );
    assert_eq!(
        validate_settle_execution("pending", &json!("2026-11-30T09:00:00")),
        Err("Invalid execution settlement".to_owned())
    );
    assert_eq!(
        validate_settle_execution("error", &json!("")),
        Err("Invalid execution settlement".to_owned())
    );
    assert_eq!(
        validate_settle_execution("error", &json!("x".repeat(65))),
        Err("Invalid execution settlement".to_owned())
    );
    assert_eq!(
        validate_execution_lookup(&json!({"indexed": false, "matched": true})),
        Err("Invalid execution lookup response".to_owned())
    );
    assert_eq!(
        validate_execution_lookup(&json!({"indexed": true, "matched": false, "extra": 1})),
        Err("Invalid execution lookup response".to_owned())
    );

    let short_circuit = finalize_settle_execution(
        4,
        &json!("exec-1"),
        "ok",
        "2026-11-30T09:00:00",
        &json!({"indexed": true, "matched": false}),
        "s1",
    )
    .unwrap();
    assert_eq!(short_circuit["short_circuit"], true);
    let settle = finalize_settle_execution(
        4,
        &json!("exec-1"),
        "ok",
        "2026-11-30T09:00:00",
        &json!({"indexed": true, "matched": true}),
        "s1",
    )
    .unwrap();
    assert_eq!(settle["short_circuit"], false);
    assert_eq!(settle["operation"], "scheduler.task.settle_execution");
    let expected_settle_digest = expected_envelope_digest(&json!({
        "operation": "scheduler.task.settle_execution",
        "owner_user_id": 4,
        "payload": settle["payload"],
    }));
    let settle_cmd = settle["command_id"].as_str().unwrap();
    assert_eq!(
        settle_cmd,
        format!(
            "scheduler.settle:4:exec-1:s1:{}",
            &expected_settle_digest[..16]
        )
    );
    assert_command_id_hygiene(settle_cmd);

    // Execution log truncation & owner isolation filtering.
    let long_result = "中".repeat(2500);
    let record =
        prepare_run_record(&agent_task, true, &long_result, "2026-11-30T09:00:00").unwrap();
    assert_eq!(
        record["log_entry"]["result"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        2000
    );
    assert_eq!(record["preview"].as_str().unwrap().chars().count(), 200);

    let entries = vec![
        json!({"user_id": 1, "task_id": "a", "seq": 1}),
        json!({"user_id": 2, "task_id": "a", "seq": 2}),
        json!({"user_id": 1, "task_id": "b", "seq": 3}),
        json!({"user_id": 1, "task_id": "a", "seq": 4}),
        json!({"user_id": "1", "task_id": "a", "seq": 5}),
    ];
    let last_two = filter_execution_log(&entries, 1, Some("a"), 2);
    assert_eq!(
        last_two
            .iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![4, 5]
    );
    let zero_limit = filter_execution_log(&entries, 1, None, 0);
    assert_eq!(zero_limit.len(), 4);
    let negative_limit = filter_execution_log(&entries, 1, None, -2);
    assert_eq!(
        negative_limit
            .iter()
            .map(|e| e["seq"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![4, 5]
    );

    // Preflight execution policy checks.
    let blocked_backup = plan_task_execution(
        "storage_backup",
        "b1",
        "Backup",
        true,
        false,
        None,
        true,
        &[],
    );
    assert_eq!(blocked_backup["action"], "return");
    assert_eq!(blocked_backup["ok"], false);
    let blocked_cmd = plan_task_execution("command", "c1", "Cmd", false, true, None, true, &[]);
    assert_eq!(blocked_cmd["ok"], false);
    let missing_ws = plan_task_execution(
        "command",
        "c1",
        "Cmd",
        true,
        true,
        Some("/gone"),
        false,
        &[],
    );
    assert_eq!(missing_ws["ok"], false);
    assert!(missing_ws["text"].as_str().unwrap().contains("/gone"));
    let allowed_cmd =
        plan_task_execution("command", "c1", "Cmd", true, true, Some("/ok"), true, &[]);
    assert_eq!(allowed_cmd["action"], "code_exec");
    assert_eq!(allowed_cmd["cwd"], "/ok");
    let svc = plan_task_execution(
        "router_watchdog_review",
        "s1",
        "Watchdog",
        false,
        false,
        None,
        false,
        &["router_watchdog_review".to_owned()],
    );
    assert_eq!(svc["action"], "service");
    let unknown = plan_task_execution("unknown_kind", "u1", "U", false, false, None, false, &[]);
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["text"], "Unknown task type: unknown_kind");
}

#[test]
fn enrich_listed_tasks_principals_formatting_and_bootstrap_plan_match_contract() {
    let rows = vec![
        json!({
            "id": "cron-on",
            "schedule": "0 9 * * *",
            "enabled": true,
            "task_type": "prompt",
            "tools_config": {"k": 1},
        }),
        json!({
            "id": "once-on",
            "schedule": "once:2026-12-05 10:00",
            "enabled": true,
            "task_type": "prompt",
            "tools_config": "{}",
        }),
        json!({
            "id": "cron-off",
            "schedule": "0 9 * * *",
            "enabled": false,
            "task_type": "prompt",
            "tools_config": "{}",
        }),
    ];
    let enriched = enrich_listed_tasks(&rows, "2026-11-30T08:00:00").unwrap();
    assert_eq!(enriched.len(), 3);
    assert_eq!(enriched[0]["task"]["next_run"], "2026-11-30T09:00:00");
    assert_eq!(enriched[0]["task"]["schedule_human"], "at 09:00, daily");
    assert_eq!(enriched[0]["task"]["tools_config"], "{\"k\":1}");
    assert_eq!(enriched[1]["task"]["next_run"], Value::Null);
    assert_eq!(
        enriched[1]["task"]["schedule_human"],
        "once at 2026-12-05 10:00"
    );
    assert_eq!(enriched[2]["task"]["next_run"], Value::Null);

    // Principal spec for user vs system scopes.
    let user_spec = task_principal_spec(&json!({"user_id": 5}), None, Some(&json!("t-1"))).unwrap();
    assert_eq!(user_spec["kind"], "user");
    assert_eq!(user_spec["subject_id"], "scheduled-user:5");
    assert_eq!(user_spec["tenant_id"], "t-1");
    let sys_spec = task_principal_spec(&json!({"user_id": 5}), Some("backup"), None).unwrap();
    assert_eq!(sys_spec["kind"], "system");
    assert_eq!(sys_spec["subject_id"], "scheduler.backup");
    assert_eq!(sys_spec["scopes"], json!(["backup"]));

    // Stop timeout clamping and invalid fallback.
    assert_eq!(parse_stop_timeout(Some(&json!(5.5))), (5.5, false));
    assert_eq!(parse_stop_timeout(Some(&json!(-3.0))), (0.0, false));
    assert_eq!(parse_stop_timeout(Some(&json!(" 1.25 "))), (1.25, false));
    assert_eq!(parse_stop_timeout(Some(&json!("NaN"))), (2.0, true));
    assert_eq!(parse_stop_timeout(None), (2.0, true));

    // Bootstrap plan gating.
    assert!(bootstrap_plan(false, true).is_empty());
    let with_backups = bootstrap_plan(true, true);
    let without_backups = bootstrap_plan(true, false);
    assert!(with_backups.contains(&"storage_backup"));
    assert!(with_backups.contains(&"storage_reclaim"));
    assert!(!without_backups.contains(&"storage_backup"));
    assert!(!without_backups.contains(&"storage_reclaim"));

    // Output formatting, sorted JSON escaping, and built-in task specs.
    assert_eq!(
        format_code_output("command", "", "oops", 2, None),
        (false, "\n[stderr] oops".to_owned())
    );
    assert_eq!(
        format_code_output("command", "   ", "", 0, None),
        (true, "(exit code: 0)".to_owned())
    );
    assert_eq!(
        format_code_output("command", "out", "", 0, Some("timed out")),
        (false, "timed out".to_owned())
    );
    assert_eq!(
        format_reserve_reclaim(
            &json!({"reclaimed": 3, "candidates": 5, "reclaimed_micro": 1200, "errors": 0})
        ),
        "reclaimed 3/5 hold(s), 1200µ (errors=0)"
    );
    assert_eq!(
        sorted_json_result(&json!({"b": "中", "a": [1, "x\n"]})),
        "{\"a\": [1, \"x\\n\"], \"b\": \"\\u4e2d\"}"
    );
    assert_eq!(
        daily_report_result(&json!({"ok": true, "b": "中", "a": 1})),
        (true, "{\"a\": 1, \"b\": \"中\", \"ok\": true}".to_owned())
    );
    assert_eq!(
        plan_run_task_now(
            &json!({"task_type": "provider_probe_daily", "system_key": "daily-provider-probe"}),
            true,
            "2026-11-30T09:00:00"
        ),
        json!({"found": true, "detect": true, "occurrence": "manual:2026-11-30T09:00:00"})
    );
    assert_eq!(
        plan_run_task_now(
            &json!({"task_type": "prompt", "system_key": ""}),
            true,
            "2026-11-30T09:00:00"
        ),
        json!({"found": false})
    );
    assert_eq!(
        builtin_task_spec("storage-backup").unwrap()["task_type"],
        "storage_backup"
    );
    assert_eq!(builtin_task_spec("nonexistent"), None);
    assert_eq!(
        service_task_metadata()["failures"]["project_wake"],
        "Project wake failed (see logs)"
    );
}

#[test]
fn format_storage_backup_and_reclaim_match_contract() {
    let ok = format_storage_backup(&json!({
        "ok": true,
        "backup": "b",
        "manifest": "m",
        "bytes": 3 * 1024 * 1024,
    }))
    .unwrap();
    assert_eq!(ok, "backup ok: b (3.0 MiB; manifest m)");
    let expected_backup_err = RpcError::runtime("storage backup returned an invalid result");
    for invalid in [
        json!({"ok": true, "backup": "b", "manifest": "m", "bytes": true}),
        json!({"ok": false, "backup": "b", "manifest": "m", "bytes": 10}),
        json!({"ok": true, "backup": "  ", "manifest": "m", "bytes": 10}),
        json!({"ok": true, "backup": "b", "manifest": "m", "bytes": -1}),
        json!("not-an-object"),
    ] {
        assert_eq!(
            format_storage_backup(&invalid).unwrap_err(),
            expected_backup_err
        );
    }
    let reclaim = format_storage_reclaim(&json!({
        "reclaimed": 2,
        "reclaimed_bytes": 1024 * 1024,
        "epochs_completed": 3,
        "epoch_in_progress": true,
    }))
    .unwrap();
    assert_eq!(
        reclaim,
        "reclaim requested: 2 blocks (1.0 MiB) freed over 3 passes since the storage engine started; a pass is running"
    );
    assert_eq!(
        format_storage_reclaim(&json!(null)).unwrap_err(),
        RpcError::runtime("storage reclaim returned an invalid result")
    );
}

#[test]
fn watchdog_review_command_id_is_stable_for_one_occurrence() {
    let first = watchdog_review_command_id(7, "review-task", "2026-12-01T23:07");
    let retry = watchdog_review_command_id(7, "review-task", "2026-12-01T23:07");
    assert_eq!(first, retry);
    assert!(first.starts_with("router-watchdog-review:"));
    assert_eq!(first.rsplit(':').next().unwrap().len(), 64);
}

#[test]
fn watchdog_review_command_id_changes_at_the_next_occurrence() {
    assert_ne!(
        watchdog_review_command_id(7, "review-task", "2026-12-01T23:07"),
        watchdog_review_command_id(7, "review-task", "2026-12-01T23:37")
    );
    assert_ne!(
        watchdog_review_command_id(7, "review-task", "2026-12-01T23:07"),
        watchdog_review_command_id(8, "review-task", "2026-12-01T23:07")
    );
}

fn is_lower_hex_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn expected_envelope_digest(envelope: &Value) -> String {
    use sha2::{Digest, Sha256};

    let canonical = format_python_sorted_json(envelope, true);
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

fn assert_command_id_hygiene(cmd_id: &str) {
    assert!(
        cmd_id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES,
        "command_id exceeded 200 bytes ({}): {cmd_id:?}",
        cmd_id.len()
    );
    assert!(
        !cmd_id.bytes().any(|b| b.is_ascii_control()),
        "command_id contained ASCII control byte: {cmd_id:?}"
    );
}

fn assert_fallback_digest(cmd_id: &str, expected_kind_prefix: &str, expected_digest: &str) {
    assert_command_id_hygiene(cmd_id);
    assert!(
        cmd_id.starts_with(expected_kind_prefix),
        "expected fallback prefix {expected_kind_prefix:?}, got {cmd_id:?}"
    );
    assert_eq!(
        cmd_id.rsplit(':').next(),
        Some(expected_digest),
        "expected trailing 64-hex digest in fallback {cmd_id:?}"
    );
}

#[test]
fn command_id_hygiene_claim_request() {
    let mut t1 = Map::new();
    t1.insert("id".into(), json!("t-agent"));
    t1.insert("user_id".into(), json!(4));
    t1.insert("task_type".into(), json!("agent"));
    let mut t2 = Map::new();
    t2.insert("task_type".into(), json!("agent"));
    t2.insert("user_id".into(), json!(4));
    t2.insert("id".into(), json!("t-agent"));

    let mut iv1 = Map::new();
    iv1.insert("b".into(), json!(2));
    iv1.insert("a".into(), json!(1));
    let mut iv2 = Map::new();
    iv2.insert("a".into(), json!(1));
    iv2.insert("b".into(), json!(2));

    let now = "2026-11-30T09:00:00";
    let (op1, p1, id1) = claim_request(
        &Value::Object(t1.clone()),
        now,
        "node-1",
        &Value::Object(iv1),
    )
    .unwrap();
    let (_, _, id2) =
        claim_request(&Value::Object(t2), now, "node-1", &Value::Object(iv2)).unwrap();
    assert_eq!(op1, "scheduler.task.claim_due");
    assert!(p1.get("claimant").is_none(), "wire payload stays clean");
    assert_eq!(id1, id2, "key order must not change claim command_id");

    let digest = expected_envelope_digest(&json!({
        "operation": "scheduler.task.claim_due",
        "owner_user_id": 4,
        "claimant": "node-1",
        "payload": p1,
    }));
    let suffix = id1
        .strip_prefix("scheduler.claim:t-agent:2026-11-30T09:00:00:node-1:")
        .expect("short claim command_id keeps readable prefix and appends digest");
    assert!(is_lower_hex_len(suffix, 16));
    assert_eq!(suffix, &digest[..16]);
    assert_command_id_hygiene(&id1);

    // Distinct claimant changes both prefix and digest; same claimant retries match.
    let (_, p_other_c, id_other_c) = claim_request(
        &Value::Object(t1.clone()),
        now,
        "node-2",
        &json!({"a": 1, "b": 2}),
    )
    .unwrap();
    assert_ne!(id1, id_other_c);
    assert_ne!(id1.rsplit(':').next(), id_other_c.rsplit(':').next());
    let (_, _, id_retry) = claim_request(
        &Value::Object(t1.clone()),
        now,
        "node-2",
        &json!({"b": 2, "a": 1}),
    )
    .unwrap();
    assert_eq!(id_other_c, id_retry);
    assert_eq!(p1, p_other_c);

    // Payload diff (different lane or minimum_interval) changes digest.
    let (_, _, id_diff_iv) =
        claim_request(&Value::Object(t1.clone()), now, "node-1", &json!(99)).unwrap();
    assert_ne!(id1, id_diff_iv);
    let (_, _, id_diff_lane) = claim_request(
        &json!({"id": "t-agent", "user_id": 4, "task_type": "prompt"}),
        now,
        "node-1",
        &json!({"a": 1, "b": 2}),
    )
    .unwrap();
    assert_ne!(id1, id_diff_lane);

    // Exact 200 vs 201 byte boundary and extreme overflow with distinct claimants.
    let fixed_len = "scheduler.claim::2026-11-30T09:00:00:n:".len() + 16;
    let task_200 = json!({"id": "x".repeat(200 - fixed_len), "user_id": 4});
    let (_, _, id_200) = claim_request(&task_200, now, "n", &json!(55)).unwrap();
    assert_eq!(id_200.len(), 200);
    assert!(is_lower_hex_len(id_200.rsplit(':').next().unwrap(), 16));

    let task_201 = json!({"id": "x".repeat(201 - fixed_len), "user_id": 4});
    let (_, p_201, id_201) = claim_request(&task_201, now, "n", &json!(55)).unwrap();
    let d_201 = expected_envelope_digest(&json!({
        "operation": "scheduler.task.claim_due",
        "owner_user_id": 4,
        "claimant": "n",
        "payload": p_201,
    }));
    assert_fallback_digest(&id_201, "scheduler.claim:4:", &d_201);

    let huge_task = json!({"id": "t".repeat(400), "user_id": i64::MAX});
    let (_, p_huge_1, id_huge_1) =
        claim_request(&huge_task, &"z".repeat(300), &"c1".repeat(200), &json!(55)).unwrap();
    let (_, p_huge_2, id_huge_2) =
        claim_request(&huge_task, &"z".repeat(300), &"c2".repeat(200), &json!(55)).unwrap();
    assert_eq!(p_huge_1, p_huge_2);
    assert_command_id_hygiene(&id_huge_1);
    assert_command_id_hygiene(&id_huge_2);
    assert_ne!(
        id_huge_1, id_huge_2,
        "distinct claimants must not collide even on fallback"
    );
    assert_ne!(id_huge_1.rsplit(':').next(), id_huge_2.rsplit(':').next());

    // Multi-byte UTF-8 > 200 bytes triggers fallback.
    let utf8_task = json!({"id": "中".repeat(70), "user_id": 4});
    let (_, p_utf8, id_utf8) = claim_request(&utf8_task, now, "n", &json!(55)).unwrap();
    assert_fallback_digest(
        &id_utf8,
        "scheduler.claim:4:",
        &expected_envelope_digest(&json!({
            "operation": "scheduler.task.claim_due",
            "owner_user_id": 4,
            "claimant": "n",
            "payload": p_utf8,
        })),
    );

    // ASCII control bytes (incl. NUL and DEL) trigger fallback.
    for bad in ["a\0b", "a\nb", "a\rb", "a\tb", "a\x1fb", "a\x7fb"] {
        let (_, _, id_bad_t) =
            claim_request(&json!({"id": bad, "user_id": 4}), now, "node-1", &json!(55)).unwrap();
        let (_, _, id_bad_c) =
            claim_request(&json!({"id": "t-1", "user_id": 4}), now, bad, &json!(55)).unwrap();
        let (_, _, id_bad_n) = claim_request(
            &json!({"id": "t-1", "user_id": 4}),
            bad,
            "node-1",
            &json!(55),
        )
        .unwrap();
        assert_command_id_hygiene(&id_bad_t);
        assert_command_id_hygiene(&id_bad_c);
        assert_command_id_hygiene(&id_bad_n);
        assert!(id_bad_t.starts_with("scheduler.claim:4:"));
        assert!(id_bad_c.starts_with("scheduler.claim:4:"));
        assert!(id_bad_n.starts_with("scheduler.claim:4:"));
    }
}

#[test]
fn command_id_hygiene_run_result_request() {
    let mut t1 = Map::new();
    t1.insert("id".into(), json!("t-res"));
    t1.insert("user_id".into(), json!(5));
    let mut t2 = Map::new();
    t2.insert("user_id".into(), json!(5));
    t2.insert("id".into(), json!("t-res"));

    let now = "2026-12-01T08:00:00";
    let (op, p1, id1) = run_result_request(&Value::Object(t1.clone()), true, "ok", now).unwrap();
    let (_, _, id2) = run_result_request(&Value::Object(t2), true, "ok", now).unwrap();
    assert_eq!(op, "scheduler.task.record_result");
    assert_eq!(id1, id2);
    let digest = expected_envelope_digest(&json!({
        "operation": "scheduler.task.record_result",
        "owner_user_id": 5,
        "payload": p1,
    }));
    assert_eq!(
        id1,
        format!("scheduler.result:t-res:{now}:{}", &digest[..16])
    );
    assert_command_id_hygiene(&id1);

    let (_, _, id_diff_body) =
        run_result_request(&Value::Object(t1.clone()), true, "changed", now).unwrap();
    let (_, _, id_diff_ok) = run_result_request(&Value::Object(t1), false, "ok", now).unwrap();
    assert_ne!(id1, id_diff_body);
    assert_ne!(id1, id_diff_ok);

    let rec = prepare_run_record(&json!({"id": "t-res", "user_id": 5}), true, "ok", now).unwrap();
    assert_eq!(rec["command_id"], id1);

    let fixed_len = "scheduler.result::2026-12-01T08:00:00:".len() + 16;
    let (_, _, id_200) = run_result_request(
        &json!({"id": "r".repeat(200 - fixed_len), "user_id": 5}),
        true,
        "ok",
        now,
    )
    .unwrap();
    assert_eq!(id_200.len(), 200);
    let (_, p_201, id_201) = run_result_request(
        &json!({"id": "r".repeat(201 - fixed_len), "user_id": 5}),
        true,
        "ok",
        now,
    )
    .unwrap();
    assert_fallback_digest(
        &id_201,
        "scheduler.result:5:",
        &expected_envelope_digest(&json!({
            "operation": "scheduler.task.record_result",
            "owner_user_id": 5,
            "payload": p_201,
        })),
    );

    let (_, _, id_ctrl) = run_result_request(
        &json!({"id": "bad\0\n\x7f", "user_id": i64::MAX}),
        true,
        "ok",
        now,
    )
    .unwrap();
    assert_command_id_hygiene(&id_ctrl);
    assert!(id_ctrl.starts_with(&format!("scheduler.result:{}:", i64::MAX)));
}

#[test]
fn command_id_hygiene_prepare_ensure_keyed_task() {
    let now = "2026-12-01T00:00:00";
    let e1 = prepare_ensure_keyed_task(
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
        now,
        "boot-1",
    );
    let e2 = prepare_ensure_keyed_task(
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
        now,
        "boot-1",
    );
    assert_eq!(e1["command_id"], e2["command_id"]);
    let digest = expected_envelope_digest(&json!({
        "operation": "scheduler.task.ensure",
        "owner_user_id": 7,
        "payload": e1["payload"],
    }));
    assert_eq!(
        e1["command_id"],
        format!("scheduler.ensure:proactive-digest:boot-1:{}", &digest[..16])
    );
    assert_command_id_hygiene(e1["command_id"].as_str().unwrap());

    let e_diff = prepare_ensure_keyed_task(
        7,
        "proactive-digest",
        "Proactive Digest",
        "0 22 * * *",
        "cmd",
        "proactive_digest",
        "desc",
        300,
        true,
        false,
        now,
        "boot-1",
    );
    assert_ne!(e1["command_id"], e_diff["command_id"]);

    let e_owner = prepare_ensure_keyed_task(
        8,
        "proactive-digest",
        "Proactive Digest",
        "0 21 * * *",
        "cmd",
        "proactive_digest",
        "desc",
        300,
        true,
        false,
        now,
        "boot-1",
    );
    assert_ne!(e1["command_id"], e_owner["command_id"]);

    let long_key = "k".repeat(300);
    let e_long_1 = prepare_ensure_keyed_task(
        7,
        &long_key,
        "N",
        "0 1 * * *",
        "c",
        "t",
        "d",
        60,
        true,
        false,
        now,
        "boot-1",
    );
    let e_long_2 = prepare_ensure_keyed_task(
        7,
        &long_key,
        "N",
        "0 1 * * *",
        "c",
        "t",
        "d",
        60,
        true,
        false,
        now,
        "boot-2",
    );
    assert_fallback_digest(
        e_long_1["command_id"].as_str().unwrap(),
        "scheduler.ensure:7:",
        &expected_envelope_digest(&json!({
            "operation": "scheduler.task.ensure",
            "owner_user_id": 7,
            "payload": e_long_1["payload"],
        })),
    );
    assert_ne!(e_long_1["command_id"], e_long_2["command_id"]);

    let e_ctrl = prepare_ensure_keyed_task(
        7,
        "sys\0key",
        "N",
        "0 1 * * *",
        "c",
        "t",
        "d",
        60,
        true,
        false,
        now,
        "s\r\n1",
    );
    assert_command_id_hygiene(e_ctrl["command_id"].as_str().unwrap());
    assert!(e_ctrl["command_id"]
        .as_str()
        .unwrap()
        .starts_with("scheduler.ensure:7:"));
}

#[test]
fn settlement_replays_nested_execution_ids_without_reordering_the_payload() {
    let left = json!([{"z":1, "a":{"y":2, "b":3}}]);
    let right = json!([{"a":{"b":3, "y":2}, "z":1}]);
    for suffix in ["run".to_owned(), "x".repeat(MAX_RECEIPT_COMMAND_ID_BYTES)] {
        let settle = |id: &Value| {
            finalize_settle_execution(
                4,
                id,
                "ok",
                "2026-11-30T09:00:00",
                &json!({"indexed":true,"matched":true}),
                &suffix,
            )
            .unwrap()
        };
        let request = settle(&left);
        assert_eq!(request["command_id"], settle(&right)["command_id"]);
        assert_eq!(
            request["payload"]["execution_task_id"].to_string(),
            left.to_string()
        );
        assert_command_id_hygiene(request["command_id"].as_str().unwrap());
    }
}

#[test]
fn command_id_hygiene_finalize_settle_execution() {
    let lookup = json!({"indexed": true, "matched": true});
    let now = "2026-11-30T09:00:00";

    let mut exec1 = Map::new();
    exec1.insert("z".into(), json!(1));
    exec1.insert("a".into(), json!(2));
    let mut exec2 = Map::new();
    exec2.insert("a".into(), json!(2));
    exec2.insert("z".into(), json!(1));

    let s1 = finalize_settle_execution(4, &Value::Object(exec1), "ok", now, &lookup, "s1").unwrap();
    let s2 = finalize_settle_execution(4, &Value::Object(exec2), "ok", now, &lookup, "s1").unwrap();
    assert_eq!(s1["command_id"], s2["command_id"]);

    let s_str = finalize_settle_execution(4, &json!("exec-1"), "ok", now, &lookup, "s1").unwrap();
    let digest = expected_envelope_digest(&json!({
        "operation": "scheduler.task.settle_execution",
        "owner_user_id": 4,
        "payload": s_str["payload"],
    }));
    assert_eq!(
        s_str["command_id"],
        format!("scheduler.settle:4:exec-1:s1:{}", &digest[..16])
    );
    assert_command_id_hygiene(s_str["command_id"].as_str().unwrap());

    let s_err =
        finalize_settle_execution(4, &json!("exec-1"), "error", now, &lookup, "s1").unwrap();
    assert_ne!(s_str["command_id"], s_err["command_id"]);

    let s_long = finalize_settle_execution(
        4,
        &json!("e".repeat(350)),
        "ok",
        now,
        &lookup,
        &"s".repeat(250),
    )
    .unwrap();
    assert_fallback_digest(
        s_long["command_id"].as_str().unwrap(),
        "scheduler.settle:4:",
        &expected_envelope_digest(&json!({
            "operation": "scheduler.task.settle_execution",
            "owner_user_id": 4,
            "payload": s_long["payload"],
        })),
    );

    let s_ctrl =
        finalize_settle_execution(4, &json!("exec\0\x1b1"), "ok", now, &lookup, "suf\n1").unwrap();
    assert_command_id_hygiene(s_ctrl["command_id"].as_str().unwrap());
    assert!(s_ctrl["command_id"]
        .as_str()
        .unwrap()
        .starts_with("scheduler.settle:4:"));
}

#[test]
fn command_id_helper_bounds_untrusted_fallback_kind_and_min_owner() {
    assert_eq!(MAX_RECEIPT_COMMAND_ID_BYTES, 200);
    let (_, id_over) = content_addressed_command_id(
        "scheduler.op",
        i64::MIN,
        &"c".repeat(250),
        &"k".repeat(200),
        &["scope"],
        json!({"a": 1}),
        None,
    );
    let (_, id_ctrl) = content_addressed_command_id(
        "scheduler.op",
        i64::MIN,
        "bad\0cand",
        "bad\0kind",
        &["scope"],
        json!({"a": 1}),
        None,
    );
    let expected_prefix = format!("scheduler:{}:", i64::MIN);
    assert_command_id_hygiene(&id_over);
    assert_command_id_hygiene(&id_ctrl);
    assert!(id_over.starts_with(&expected_prefix));
    assert!(id_ctrl.starts_with(&expected_prefix));
    assert_ne!(id_over, id_ctrl);
}

#[test]
fn update_validation_fractional_owner_and_i64_min_log_limit_are_safe() {
    // Non-integral float owner ID is rejected instead of truncated.
    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": 1.9})),
        Err(RpcError::value("scheduled task is missing a numeric owner"))
    );
    assert_eq!(
        task_owner_user_id_from_value(&json!({"user_id": 2.0})),
        Ok(2)
    );

    // prepare_update_task validates schedule and rejects malformed JSON string tools_config.
    let bad_sched = prepare_update_task(
        "t1",
        7,
        &json!({"schedule": "99 * * * *"}),
        None,
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap_err();
    assert_eq!(bad_sched.error_type, "ValueError");

    let bad_cfg = prepare_update_task(
        "t1",
        7,
        &json!({"tools_config": "{not-json"}),
        None,
        false,
        "2026-11-30T09:00:00",
    )
    .unwrap_err();
    assert_eq!(bad_cfg.error_type, "ValueError");
    assert!(bad_cfg.message.contains("invalid tools_config JSON"));

    // filter_execution_log handles i64::MIN without overflowing `-limit`.
    let entries = vec![
        json!({"user_id": 7, "task_id": "t1"}),
        json!({"user_id": 7, "task_id": "t1"}),
    ];
    assert!(filter_execution_log(&entries, 7, Some("t1"), i64::MIN).is_empty());
}

#[test]
fn feb29_leap_year_validates_in_non_leap_year_and_utc_once_avoids_dst_drift() {
    // 2025 is a non-leap year; Feb 29 (next occurs in 2028) must validate within 4-year cycle.
    validate_cron_schedule("0 9 29 2 *", 2025, 3, 1, 0, 0)
        .expect("Feb 29 validates in non-leap year");

    // UTC-aware once: comparison uses UTC epoch ms regardless of local offset representation.
    let tasks = vec![json!({
        "id": "wd-recheck-1",
        "schedule": "once:2026-12-01T08:00:00Z",
        "task_type": "router_watchdog_review",
        "run_count": 0,
    })];
    // At 15:30+08:00 (= 07:30Z), task is NOT due yet.
    let early = evaluate_due_tasks(&tasks, &[], "2026-12-01T15:30:00+08:00").unwrap();
    assert!(early.is_empty());
    // At 16:00+08:00 (= 08:00Z), task IS due.
    let due = evaluate_due_tasks(&tasks, &[], "2026-12-01T16:00:00+08:00").unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0]["kind"], json!("once_due"));

    // Monotonic UTC epoch ms claim interval never goes negative across DST fall-back.
    assert!(!claim_interval_elapsed_utc_ms(
        1_700_000_000_000,
        1_700_000_054_999,
        55
    ));
    assert!(claim_interval_elapsed_utc_ms(
        1_700_000_000_000,
        1_700_000_055_000,
        55
    ));
}
