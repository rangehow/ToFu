use super::*;

#[test]
fn missing_planned_tool_slot_returns_typed_error_instead_of_panicking() {
    let error = planned_tool_slot(None, 3).expect_err("missing slot must be typed error");
    assert_eq!(error.code, "invalid_session_state");
    assert!(!error.transient);
    assert!(error.message.contains("call index 3"));
}

#[test]
fn malformed_done_event_fields_return_typed_error_instead_of_panicking() {
    let error = parse_done_event_fields(json!({"finishReason": 42}))
        .expect_err("non-string finishReason must be a typed error");
    assert_eq!(error.code, "invalid_session_state");
    assert!(error.message.contains("done event"));
    let valid = parse_done_event_fields(json!({"finishReason": "stop", "model": "m"}))
        .expect("valid fields still parse");
    assert_eq!(valid.finish_reason.as_deref(), Some("stop"));
    assert_eq!(valid.model.as_deref(), Some("m"));
}

#[test]
fn push_into_missing_open_wave_returns_typed_error_instead_of_panicking() {
    let mut waves: Vec<Vec<u32>> = Vec::new();
    let error = push_open_wave(&mut waves, 1).expect_err("missing open wave is typed error");
    assert_eq!(error.code, "invalid_session_state");
    assert!(!error.transient);
    waves.push(Vec::new());
    push_open_wave(&mut waves, 1).expect("open wave accepts the item");
    assert_eq!(waves, vec![vec![1]]);
}

#[test]
fn second_emitter_take_returns_typed_error_instead_of_panicking() {
    let shared = StreamingDeltaShared::new(Emitter::new("task-1", "attempt-1"), false);
    assert!(
        shared.take_emitter_and_trace().is_ok(),
        "first take owns the emitter"
    );
    let error = match shared.take_emitter_and_trace() {
        Err(error) => error,
        Ok(_) => panic!("second take must be a typed error"),
    };
    assert_eq!(error.code, "invalid_session_state");
    assert!(error.message.contains("emitter ownership"));
}

#[test]
fn context_overflow_switches_to_strictly_larger_healthy_fallback_model() {
    use super::smart_429_failover_tests::{NoopSink, NoopStore, NoopTools};
    struct OverflowThenLargerProvider;
    impl ProviderPort for OverflowThenLargerProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if request.model == "small-128k" {
                ProviderOutcome::ContextOverflow {
                    detail: "prompt exceeds 128k context".into(),
                }
            } else if request.model == "large-1m" {
                on_item(StreamItem::Text("handled by 1M context model".into()));
                ProviderOutcome::Completed {
                    text: "handled by 1M context model".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: Value::Null,
                    reasoning_blocks: Vec::new(),
                }
            } else {
                ProviderOutcome::Internal {
                    detail: format!("unexpected model {}", request.model),
                }
            }
        }
    }
    let cancel = CancelToken::new();
    let provider = OverflowThenLargerProvider;
    let redactor = super::super::redaction::ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let config = SessionConfig {
        task_id: "t-overflow".into(),
        attempt_id: "a-overflow".into(),
        turn_id: "turn-overflow".into(),
        owner_user_id: 1,
        primary_model: "small-128k".into(),
        fallback_model: Some("large-1m".into()),
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let runtime = RuntimeOptions {
        fallback_models: vec!["tiny-64k".into(), "large-1m".into()],
        model_context_windows: HashMap::from([
            ("small-128k".into(), 128_000),
            ("tiny-64k".into(), 64_000),
            ("large-1m".into(), 1_000_000),
        ]),
        ..RuntimeOptions::default()
    };
    let outcome = run_with_runtime(
        &config,
        vec![Message::text(Role::User, "analyze large document")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &NoopTools,
            store: &NoopStore,
            sink: &NoopSink,
            redactor: &redactor,
            pause: &pause,
        },
        &runtime,
        &cancel,
    );
    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(outcome.content, "handled by 1M context model");
    assert!(outcome
        .fallbacks
        .iter()
        .any(|f| f.from == "small-128k" && f.to == "large-1m" && f.kind == "context_limit"));
}

