use super::*;

#[test]
fn lazy_tool_results_defers_large_read_and_command_rounds() {
    let big = "a".repeat(5000);
    let turns = json!([{
        "turnId": "t1",
        "conversationId": "c1",
        "status": "completed",
        "projectionRevision": 2,
        "projection": {
            "segments": [{"type": "tool_use", "id": "call-1", "roundRef": "call-1"}],
            "toolRounds": [{
                "toolName": "read_files",
                "toolCallId": "call-1",
                "status": "done",
                "toolContent": big,
                "result": {"content": big, "ok": true}
            }]
        }
    }]);
    let out = turns_with_lazy_tool_results(&turns, "c1", "scope-abc");
    let round = &out[0]["projection"]["toolRounds"][0];
    assert!(round.get("toolContent").is_none());
    assert!(round["result"].get("content").is_none());
    assert_eq!(round["_snapshotToolResult"]["chars"], 5000);
    assert_eq!(round["_snapshotToolResult"]["ownerScope"], "scope-abc");

    let detail = tool_result_from_turn(&turns[0], "c1", "t1", 0, 2).unwrap();
    assert_eq!(detail["ok"], true);
    assert_eq!(detail["toolContent"], big);
    assert_eq!(
        tool_result_from_turn(&turns[0], "c1", "t1", 0, 1),
        Err(ToolResultError::Stale(2))
    );
    assert_eq!(
        tool_result_from_turn_value(&turns[0], "c1", "t1", &Value::Bool(true), 1),
        Err(ToolResultError::Stale(2))
    );
    assert_eq!(
        tool_result_from_turn_value(&turns[0], "c1", "t1", &Value::Bool(true), 2),
        Err(ToolResultError::NotFound)
    );
}

#[test]
fn utf16_preview_handles_surrogate_boundary() {
    let s = "😀".repeat(200);
    let p = utf16_preview(&s);
    // Each emoji is 2 UTF-16 code units, so 240 units = 120 emojis.
    assert_eq!(p.chars().count(), 120);
    // Odd UTF-16 prefix (1 ASCII + 120 emojis = 241 units) drops the trailing unpaired high surrogate cleanly.
    let shifted = format!("a{}", "😀".repeat(200));
    let ps = utf16_preview(&shifted);
    assert_eq!(ps.chars().count(), 120);
    assert!(ps.starts_with('a'));
}

