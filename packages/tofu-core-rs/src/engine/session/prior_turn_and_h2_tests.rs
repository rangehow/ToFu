use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[test]
fn mid_prose_restart_stop_preserves_clean_tool_boundary_checkpoint_digest() {
    struct RecordingStore {
        checkpoints: Mutex<Vec<Value>>,
        terminal_projection: Mutex<Option<Value>>,
    }
    impl DurableStore for RecordingStore {
        fn record_events(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn commit_tool_intent(&self, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn commit_tool_settlement(&self, _: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
            self.checkpoints.lock().unwrap().push(checkpoint.clone());
            Ok(())
        }
        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }
        fn confirm_steers(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn requeue_steers(&self, _: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn settle_terminal(&self, _: &Value, projection: &Value) -> Result<(), StoreError> {
            *self.terminal_projection.lock().unwrap() = Some(projection.clone());
            Ok(())
        }
    }
    struct ToolThenCancelledProseProvider(AtomicUsize);
    impl ProviderPort for ToolThenCancelledProseProvider {
        fn stream(
            &self,
            _: &ProviderRequest,
            emit: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                emit(StreamItem::ToolCall(ToolCall {
                    id: "c-clean".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a"}"#.into(),
                }));
                ProviderOutcome::Completed {
                    text: String::new(),
                    finish_reason: "tool_calls".into(),
                    tool_calls: vec![ToolCall {
                        id: "c-clean".into(),
                        name: "read_file".into(),
                        arguments: r#"{"path":"a"}"#.into(),
                    }],
                    usage: json!({"prompt_tokens": 100, "completion_tokens": 10}),
                    reasoning_blocks: Vec::new(),
                }
            } else {
                emit(StreamItem::Text(
                    "Partial final summary before restart".into(),
                ));
                cancel.cancel(super::super::abort::PLANNED_RESTART);
                ProviderOutcome::Cancelled {
                    partial_text: "Partial final summary before restart".into(),
                }
            }
        }
    }
    struct OkTools;
    impl ToolPort for OkTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "file-body".into(),
                is_error: false,
            }
        }
    }

    let store = RecordingStore {
        checkpoints: Mutex::new(Vec::new()),
        terminal_projection: Mutex::new(None),
    };
    let cfg = SessionConfig {
        task_id: "t-midprose".into(),
        attempt_id: "a-midprose".into(),
        turn_id: "turn-midprose".into(),
        owner_user_id: 1,
        primary_model: "gpt-5.4".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let redactor = super::super::redaction::ExactValueRedactor::default();
    let sink = super::super::ports::NullEventSink;
    let cancel = CancelToken::new();
    let out = run(
        &cfg,
        vec![Message::text(Role::User, "go")],
        &Ports {
            provider: &ToolThenCancelledProseProvider(AtomicUsize::new(0)),
            tools: &OkTools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &cancel,
    );
    assert_eq!(out.kind, TerminalKind::Done);
    let ckpts = store.checkpoints.lock().unwrap();
    assert_eq!(
        ckpts.len(),
        1,
        "terminal settlement after partial prose must not overwrite the clean tool-round checkpoint"
    );
    assert_eq!(
        ckpts[0]["resumeWitness"]["executionDigest"],
        json!(super::super::checkpoint::resume_execution_digest("", ""))
    );
    let proj = store.terminal_projection.lock().unwrap().clone().unwrap();
    assert_eq!(proj["checkpointCommitted"], json!(true));
    assert_eq!(proj["usageComplete"], json!(false));
}

#[test]
fn turn2_with_ledger_prior_turn_tools_saves_current_turn_tool_round_count_and_validates() {
    struct OneToolThenStop(AtomicUsize);
    impl ProviderPort for OneToolThenStop {
        fn stream(
            &self,
            _req: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                let call = ToolCall {
                    id: "turn2_call_1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"README.md"}"#.into(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 20, "completion_tokens": 5}),
                }
            } else {
                ProviderOutcome::Completed {
                    text: "Turn 2 complete".into(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 30, "completion_tokens": 6}),
                }
            }
        }
    }

    struct StaticTool;
    impl ToolPort for StaticTool {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "turn2-tool-output".into(),
                is_error: false,
            }
        }
    }

    let cfg = SessionConfig {
        task_id: "task-t2".into(),
        attempt_id: "att-t2".into(),
        turn_id: "turn-2".into(),
        owner_user_id: 1,
        primary_model: "gpt-6.3-astra".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let mut prior_assistant = Message::text(Role::Assistant, "");
    prior_assistant.tool_calls = vec![
        ToolCall {
            id: "prior_1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        },
        ToolCall {
            id: "prior_2".into(),
            name: "grep_search".into(),
            arguments: "{}".into(),
        },
        ToolCall {
            id: "prior_3".into(),
            name: "run_command".into(),
            arguments: "{}".into(),
        },
    ];
    // Wave-3 ledger-hydrated Turn 2 input: 3 prior-turn Role::Tool messages before Turn 2's User prompt.
    let initial_messages = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "Turn 1"),
        prior_assistant,
        Message::tool_result("prior_1", "p1"),
        Message::tool_result("prior_2", "p2"),
        Message::tool_result("prior_3", "p3"),
        Message::text(Role::Assistant, "Turn 1 reply"),
        Message::text(Role::User, "Turn 2 follow-up"),
    ];
    let store = super::super::memory_store::MemoryStore::default();
    let sink = super::super::ports::NullEventSink;
    let redactor = super::super::redaction::ExactValueRedactor::default();
    let outcome = run_with_runtime(
        &cfg,
        initial_messages,
        String::new(),
        &Ports {
            provider: &OneToolThenStop(AtomicUsize::new(0)),
            tools: &StaticTool,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    let checkpoints = store.checkpoints();
    assert!(
        !checkpoints.is_empty(),
        "Turn 2 must save a round checkpoint"
    );
    let ck = checkpoints.last().unwrap();
    assert_eq!(ck["resumeWitness"]["priorTurnToolCount"], 3);
    assert_eq!(ck["resumeWitness"]["toolRoundCount"], 1);

    // Validate saved checkpoint directly through recovery::validate_checkpoint_view!
    let mut receipt = ck.clone();
    let post = receipt
        .as_object_mut()
        .unwrap()
        .remove("postMessages")
        .unwrap();
    let archive_resp = json!({
        "archive": {
            "id": "ckpt-att-t2",
            "convId": "conv-t2",
            "resultStatus": "completed",
            "receipt": receipt,
        },
        "postMessages": post,
    });
    let summary = super::super::recovery::summarize_source_task_log(&store.events()).unwrap();
    let lineage = super::super::recovery::AcceptedRecoveryLineage {
        owner_user_id: 1,
        conversation_id: "conv-t2".into(),
        turn_id: "turn-2".into(),
        successor_attempt_id: "att-t2-resume".into(),
        successor_task_id: "conversation-attempt:att-t2-resume".into(),
        successor_operation: "continue".into(),
        source_attempt_id: "att-t2".into(),
        source_task_id: "conversation-attempt:att-t2".into(),
        source_status: "interrupted".into(),
        source_cause: "server_restart".into(),
        source_inherits_working_view: false,
    };
    let validated = super::super::recovery::validate_checkpoint_view(
        &lineage,
        "ckpt-att-t2",
        &archive_resp,
        &summary,
        None,
        &super::super::recovery::CheckpointPolicyExpectations::default(),
    )
    .expect("Turn 2 checkpoint with prior-turn ledger tools must validate without checkpoint_tool_prefix_mismatch");
    assert_eq!(validated.prior_turn_tool_count, 3);
    assert_eq!(validated.tool_round_count, 1);
    assert_eq!(validated.attempt_tool_rounds, 1);
}

#[test]
fn turn2_with_ledger_prior_turn_tools_saves_pending_guidance_checkpoint_with_zero_own_rounds() {
    struct AskHumanThenStop(AtomicUsize);
    impl ProviderPort for AskHumanThenStop {
        fn stream(
            &self,
            _req: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                let call = ToolCall {
                    id: "ask_t2_1".into(),
                    name: "ask_human".into(),
                    arguments: r#"{"question":"Proceed?"}"#.into(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 20, "completion_tokens": 5}),
                }
            } else {
                ProviderOutcome::Completed {
                    text: "Done after guidance".into(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 30, "completion_tokens": 6}),
                }
            }
        }
    }

    struct GuidanceTool;
    impl ToolPort for GuidanceTool {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn prepare_human_guidance<'a>(
            &'a self,
            call: &ToolCall,
            _guidance_id: &str,
            _cancel: &'a CancelToken,
        ) -> Result<Option<super::super::ports::PreparedHumanGuidance<'a>>, String> {
            if call.name != "ask_human" {
                return Ok(None);
            }
            Ok(Some(super::super::ports::PreparedHumanGuidance {
                question: "Proceed?".into(),
                response_type: "free_text".into(),
                options: Vec::new(),
                wait: Box::new(|| ToolRun::Finished {
                    output: r#"{"response":"yes"}"#.into(),
                    is_error: false,
                }),
            }))
        }
        fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
            unreachable!("ask_human runs through prepare_human_guidance")
        }
    }

    let cfg = SessionConfig {
        task_id: "task-t2-guid".into(),
        attempt_id: "att-t2-guid".into(),
        turn_id: "turn-2-guid".into(),
        owner_user_id: 1,
        primary_model: "gpt-6.3-astra".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let mut prior_assistant = Message::text(Role::Assistant, "");
    prior_assistant.tool_calls = vec![
        ToolCall {
            id: "p1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        },
        ToolCall {
            id: "p2".into(),
            name: "grep_search".into(),
            arguments: "{}".into(),
        },
        ToolCall {
            id: "p3".into(),
            name: "run_command".into(),
            arguments: "{}".into(),
        },
    ];
    let initial_messages = vec![
        Message::text(Role::System, "sys"),
        Message::text(Role::User, "Turn 1"),
        prior_assistant,
        Message::tool_result("p1", "o1"),
        Message::tool_result("p2", "o2"),
        Message::tool_result("p3", "o3"),
        Message::text(Role::Assistant, "Turn 1 done"),
        Message::text(Role::User, "Turn 2"),
    ];
    let store = super::super::memory_store::MemoryStore::default();
    let sink = super::super::ports::NullEventSink;
    let redactor = super::super::redaction::ExactValueRedactor::default();
    let outcome = run_with_runtime(
        &cfg,
        initial_messages,
        String::new(),
        &Ports {
            provider: &AskHumanThenStop(AtomicUsize::new(0)),
            tools: &GuidanceTool,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    let checkpoints = store.checkpoints();
    let guidance_ckpt = checkpoints
        .iter()
        .find(|ck| {
            ck["resumeWitness"]
                .get(tofu_contracts::pending_guidance::PENDING_GUIDANCE_KEY)
                .is_some()
        })
        .expect(
            "Turn 2 ask_human with prior-turn ledger tools must save a pendingGuidance checkpoint",
        );
    assert_eq!(guidance_ckpt["resumeWitness"]["toolRoundCount"], 0);
    assert_eq!(guidance_ckpt["resumeWitness"]["priorTurnToolCount"], 3);
}

#[test]
fn session_recovers_midstream_h2_body_read_abort_via_premature_close_and_continuation_not_delivery_unknown(
) {
    struct H2BodyResetThenSucceed {
        calls: AtomicUsize,
        emit_partial: bool,
    }
    impl ProviderPort for H2BodyResetThenSucceed {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                let partial = if self.emit_partial {
                    on_item(StreamItem::Text("Hello ".into()));
                    "Hello ".to_owned()
                } else {
                    String::new()
                };
                ProviderOutcome::Dropped {
                    partial_text: partial,
                    detail: "h2 body read failed: stream error received: unexpected internal error encountered".into(),
                }
            } else {
                let text = if self.emit_partial {
                    format!("world (via {})", request.model)
                } else {
                    "clean-retry-reply".into()
                };
                on_item(StreamItem::Text(text.clone()));
                ProviderOutcome::Completed {
                    text,
                    reasoning_blocks: Vec::new(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 10, "completion_tokens": 4}),
                }
            }
        }
    }

    struct NoopTools;
    impl ToolPort for NoopTools {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: String::new(),
                is_error: false,
            }
        }
    }

    // 1. Zero-output H2 body read abort recovers via premature_close resend (not delivery_unknown).
    let cfg = SessionConfig {
        task_id: "t-h2-zero".into(),
        attempt_id: "a-h2-zero".into(),
        turn_id: "turn-h2-zero".into(),
        owner_user_id: 1,
        primary_model: "gpt-6.3-astra".into(),
        fallback_model: Some("fallback-model".into()),
        resumed_accepted_model: None,
        auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
    };
    let p_zero = H2BodyResetThenSucceed {
        calls: AtomicUsize::new(0),
        emit_partial: false,
    };
    let store = super::super::memory_store::MemoryStore::default();
    let sink = super::super::ports::NullEventSink;
    let redactor = super::super::redaction::ExactValueRedactor::default();
    let out_zero = run(
        &cfg,
        vec![Message::text(Role::User, "solve")],
        &Ports {
            provider: &p_zero,
            tools: &NoopTools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &CancelToken::new(),
    );
    assert_eq!(out_zero.finish_reason.as_deref(), Some("stop"));
    assert_eq!(out_zero.content, "clean-retry-reply");
    assert_eq!(p_zero.calls.load(Ordering::SeqCst), 2);

    // 2. Partial-output H2 body read abort preserves visible text and seamlessly continues on fallback.
    let p_partial = H2BodyResetThenSucceed {
        calls: AtomicUsize::new(0),
        emit_partial: true,
    };
    let store2 = super::super::memory_store::MemoryStore::default();
    let out_partial = run(
        &cfg,
        vec![Message::text(Role::User, "solve")],
        &Ports {
            provider: &p_partial,
            tools: &NoopTools,
            store: &store2,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &CancelToken::new(),
    );
    assert_eq!(out_partial.finish_reason.as_deref(), Some("stop"));
    assert_eq!(out_partial.content, "Hello world (via fallback-model)");
    assert_eq!(p_partial.calls.load(Ordering::SeqCst), 2);
}