#[test]
fn mid_stream_rate_limit_preserves_emitted_prefix_and_continues_on_fallback_without_delta_reset() {
    use super::smart_429_failover_tests::{NoopSink, NoopStore, NoopTools};
    struct MidStreamFailProvider;
    impl ProviderPort for MidStreamFailProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if request.model == "primary-m" {
                on_item(StreamItem::Text("Hello ".into()));
                ProviderOutcome::HttpError {
                    status: 429,
                    partial_text: "Hello ".into(),
                    detail:
                        r#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#
                            .into(),
                }
            } else {
                assert!(
                    request
                        .messages
                        .iter()
                        .any(|m| m.role == Role::Assistant && m.content == "Hello "),
                    "fallback request must receive the already-emitted continuation prefix"
                );
                on_item(StreamItem::Text("world!".into()));
                ProviderOutcome::Completed {
                    text: "world!".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: Value::Null,
                    reasoning_blocks: Vec::new(),
                }
            }
        }
    }
    let cancel = CancelToken::new();
    let provider = MidStreamFailProvider;
    let redactor = super::super::redaction::ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let config = SessionConfig {
        task_id: "t-mid".into(),
        attempt_id: "a-mid".into(),
        turn_id: "turn-mid".into(),
        owner_user_id: 1,
        primary_model: "primary-m".into(),
        fallback_model: Some("backup-m".into()),
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let runtime = RuntimeOptions {
        fallback_models: vec!["backup-m".into()],
        ..RuntimeOptions::default()
    };
    let outcome = run_with_runtime(
        &config,
        vec![Message::text(Role::User, "greet")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &NoopTools,
            store: &NoopStore,
            sink: &NoopSink,
            redactor: &redactor,
            pause: &pause,
        },
        &runtime,
        &cancel,
    );
    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(outcome.content, "Hello world!");
    assert!(
        !outcome.events.iter().any(|e| e["type"] == "delta_reset"),
        "must never emit delta_reset when preserving mid-stream continuation prefix"
    );
}

#[test]
fn supply_wait_event_is_emitted_when_supply_authority_is_attached_and_rate_limited() {
    use super::smart_429_failover_tests::{NoopSink, NoopStore, NoopTools};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Flaky429Provider {
        calls: AtomicUsize,
    }
    impl ProviderPort for Flaky429Provider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ProviderOutcome::HttpError {
                    status: 429,
                    partial_text: String::new(),
                    detail: "Rate limit exceeded; retry after 5s".into(),
                }
            } else {
                on_item(StreamItem::Text("ok after wait".into()));
                ProviderOutcome::Completed {
                    text: "ok after wait".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: Value::Null,
                    reasoning_blocks: Vec::new(),
                }
            }
        }
    }
    let cancel = CancelToken::new();
    let provider = Flaky429Provider {
        calls: AtomicUsize::new(0),
    };
    let redactor = super::super::redaction::ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let config = SessionConfig {
        task_id: "t-wait".into(),
        attempt_id: "a-wait".into(),
        turn_id: "turn-wait".into(),
        owner_user_id: 1,
        primary_model: "solo-m".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let runtime = RuntimeOptions {
        fallback_disabled: true,
        supply_authority: Some(Arc::new(
            tofu_model_routing::resilience::SupplyHealthAuthority::new(),
        )),
        ..RuntimeOptions::default()
    };
    let outcome = run_with_runtime(
        &config,
        vec![Message::text(Role::User, "ping")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &NoopTools,
            store: &NoopStore,
            sink: &NoopSink,
            redactor: &redactor,
            pause: &pause,
        },
        &runtime,
        &cancel,
    );
    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(outcome.content, "ok after wait");
    let wait_ev = outcome
        .events
        .iter()
        .find(|e| e["type"] == "supply_wait")
        .expect("expected supply_wait SSE event before rate-limit wait");
    assert!(wait_ev["waitMs"].as_u64().unwrap_or(0) > 0);
    assert_eq!(wait_ev["resumingModel"], "solo-m");
}