#[test]
fn lazy_tool_results_enforces_thresholds_uniqueness_command_safety_and_strips_spoofs() {
    let exact_threshold = "x".repeat(MIN_LAZY_CHARS);
    let over_threshold = "y".repeat(MIN_LAZY_CHARS + 1);

    // Non-array or empty owner_scope returns input unchanged.
    assert_eq!(
        turns_with_lazy_tool_results(&json!({"not": "array"}), "c1", "scope"),
        json!({"not": "array"})
    );
    let simple =
        json!([{"status": "completed", "projectionRevision": 1, "projection": {"toolRounds": []}}]);
    assert_eq!(turns_with_lazy_tool_results(&simple, "c1", ""), simple);

    // Threshold boundary (4096 stays inline, 4097 defers), spoofed _snapshotToolResult
    // stripped even when not deferred, duplicate toolCallId stays inline, and unreferenced
    // segment mirror stays inline.
    let turns = json!([{
        "turnId": "t1",
        "conversationId": "c1",
        "status": "completed",
        "projectionRevision": 3,
        "projection": {
            "segments": [
                {"type": "tool_use", "id": "unlinked", "roundRef": "other-id"},
                {"type": "tool_use", "id": "ok-read", "roundRef": "ok-read"}
            ],
            "toolRounds": [
                {
                    "toolName": "read_files",
                    "toolCallId": "at-limit",
                    "status": "done",
                    "toolContent": exact_threshold,
                    "_snapshotToolResult": {"spoof": true}
                },
                {
                    "toolName": "grep_search",
                    "toolCallId": "ok-read",
                    "status": "done",
                    "toolContent": over_threshold
                },
                {
                    "toolName": "read_files",
                    "toolCallId": "dup",
                    "status": "done",
                    "toolContent": over_threshold
                },
                {
                    "toolName": "read_files",
                    "toolCallId": "dup",
                    "status": "done",
                    "toolContent": over_threshold
                },
                {
                    "toolName": "read_files",
                    "toolCallId": "unlinked",
                    "status": "done",
                    "toolContent": over_threshold
                },
                {
                    "toolName": "run_command",
                    "toolCallId": "cmd-safe",
                    "status": "done",
                    "toolContent": over_threshold,
                    "results": [{"exitCode": 0, "output": over_threshold}]
                },
                {
                    "toolName": "code_exec",
                    "toolCallId": "cmd-str-zero",
                    "status": "done",
                    "toolContent": "short",
                    "results": [{"exitCode": "0", "output": over_threshold}]
                },
                {
                    "toolName": "run_command",
                    "toolCallId": "cmd-nonzero",
                    "status": "done",
                    "toolContent": over_threshold,
                    "results": [{"exitCode": 1, "output": over_threshold}]
                },
                {
                    "toolName": "run_command",
                    "toolCallId": "cmd-bg-arg",
                    "status": "done",
                    "toolArgs": {"background": true},
                    "toolContent": over_threshold,
                    "results": [{"exitCode": 0, "output": over_threshold}]
                },
                {
                    "toolName": "run_command",
                    "toolCallId": "cmd-timeout-tail",
                    "status": "done",
                    "toolContent": format!("{over_threshold}\n[Command timed out]"),
                    "results": [{"exitCode": 0, "output": over_threshold}]
                },
                {
                    "toolName": "run_command",
                    "toolCallId": "cmd-unsafe-flag",
                    "status": "done",
                    "timedOut": true,
                    "toolContent": over_threshold,
                    "results": [{"exitCode": 0, "output": over_threshold}]
                }
            ]
        }
    }]);

    let out = turns_with_lazy_tool_results(&turns, "c1", "scope-1");
    let rounds = out[0]["projection"]["toolRounds"].as_array().unwrap();

    // idx 0: exactly MIN_LAZY_CHARS stays inline AND spoofed _snapshotToolResult is removed.
    assert_eq!(rounds[0]["toolContent"], exact_threshold);
    assert!(rounds[0].get("_snapshotToolResult").is_none());

    // idx 1: over threshold grep_search defers cleanly without fields:["toolContent","results"].
    assert!(rounds[1].get("toolContent").is_none());
    assert_eq!(rounds[1]["_snapshotToolResult"]["toolCallId"], "ok-read");
    assert_eq!(rounds[1]["_snapshotToolResult"]["roundIndex"], 1);
    assert!(rounds[1]["_snapshotToolResult"].get("fields").is_none());

    // idx 2 & 3: duplicate toolCallId stays inline.
    assert_eq!(rounds[2]["toolContent"], over_threshold);
    assert_eq!(rounds[3]["toolContent"], over_threshold);

    // idx 4: unreferenced segment mirror stays inline.
    assert_eq!(rounds[4]["toolContent"], over_threshold);

    // idx 5 & 6: safe run_command (exitCode 0) and code_exec (exitCode "0" with large output)
    // both defer, stripping results[*].output and recording fields.
    for idx in [5usize, 6usize] {
        assert!(rounds[idx].get("toolContent").is_none());
        assert!(rounds[idx]["results"][0].get("output").is_none());
        assert_eq!(
            rounds[idx]["_snapshotToolResult"]["fields"],
            json!(["toolContent", "results"])
        );
    }

    // idx 7..=10: unsafe command rounds stay inline.
    for (idx, round) in rounds.iter().enumerate().take(11).skip(7) {
        assert!(
            round.get("toolContent").is_some(),
            "unsafe command round {idx} must stay inline"
        );
        assert!(round.get("_snapshotToolResult").is_none());
    }

    // tool_result_from_turn returns results for safe command rounds and rejects unsafe/wrong identity.
    let cmd_detail = tool_result_from_turn(&turns[0], "c1", "t1", 5, 3).unwrap();
    assert_eq!(
        cmd_detail["contract"],
        "tofu.conversation-sync.tool-result/v1"
    );
    assert_eq!(cmd_detail["results"][0]["exitCode"], 0);
    assert_eq!(
        tool_result_from_turn(&turns[0], "c1", "t1", 7, 3),
        Err(ToolResultError::NotFound)
    );
    assert_eq!(
        tool_result_from_turn(&turns[0], "other-conv", "t1", 5, 3),
        Err(ToolResultError::NotFound)
    );
    assert_eq!(
        tool_result_from_turn(&turns[0], "c1", "t1", -1, 3),
        Err(ToolResultError::NotFound)
    );
    assert_eq!(
        tool_result_from_turn(&turns[0], "c1", "t1", 99, 3),
        Err(ToolResultError::NotFound)
    );
    assert_eq!(
        tool_result_from_turn(&Value::Null, "c1", "t1", 0, 0),
        Err(ToolResultError::NotFound)
    );
}

