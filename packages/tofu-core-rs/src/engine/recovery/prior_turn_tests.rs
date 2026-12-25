use super::*;
use serde_json::json;

fn sample_lineage() -> AcceptedRecoveryLineage {
    AcceptedRecoveryLineage {
        owner_user_id: 7,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        successor_attempt_id: "att-2".into(),
        successor_task_id: "conversation-attempt:att-2".into(),
        successor_operation: "continue".into(),
        source_attempt_id: "att-1".into(),
        source_task_id: "task-1".into(),
        source_status: "interrupted".into(),
        source_cause: "server_restart".into(),
        source_inherits_working_view: false,
    }
}

fn strict_expectations() -> CheckpointPolicyExpectations {
    CheckpointPolicyExpectations {
        forbid_uncertain_effects: true,
        ..Default::default()
    }
}

#[test]
fn reconstruct_adopted_tool_rounds_preserves_rich_projection_metadata_and_inherited_hops() {
    // Multi-hop transcript: call `c1` inherited from attempt 1, call `c2` settled in attempt 2.
    let mut assistant_1 = Message::text(Role::Assistant, "");
    assistant_1.tool_calls.push(ToolCall {
        id: "c1".into(),
        name: "read_file".into(),
        arguments: r#"{"path":"AGENTS.md","start_line":1,"end_line":20}"#.into(),
    });
    let mut assistant_2 = Message::text(Role::Assistant, "");
    assistant_2.tool_calls.push(ToolCall {
        id: "c2".into(),
        name: "run_command".into(),
        arguments: r#"{"command":"git status"}"#.into(),
    });
    let messages = vec![
        Message::text(Role::User, "inspect"),
        assistant_1,
        Message::tool_result("c1", "file body"),
        assistant_2,
        Message::tool_result("c2", "clean"),
    ];
    // Source attempt 2's own task log only contains `c2`, NOT inherited `c1`.
    let settled_tools = vec![SettledToolEvidence {
        call_id: "c2".into(),
        tool_name: "run_command".into(),
        effect_state: "returned".into(),
        is_error: false,
        result: "clean".into(),
        operation_id: Some("op-2".into()),
    }];
    let projection = json!({
        "toolRounds": [
            {
                "toolCallId": "c1",
                "toolName": "read_file",
                "toolArgs": "{\"path\":\"AGENTS.md\",\"start_line\":1,\"end_line\":20}",
                "query": "Read AGENTS.md L1-20",
                "toolContent": "file body",
                "status": "done",
                "tStart": 1000,
                "tEnd": 1050,
                "attemptId": "att-1",
                "llmRound": 1
            },
            {
                "toolCallId": "c2",
                "toolName": "run_command",
                "toolArgs": "{\"command\":\"git status\"}",
                "query": "$ git status",
                "results": [{"command": "git status", "exitCode": 0, "badge": "exit 0"}],
                "toolContent": "clean",
                "status": "done",
                "attemptId": "att-2",
                "llmRound": 2
            }
        ]
    });
    let reconstructed =
        reconstruct_adopted_tool_rounds(&messages, 0, &settled_tools, projection.as_object());
    assert_eq!(reconstructed.len(), 2);
    assert_eq!(reconstructed[0]["toolCallId"], "c1");
    assert_eq!(reconstructed[0]["query"], "Read AGENTS.md L1-20");
    assert_eq!(
        reconstructed[0]["toolArgs"],
        "{\"path\":\"AGENTS.md\",\"start_line\":1,\"end_line\":20}"
    );
    assert_eq!(reconstructed[0]["attemptId"], "att-1");
    assert_eq!(reconstructed[1]["toolCallId"], "c2");
    assert_eq!(reconstructed[1]["results"][0]["badge"], "exit 0");
}