#[test]
fn failover_selector_prefers_context_fitting_and_reasoning_capable_models_while_degrading_cleanly()
{
    let mut caps: HashMap<String, Vec<String>> = HashMap::new();
    caps.insert("qwen2.5-7b-instruct".into(), vec!["text".into()]);
    caps.insert(
        "non-reasoning-large".into(),
        vec!["text".into(), "vision".into()],
    );
    caps.insert(
        "reasoning-small".into(),
        vec!["text".into(), "vision".into(), "thinking".into()],
    );
    caps.insert(
        "reasoning-large".into(),
        vec!["text".into(), "vision".into(), "thinking".into()],
    );

    let mut windows: HashMap<String, u64> = HashMap::new();
    windows.insert("qwen2.5-7b-instruct".into(), 32_768);
    windows.insert("non-reasoning-large".into(), 500_000);
    windows.insert("reasoning-small".into(), 128_000);
    windows.insert("reasoning-large".into(), 1_000_000);

    let mut reasoning_support: HashMap<String, bool> = HashMap::new();
    reasoning_support.insert("qwen2.5-7b-instruct".into(), false);
    reasoning_support.insert("non-reasoning-large".into(), false);
    reasoning_support.insert("reasoning-small".into(), true);
    reasoning_support.insert("reasoning-large".into(), true);

    let mut providers: HashMap<String, Vec<String>> = HashMap::new();
    providers.insert("qwen2.5-7b-instruct".into(), vec!["auto_vllm_8000".into()]);
    providers.insert("non-reasoning-large".into(), vec!["provider_a".into()]);
    providers.insert("reasoning-small".into(), vec!["provider_b".into()]);
    providers.insert("reasoning-large".into(), vec!["provider_c".into()]);

    let runtime = RuntimeOptions {
        model_capabilities: caps,
        model_context_windows: windows,
        model_reasoning_supported: reasoning_support,
        model_providers: providers,
        request_wants_reasoning: true,
        ..Default::default()
    };
    let remaining = vec![
        "qwen2.5-7b-instruct".to_owned(),
        "reasoning-small".to_owned(),
        "non-reasoning-large".to_owned(),
        "reasoning-large".to_owned(),
    ];
    let deprioritized: HashSet<String> = HashSet::new();

    // 386k-token vision + reasoning prompt (mxxth1ow102our):
    // - rejects text-only qwen2.5-7b-instruct,
    // - ranks context-fitting (>= 386k) ahead of 128k reasoning-small,
    // - ranks reasoning-large ahead of non-reasoning-large!
    let picked = select_best_fallback_candidate(
        &runtime,
        &remaining,
        "gemini-4-neon",
        true,
        false,
        true,
        386_406,
        &deprioritized,
    );
    assert_eq!(picked, Some(3), "must pick reasoning-large");

    // Text-only small prompt with reasoning active: prefers reasoning-small over qwen2.5-7b-instruct.
    let picked_small_reasoning = select_best_fallback_candidate(
        &runtime,
        &remaining[..2],
        "gemini-4-neon",
        false,
        false,
        true,
        4_000,
        &deprioritized,
    );
    assert_eq!(picked_small_reasoning, Some(1), "must pick reasoning-small");

    // When every remaining candidate is smaller than 386k, picks the largest context window
    // (128k reasoning-small ahead of 32k qwen2.5-7b-instruct).
    let picked_overflow = select_best_fallback_candidate(
        &runtime,
        &remaining[..2],
        "gemini-4-neon",
        false,
        false,
        true,
        386_406,
        &deprioritized,
    );
    assert_eq!(picked_overflow, Some(1));

    // When ONLY a non-reasoning model remains for a text-only prompt, gracefully falls back to it.
    let picked_degraded = select_best_fallback_candidate(
        &runtime,
        &remaining[..1],
        "gemini-4-neon",
        false,
        false,
        true,
        4_000,
        &deprioritized,
    );
    assert_eq!(picked_degraded, Some(0));

    // Vision prompt NEVER falls back to text-only qwen2.5-7b-instruct.
    let picked_vision_blocked = select_best_fallback_candidate(
        &runtime,
        &remaining[..1],
        "gemini-4-neon",
        true,
        false,
        true,
        4_000,
        &deprioritized,
    );
    assert_eq!(picked_vision_blocked, None);
}