#[test]
fn plan_effect_row_inspection_covers_not_found_conflict_unsupported_schema_and_inspect() {
    let schemas = json!({
        "ProjectFileWriteReconciliation": {
            "type": "object",
            "required": ["taskId", "path"],
            "properties": {
                "taskId": {"type": "string"},
                "path": {"type": "string"}
            }
        }
    });
    let set = crate::schema_validation::CompiledSchemaSet::compile(schemas.as_object().unwrap());

    // Not found when rows empty or non-array.
    assert_eq!(
        plan_effect_row_inspection(&json!([]), "op-1", "workspace", Some("t1"), Some(&set)),
        json!({"status": "not_found"})
    );
    assert_eq!(
        plan_effect_row_inspection(&Value::Null, "op-1", "workspace", None, None),
        json!({"status": "not_found"})
    );

    // Duplicate matching operationId triggers evidence_conflict.
    let dup = json!([
        {"executionEffect": {"operationId": "op-1"}},
        {"executionEffect": {"operationId": "op-1"}}
    ]);
    assert_eq!(
        plan_effect_row_inspection(&dup, "op-1", "workspace", None, None),
        json!({"status": "verdict", "outcome": "unknown", "reason": "evidence_conflict"})
    );

    // Wrong scope, wrong toolName, or missing reconciliation -> unsupported.
    for bad_row in [
        json!([{"toolName": "write_file", "executionEffect": {"operationId": "op-1", "scope": "other", "reconciliation": {"taskId": "t1", "path": "a"}}}]),
        json!([{"toolName": "run_command", "executionEffect": {"operationId": "op-1", "scope": "workspace", "reconciliation": {"taskId": "t1", "path": "a"}}}]),
        json!([{"toolName": "write_file", "executionEffect": {"operationId": "op-1", "scope": "workspace"}}]),
    ] {
        assert_eq!(
            plan_effect_row_inspection(&bad_row, "op-1", "workspace", Some("t1"), Some(&set)),
            json!({"status": "verdict", "outcome": "unknown", "reason": "unsupported"})
        );
    }

    // Schema-invalid reconciliation fails closed as evidence_conflict.
    let bad_schema_row = json!([{
        "toolName": "write_file",
        "taskId": "t1",
        "executionEffect": {
            "operationId": "op-1",
            "scope": "workspace",
            "reconciliation": {"taskId": 999}
        }
    }]);
    assert_eq!(
        plan_effect_row_inspection(&bad_schema_row, "op-1", "workspace", Some("t1"), Some(&set)),
        json!({"status": "verdict", "outcome": "unknown", "reason": "evidence_conflict"})
    );

    // taskId mismatch rejects when schema_set is provided, reports taskIdMismatch=true without it.
    let mismatch_row = json!([{
        "toolName": "write_file",
        "taskId": "t-row",
        "executionEffect": {
            "operationId": "op-1",
            "scope": "workspace",
            "reconciliation": {"taskId": "t-ref", "path": "a.rs"}
        }
    }]);
    assert_eq!(
        plan_effect_row_inspection(
            &mismatch_row,
            "op-1",
            "workspace",
            Some("t-row"),
            Some(&set)
        ),
        json!({"status": "verdict", "outcome": "unknown", "reason": "evidence_conflict"})
    );
    let no_schema =
        plan_effect_row_inspection(&mismatch_row, "op-1", "workspace", Some("t-row"), None);
    assert_eq!(no_schema["status"], "inspect");
    assert_eq!(no_schema["taskIdMismatch"], true);

    // Matching single valid row yields inspect with taskIdMismatch=false.
    let ok_row = json!([{
        "toolName": "write_file",
        "taskId": "t1",
        "executionEffect": {
            "operationId": "op-1",
            "scope": "workspace",
            "reconciliation": {"taskId": "t1", "path": "a.rs"}
        }
    }]);
    assert_eq!(
        plan_effect_row_inspection(&ok_row, "op-1", "workspace", Some("t1"), Some(&set)),
        json!({
            "status": "inspect",
            "reference": {"taskId": "t1", "path": "a.rs"},
            "taskIdMismatch": false
        })
    );
}

