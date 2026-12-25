use super::*;

const STALL_TEXT: &str = "该钩子阻止了我的回退方案。让我仅使用显式路径。";

fn blocked_round() -> ToolRoundOutcome {
    ToolRoundOutcome {
        tool_name: "run_command".into(),
        batch: 17,
        round_num: Some(17),
        status: "blocked".into(),
        results: vec![ToolResultMeta {
            badge: "blocked".into(),
            not_run: true,
            reason: "Tool blocked by pre-execution hook: Blocked catastrophic delete of $(git"
                .into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn ok_round() -> ToolRoundOutcome {
    ToolRoundOutcome {
        tool_name: "read_files".into(),
        batch: 3,
        status: "ok".into(),
        results: vec![ToolResultMeta {
            badge: "ok".into(),
            exit_code: Some("0".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn background_round(tool: &str) -> ToolRoundOutcome {
    ToolRoundOutcome {
        tool_name: tool.into(),
        batch: 1,
        round_num: Some(1),
        status: "done".into(),
        results: vec![ToolResultMeta {
            exit_code: Some("background".into()),
            badge: "background".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn inputs<'a>(rounds: &'a [ToolRoundOutcome], text: &'a str) -> StallInputs<'a> {
    StallInputs {
        tool_rounds: rounds,
        answer_text: text,
        answer_tool_calls: &[],
        pending_human_guidance: false,
        nudges_used: 0,
        round_num: 18,
        require_action_on_open_work: false,
    }
}

#[test]
fn coordinator_prose_only_plan_is_nudged_when_open_work_requires_action() {
    let mut inp = inputs(
        &[],
        "I will now dispatch the 4 workers to implement the plan.",
    );
    assert_eq!(
        should_nudge_intent_stall(&inp),
        (false, REASON_NO_TOOL_ROUNDS)
    );
    inp.require_action_on_open_work = true;
    assert_eq!(
        should_nudge_intent_stall(&inp),
        (true, REASON_COORDINATOR_PLAN_STALL)
    );
    // After a successful read-only tool call, announcing delegation without calling tools is also nudged.
    let ok_read = ToolRoundOutcome {
        tool_name: "read_files".into(),
        status: "done".into(),
        ..Default::default()
    };
    let rounds = [ok_read];
    let mut inp2 = inputs(&rounds, "接下来我将派发并行 worker 执行修改。");
    inp2.require_action_on_open_work = true;
    assert_eq!(
        should_nudge_intent_stall(&inp2),
        (true, REASON_COORDINATOR_PLAN_STALL)
    );
}

fn verdict(rounds: &[ToolRoundOutcome], text: &str) -> (bool, &'static str) {
    should_nudge_intent_stall(&inputs(rounds, text))
}

// packages/tofu-tasks/src

#[test]
fn the_ground_truth_sample_is_nudged() {
    assert_eq!(
        verdict(&[blocked_round()], STALL_TEXT),
        (true, "intent_stall")
    );
}

#[test]
fn an_errored_round_also_counts_not_just_a_blocked_one() {
    let mut errored = ok_round();
    errored.results[0] = ToolResultMeta {
        badge: "error".into(),
        exit_code: Some("1".into()),
        ..Default::default()
    };
    assert!(verdict(&[errored], STALL_TEXT).0);
}

#[test]
fn a_successful_previous_round_is_not_a_stall() {
    let text = "Done. All 27 tests pass.";
    assert_eq!(verdict(&[ok_round()], text), (false, "prev_tool_ok"));
}

#[test]
fn a_round_that_still_called_a_tool_is_not_a_stall() {
    let rounds = [blocked_round()];
    let calls = [ToolCall {
        id: "c1".into(),
        name: "run_command".into(),
        arguments: "{}".into(),
    }];
    let mut probe = inputs(&rounds, "Retrying with explicit paths.");
    probe.answer_tool_calls = &calls;
    assert_eq!(should_nudge_intent_stall(&probe), (false, "has_tool_calls"));
}

#[test]
fn an_absent_tool_is_never_nudged() {
    let absent = ToolRoundOutcome {
        tool_name: "project_board_complete".into(),
        batch: 9,
        status: "rejected".into(),
        rejected: Some("{'attempted': 'project_board_complete'}".into()),
        results: vec![ToolResultMeta {
            badge: "error".into(),
            reason: "Error: `project_board_complete` is not a real tool and was NOT \
                     executed. It is not in the list of tools available to you this turn."
                .into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert_eq!(
        verdict(&[absent], "Let me mark it done another way."),
        (false, "non_retryable")
    );
}

#[test]
fn a_hand_back_to_the_user_is_never_nudged() {
    let ask = ToolRoundOutcome {
        tool_name: "ask_user".into(),
        batch: 18,
        status: "ok".into(),
        ..Default::default()
    };
    assert_eq!(
        verdict(&[blocked_round(), ask], "要我按 A 还是 B 走?"),
        (false, "awaiting_human")
    );
}

#[test]
fn a_prose_hand_back_is_suppressed_by_the_self_declaration() {
    let text = "两条路你定。[END_TURN: awaiting_human]";
    assert_eq!(verdict(&[blocked_round()], text), (false, "awaiting_human"));
}

#[test]
fn an_explicit_done_or_blocked_declaration_also_stops() {
    for declared in ["done", "blocked"] {
        let text = format!("收工。[END_TURN: {declared}]");
        assert_eq!(
            verdict(&[blocked_round()], &text),
            (false, "awaiting_human")
        );
    }
}

#[test]
fn an_invented_end_reason_does_not_suppress_the_nudge() {
    let text = "继续。[END_TURN: whatever_i_want]";
    assert_eq!(parse_end_turn_reason(text), None);
    assert!(verdict(&[blocked_round()], text).0);
}

#[test]
fn wording_is_not_a_criterion_in_either_direction() {
    assert!(verdict(&[blocked_round()], "嗯。").0);
    assert_eq!(
        verdict(&[ok_round()], "让我立刻用显式路径重跑一遍。"),
        (false, "prev_tool_ok")
    );
}

#[test]
fn the_analyser_re_drives_the_loop_and_appends_the_nudge() {
    let rounds = [blocked_round()];
    let StallDecision::Nudge(nudged) = stall_decision(&inputs(&rounds, STALL_TEXT)) else {
        panic!("the intent stall must re-drive the loop");
    };
    let StallNudge {
        assistant,
        nudge,
        record,
    } = *nudged;
    assert_eq!(assistant, Message::text(Role::Assistant, STALL_TEXT));
    assert_eq!(nudge, Message::text(Role::User, NUDGE_TEXT));
    // packages/tofu-server/tests::
    // test_the_record_carries_the_trigger_provenance
    assert_eq!(
        record,
        StallNudgeRecord {
            round: 20,
            tool: "run_command".into(),
            failed_round: Some(17),
            badge: "blocked".into(),
            prompt: NUDGE_TEXT,
            max: 1,
        }
    );
}

#[test]
fn the_nudge_is_bounded_to_one_per_task() {
    let rounds = [blocked_round()];
    let mut probe = inputs(&rounds, STALL_TEXT);
    probe.nudges_used = 1;
    assert_eq!(
        stall_decision(&probe),
        StallDecision::Settle {
            reason: REASON_BUDGET_EXHAUSTED
        }
    );
}

#[test]
fn a_normal_stop_is_untouched() {
    let rounds = [ok_round()];
    assert_eq!(
        stall_decision(&inputs(&rounds, "All done.")),
        StallDecision::Settle {
            reason: "prev_tool_ok"
        }
    );
}

#[test]
fn live_structured_wait_suppresses_stall() {
    for status in ["pending_approval", "awaiting_human", "awaiting_stdin"] {
        let wait = ToolRoundOutcome {
            tool_name: "run_command".into(),
            status: status.into(),
            ..Default::default()
        };
        assert_eq!(
            verdict(&[blocked_round(), wait], STALL_TEXT),
            (false, "awaiting_human")
        );
    }
}

#[test]
fn pending_human_guidance_suppresses_stall() {
    let rounds = [blocked_round()];
    let mut probe = inputs(&rounds, STALL_TEXT);
    probe.pending_human_guidance = true;
    assert_eq!(should_nudge_intent_stall(&probe), (false, "awaiting_human"));
}

#[test]
fn end_turn_declaration_requires_closing_bracket() {
    for reason in ["done", "blocked", "awaiting_human"] {
        assert_eq!(
            parse_end_turn_reason(&format!("Status. [END_TURN: {reason}")),
            None
        );
        assert_eq!(
            parse_end_turn_reason(&format!("Status. [END_TURN: {reason}]")),
            Some(reason)
        );
    }
}

#[test]
fn unknown_token_cannot_hide_later_explicit_handoff() {
    let text = "[END_TURN: unknown] Status. [END_TURN: awaiting_human]";
    assert_eq!(parse_end_turn_reason(text), Some("awaiting_human"));
    assert_eq!(verdict(&[blocked_round()], text), (false, "awaiting_human"));
}

#[test]
fn the_nudge_names_the_structural_fact_and_teaches_the_contract() {
    assert!(NUDGE_TEXT.contains("rejected or failed"));
    assert!(NUDGE_TEXT.contains("may already have executed"));
    assert!(NUDGE_TEXT.contains("do not blindly"));
    assert!(!NUDGE_TEXT.contains("so it never executed"));
    for reason in ["awaiting_human", "done", "blocked"] {
        assert!(NUDGE_TEXT.contains(&format!("{END_TURN_MARKER} {reason}]")));
    }
}

#[test]
fn git_guard_is_external_blocker_without_model_end_token() {
    let guarded = ToolRoundOutcome {
        tool_name: "run_command".into(),
        batch: 3,
        status: "rejected".into(),
        rejection_kind: Some("git_guard".into()),
        ..Default::default()
    };
    let mut sibling = ok_round();
    sibling.batch = 3;
    let mut rounds = vec![guarded, sibling];
    assert_eq!(verdict(&rounds, STALL_TEXT), (false, "external_blocker"));
    let mut later = ok_round();
    later.batch = 4;
    rounds.push(later);
    assert_eq!(verdict(&rounds, STALL_TEXT), (false, "prev_tool_ok"));
}

#[test]
fn empty_answer_is_not_a_stall() {
    assert_eq!(verdict(&[blocked_round()], " \n"), (false, "no_content"));
    assert_eq!(verdict(&[], STALL_TEXT), (false, "no_tool_rounds"));
}

// packages/tofu-tasks/src

#[test]
fn background_launch_does_not_nudge_duplicate_execution() {
    for tool in ["run_command", "code_exec"] {
        assert_eq!(
            verdict(
                &[background_round(tool)],
                "The command is running in the background."
            ),
            (false, "prev_tool_ok")
        );
    }
}

#[test]
fn background_flag_does_not_hide_structural_failure() {
    let failures: [fn(&mut ToolResultMeta); 7] = [
        |r| r.exit_code = Some("1".into()),
        |r| r.exit_code = Some("2".into()),
        |r| r.exit_code = Some("timeout".into()),
        |r| r.exit_code = Some("not-run".into()),
        |r| r.not_run = true,
        |r| r.badge = "error".into(),
        |r| r.result_type = "error".into(),
    ];
    for apply in failures {
        let mut entry = background_round("run_command");
        apply(&mut entry.results[0]);
        assert_eq!(verdict(&[entry], "bg"), (true, "intent_stall"));
    }
}

#[test]
fn background_receipt_does_not_hide_failed_round_status() {
    let mut entry = background_round("run_command");
    entry.status = "failed".into();
    assert_eq!(verdict(&[entry], "bg"), (true, "intent_stall"));
}

#[test]
fn background_sibling_does_not_hide_failure_in_same_batch() {
    let mut failed = background_round("run_command");
    failed.results[0] = ToolResultMeta {
        exit_code: Some("1".into()),
        badge: "exit 1".into(),
        ..Default::default()
    };
    let background = background_round("code_exec");
    for rounds in [
        [failed.clone(), background.clone()],
        [background.clone(), failed.clone()],
    ] {
        assert_eq!(verdict(&rounds, "bg"), (true, "intent_stall"));
    }
}

#[test]
fn background_result_does_not_hide_failure_in_same_round() {
    let mut entry = background_round("run_command");
    entry.results.push(ToolResultMeta {
        exit_code: Some("1".into()),
        ..Default::default()
    });
    assert_eq!(verdict(&[entry], "bg"), (true, "intent_stall"));
}

// packages/tofu-tasks/src (the
// `type: error` stamp is produced by `build_project_tool_meta`, upstream
// of this module; content mentioning "Error:" is never read here).

fn error_as_content(batch: u64, round_num: i64) -> ToolRoundOutcome {
    ToolRoundOutcome {
        tool_name: "read_files".into(),
        batch,
        round_num: Some(round_num),
        status: "done".into(),
        results: vec![ToolResultMeta {
            badge: "21961L".into(),
            result_type: "error".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn success_mentioning_error(batch: u64, round_num: i64) -> ToolRoundOutcome {
    ToolRoundOutcome {
        tool_name: "grep_search".into(),
        batch,
        round_num: Some(round_num),
        status: "done".into(),
        results: vec![ToolResultMeta {
            badge: "12 matches".into(),
            reason: "Error: requested line range 6171-6162 is empty".into(),
            exit_code: Some("0".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn successful_rounds_whose_content_mentions_error_are_not_failures() {
    assert!(!round_failed(&success_mentioning_error(6, 11)));
    assert!(round_failed(&error_as_content(25, 35)));
}

#[test]
fn recovered_failure_in_an_earlier_batch_is_covered() {
    let rounds = [error_as_content(25, 35), success_mentioning_error(26, 36)];
    assert_eq!(verdict(&rounds, STALL_TEXT), (false, "prev_tool_ok"));
}

#[test]
fn a_failure_in_the_final_batch_is_uncovered_even_beside_a_success() {
    let rounds = [error_as_content(9, 40), success_mentioning_error(9, 41)];
    assert_eq!(
        uncovered_failure(&rounds).and_then(|r| r.round_num),
        Some(40)
    );
    assert_eq!(verdict(&rounds, STALL_TEXT), (true, "intent_stall"));
}

#[test]
fn a_stall_directly_after_the_error_round_does_fire() {
    assert_eq!(
        verdict(&[error_as_content(25, 35)], STALL_TEXT),
        (true, "intent_stall")
    );
}

// packages/tofu-tasks/src

#[test]
fn the_control_token_is_removed_from_the_answer() {
    for (body, expect) in [
        (
            "Done — the migration is applied.\n\n[END_TURN: done]",
            "Done — the migration is applied.",
        ),
        (
            "I need your call on this.\n[END_TURN: awaiting_human]",
            "I need your call on this.",
        ),
        (
            "Blocked on credentials.\n\n\n[END_TURN: blocked]",
            "Blocked on credentials.",
        ),
        (
            "First part. [END_TURN: done] Second part.",
            "First part.  Second part.",
        ),
    ] {
        assert_eq!(strip_end_turn_marker(body), expect);
    }
}

#[test]
fn an_invented_reason_is_also_stripped() {
    let text = "All set.\n\n[END_TURN: banana]";
    assert_eq!(parse_end_turn_reason(text), None);
    assert_eq!(strip_end_turn_marker(text), "All set.");
}

#[test]
fn ordinary_prose_is_returned_untouched() {
    let body = "Here is the summary you asked for.\n\nNo control tokens in sight.";
    assert!(matches!(strip_end_turn_marker(body), Cow::Borrowed(b) if std::ptr::eq(b, body)));
}

#[test]
fn stripping_is_idempotent() {
    let once = strip_end_turn_marker("Done.\n\n[END_TURN: done]").into_owned();
    assert_eq!(strip_end_turn_marker(&once), once);
}

#[test]
fn bracketed_prose_that_is_not_the_token_survives() {
    let body = "See [END_TURN_MARKER] in the docs, and [note: keep this].";
    assert_eq!(strip_end_turn_marker(body), body);
}

#[test]
fn interior_blank_runs_collapse_only_after_a_token() {
    assert_eq!(
        strip_end_turn_marker("a\n\n\n\nb [END_TURN: done]\n\n"),
        "a\n\nb"
    );
    assert_eq!(strip_end_turn_marker("a\n\nb\n[END_TURN: x]"), "a\n\nb");
}

#[test]
fn the_nudge_text_teaches_exactly_the_token_the_stripper_removes() {
    let taught = end_turn_tokens(NUDGE_TEXT);
    assert_eq!(taught.len(), 3);
    for (start, end) in taught {
        let token = &NUDGE_TEXT[start..end];
        assert_eq!(
            strip_end_turn_marker(&format!("Answer.\n\n{token}")),
            "Answer."
        );
    }
}

#[test]
fn the_exact_nudge_text() {
    assert_eq!(
        NUDGE_TEXT,
        "[SYSTEM: UNRESOLVED TOOL FAILURE]\nA previous tool call was rejected or failed, \
         and no later tool result has resolved that failure. This response contains no \
         tool calls.\n\nInspect the failure evidence before deciding the next action. A \
         failed command may already have executed and changed state; do not blindly repeat \
         side effects. If recovery is needed, use an appropriate tool, adjusting invalid \
         arguments or checking existing state first.\nIf you are waiting on the user, or \
         the task is genuinely finished or blocked, end your turn with [END_TURN: \
         awaiting_human], [END_TURN: done] or [END_TURN: blocked] so this is not mistaken \
         for an interrupted turn."
    );
}

// SILENT marker (packages/tofu-channels-router/tests covers the lane).

#[test]
fn only_a_bare_silent_token_is_silence() {
    assert!(is_silent_turn("[SILENT]"));
    assert!(is_silent_turn("  [SILENT]\n[END_TURN: done]"));
    assert!(!is_silent_turn("Nothing to do. [SILENT]"));
    assert!(!is_silent_turn("silent"));
    assert_eq!(strip_silent_turn_marker("[SILENT]"), "");
    assert_eq!(strip_silent_turn_marker("x [SILENT]"), "x [SILENT]");
}

// packages/tofu-tasks/src

#[test]
fn the_next_message_starts_a_new_paragraph() {
    for (live, separator) in [
        ("answer", "\n\n"),
        ("answer\n", "\n"),
        ("answer\n\n", ""),
        ("", ""),
    ] {
        assert_eq!(paragraph_separator(live), separator);
    }
}

#[test]
fn the_stall_nudge_keeps_the_vetoed_answer_as_the_provisional_answer() {
    let answer = "The worktree is clean.";
    let mut live = answer.to_string();
    live.push_str(paragraph_separator(&live));
    // The nudged request fails: the provisional answer is delivered.
    assert_eq!(delivered_answer(&live), format!("{answer}\n\n"));
    // The follow-up only declares the end of the turn.
    live.push_str("[END_TURN: done]");
    assert_eq!(delivered_answer(&live), answer);
}

#[test]
fn a_provisional_answer_followed_by_prose_only_renders_once() {
    let mut live = "ANSWER".to_string();
    live.push_str(paragraph_separator(&live));
    live.push_str("ADDENDUM\n\n[END_TURN: done]");
    assert_eq!(delivered_answer(&live), "ANSWER\n\nADDENDUM");
}

#[test]
fn canonical_tool_args_sha256_normalizes_json_key_order_and_whitespace() {
    let a = canonical_tool_args_sha256(r#"{"b": 2, "a": {"y": true, "x": [1, 2]}}"#);
    let b = canonical_tool_args_sha256(r#"{"a":{"x":[1,2],"y":true},"b":2}"#);
    let c = canonical_tool_args_sha256(r#"{"a":{"x":[2,1],"y":true},"b":2}"#);
    assert_eq!(a, b);
    assert_ne!(a, c);
}

#[test]
fn failing_cycle_detects_identical_repeat_and_two_and_three_cycles() {
    let fp = |name: &str, args: &str, err: bool| ToolCallFingerprint::new(name, args, err);

    // 1. Period-1 identical repeat (even with reordered JSON keys).
    let p1 = vec![
        fp("edit_file", r#"{"path":"a.rs","target":"x"}"#, true),
        fp("edit_file", r#"{"target":"x","path":"a.rs"}"#, true),
    ];
    let hit1 = detect_failing_cycle(&p1).expect("period-1 failing repeat");
    assert_eq!(hit1.period, 1);
    assert_eq!(hit1.repetitions, 2);
    assert_eq!(hit1.cycle_tools, vec!["edit_file"]);
    let suffix1 = format_failing_cycle_recovery_suffix(&hit1);
    assert!(suffix1.contains("REPEATED FAILING CALL DETECTED"));
    assert!(suffix1.contains("edit_file"));

    // 3rd identical failure reports repetitions == 3.
    let mut p1_3 = p1.clone();
    p1_3.push(fp("edit_file", r#"{"path":"a.rs","target":"x"}"#, true));
    let hit1_3 = detect_failing_cycle(&p1_3).expect("period-1 triple repeat");
    assert_eq!(hit1_3.period, 1);
    assert_eq!(hit1_3.repetitions, 3);

    // 2. Period-2 failing oscillation: A(err), B(err), A(err), B(err).
    let p2 = vec![
        fp("run_command", r#"{"command":"cargo test"}"#, true),
        fp("edit_file", r#"{"path":"a.rs","target":"missing"}"#, true),
        fp("run_command", r#"{"command":"cargo test"}"#, true),
        fp("edit_file", r#"{"path":"a.rs","target":"missing"}"#, true),
    ];
    let hit2 = detect_failing_cycle(&p2).expect("period-2 failing oscillation");
    assert_eq!(hit2.period, 2);
    assert_eq!(hit2.repetitions, 2);
    assert_eq!(hit2.cycle_tools, vec!["run_command", "edit_file"]);
    let suffix2 = format_failing_cycle_recovery_suffix(&hit2);
    assert!(suffix2.contains("FAILING TOOL CYCLE DETECTED"));
    assert!(suffix2.contains("run_command -> edit_file"));

    // 3. Period-3 failing oscillation: A, B, C, A, B, C.
    let p3 = vec![
        fp("run_command", r#"{"command":"make a"}"#, true),
        fp("run_command", r#"{"command":"make b"}"#, true),
        fp("run_command", r#"{"command":"make c"}"#, true),
        fp("run_command", r#"{"command":"make a"}"#, true),
        fp("run_command", r#"{"command":"make b"}"#, true),
        fp("run_command", r#"{"command":"make c"}"#, true),
    ];
    let hit3 = detect_failing_cycle(&p3).expect("period-3 failing oscillation");
    assert_eq!(hit3.period, 3);
    assert_eq!(hit3.repetitions, 2);
    assert_eq!(hit3.cycle_tools.len(), 3);
}

#[test]
fn failing_cycle_never_triggers_on_valid_progress_or_succeeding_calls() {
    let fp = |name: &str, args: &str, err: bool| ToolCallFingerprint::new(name, args, err);

    // Single failure never triggers.
    assert_eq!(
        detect_failing_cycle(&[fp("run_command", r#"{"command":"pytest"}"#, true)]),
        None
    );

    // Intervening successful edit between identical failing test runs is valid progress.
    let edit_retest = vec![
        fp("run_command", r#"{"command":"pytest"}"#, true),
        fp("edit_file", r#"{"path":"app.py","target":"a"}"#, false),
        fp("run_command", r#"{"command":"pytest"}"#, true),
        fp("edit_file", r#"{"path":"app.py","target":"b"}"#, false),
        fp("run_command", r#"{"command":"pytest"}"#, true),
    ];
    assert_eq!(detect_failing_cycle(&edit_retest), None);

    // Identical succeeding calls never trigger.
    let ok_repeats = vec![
        fp("read_file", r#"{"path":"a.rs"}"#, false),
        fp("read_file", r#"{"path":"a.rs"}"#, false),
    ];
    assert_eq!(detect_failing_cycle(&ok_repeats), None);

    // Distinct failing arguments never trigger.
    let varied_failures = vec![
        fp("run_command", r#"{"command":"pytest tests/a.py"}"#, true),
        fp("run_command", r#"{"command":"pytest tests/b.py"}"#, true),
    ];
    assert_eq!(detect_failing_cycle(&varied_failures), None);

    // Polling ok + failing check oscillation is not an all-failing doom loop.
    let poll_and_check = vec![
        fp("poll", r#"{"id":"bg1"}"#, false),
        fp("run_command", r#"{"command":"check"}"#, true),
        fp("poll", r#"{"id":"bg1"}"#, false),
        fp("run_command", r#"{"command":"check"}"#, true),
    ];
    assert_eq!(detect_failing_cycle(&poll_and_check), None);
}

#[test]
fn post_edit_diagnostic_error_predicate_matches_all_lsp_and_ast_error_blocks_only() {
    assert!(has_post_edit_diagnostic_error(
        "edit_file",
        "Edited src/lib.rs\n[Diagnostics for src/lib.rs]\n  12:4: [error] expected `;`"
    ));
    assert!(has_post_edit_diagnostic_error(
        "write_file",
        "Wrote src/lib.rs\n[LSP Diagnostics for src/lib.rs]\n  12:4: [error] mismatched types"
    ));
    assert!(has_post_edit_diagnostic_error(
        "apply_patch",
        "Patched src/lib.rs\n[LSP Cross-File Diagnostics (newly introduced after editing src/lib.rs)]\n  src/main.rs:8:2: [error] missing argument"
    ));
    assert!(has_post_edit_diagnostic_error(
        "edit_file",
        "Edited Cargo.toml\n[Diagnostics for Cargo.toml]\n  [error] invalid TOML syntax"
    ));

    // Warning-only blocks and clean edits never trigger.
    assert!(!has_post_edit_diagnostic_error(
        "edit_file",
        "Edited src/lib.rs\n[LSP Diagnostics for src/lib.rs]\n  12:4: [warning] unused variable `x`"
    ));
    assert!(!has_post_edit_diagnostic_error(
        "edit_file",
        "Edited src/lib.rs (1 replacement)"
    ));

    // Read/search tools that read source code mentioning `[Diagnostics for ...]` never trigger.
    assert!(!has_post_edit_diagnostic_error(
        "read_file",
        "[Diagnostics for src/lib.rs]\n  12:4: [error] literal string in source code"
    ));
    assert!(!has_post_edit_diagnostic_error(
        "grep_search",
        "[Diagnostics for src/lib.rs]\n  12:4: [error] match"
    ));
}

#[test]
fn unresolved_post_edit_diagnostic_triggers_targeted_self_correction_nudge() {
    let diag_edit = ToolRoundOutcome {
        tool_name: "edit_file".into(),
        batch: 2,
        round_num: Some(2),
        status: "done".into(),
        results: vec![ToolResultMeta {
            badge: DIAGNOSTIC_ERROR_BADGE.into(),
            ..Default::default()
        }],
        ..Default::default()
    };

    // Premature prose-only stop after a diagnostic-error edit triggers diagnostic self-correction.
    assert_eq!(
        verdict(
            std::slice::from_ref(&diag_edit),
            "Done! Updated src/lib.rs."
        ),
        (true, REASON_DIAGNOSTIC_STALL)
    );
    let StallDecision::Nudge(nudged) = stall_decision(&inputs(
        std::slice::from_ref(&diag_edit),
        "Done! Updated src/lib.rs.",
    )) else {
        panic!("expected targeted diagnostic self-correction nudge");
    };
    assert_eq!(
        nudged.nudge,
        Message::text(Role::User, DIAGNOSTIC_NUDGE_TEXT)
    );
    assert_eq!(nudged.record.tool, "edit_file");
    assert_eq!(nudged.record.failed_round, Some(2));
    assert_eq!(nudged.record.badge, DIAGNOSTIC_ERROR_BADGE);
    assert_eq!(nudged.record.prompt, DIAGNOSTIC_NUDGE_TEXT);
    assert_eq!(end_turn_tokens(DIAGNOSTIC_NUDGE_TEXT).len(), 3);

    // Explicit [END_TURN: done|blocked|awaiting_human] bypasses the nudge cleanly.
    for reason in ["done", "blocked", "awaiting_human"] {
        assert_eq!(
            verdict(
                std::slice::from_ref(&diag_edit),
                &format!("Status.\n[END_TURN: {reason}]")
            ),
            (false, REASON_AWAITING_HUMAN)
        );
    }

    // A subsequent clean batch (follow-up edit or passing verification command) clears the stall.
    let mut clean_followup = ok_round();
    clean_followup.batch = 3;
    clean_followup.tool_name = "edit_file".into();
    assert_eq!(
        verdict(&[diag_edit.clone(), clean_followup], "Fixed and verified."),
        (false, REASON_PREV_TOOL_OK)
    );

    // Budget stays strictly bounded to MAX_STALL_NUDGES (1).
    let rounds = [diag_edit];
    let mut exhausted = inputs(&rounds, "Done.");
    exhausted.nudges_used = 1;
    assert_eq!(
        stall_decision(&exhausted),
        StallDecision::Settle {
            reason: REASON_BUDGET_EXHAUSTED
        }
    );
}
