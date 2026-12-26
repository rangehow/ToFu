use super::*;
use crate::engine::abort::{LEAD_HOLD, PLANNED_RESTART};
use crate::engine::compaction::AdmissionBudget;
use crate::engine::cost::TurnUsageTotals;
use crate::engine::intent_stall::{
    self, StallDecision, StallInputs, ToolResultMeta, ToolRoundOutcome,
};
use crate::engine::ledger_runtime::LedgerStorageConfig;
use crate::engine::ports::{
    NullEventSink, ProviderPort, ProviderRequest, StoreError, StreamItem, ToolPort,
};
use crate::engine::settlement::TerminalKind;
use crate::engine::types::{EffectClass, ProviderOutcome, ToolCall, ToolRun};
use serde_json::json;
use std::sync::{Arc, Mutex};

struct RecordingStore {
    steers: Mutex<Vec<Value>>,
    requeued: Mutex<Vec<Vec<Value>>>,
    fail_requeue_transient: bool,
    terminal_projections: Mutex<Vec<Value>>,
    terminal_events: Mutex<Vec<Value>>,
    record_events_error: Mutex<Option<StoreError>>,
    recorded_events: Mutex<Vec<Value>>,
}

impl RecordingStore {
    fn new() -> Self {
        Self {
            steers: Mutex::new(Vec::new()),
            requeued: Mutex::new(Vec::new()),
            fail_requeue_transient: false,
            terminal_projections: Mutex::new(Vec::new()),
            terminal_events: Mutex::new(Vec::new()),
            record_events_error: Mutex::new(None),
            recorded_events: Mutex::new(Vec::new()),
        }
    }
}

impl DurableStore for RecordingStore {
    fn commit_tool_intent(&self, _intent: &Value) -> Result<(), StoreError> {
        Ok(())
    }

    fn commit_tool_settlement(&self, _settlement: &Value) -> Result<(), StoreError> {
        Ok(())
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        if let Some(err) = self.record_events_error.lock().unwrap().clone() {
            return Err(err);
        }
        self.recorded_events
            .lock()
            .unwrap()
            .extend(events.iter().cloned());
        Ok(())
    }

    fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
        Ok(())
    }

    fn settle_terminal(&self, event: &Value, projection: &Value) -> Result<(), StoreError> {
        self.terminal_events.lock().unwrap().push(event.clone());
        self.terminal_projections
            .lock()
            .unwrap()
            .push(projection.clone());
        Ok(())
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        Ok(std::mem::take(&mut *self.steers.lock().unwrap()))
    }

    fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }

    fn requeue_steers(&self, records: &[Value]) -> Result<(), StoreError> {
        if self.fail_requeue_transient {
            return Err(StoreError {
                code: "database_unavailable".into(),
                message: "storage shutting down".into(),
                transient: true,
                not_dispatched: false,
            });
        }
        self.requeued.lock().unwrap().push(records.to_vec());
        Ok(())
    }
}

struct NoopTools;
impl ToolPort for NoopTools {
    fn effect_class(&self, _name: &str) -> EffectClass {
        EffectClass::ReadOnly
    }

    fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        ToolRun::Finished {
            output: "ok".into(),
            is_error: false,
        }
    }
}

struct CancelImmediatelyProvider {
    reason: &'static str,
}
impl ProviderPort for CancelImmediatelyProvider {
    fn stream(
        &self,
        _request: &ProviderRequest,
        _on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        cancel.cancel(self.reason);
        ProviderOutcome::Cancelled {
            partial_text: String::new(),
        }
    }
}

fn test_cfg() -> SessionConfig {
    SessionConfig {
        task_id: "task-1".into(),
        attempt_id: "att-1".into(),
        turn_id: "turn-1".into(),
        owner_user_id: 7,
        primary_model: "gpt-4.1".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: crate::engine::fallback::AUTO_TURN_RETRY_MAX,
    }
}