#[test]
fn parallel_fast_tool_records_own_t_end_not_slow_sibling_duration() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct TwoToolProvider(AtomicUsize);
    impl ProviderPort for TwoToolProvider {
        fn stream(
            &self,
            _req: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                let fast_call = ToolCall {
                    id: "call_fast".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.rs"}"#.into(),
                };
                let slow_call = ToolCall {
                    id: "call_slow".into(),
                    name: "grep_search".into(),
                    arguments: r#"{"query":"x"}"#.into(),
                };
                on_item(StreamItem::ToolCall(fast_call.clone()));
                on_item(StreamItem::ToolCall(slow_call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: vec![fast_call, slow_call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({"prompt_tokens": 10, "completion_tokens": 5}),
                }
            } else {
                ProviderOutcome::Completed {
                    text: "all-done".into(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 20, "completion_tokens": 4}),
                }
            }
        }
    }

    struct FastAndSlowTools;
    impl ToolPort for FastAndSlowTools {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
            if call.id == "call_slow" {
                std::thread::sleep(Duration::from_millis(250));
            }
            ToolRun::Finished {
                output: format!("ok:{}", call.id),
                is_error: false,
            }
        }
    }

    struct NullStore;
    impl DurableStore for NullStore {
        fn commit_tool_intent(&self, _event: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn commit_tool_settlement(&self, _event: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn record_events(&self, _events: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn settle_terminal(
            &self,
            _terminal: &Value,
            _projection: &Value,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }
        fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct CaptureSink(Mutex<Vec<Value>>);
    impl EventSink for CaptureSink {
        fn publish(&self, event: &Value) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    let provider = TwoToolProvider(AtomicUsize::new(0));
    let tools = FastAndSlowTools;
    let store = NullStore;
    let sink = CaptureSink(Mutex::new(Vec::new()));
    let redactor = super::super::redaction::ExactValueRedactor::new([]);
    let cfg = SessionConfig {
        task_id: "t-timing".into(),
        attempt_id: "a-timing".into(),
        turn_id: "turn-timing".into(),
        owner_user_id: 1,
        primary_model: "gpt-5.4".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "go")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert!(outcome.terminal_committed);
    let events = sink.0.lock().unwrap();
    let fast_complete = events
        .iter()
        .find(|e| e["type"] == "tool_complete" && e["toolCallId"] == "call_fast")
        .expect("call_fast tool_complete");
    let slow_complete = events
        .iter()
        .find(|e| e["type"] == "tool_complete" && e["toolCallId"] == "call_slow")
        .expect("call_slow tool_complete");
    assert_eq!(fast_complete["toolArgs"], json!(r#"{"path":"a.rs"}"#));
    assert_eq!(slow_complete["toolArgs"], json!(r#"{"query":"x"}"#));
    for complete in [fast_complete, slow_complete] {
        let query = complete["query"].as_str().expect("tool_complete query");
        assert!(!query.trim().is_empty() && query != "$", "query={query:?}");
    }
    let fast_dur =
        fast_complete["tEnd"].as_f64().unwrap() - fast_complete["tStart"].as_f64().unwrap();
    let slow_dur =
        slow_complete["tEnd"].as_f64().unwrap() - slow_complete["tStart"].as_f64().unwrap();
    assert!(
        slow_dur >= 200.0,
        "slow tool duration should reflect its ~250ms sleep, got {slow_dur}ms"
    );
    assert!(
        fast_dur < 150.0,
        "fast sibling tool must record its own completion tEnd (~0ms), not the 250ms slow sibling's tEnd: fast_dur={fast_dur}ms slow_dur={slow_dur}ms"
    );
}

#[test]
fn post_failover_reconfigures_context_budget_and_ledger_window() {
    use super::super::agent_runner::InMemoryContextLedgerPort;
    use super::super::ledger_runtime::LedgerStorageConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailoverThenReplyProvider {
        calls: AtomicUsize,
        seen_models: Mutex<Vec<String>>,
    }
    impl ProviderPort for FailoverThenReplyProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.seen_models.lock().unwrap().push(request.model.clone());
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ProviderOutcome::HttpError {
                    status: 503,
                    partial_text: String::new(),
                    detail: "connection refused on local 32K primary".into(),
                }
            } else {
                on_item(StreamItem::Text("ok after failover".into()));
                ProviderOutcome::Completed {
                    text: "ok after failover".into(),
                    reasoning_blocks: Vec::new(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({"prompt_tokens": 200, "completion_tokens": 12}),
                }
            }
        }
    }

    struct EmptyTools;
    impl ToolPort for EmptyTools {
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

    struct NullStore;
    impl DurableStore for NullStore {
        fn commit_tool_intent(&self, _event: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn commit_tool_settlement(&self, _event: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
            Ok(())
        }
        fn record_events(&self, _events: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn settle_terminal(
            &self,
            _terminal: &Value,
            _projection: &Value,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }
        fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
        fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct NullSink;
    impl EventSink for NullSink {
        fn publish(&self, _event: &Value) {}
    }

    // Start on a dead 32K primary (`qwen2.5-7b-instruct`), with a 1M fallback
    // (`deepseek-v4.1-flash-1214`) in `model_context_windows`.
    let initial_ledger_cfg = LedgerStorageConfig::select_for_model(
        Some(32_768),
        16_384,
        1_000,
        None,
        Some("task_worker_l2"),
        0,
        false,
        true,
        Some("qwen2.5-7b-instruct"),
        Some("auto_vllm_8000"),
    );
    assert!(
        initial_ledger_cfg.b_hist_tokens < 20_000,
        "32K primary should start clamped (~14K): {}",
        initial_ledger_cfg.b_hist_tokens
    );
    let ledger_port = InMemoryContextLedgerPort::new(initial_ledger_cfg);
    let provider = FailoverThenReplyProvider {
        calls: AtomicUsize::new(0),
        seen_models: Mutex::new(Vec::new()),
    };
    let tools = EmptyTools;
    let store = NullStore;
    let sink = NullSink;
    let redactor = super::super::redaction::ExactValueRedactor::new([]);
    let cfg = SessionConfig {
        task_id: "t-failover-win".into(),
        attempt_id: "a-failover-win".into(),
        turn_id: "turn-failover-win".into(),
        owner_user_id: 1,
        primary_model: "qwen2.5-7b-instruct".into(),
        fallback_model: Some("deepseek-v4.1-flash-1214".into()),
        resumed_accepted_model: None,
        auto_turn_retry_max: 0,
    };
    let mut budget = ContextBudgetConfig::new("conv-failover-win", 32_768, 16_384)
        .with_model("qwen2.5-7b-instruct", Some("auto_vllm_8000".into()));
    budget.tool_schema_tokens = 1_000;
    let runtime = RuntimeOptions {
        context_budget: Some(budget),
        model_context_windows: HashMap::from([
            ("qwen2.5-7b-instruct".into(), 32_768),
            ("deepseek-v4.1-flash-1214".into(), 1_000_000),
        ]),
        ledger: Some(LedgerBinding {
            port: &ledger_port,
            worker: None,
            conversation_id: "conv-failover-win".into(),
            frame_id: 0,
            append_initial: true,
            cold_resume: false,
        }),
        ..RuntimeOptions::default()
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "hello after local dead")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &|_| {},
        },
        &runtime,
        &CancelToken::new(),
    );
    assert!(
        outcome.terminal_committed,
        "turn must finish after failover"
    );
    assert_eq!(
        *provider.seen_models.lock().unwrap(),
        vec![
            "qwen2.5-7b-instruct".to_owned(),
            "deepseek-v4.1-flash-1214".to_owned()
        ]
    );
    // After failing over to the 1M fallback, the ledger budget must expand
    // immediately out of the dead 32K primary's ~14K amnesia clamp!
    let reconfigured = ledger_port.current_config();
    assert!(
        reconfigured.b_hist_tokens > 200_000,
        "ledger b_hist_tokens must expand to fallback's 1M window, got {}",
        reconfigured.b_hist_tokens
    );
    assert_eq!(reconfigured.policy, "subagent_swarm");
}