#[test]
fn multi_turn_checkpoint_with_prior_turn_tools_validates_and_reconstructs_only_current_turn_rounds()
{
    let mut post_messages = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "prior turn prompt"}),
    ];
    // 62 settled tool calls from Turn 1 in the compiled L0 ledger history.
    for i in 1..=62usize {
        let cid = format!("prior_call_{i}");
        post_messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": cid, "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
        }));
        post_messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("prior_call_{i}"),
            "content": format!("prior-out-{i}")
        }));
    }
    post_messages.push(json!({"role": "assistant", "content": "Turn 1 done."}));
    post_messages.push(json!({"role": "user", "content": "Turn 2 follow-up"}));

    // 6 settled tool calls belonging to Turn 2 Attempt 1.
    let mut source_events = Vec::new();
    for i in 1..=6usize {
        let cid = format!("own_call_{i}");
        let out = format!("own-out-{i}");
        post_messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": cid, "type": "function", "function": {"name": "grep_search", "arguments": "{}"}}]
        }));
        post_messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("own_call_{i}"),
            "content": out
        }));
        source_events.push(json!({"type": "round_start", "roundNum": i}));
        source_events.push(json!({
            "type": "tool_start",
            "toolCallId": format!("own_call_{i}"),
            "toolName": "grep_search",
            "roundNum": i
        }));
        source_events.push(json!({
            "type": "tool_complete",
            "toolCallId": format!("own_call_{i}"),
            "toolName": "grep_search",
            "toolContent": format!("own-out-{i}"),
            "isError": false
        }));
        source_events.push(json!({"type": "round_end", "roundNum": i, "reason": "tool_calls"}));
    }

    let summary = summarize_source_task_log(&source_events).unwrap();
    let lineage = sample_lineage();
    let archive = json!({
        "archive": {
            "id": "ckpt-att-1",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "priorTurnToolCount": 62,
                    "toolRoundCount": 6,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": post_messages,
    });

    let validated = validate_checkpoint_view(
        &lineage,
        "ckpt-att-1",
        &archive,
        &summary,
        None,
        &strict_expectations(),
    )
    .expect(
        "Turn 2 checkpoint with explicit priorTurnToolCount=62 and toolRoundCount=6 must validate",
    );
    assert_eq!(validated.prior_turn_tool_count, 62);
    assert_eq!(validated.tool_round_count, 6);
    assert_eq!(validated.attempt_tool_rounds, 6);

    let adopted_rounds = reconstruct_adopted_tool_rounds(
        &validated.messages,
        validated.prior_turn_tool_count,
        &validated.settled_tools,
        None,
    );
    assert_eq!(
        adopted_rounds.len(),
        6,
        "reconstructed Turn 2 projection.toolRounds must NOT leak the 62 prior-turn tools"
    );
    assert_eq!(adopted_rounds[0]["toolCallId"], "own_call_1");
    assert_eq!(adopted_rounds[5]["toolCallId"], "own_call_6");

    // Forged single-turn checkpoint claiming priorTurnToolCount without a Turn User boundary MUST fail closed.
    let forged_single_turn = json!({
        "archive": {
            "id": "ckpt-forged",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "priorTurnToolCount": 2,
                    "toolRoundCount": 2,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": [
            {"role": "user", "content": "single turn only"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "f1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "f1", "content": "forged-1"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "f2", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "f2", "content": "forged-2"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "own_call_1", "type": "function", "function": {"name": "grep_search", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "own_call_1", "content": "own-out-1"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "own_call_2", "type": "function", "function": {"name": "grep_search", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "own_call_2", "content": "own-out-2"},
        ],
    });
    let err = validate_checkpoint_view(
        &lineage,
        "ckpt-forged",
        &forged_single_turn,
        &summary,
        None,
        &strict_expectations(),
    )
    .unwrap_err();
    assert_eq!(err.code, RecoveryRefusalCode::CheckpointToolPrefixMismatch);
}

#[test]
fn legacy_wave3_checkpoint_without_prior_turn_tool_count_recovers_only_across_turn_user_boundary() {
    // Reproduce exact production failure: Turn 1 ran 62 tools, Turn 2 ran 6 own tools,
    // and the pre-fix Wave-3 binary saved `toolRoundCount: 68` with no `priorTurnToolCount`.
    let mut post_messages = vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "turn 1"}),
    ];
    for i in 1..=62usize {
        let cid = format!("p{i}");
        post_messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": cid, "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
        }));
        post_messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("p{i}"),
            "content": format!("pout-{i}")
        }));
    }
    post_messages.push(json!({"role": "assistant", "content": "turn 1 done"}));
    post_messages.push(json!({"role": "user", "content": "turn 2"}));

    let mut source_events = Vec::new();
    for i in 1..=6usize {
        let cid = format!("c{i}");
        post_messages.push(json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": cid, "type": "function", "function": {"name": "run_command", "arguments": "{}"}}]
        }));
        post_messages.push(json!({
            "role": "tool",
            "tool_call_id": format!("c{i}"),
            "content": format!("cout-{i}")
        }));
        source_events.push(json!({"type": "round_start", "roundNum": i}));
        source_events.push(json!({"type": "tool_start", "toolCallId": format!("c{i}"), "toolName": "run_command", "roundNum": i}));
        source_events.push(json!({"type": "tool_complete", "toolCallId": format!("c{i}"), "toolName": "run_command", "toolContent": format!("cout-{i}"), "isError": false}));
        source_events.push(json!({"type": "round_end", "roundNum": i, "reason": "tool_calls"}));
    }

    let summary = summarize_source_task_log(&source_events).unwrap();
    let legacy_archive = json!({
        "archive": {
            "id": "ckpt-att-1",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 68,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": post_messages,
    });

    let validated = validate_checkpoint_view(
        &sample_lineage(),
        "ckpt-att-1",
        &legacy_archive,
        &summary,
        None,
        &strict_expectations(),
    )
    .expect("legacy Wave-3 checkpoint (62 prior + 6 own = 68) must recover cleanly");
    assert_eq!(validated.prior_turn_tool_count, 62);
    assert_eq!(validated.tool_round_count, 6);
    assert_eq!(validated.attempt_tool_rounds, 6);

    let adopted_rounds = reconstruct_adopted_tool_rounds(
        &validated.messages,
        validated.prior_turn_tool_count,
        &validated.settled_tools,
        None,
    );
    assert_eq!(adopted_rounds.len(), 6);
    assert_eq!(adopted_rounds[0]["toolCallId"], "c1");
    assert_eq!(adopted_rounds[5]["toolCallId"], "c6");
}