#[test]
fn system_failure_stop_and_lead_hold_preserve_verdict_authority() {
    // 1. Failure-class system stop (`worker_lease_lost`) settles as Error (never Interrupted/server_restart).
    let store = RecordingStore::new();
    let provider = CancelImmediatelyProvider {
        reason: "worker_lease_lost",
    };
    let tools = NoopTools;
    let sink = NullEventSink;
    let redactor = crate::engine::redaction::ExactValueRedactor::default();
    let pause = |_: f64| {};
    let cancel = CancelToken::new();
    let cfg = test_cfg();
    let outcome = run(
        &cfg,
        vec![Message::text(Role::User, "hello")],
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &cancel,
    );
    assert!(outcome.terminal_committed);
    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(outcome.finish_reason.as_deref(), Some("error"));
    assert_eq!(outcome.error_kind.as_deref(), Some("storage_fence"));
    let proj = store.terminal_projections.lock().unwrap().pop().unwrap();
    assert_eq!(proj["status"], "error");
    assert_eq!(proj["settlementCause"], "internal_fence_abort");

    // 2. `LEAD_HOLD` settles as Interrupted with explicit `settlementCause: "lead_hold"`,
    //    never downgraded to `server_restart`.
    let hold_store = RecordingStore::new();
    let hold_provider = CancelImmediatelyProvider { reason: LEAD_HOLD };
    let hold_cancel = CancelToken::new();
    let hold_outcome = run(
        &cfg,
        vec![Message::text(Role::User, "hello")],
        &Ports {
            provider: &hold_provider,
            tools: &tools,
            store: &hold_store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &hold_cancel,
    );
    assert!(hold_outcome.terminal_committed);
    let hold_proj = hold_store
        .terminal_projections
        .lock()
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(hold_proj["status"], "interrupted");
    assert_eq!(hold_proj["settlementCause"], LEAD_HOLD);
    assert_eq!(hold_proj["settlementEvidence"], "system_recovery");
}

#[test]
fn restart_paused_skips_steer_salvage_and_shutdown_exits_requeue_cleanly() {
    let pending_steer = json!({
        "blockId": "steer-1",
        "text": "keep going",
        "commandId": "cmd-1",
    });
    let tools = NoopTools;
    let sink = NullEventSink;
    let redactor = crate::engine::redaction::ExactValueRedactor::default();
    let pause = |_: f64| {};
    let cfg = test_cfg();

    // 1. `planned_restart` skips `salvage_steers()` completely so late pending
    //    steers arriving during the round stay on `_userSteerInjects` instead
    //    of spawning a superseding queued Turn.
    struct LateSteerThenCancelProvider<'a> {
        store: &'a RecordingStore,
        steer: Value,
        reason: &'static str,
    }
    impl ProviderPort for LateSteerThenCancelProvider<'_> {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.store.steers.lock().unwrap().push(self.steer.clone());
            cancel.cancel(self.reason);
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }

    let restart_store = RecordingStore::new();
    let restart_provider = LateSteerThenCancelProvider {
        store: &restart_store,
        steer: pending_steer.clone(),
        reason: PLANNED_RESTART,
    };
    let restart_cancel = CancelToken::new();
    let restart_outcome = run(
        &cfg,
        vec![Message::text(Role::User, "hello")],
        &Ports {
            provider: &restart_provider,
            tools: &tools,
            store: &restart_store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &restart_cancel,
    );
    assert!(restart_outcome.terminal_committed);
    assert!(
        restart_store.requeued.lock().unwrap().is_empty(),
        "restart-paused Turn must not requeue steers"
    );
    assert_eq!(
        restart_store.steers.lock().unwrap().len(),
        1,
        "restart-paused Turn must leave late steers untouched for recovery"
    );

    // 2. Process shutdown (`server_shutdown`) with transient requeue failure exits
    //    cleanly instead of hanging forever in `retry_requeue_transient`.
    let mut shut_store = RecordingStore::new();
    shut_store.fail_requeue_transient = true;
    let shut_provider = LateSteerThenCancelProvider {
        store: &shut_store,
        steer: pending_steer,
        reason: "server_shutdown",
    };
    let shut_cancel = CancelToken::new();
    let shut_outcome = run(
        &cfg,
        vec![Message::text(Role::User, "hello")],
        &Ports {
            provider: &shut_provider,
            tools: &tools,
            store: &shut_store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &shut_cancel,
    );
    assert!(shut_outcome.terminal_committed);
}

#[test]
fn continuation_prefix_state_combines_partial_and_emits_reset_once() {
    let mut state = ContinuationPrefixState::default();
    assert!(state.is_empty());
    state.push_streamed("Hello ");
    assert!(!state.is_empty());
    assert_eq!(state.as_str(), "Hello ");
    assert_eq!(state.combined_partial("world"), "Hello world");
    assert_eq!(state.combined_partial(""), "Hello ");

    // End-to-end verification: attempt 0 emits partial text and drops (populating
    // `continuation_prefix`), then attempt 1 hits refusal with empty streamed text
    // and fails over to a second distinct fallback — `delta_reset` MUST be emitted
    // and terminal content must NOT duplicate the prefix.
    struct DropThenRefusalThenSucceed {
        attempt: std::sync::atomic::AtomicUsize,
    }
    impl ProviderPort for DropThenRefusalThenSucceed {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            match self
                .attempt
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            {
                0 => {
                    on_item(StreamItem::Text("Hello ".into()));
                    ProviderOutcome::Dropped {
                        partial_text: "Hello ".into(),
                        detail: "connection reset".into(),
                    }
                }
                1 => ProviderOutcome::ContentFilter {
                    detail: "blocked".into(),
                    partial_text: String::new(),
                },
                _ => {
                    on_item(StreamItem::Text("Fresh reply".into()));
                    ProviderOutcome::Completed {
                        text: "Fresh reply".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: Value::Null,
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }
    }

    let mut cfg = test_cfg();
    cfg.fallback_model = Some("claude-sonnet-4".into());
    let runtime = RuntimeOptions {
        fallback_models: vec!["claude-sonnet-4".into(), "gemini-2.5-pro".into()],
        ..Default::default()
    };
    let store = RecordingStore::new();
    let provider = DropThenRefusalThenSucceed {
        attempt: std::sync::atomic::AtomicUsize::new(0),
    };
    let tools = NoopTools;
    let sink = NullEventSink;
    let redactor = crate::engine::redaction::ExactValueRedactor::default();
    let pause = |_: f64| {};
    let cancel = CancelToken::new();
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "hello")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &runtime,
        &cancel,
    );
    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(outcome.content, "Fresh reply");
    let saw_delta_reset = store
        .recorded_events
        .lock()
        .unwrap()
        .iter()
        .any(|ev| ev["type"] == "delta_reset");
    assert!(
        saw_delta_reset,
        "non-empty continuation_prefix must emit delta_reset even when attempt 2 streamed empty text"
    );
}

#[test]
fn cost_ignores_empty_usage_and_counts_compaction_tags() {
    let mut totals = TurnUsageTotals::default();
    totals.record_round(
        1,
        "gpt-4.1",
        "R1",
        &json!({"prompt_tokens": 1200, "completion_tokens": 300}),
    );
    assert_eq!(totals.rounds, 1);
    assert_eq!(
        totals.last_round_usage.as_ref().unwrap()["tokensIn"],
        json!(1200)
    );

    // Empty `{}` usage must NOT overwrite `last_round_usage` with 0/0 or increment `rounds`.
    totals.record_round(2, "gpt-4.1", "R2", &json!({}));
    assert_eq!(totals.rounds, 1);
    assert_eq!(
        totals.last_round_usage.as_ref().unwrap()["tokensIn"],
        json!(1200)
    );

    // Both COMPACTION and AUTO_COMPACTION tags must record into `compaction`.
    totals.record_round(
        2,
        "gpt-4.1",
        "AUTO_COMPACTION",
        &json!({"prompt_tokens": 500, "completion_tokens": 100}),
    );
    assert_eq!(totals.compaction.rounds, 1);
    assert_eq!(totals.compaction.input_tokens, 500);
}

#[test]
fn pricing_cliff_budget_unified_between_admission_and_ledger() {
    // 1M context window, 128K output reserve, 272K pricing cliff:
    // output is reserved against the physical 1M window first, then input is
    // clamped to the 272K cliff — both budgets agree within safety margin (no ~84K gap).
    let admission =
        AdmissionBudget::resolve_with_pricing_cliff(1_000_000, 128_000, false, Some(272_000));
    let ledger = LedgerStorageConfig::select_with_pricing_cliff(
        Some(1_000_000),
        128_000,
        0,
        None,
        None,
        0,
        false,
        true,
        Some(272_000),
    );
    let ledger_hist = u64::from(ledger.b_hist_tokens);
    assert!(
        (250_000..272_000).contains(&admission.hard_ceiling),
        "unexpected admission hard_ceiling={}",
        admission.hard_ceiling
    );
    assert!(
        (250_000..272_000).contains(&ledger_hist),
        "unexpected ledger b_hist_tokens={ledger_hist}",
    );
    let diff = admission.hard_ceiling.abs_diff(ledger_hist);
    assert!(
        diff <= 16_000,
        "AdmissionBudget ({}) and LedgerStorageConfig ({ledger_hist}) diverged by {diff}",
        admission.hard_ceiling,
    );
}

#[test]
fn intent_stall_handoff_tools_and_coordinator_plan_nudge_and_rejection_kind() {
    // 1. All 4 modern handoff tools exempt the round from false stall nudges.
    for tool in [
        "ask_human",
        "ask_user_question",
        "request_approval",
        "request_user_decision",
    ] {
        let rounds = vec![
            ToolRoundOutcome {
                tool_name: "run_command".into(),
                batch: 1,
                round_num: Some(1),
                status: "error".into(),
                rejected: None,
                rejection_kind: None,
                results: vec![ToolResultMeta {
                    not_run: false,
                    badge: "error".into(),
                    result_type: "error".into(),
                    exit_code: Some("1".into()),
                    rejected: false,
                    reason: "command failed".into(),
                }],
            },
            ToolRoundOutcome {
                tool_name: tool.into(),
                batch: 2,
                round_num: Some(2),
                status: "completed".into(),
                rejected: None,
                rejection_kind: None,
                results: vec![ToolResultMeta {
                    not_run: false,
                    badge: String::new(),
                    result_type: String::new(),
                    exit_code: None,
                    rejected: false,
                    reason: "asked".into(),
                }],
            },
        ];
        let decision = intent_stall::stall_decision(&StallInputs {
            tool_rounds: &rounds,
            answer_text: "I asked the user to confirm.",
            answer_tool_calls: &[],
            pending_human_guidance: false,
            nudges_used: 0,
            round_num: 2,
            require_action_on_open_work: false,
        });
        assert!(
            matches!(decision, StallDecision::Settle { .. }),
            "handoff tool {tool} must exempt turn from stall nudge: {decision:?}"
        );
    }

    // 2. Coordinator plan stall injects dedicated coordinator plan nudge, never
    //    a false `[SYSTEM: UNRESOLVED TOOL FAILURE]` error prompt.
    let plan_decision = intent_stall::stall_decision(&StallInputs {
        tool_rounds: &[],
        answer_text: "I will now dispatch the worker to implement the feature.",
        answer_tool_calls: &[],
        pending_human_guidance: false,
        nudges_used: 0,
        round_num: 1,
        require_action_on_open_work: true,
    });
    match plan_decision {
        StallDecision::Nudge(nudge) => {
            assert!(
                !nudge.nudge.content.contains("UNRESOLVED TOOL FAILURE"),
                "{}",
                nudge.nudge.content
            );
            assert!(
                nudge.nudge.content.contains("EXECUTE ANNOUNCED DISPATCH"),
                "{}",
                nudge.nudge.content
            );
        }
        other => panic!("expected coordinator plan stall nudge, got {other:?}"),
    }

    // 3. `git_guard` rejection_kind exempts external-blocker failures from stall nudge.
    let rounds = vec![ToolRoundOutcome {
        tool_name: "run_command".into(),
        batch: 1,
        round_num: Some(1),
        status: "rejected".into(),
        rejected: Some("blocked by git guard".into()),
        rejection_kind: Some("git_guard".into()),
        results: vec![ToolResultMeta {
            not_run: true,
            badge: "blocked".into(),
            result_type: "error".into(),
            exit_code: None,
            rejected: true,
            reason: "blocked by git guard".into(),
        }],
    }];
    let decision = intent_stall::stall_decision(&StallInputs {
        tool_rounds: &rounds,
        answer_text: "Blocked by git guard; awaiting owner confirmation.",
        answer_tool_calls: &[],
        pending_human_guidance: false,
        nudges_used: 0,
        round_num: 1,
        require_action_on_open_work: false,
    });
    assert!(
        matches!(decision, StallDecision::Settle { .. }),
        "git_guard external blocker must not trigger false stall nudge: {decision:?}"
    );
}

#[test]
fn flusher_non_transient_error_sets_fatal_and_does_not_pollute_trace_events() {
    let store = Arc::new(RecordingStore::new());
    *store.record_events_error.lock().unwrap() = Some(StoreError {
        code: "turn_attempt_stale_fence".into(),
        message: "fence revoked".into(),
        transient: false,
        not_dispatched: false,
    });
    let sink = NullEventSink;
    let emitter = Emitter::new("task-1", "attempt-1");
    let shared = Arc::new(StreamingDeltaShared::new(emitter, true));
    let cancel = CancelToken::new();

    shared.push_content("hi");
    shared.close();
    shared.run_flusher(store.as_ref(), &sink, &cancel);

    let (_, trace, sync) = shared.take_emitter_and_trace().unwrap();
    assert!(
        trace.is_empty(),
        "failed durable commit must NOT pollute trace_events"
    );
    let fatal = sync
        .fatal_error
        .expect("non-transient fence error must propagate via fatal_error");
    assert_eq!(fatal.code, "turn_attempt_stale_fence");
}