#[test]
fn lazy_tool_results_in_place_matches_allocating_version_exactly() {
    let large_read = "line of read output 0123456789\n".repeat(200);
    let large_cmd = "stdout line 0123456789\n".repeat(250);
    let turns = json!([
        {
            "turnId": "t1",
            "status": "completed",
            "projectionRevision": 4,
            "projection": {
                "segments": [
                    {"type": "tool_use", "id": "c-read", "roundRef": "c-read"},
                    {"type": "tool_use", "id": "c-cmd", "roundRef": "c-cmd"},
                    {"type": "tool_use", "id": "c-nonref"},
                    {"type": "tool_use", "id": "c-spoof", "roundRef": "c-spoof"}
                ],
                "toolRounds": [
                    {
                        "toolName": "read_files",
                        "toolCallId": "c-read",
                        "status": "done",
                        "toolContent": large_read,
                        "result": {"content": large_read, "ok": true}
                    },
                    {
                        "toolName": "run_command",
                        "toolCallId": "c-cmd",
                        "status": "done",
                        "toolContent": large_cmd,
                        "results": [{"exitCode": 0, "output": large_cmd}],
                        "result": {"content": large_cmd, "ok": true}
                    },
                    {
                        "toolName": "read_files",
                        "toolCallId": "c-nonref",
                        "status": "done",
                        "toolContent": large_read
                    },
                    {
                        "toolName": "write_file",
                        "toolCallId": "c-spoof",
                        "status": "done",
                        "toolContent": large_read,
                        "_snapshotToolResult": {"spoofed": true}
                    },
                    {
                        "toolName": "run_command",
                        "toolCallId": "c-unsafe",
                        "status": "done",
                        "toolContent": format!("{large_cmd}[Command timed out]"),
                        "results": [{"exitCode": 0, "output": large_cmd}]
                    }
                ]
            }
        },
        {
            "turnId": "t2",
            "status": "running",
            "projectionRevision": 4,
            "projection": {
                "toolRounds": [{
                    "toolName": "read_files",
                    "toolCallId": "c-live",
                    "status": "done",
                    "toolContent": large_read
                }]
            }
        }
    ]);

    let expected = turns_with_lazy_tool_results(&turns, "conv-1", "owner-scope");
    let mut actual = turns.as_array().unwrap().clone();
    turns_with_lazy_tool_results_in_place(&mut actual, "conv-1", "owner-scope");
    assert_eq!(Value::Array(actual), expected);
}