#[test]
fn mixed_legacy_grandparent_to_fixed_child_multi_hop_recovery_adopts_only_current_turn_rounds() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::time::Duration;
    use tofu_contracts::storage_protocol::{
        read_frame, write_frame, Message as WireMessage, Response,
    };
    use tofu_storage_client::{ClientConfig, StorageV2Client};

    let make_turn_messages = |prior_count: usize, own_count: usize| -> Vec<Value> {
        let mut msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "turn 1"}),
        ];
        for i in 1..=prior_count {
            let pid = format!("p{i}");
            msgs.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": pid, "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]
            }));
            msgs.push(json!({
                "role": "tool",
                "tool_call_id": format!("p{i}"),
                "content": format!("pout-{i}")
            }));
        }
        msgs.push(json!({"role": "assistant", "content": "turn 1 complete"}));
        msgs.push(json!({"role": "user", "content": "turn 2"}));
        for i in 1..=own_count {
            let cid = format!("c{i}");
            msgs.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": cid, "type": "function", "function": {"name": "run_command", "arguments": "{}"}}]
            }));
            msgs.push(json!({
                "role": "tool",
                "tool_call_id": format!("c{i}"),
                "content": format!("cout-{i}")
            }));
        }
        msgs
    };

    // Grandparent `ckpt-att-0`: legacy pre-fix Wave-3 checkpoint (62 prior + 6 own = 68, no `priorTurnToolCount`).
    let gp_legacy = json!({
        "archive": {
            "id": "ckpt-att-0",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-0",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "toolRoundCount": 68,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": make_turn_messages(62, 6),
    });
    // Child `ckpt-att-1`: fixed checkpoint inheriting 6 from `att-0` and settling 4 own (`c7..=c10`) -> total 10 own + 62 prior.
    let child_fixed = json!({
        "archive": {
            "id": "ckpt-att-1",
            "convId": "conv-1",
            "resultStatus": "completed",
            "receipt": {
                "status": "completed",
                "implementation": CHECKPOINT_IMPLEMENTATION,
                "trigger": "checkpoint",
                "turnId": "turn-1",
                "attemptId": "att-1",
                "resumeWitness": {
                    "version": 1,
                    "turnId": "turn-1",
                    "priorTurnToolCount": 62,
                    "toolRoundCount": 10,
                    "executionDigest": resume_execution_digest("", ""),
                }
            }
        },
        "postMessages": make_turn_messages(62, 10),
    });
    let mut att1_events = Vec::new();
    let mut seq = 1i64;
    for i in 7..=10usize {
        let round = i - 6;
        att1_events
            .push(json!({"sequence": seq, "event": {"type": "round_start", "roundNum": round}}));
        seq += 1;
        att1_events.push(json!({"sequence": seq, "event": {"type": "tool_start", "roundNum": round, "toolCallId": format!("c{i}"), "toolName": "run_command"}}));
        seq += 1;
        att1_events.push(json!({"sequence": seq, "event": {"type": "tool_complete", "roundNum": round, "toolCallId": format!("c{i}"), "toolName": "run_command", "toolContent": format!("cout-{i}"), "isError": false}}));
        seq += 1;
        att1_events.push(
            json!({"sequence": seq, "event": {"type": "round_end", "roundNum": round, "reason": "tool_calls"}}),
        );
        seq += 1;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        loop {
            let Ok(frame) = read_frame(&mut stream) else {
                break;
            };
            match frame {
                WireMessage::Hello(hello) => {
                    let ack = WireMessage::Response(Response {
                        correlation_id: hello.correlation_id,
                        schema_id: *hello.schema_ids.last().unwrap(),
                        payload: Vec::new(),
                        status: 0,
                        error_code: None,
                        error_message: None,
                        retryable: false,
                    });
                    write_frame(&mut stream, &ack).unwrap();
                    stream.flush().unwrap();
                }
                WireMessage::Request(req) => {
                    let payload: Value = serde_json::from_slice(&req.payload).unwrap();
                    let reply: Result<Value, (&str, &str, bool)> = match req.operation.as_str() {
                        "worker_job.claim_state" => Ok(json!({"ok": true})),
                        "turn.attempt.get" => match payload["attempt_id"].as_str() {
                            Some("att-2") => Ok(json!({
                                "attemptId": "att-2",
                                "taskId": "conversation-attempt:att-2",
                                "turnId": "turn-1",
                                "conversationId": "conv-1",
                                "operation": "continue",
                                "status": "running",
                                "config": {
                                    "_resumeSource": {
                                        "attemptId": "att-1",
                                        "taskId": "conversation-attempt:att-1",
                                        "status": "interrupted",
                                        "cause": "server_restart",
                                    }
                                }
                            })),
                            Some("att-1") => Ok(json!({
                                "attemptId": "att-1",
                                "taskId": "conversation-attempt:att-1",
                                "turnId": "turn-1",
                                "conversationId": "conv-1",
                                "operation": "continue",
                                "status": "interrupted",
                                "config": {
                                    "_resumeSource": {
                                        "attemptId": "att-0",
                                        "taskId": "conversation-attempt:att-0",
                                        "status": "interrupted",
                                        "cause": "server_restart",
                                    }
                                }
                            })),
                            other => Err(("database_not_found", other.unwrap_or(""), false)),
                        },
                        "turn.get" => Ok(json!({
                            "turnId": "turn-1",
                            "conversationId": "conv-1",
                            "currentAttemptId": "att-2",
                            "status": "running",
                            "projectionRevision": 4,
                            "projection": {"content": "", "thinking": ""},
                        })),
                        "event.list" => Ok(Value::Array(att1_events.clone())),
                        "compaction_archive.get" => match payload["archive_id"].as_str() {
                            Some("ckpt-att-1") => Ok(child_fixed.clone()),
                            Some("ckpt-att-0") => Ok(gp_legacy.clone()),
                            _ => Err(("database_not_found", "missing archive", false)),
                        },
                        _ => Err(("database_protocol_error", "unexpected op", false)),
                    };
                    let wire = match reply {
                        Ok(body) => Response {
                            correlation_id: req.correlation_id,
                            schema_id: req.schema_id,
                            payload: serde_json::to_vec(&body).unwrap(),
                            status: 0,
                            error_code: None,
                            error_message: None,
                            retryable: false,
                        },
                        Err((code, msg, retryable)) => Response {
                            correlation_id: req.correlation_id,
                            schema_id: req.schema_id,
                            payload: Vec::new(),
                            status: 1,
                            error_code: Some(code.to_owned()),
                            error_message: Some(msg.to_owned()),
                            retryable,
                        },
                    };
                    write_frame(&mut stream, &WireMessage::Response(wire)).unwrap();
                    stream.flush().unwrap();
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    });

    let mut cfg = ClientConfig::new(
        "127.0.0.1",
        port,
        b"0123456789abcdef0123456789abcdef",
        7,
        Some(1),
    );
    cfg.read_attempts = 1;
    cfg.session_pool_size = Some(1);
    cfg.timeout = Duration::from_secs(2);
    let client = StorageV2Client::new(cfg).unwrap();
    let adopted = verify_and_adopt_checkpoint(
        &client,
        &AdoptRecoveryRequest {
            owner_user_id: 7,
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            successor_attempt_id: "att-2".into(),
            successor_task_id: "conversation-attempt:att-2".into(),
            claim: WorkerClaim {
                worker_id: "worker-1".into(),
                fencing_token: 3,
            },
            archive_id: "ckpt-att-1".into(),
            expectations: strict_expectations(),
            now_ms: 1_700_000_000_000,
        },
    )
    .expect("mixed legacy-grandparent -> fixed-child multi-hop resume must adopt cleanly");
    drop(client);
    let _ = server.join();

    assert_eq!(adopted.prior_turn_tool_count, 62);
    assert_eq!(adopted.tool_round_count, 10);
    assert_eq!(adopted.settled_tools.len(), 4);
    assert_eq!(adopted.adopted_tool_rounds.len(), 10);
    assert_eq!(adopted.adopted_tool_rounds[0]["toolCallId"], "c1");
    assert_eq!(adopted.adopted_tool_rounds[9]["toolCallId"], "c10");
}

#[test]
fn reconstruct_prior_usage_and_timing_preserve_multi_hop_history_across_hard_kills() {
    let mut cumulative = TurnUsageTotals::default();
    cumulative.record_round(
        1,
        "deepseek-v4.1-flash-1214",
        "R1",
        &json!({"prompt_tokens": 100_000, "completion_tokens": 2_000, "stream_elapsed_ms": 12_000}),
    );
    cumulative.record_round(
        2,
        "deepseek-v4.1-flash-1214",
        "R2",
        &json!({"prompt_tokens": 120_000, "completion_tokens": 1_500, "stream_elapsed_ms": 9_000}),
    );
    let source_events = vec![json!({
        "sequence": 1,
        "event": {
            "type": "round_usage",
            "roundNum": 1,
            "model": "deepseek-v4.1-flash-1214",
            "tag": "R1",
            "usage": {"prompt_tokens": 120_000, "completion_tokens": 1_500, "stream_elapsed_ms": 9_000}
        }
    })];
    let turn_projection = json!({
        "usage": cumulative.to_projection_json(),
        "apiRounds": cumulative.api_rounds,
        "lastRoundUsage": cumulative.last_round_usage,
        "model": "deepseek-v4.1-flash-1214",
    });
    let recovered_usage = reconstruct_prior_usage(turn_projection.as_object(), &source_events);
    assert_eq!(recovered_usage.rounds, 2);
    assert_eq!(recovered_usage.input_tokens, 220_000);
    assert_eq!(recovered_usage.output_tokens, 3_500);
    assert_eq!(recovered_usage.api_rounds.len(), 2);

    let lineage = AcceptedRecoveryLineage {
        owner_user_id: 1,
        conversation_id: "conv-1".into(),
        turn_id: "turn-1".into(),
        successor_attempt_id: "att-5".into(),
        successor_task_id: "conversation-attempt:att-5".into(),
        successor_operation: "continue".into(),
        source_attempt_id: "att-4".into(),
        source_task_id: "conversation-attempt:att-4".into(),
        source_status: "interrupted".into(),
        source_cause: "server_restart".into(),
        source_inherits_working_view: true,
    };
    let current_turn = json!({"turnId": "turn-1", "createdAt": 1_798_080_143_518_u64});
    let source_attempt = json!({
        "attemptId": "att-4",
        "createdAt": 1_798_084_020_000_u64,
        "startedAt": 1_798_084_022_000_u64,
    });
    let timing = reconstruct_prior_timing(
        &current_turn,
        &source_attempt,
        &lineage,
        turn_projection.as_object(),
        &[],
        &recovered_usage,
    );
    assert_eq!(timing.turn_started_at_ms, Some(1_798_080_143_518));

    let mut with_trace = turn_projection.as_object().unwrap().clone();
    with_trace.insert(
        "timingTrace".into(),
        json!({
            "version": 1,
            "tStart": 1_798_080_143_600_u64,
            "tEnd": 1_798_081_271_600_u64,
            "summary": {
                "admissionWaitMs": 82,
                "retryWaitMs": 300,
                "compactionMs": 1_400,
                "approvalWaitMs": 500,
                "orchestrationMs": 250,
                "startupMs": 180,
                "ttftMs": 1_900,
            },
            "spans": [
                {"spanId": "turn", "parent": null, "depth": 0, "kind": "turn", "name": "turn", "tStart": 1_798_080_143_600_u64, "tEnd": 1_798_081_271_600_u64, "status": "aborted", "attrs": {}},
                {"spanId": "compact-1", "parent": "turn", "depth": 1, "kind": "compaction", "name": "compaction", "tStart": 1_798_080_500_000_u64, "tEnd": 1_798_080_501_400_u64, "status": "done", "attrs": {}}
            ],
            "gaps": [{"tStart": 1_798_080_400_000_u64, "tEnd": 1_798_080_410_000_u64}],
        }),
    );
    let settled_timing = reconstruct_prior_timing(
        &current_turn,
        &source_attempt,
        &lineage,
        Some(&with_trace),
        &[],
        &recovered_usage,
    );
    assert_eq!(settled_timing.turn_started_at_ms, Some(1_798_080_143_600));
    assert_eq!(settled_timing.prior_t_end_ms, Some(1_798_081_271_600));
    assert_eq!(settled_timing.prior_admission_wait_ms, 82);
    assert_eq!(settled_timing.prior_retry_wait_ms, 300);
    assert_eq!(settled_timing.prior_compaction_ms, 1_400);
    assert_eq!(settled_timing.prior_approval_wait_ms, 500);
    assert_eq!(settled_timing.prior_orchestration_ms, 250);
    assert_eq!(settled_timing.prior_startup_ms, 180);
    assert_eq!(settled_timing.prior_ttft_ms, Some(1_900));
    assert_eq!(settled_timing.prior_spans.len(), 1);
    assert_eq!(settled_timing.prior_spans[0]["spanId"], "compact-1");
    assert_eq!(settled_timing.prior_gaps.len(), 1);
}
