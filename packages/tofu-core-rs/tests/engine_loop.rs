//! Loop-level rows of "Behaviours that are easy to lose"
//! (docs/RUST_REWRITE_EVIDENCE.md) pinned on the composed engine, beyond the
//! per-module tests and the Python-parity corpus (`engine_session_golden.rs`).

use std::sync::{Arc, Barrier, Mutex};

use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::memory_store::{MemoryStore, OP_TOOL_INTENT};
use tofu_core_rs::engine::ports::{
    EventSink, ProviderPort, ProviderRequest, StoreError, StreamItem, ToolPort,
};
use tofu_core_rs::engine::redaction::ExactValueRedactor;
use tofu_core_rs::engine::session::{run, Ports, SessionConfig, SessionOutcome};
use tofu_core_rs::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};

struct Script(Mutex<Vec<ProviderOutcome>>);

impl ProviderPort for Script {
    fn stream(
        &self,
        _request: &ProviderRequest,
        _on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        let mut steps = self.0.lock().unwrap();
        if steps.is_empty() {
            return ProviderOutcome::Internal {
                detail: "script exhausted".into(),
            };
        }
        steps.remove(0)
    }
}

fn answer(text: &str) -> ProviderOutcome {
    ProviderOutcome::Completed {
        text: text.into(),
        tool_calls: Vec::new(),
        finish_reason: "stop".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    }
}

fn calls(names: &[(&str, &str)]) -> ProviderOutcome {
    ProviderOutcome::Completed {
        text: String::new(),
        tool_calls: names
            .iter()
            .map(|(id, name)| ToolCall {
                id: (*id).into(),
                name: (*name).into(),
                arguments: "{}".into(),
            })
            .collect(),
        finish_reason: "tool_calls".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    }
}

struct Published(Mutex<Vec<Value>>);

impl EventSink for Published {
    fn publish(&self, event: &Value) {
        self.0.lock().unwrap().push(event.clone());
    }
}

fn config() -> SessionConfig {
    SessionConfig {
        task_id: "t".into(),
        attempt_id: "a".into(),
        turn_id: "turn".into(),
        owner_user_id: 7,
        primary_model: "primary".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    }
}

fn drive(
    provider: &dyn ProviderPort,
    tools: &dyn ToolPort,
    store: &MemoryStore,
    redactor: &ExactValueRedactor,
) -> (SessionOutcome, Vec<Value>) {
    let sink = Published(Mutex::new(Vec::new()));
    let pause = |_: f64| {};
    let ports = Ports {
        provider,
        tools,
        store,
        sink: &sink,
        redactor,
        pause: &pause,
    };
    let outcome = run(
        &config(),
        vec![Message::text(Role::User, "go")],
        &ports,
        &CancelToken::new(),
    );
    let published = sink.0.into_inner().unwrap();
    (outcome, published)
}

/// Row "Defensive: calls in a round run in parallel" (no pool, no lease):
/// both calls of one round must be inside their handlers at the same time.
#[test]
fn calls_of_one_round_run_at_the_same_time() {
    struct Rendezvous(Barrier);
    impl ToolPort for Rendezvous {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
            self.0.wait();
            ToolRun::Finished {
                output: format!("ran {}", call.id),
                is_error: false,
            }
        }
    }
    let provider = Script(Mutex::new(vec![
        calls(&[("a", "read_files"), ("b", "read_files")]),
        answer("done"),
    ]));
    let tools = Rendezvous(Barrier::new(2));
    let store = MemoryStore::new();
    let (outcome, _) = drive(&provider, &tools, &store, &ExactValueRedactor::new([]));
    let results: Vec<&str> = outcome.tools.iter().map(|t| t.result.as_str()).collect();
    assert_eq!(results, ["ran a", "ran b"]);
    assert_eq!(outcome.content, "done");
}

/// Row "Tool effects: non-read-only calls commit an intent with an exact
/// storage ack before entry" (packages/tofu-tasks/src):
/// without the ack the handler never runs and the call settles not_started.
#[test]
fn a_mutating_call_without_an_acknowledged_intent_never_enters() {
    struct Forbidden(Arc<Mutex<u32>>);
    impl ToolPort for Forbidden {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            *self.0.lock().unwrap() += 1;
            ToolRun::Finished {
                output: "wrote".into(),
                is_error: false,
            }
        }
    }
    let entered = Arc::new(Mutex::new(0));
    let provider = Script(Mutex::new(vec![
        calls(&[("w", "write_file")]),
        answer("ok"),
    ]));
    let store = MemoryStore::new();
    store.fail_next(
        OP_TOOL_INTENT,
        1,
        StoreError {
            code: "quota_exceeded".into(),
            message: "refused".into(),
            transient: false,
            not_dispatched: true,
        },
    );
    let (outcome, _) = drive(
        &provider,
        &Forbidden(Arc::clone(&entered)),
        &store,
        &ExactValueRedactor::new([]),
    );
    assert_eq!(*entered.lock().unwrap(), 0);
    let record = &outcome.tools[0];
    assert_eq!(
        record.effect.as_ref().unwrap().state.as_str(),
        "not_started"
    );
    assert!(record.is_error);
    assert!(store.intents().is_empty());
}

/// Row "a read pays nothing": read-only calls commit no intent and no
/// settlement.
#[test]
fn a_read_only_call_commits_no_intent() {
    struct Reader;
    impl ToolPort for Reader {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "text".into(),
                is_error: false,
            }
        }
    }
    let provider = Script(Mutex::new(vec![
        calls(&[("r", "read_files")]),
        answer("ok"),
    ]));
    let store = MemoryStore::new();
    drive(&provider, &Reader, &store, &ExactValueRedactor::new([]));
    assert!(store.intents().is_empty());
    assert!(store.settlements().is_empty());
}

/// Recent fix "credential redaction at tool settlement": a known credential
/// in tool output never reaches the model-visible result, the settlement
/// commit or the published events.
#[test]
fn a_known_credential_is_redacted_before_settlement_and_publication() {
    const SECRET: &str = "sk-live-0123456789abcdef";
    struct Leaky;
    impl ToolPort for Leaky {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: format!("token={SECRET}"),
                is_error: false,
            }
        }
    }
    let provider = Script(Mutex::new(vec![
        calls(&[("c", "run_command")]),
        answer("ok"),
    ]));
    let store = MemoryStore::new();
    let redactor = ExactValueRedactor::new([("api_key", SECRET)]);
    let (outcome, published) = drive(&provider, &Leaky, &store, &redactor);
    let everything = format!("{:?}{:?}{}", outcome.messages, published, store.snapshot());
    assert!(!everything.contains(SECRET));
    assert!(!outcome.tools[0].result.contains(SECRET));
}

/// A known credential typed into tool arguments (not output) must never reach
/// live sink publication (`tool_start`/`tool_result`/`tool_complete`'s query,
/// toolArgs and results), while the real execution input keeps its exact raw
/// arguments.
#[test]
fn known_credential_in_tool_arguments_is_redacted_from_live_publication() {
    const SECRET: &str = "sk-args-only-0123456789abcdef";
    struct Capture(Arc<Mutex<Vec<String>>>);
    impl ToolPort for Capture {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
            self.0.lock().unwrap().push(call.arguments.clone());
            ToolRun::Finished {
                output: "clean output".into(),
                is_error: false,
            }
        }
    }
    let arguments = json!({
        "command": format!("printf '{SECRET}'"),
        "description": format!("use credential {SECRET}"),
    })
    .to_string();
    let provider = Script(Mutex::new(vec![
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "c-args".into(),
                name: "run_command".into(),
                arguments: arguments.clone(),
            }],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        },
        answer("ok"),
    ]));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let tools = Capture(Arc::clone(&captured));
    let store = MemoryStore::new();
    let redactor = ExactValueRedactor::new([("api_key", SECRET)]);
    let (outcome, published) = drive(&provider, &tools, &store, &redactor);

    // The real tool execution receives the exact raw arguments.
    assert_eq!(captured.lock().unwrap().as_slice(), [arguments]);
    let event = |kind: &str| -> &Value {
        published
            .iter()
            .find(|event| event["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} event: {published:?}"))
    };
    let start = event("tool_start");
    let result = event("tool_result");
    let complete = event("tool_complete");
    for (kind, event) in [
        ("tool_start", start),
        ("tool_result", result),
        ("tool_complete", complete),
    ] {
        let encoded = serde_json::to_string(event).unwrap();
        assert!(!encoded.contains(SECRET), "{kind} leaked: {encoded}");
    }
    assert!(start["toolArgs"]
        .as_str()
        .unwrap()
        .contains("[redacted credential: api_key]"));
    assert!(!start["query"].as_str().unwrap().contains(SECRET));
    assert!(result["results"]
        .to_string()
        .contains("[redacted credential: api_key]"));
    assert!(!result["query"].as_str().unwrap().contains(SECRET));
    assert!(complete["toolArgs"]
        .as_str()
        .unwrap()
        .contains("[redacted credential: api_key]"));
    assert!(!complete["query"].as_str().unwrap().contains(SECRET));
    assert!(!outcome.tools[0].result.contains(SECRET));
}

/// Row "Settlement: terminal state is monotonic; settlement and terminal
/// projection commit together; nothing reaches the browser before commit".
#[test]
fn the_terminal_is_published_only_after_it_commits_with_its_projection() {
    struct NoTools;
    impl ToolPort for NoTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }
    let provider = Script(Mutex::new(vec![answer("final")]));
    let store = MemoryStore::new();
    store.fail_next(
        tofu_core_rs::engine::memory_store::OP_TERMINAL,
        2,
        StoreError {
            code: "storage_unavailable".into(),
            message: "restarting".into(),
            transient: true,
            not_dispatched: true,
        },
    );
    let (outcome, published) = drive(&provider, &NoTools, &store, &ExactValueRedactor::new([]));
    let (terminal, projection) = store.terminal().expect("settled once");
    assert_eq!(terminal["type"], "done");
    assert_eq!(projection["content"], "final");
    assert_eq!(outcome.content, "final");
    let dones: Vec<_> = published.iter().filter(|e| e["type"] == "done").collect();
    assert_eq!(
        dones,
        [&terminal],
        "the retried commit replays one terminal"
    );
    assert_eq!(store.snapshot()["failedCommits"]["terminal"], 2);
}

/// A refused terminal is retained, never reported as a committed result.
#[test]
fn terminal_commit_failure_is_exposed_without_a_false_completion() {
    struct NoTools;
    impl ToolPort for NoTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }
    let provider = Script(Mutex::new(vec![answer("final")]));
    let store = MemoryStore::new();
    store.fail_next(
        tofu_core_rs::engine::memory_store::OP_TERMINAL,
        1,
        StoreError {
            code: "disk_full".into(),
            message: "refused commit".into(),
            transient: false,
            not_dispatched: true,
        },
    );
    let (outcome, published) = drive(&provider, &NoTools, &store, &ExactValueRedactor::new([]));
    assert!(!outcome.terminal_committed);
    assert_eq!(outcome.settlement_error.as_ref().unwrap().code, "disk_full");
    assert!(outcome.pending_terminal.is_some());
    assert!(store.terminal().is_none());
    assert!(published.iter().all(|event| event["type"] != "done"));
}

/// A tool panic after entry settles unknown and cannot erase its intent or
/// prevent an independent parallel call's result from settling.
#[test]
fn tool_panics_settle_unknown_without_losing_sibling_results() {
    struct Panicking;
    impl ToolPort for Panicking {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
            if call.id == "panic" {
                panic!("lost handler");
            }
            ToolRun::Finished {
                output: "sibling result".into(),
                is_error: false,
            }
        }
    }
    let provider = Script(Mutex::new(vec![
        calls(&[("panic", "write_file"), ("sibling", "write_file")]),
        answer("[END_TURN: blocked]"),
    ]));
    let store = MemoryStore::new();
    let (outcome, _) = drive(&provider, &Panicking, &store, &ExactValueRedactor::new([]));
    assert_eq!(
        outcome.tools[0].effect.as_ref().unwrap().state.as_str(),
        "unknown"
    );
    assert_eq!(outcome.tools[1].result, "sibling result");
    assert_eq!(store.intents().len(), 2);
    assert_eq!(store.settlements().len(), 2);
}

#[test]
fn a_refused_terminal_can_retry_the_exact_pair_without_rerunning_work() {
    struct NoTools;
    impl ToolPort for NoTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }
    let provider = Script(Mutex::new(vec![answer("final")]));
    let store = MemoryStore::new();
    store.fail_next(
        tofu_core_rs::engine::memory_store::OP_TERMINAL,
        1,
        StoreError {
            code: "disk_full".into(),
            message: "refused commit".into(),
            transient: false,
            not_dispatched: true,
        },
    );
    let (mut outcome, _) = drive(&provider, &NoTools, &store, &ExactValueRedactor::new([]));
    let retained = outcome.pending_terminal.as_ref().unwrap().clone();
    let sink = Published(Mutex::new(Vec::new()));
    tofu_core_rs::engine::session::retry_terminal(&mut outcome, &store, &sink).unwrap();
    assert!(outcome.terminal_committed);
    assert_eq!(
        store.terminal(),
        Some((retained.event, retained.projection))
    );
    assert!(provider.0.lock().unwrap().is_empty());
    assert_eq!(outcome.requests.len(), 1);
}

#[test]
fn reused_provider_call_ids_have_distinct_effect_occurrences() {
    struct Writer;
    impl ToolPort for Writer {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "wrote".into(),
                is_error: false,
            }
        }
    }
    let provider = Script(Mutex::new(vec![
        calls(&[("same", "write_file"), ("same", "run_command")]),
        calls(&[("same", "write_file")]),
        answer("done"),
    ]));
    let store = MemoryStore::new();
    let (outcome, _) = drive(&provider, &Writer, &store, &ExactValueRedactor::new([]));
    let ids: std::collections::BTreeSet<_> = outcome
        .tools
        .iter()
        .map(|record| record.effect.as_ref().unwrap().operation_id.as_str())
        .collect();
    assert_eq!(ids.len(), 3);
}

#[test]
fn verified_steers_are_acknowledged_and_never_injected_again() {
    struct NoTools;
    impl ToolPort for NoTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }
    let provider = Script(Mutex::new(vec![answer("received"), answer("next")]));
    let store = MemoryStore::new();
    let steer = tofu_core_rs::engine::steer::SteerCommand {
        conversation_id: "conv",
        attempt_id: "a",
        command_id: "steer1",
        text: "use a scratch deployment",
        author: None,
    }
    .record()
    .unwrap();
    store.push_steer(steer);
    let (first, _) = drive(&provider, &NoTools, &store, &ExactValueRedactor::new([]));
    assert_eq!(
        first.requests[0].messages.last().unwrap().content,
        format!(
            "{}steer1]\nuse a scratch deployment",
            tofu_core_rs::engine::steer::NONHUMAN_STEER_CARRIER_LABEL
        )
    );
    assert_eq!(
        store.snapshot()["confirmedSteers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (second, _) = drive(&provider, &NoTools, &store, &ExactValueRedactor::new([]));
    assert_eq!(second.requests[0].messages.len(), 1);
    assert!(store.snapshot()["requeuedSteers"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn a_steer_committed_during_the_last_request_is_requeued_on_completion() {
    struct LastRequest<'a>(&'a MemoryStore);
    impl ProviderPort for LastRequest<'_> {
        fn stream(
            &self,
            _: &ProviderRequest,
            _: &mut dyn FnMut(StreamItem),
            _: &CancelToken,
        ) -> ProviderOutcome {
            let steer = tofu_core_rs::engine::steer::SteerCommand {
                conversation_id: "conv",
                attempt_id: "a",
                command_id: "late",
                text: "do not lose this",
                author: None,
            }
            .record()
            .unwrap();
            self.0.push_steer(steer);
            answer("already finishing")
        }
    }
    struct NoTools;
    impl ToolPort for NoTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            unreachable!()
        }
    }
    let store = MemoryStore::new();
    let (_, _) = drive(
        &LastRequest(&store),
        &NoTools,
        &store,
        &ExactValueRedactor::new([]),
    );
    let snapshot = store.snapshot();
    let queued = snapshot["requeuedSteers"].as_array().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["previews"][0]["text"], "do not lose this");
}

#[test]
fn cancellation_while_awaiting_approval_fences_the_entire_unstarted_batch() {
    use tofu_core_rs::engine::ports::{
        ApprovalDecision, ApprovalGatePort, HarnessHook, HookDecision,
    };
    use tofu_core_rs::engine::session::{run_with_runtime, RuntimeOptions};

    #[derive(Default)]
    struct RecordEntry(Mutex<Vec<String>>);
    impl ToolPort for RecordEntry {
        fn effect_class(&self, name: &str) -> EffectClass {
            if name == "read_files" {
                EffectClass::ReadOnly
            } else {
                EffectClass::Mutating
            }
        }
        fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
            self.0.lock().unwrap().push(call.id.clone());
            ToolRun::Finished {
                output: "entered".into(),
                is_error: false,
            }
        }
    }

    struct CancelOnApproval(ApprovalDecision);
    impl HarnessHook for CancelOnApproval {
        fn before_tool(&self, _: u32, call: &ToolCall, _: &CancelToken) -> HookDecision {
            assert_eq!(call.id, "ready", "hook invoked after Stop");
            HookDecision::Continue
        }
    }
    impl ApprovalGatePort for CancelOnApproval {
        fn requires_approval(&self, call: &ToolCall) -> bool {
            call.name == "computer_use"
        }
        fn await_approval(&self, _: &str, _: &ToolCall, cancel: &CancelToken) -> ApprovalDecision {
            cancel.cancel("user_abort");
            self.0.clone()
        }
    }

    // The owner may stop the Turn at the same time an approval is delivered.
    for decision in [ApprovalDecision::Cancelled, ApprovalDecision::Approved] {
        let gate = Arc::new(CancelOnApproval(decision));
        let provider = Script(Mutex::new(vec![calls(&[
            ("ready", "read_files"),
            ("gate", "computer_use"),
            ("write", "write_file"),
            ("later", "computer_use"),
        ])]));
        let store = MemoryStore::new();
        let sink = Published(Mutex::new(Vec::new()));
        let tools = RecordEntry::default();
        let outcome = run_with_runtime(
            &config(),
            vec![Message::text(Role::User, "go")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &ExactValueRedactor::new([]),
                pause: &|_| {},
            },
            &RuntimeOptions {
                approval_gate: Some(gate.as_ref()),
                hooks: vec![gate.clone()],
                ..RuntimeOptions::default()
            },
            &CancelToken::new(),
        );
        let approvals = sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "approval_required")
            .count();
        let entered = tools.0.into_inner().unwrap();
        let intents = store.intents();
        assert!(
            entered.is_empty() && intents.is_empty() && approvals == 1,
            "entered={entered:?}, intents={intents:?}, approvals={approvals}"
        );
        assert_eq!(
            outcome
                .tools
                .iter()
                .map(|t| t.call.id.as_str())
                .collect::<Vec<_>>(),
            ["ready", "gate", "write", "later"]
        );
        for record in &outcome.tools {
            assert_eq!(
                record.effect.as_ref().unwrap().state.as_str(),
                "not_started"
            );
            let receipt: Value = serde_json::from_str(&record.result).unwrap();
            assert_eq!(receipt["code"], "tool_execution_cancelled");
            assert_eq!(receipt["retryable"], false);
        }
    }
}

#[test]
fn cancelled_entered_writes_expose_the_nonretryable_unknown_receipt() {
    struct Interrupted;
    impl ToolPort for Interrupted {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, _: &ToolCall, cancel: &CancelToken) -> ToolRun {
            cancel.cancel("server_shutdown");
            ToolRun::Cancelled { entered: true }
        }
    }
    let provider = Script(Mutex::new(vec![calls(&[("write", "write_file")])]));
    let store = MemoryStore::new();
    let (outcome, _) = drive(
        &provider,
        &Interrupted,
        &store,
        &ExactValueRedactor::new([]),
    );
    let record = &outcome.tools[0];
    let receipt: Value = serde_json::from_str(&record.result).unwrap();
    assert_eq!(receipt["code"], "tool_effect_unknown");
    assert_eq!(receipt["retryable"], false);
    assert!(record
        .result
        .contains(&record.effect.as_ref().unwrap().operation_id));
}

#[test]
fn ledger_session_skips_cold_resume_on_normal_turn_preserves_steers_nudges_and_deferred_folds() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tofu_core_rs::engine::ports::{ContextLedgerPort, LedgerFrame, LedgerTickets};
    use tofu_core_rs::engine::session::{run_with_runtime, LedgerBinding, RuntimeOptions};
    use tofu_core_rs::engine::steer::SteerCommand;

    struct RecordingLedger {
        settle_calls: AtomicUsize,
        events_log: Mutex<Vec<String>>,
        spans: Mutex<Vec<Value>>,
    }

    impl ContextLedgerPort for RecordingLedger {
        fn settle_cold_resume(
            &self,
            _frame: &LedgerFrame,
            resume_token: &str,
        ) -> Result<(), StoreError> {
            self.settle_calls.fetch_add(1, Ordering::SeqCst);
            self.events_log
                .lock()
                .unwrap()
                .push(format!("settle:{resume_token}"));
            Ok(())
        }

        fn append_round_group(
            &self,
            _frame: &LedgerFrame,
            group_token: &str,
            spans: &[Value],
        ) -> Result<LedgerTickets, StoreError> {
            self.events_log
                .lock()
                .unwrap()
                .push(format!("append:{group_token}:{}", spans.len()));
            self.spans.lock().unwrap().extend(spans.iter().cloned());
            Ok(LedgerTickets::default())
        }

        fn compile_round_context(
            &self,
            _frame: &LedgerFrame,
            system_prompt: &str,
        ) -> Result<Vec<Value>, StoreError> {
            let mut out = vec![json!({
                "kind": "system",
                "content": system_prompt,
                "cache_breakpoint": true,
            })];
            for span in self.spans.lock().unwrap().iter() {
                match span["role"].as_str().unwrap_or("") {
                    "user" => out.push(json!({
                        "kind": "user",
                        "content": span["content_text"],
                        "is_meta": false,
                        "cache_breakpoint": false,
                    })),
                    "assistant" => out.push(json!({
                        "kind": "assistant",
                        "content": span["content_text"],
                        "tool_calls": span["tool_calls"],
                        "reasoning_blocks": [],
                        "cache_breakpoint": false,
                    })),
                    "tool_result" => out.push(json!({
                        "kind": "tool_result",
                        "tool_call_id": span["tool_call_id"],
                        "tool_name": span["tool_name"],
                        "content": span["content_text"],
                        "is_error": span["is_error"],
                        "cache_breakpoint": false,
                    })),
                    _ => {}
                }
            }
            Ok(out)
        }

        fn fold_subframe(
            &self,
            _frame: &LedgerFrame,
            child_frame_id: u64,
            receipt_text: &str,
            _fold_token: &str,
        ) -> Result<(), StoreError> {
            self.events_log
                .lock()
                .unwrap()
                .push(format!("fold:{child_frame_id}:{receipt_text}"));
            Ok(())
        }
    }

    struct FoldingTools {
        store: Arc<MemoryStore>,
        pending: Mutex<Vec<(u64, String)>>,
    }

    impl ToolPort for FoldingTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _call: &ToolCall, _: &CancelToken) -> ToolRun {
            // Queue a deferred subframe fold AND inject a mid-turn human steer
            // that the next compiled ledger request must carry and confirm.
            self.pending.lock().unwrap().push((9, "subframe ok".into()));
            let steer = SteerCommand {
                conversation_id: "conv-ledger",
                attempt_id: "a",
                command_id: "steer-mid",
                text: "focus on tests",
                author: None,
            }
            .record()
            .unwrap();
            self.store.push_steer(steer);
            ToolRun::Finished {
                output: "agent finished".into(),
                is_error: false,
            }
        }
        fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
            std::mem::take(&mut *self.pending.lock().unwrap())
        }
    }

    struct CapturingScript {
        steps: Mutex<Vec<ProviderOutcome>>,
        seen: Mutex<Vec<Vec<std::sync::Arc<Message>>>>,
    }

    impl ProviderPort for CapturingScript {
        fn stream(
            &self,
            request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.seen.lock().unwrap().push(request.messages.clone());
            self.steps.lock().unwrap().remove(0)
        }
    }

    let ledger = RecordingLedger {
        settle_calls: AtomicUsize::new(0),
        events_log: Mutex::new(Vec::new()),
        spans: Mutex::new(Vec::new()),
    };
    let store = Arc::new(MemoryStore::new());
    let tools = FoldingTools {
        store: Arc::clone(&store),
        pending: Mutex::new(Vec::new()),
    };
    let provider = CapturingScript {
        steps: Mutex::new(vec![
            calls(&[("c1", "get_agent_result")]),
            answer("all done"),
        ]),
        seen: Mutex::new(Vec::new()),
    };
    let sink = Published(Mutex::new(Vec::new()));
    let pause = |_: f64| {};
    let redactor = ExactValueRedactor::new([]);
    let outcome = run_with_runtime(
        &config(),
        vec![
            Message::text(Role::System, "SYS"),
            Message::text(Role::User, "first turn"),
            Message::text(Role::Assistant, "first reply"),
            Message::text(Role::User, "second turn"),
        ],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: store.as_ref(),
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions {
            ledger: Some(LedgerBinding {
                port: &ledger,
                worker: None,
                conversation_id: "conv-ledger".into(),
                frame_id: 0,
                append_initial: true,
                cold_resume: false,
            }),
            ..RuntimeOptions::default()
        },
        &CancelToken::new(),
    );
    assert_eq!(outcome.content, "all done");
    assert_eq!(
        ledger.settle_calls.load(Ordering::SeqCst),
        0,
        "ordinary turn must never call settle_cold_resume"
    );
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[0][0].cache_breakpoint,
        "system message cache_breakpoint must be preserved"
    );
    assert!(
        seen[0].iter().any(|m| m.content == "first turn")
            && seen[0].iter().any(|m| m.content == "first reply")
            && seen[0].iter().any(|m| m.content == "second turn"),
        "empty ledger bootstrap must backfill all prior turns, not only the last user message"
    );
    let expected_mid_steer = format!(
        "{}steer-mid]\nfocus on tests",
        tofu_core_rs::engine::steer::NONHUMAN_STEER_CARRIER_LABEL
    );
    assert!(
        seen[1].iter().any(|m| m.content == expected_mid_steer),
        "mid-turn steer must be appended to ledger and compiled into the next request"
    );
    let log = ledger.events_log.lock().unwrap().clone();
    let append_pos = log
        .iter()
        .position(|entry| entry.starts_with("append:a:1:"))
        .expect("round 1 tool batch append");
    let fold_pos = log
        .iter()
        .position(|entry| entry == "fold:9:subframe ok")
        .expect("deferred subframe fold");
    assert!(
        fold_pos > append_pos,
        "SubFrameReceipt fold must occur chronologically AFTER appending [Assistant, ToolResult]: {log:?}"
    );
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot["confirmedSteers"].as_array().map_or(0, Vec::len),
        1,
        "mid-turn steer carried via ledger compiled view must still be confirmed consumed"
    );
}

/// Cross-layer contract (the "Execute shell" regression): a real session
/// driving the real `ProductionToolPort` gateway must publish child rounds
/// that the real `LiveProjection` turns into preserved `toolRounds` rows —
/// outer shell with `toolArgs`, child with `parentToolCallId`/`toolArgs`/
/// `query`. Per-layer mocks on both sides hid this break for a week; this
/// test runs the composed producer -> projection path with no hand-written
/// event JSON. Set `TOFU_TOOL_ROUNDS_FIXTURE_OUT` to dump the projected
/// rounds JSON consumed by the frontend fixture test.
#[test]
fn execute_batch_children_reach_the_live_projection_as_real_rounds() {
    use tofu_core_rs::engine::serve::LiveProjection;
    use tofu_core_rs::engine::storage_v2::{StorageIdentity, StorageProjection};
    use tofu_core_rs::engine::tools::ProductionToolPort;

    let ws = std::env::temp_dir().join(format!(
        "tofu-exec-loop-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("hello.txt"), "hello body").unwrap();
    let tools = ProductionToolPort::new(ws.clone(), 7, "t", None, None);
    let execute_call = ToolCall {
        id: "call-exec".into(),
        name: "execute".into(),
        arguments: json!({
            "calls": [{"name": "read_files", "arguments": {"paths": ["hello.txt"]}}]
        })
        .to_string(),
    };
    let provider = Script(Mutex::new(vec![
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![execute_call],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        },
        answer("done"),
    ]));
    let store = MemoryStore::new();
    let (outcome, published) = drive(&provider, &tools, &store, &ExactValueRedactor::new([]));
    assert!(
        outcome
            .tools
            .iter()
            .any(|tool| tool.call.name == "execute" && !tool.is_error),
        "{outcome:?}"
    );
    assert!(
        published.iter().any(|event| {
            event["type"] == "tool_start"
                && event["toolName"] == "read_files"
                && event["parentToolCallId"] == "call-exec"
        }),
        "child tool_start missing from published events: {published:?}"
    );

    let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
    let identity = StorageIdentity {
        owner_user_id: 7,
        conversation_id: "conv".into(),
        task_id: "t".into(),
        turn_id: "turn".into(),
        attempt_id: "a".into(),
    };
    for event in &published {
        projection.prepare(&identity, event, None).unwrap();
    }
    let terminal = projection
        .prepare(
            &identity,
            &json!({"type": "done", "finishReason": "stop", "error": null}),
            Some(&json!({"status": "completed"})),
        )
        .unwrap();
    let rounds = terminal.projection["toolRounds"]
        .as_array()
        .expect("toolRounds array")
        .clone();
    let shell = rounds
        .iter()
        .find(|round| round["toolCallId"] == "call-exec")
        .expect("execute shell row");
    assert!(
        shell["toolArgs"]
            .as_str()
            .is_some_and(|args| args.contains("\"calls\"")),
        "shell lost toolArgs (frontend cannot classify batch): {shell:?}"
    );
    assert_eq!(shell["llmRound"], 0);
    let child = rounds
        .iter()
        .find(|round| round["toolName"] == "read_files")
        .expect("read_files child row");
    assert_eq!(child["parentToolCallId"], "call-exec");
    assert_eq!(child["status"], "done");
    assert_eq!(child["query"], "Read 1 file: hello.txt");
    assert!(
        child["toolContent"]
            .as_str()
            .is_some_and(|body| body.contains("hello body")),
        "{child:?}"
    );
    assert_eq!(
        rounds
            .iter()
            .filter(|round| round["toolName"] == "execute")
            .count(),
        1,
        "exactly one execute shell row: {rounds:?}"
    );

    if let Ok(path) = std::env::var("TOFU_TOOL_ROUNDS_FIXTURE_OUT") {
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&json!({
                "toolRounds": rounds,
                "content": terminal.projection["content"],
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn streaming_speculation_write_barrier_prevents_stale_read_after_write() {
    use tofu_core_rs::engine::session::{run_with_runtime, RuntimeOptions};
    use tofu_core_rs::engine::tools::ProductionToolPort;

    let ws = std::env::temp_dir().join(format!("tofu-wave2-raw-barrier-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("target.txt"), "OLD_PRE_EDIT_CONTENT").unwrap();

    struct StreamingRawProvider {
        round: std::sync::atomic::AtomicUsize,
    }
    impl ProviderPort for StreamingRawProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            let idx = self.round.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if idx == 0 {
                let write_call = ToolCall {
                    id: "c-write".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "target.txt", "content": "NEW_POST_WRITE_CONTENT"})
                        .to_string(),
                };
                let read_call = ToolCall {
                    id: "c-read".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "target.txt"}).to_string(),
                };
                // Stream mutating call first, then read call while still streaming.
                on_item(StreamItem::ToolCall(write_call.clone()));
                on_item(StreamItem::ToolCall(read_call.clone()));
                // Yield without a fixed wall-clock sleep; any wrongly spawned speculative
                // read would be observed via the wrapper or stale content.
                std::thread::yield_now();
                ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![write_call, read_call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({}),
                    reasoning_blocks: Vec::new(),
                }
            } else {
                let read_result = request
                    .messages
                    .iter()
                    .find(|m| m.tool_call_id.as_deref() == Some("c-read"))
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                answer(&format!("observed:{read_result}"))
            }
        }
    }

    let provider = StreamingRawProvider {
        round: std::sync::atomic::AtomicUsize::new(0),
    };
    let tools = ProductionToolPort::new(ws.clone(), 7, "t-raw", None, None);
    let store = MemoryStore::new();
    let sink = Published(Mutex::new(Vec::new()));
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let ports = Ports {
        provider: &provider,
        tools: &tools,
        store: &store,
        sink: &sink,
        redactor: &redactor,
        pause: &pause,
    };
    let runtime = RuntimeOptions {
        enable_streaming_tool_exec: true,
        enable_tool_input_repair: true,
        ..RuntimeOptions::default()
    };
    let outcome = run_with_runtime(
        &config(),
        vec![Message::text(Role::User, "write then read")],
        String::new(),
        &ports,
        &runtime,
        &CancelToken::new(),
    );
    let _ = std::fs::remove_dir_all(&ws);

    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    let expected_read = "   1\tNEW_POST_WRITE_CONTENT\n[Showing lines 1-1 of 1]";
    assert_eq!(outcome.content, format!("observed:{expected_read}"));
    let read_rec = outcome
        .tools
        .iter()
        .find(|t| t.call.id == "c-read")
        .expect("read record");
    assert_eq!(read_rec.result, expected_read);
}

#[test]
fn causal_waves_run_disjoint_edits_concurrently_and_enforce_barriers() {
    struct WaveToolPort {
        disjoint_barrier: Barrier,
        log: Mutex<Vec<String>>,
        same_path_active: std::sync::atomic::AtomicUsize,
        same_path_overlap: std::sync::atomic::AtomicBool,
    }
    impl ToolPort for WaveToolPort {
        fn effect_class(&self, name: &str) -> EffectClass {
            match name {
                "read_file" => EffectClass::ReadOnly,
                _ => EffectClass::Mutating,
            }
        }
        fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
            match call.id.as_str() {
                "e-a" | "e-b" => {
                    self.log.lock().unwrap().push(format!("start:{}", call.id));
                    // Both disjoint edits MUST reach this barrier concurrently in Wave 0!
                    self.disjoint_barrier.wait();
                    std::thread::yield_now();
                    self.log.lock().unwrap().push(format!("end:{}", call.id));
                    ToolRun::Finished {
                        output: format!("edited {}", call.id),
                        is_error: false,
                    }
                }
                "cmd-1" | "r-c" => {
                    self.log.lock().unwrap().push(format!("start:{}", call.id));
                    std::thread::yield_now();
                    self.log.lock().unwrap().push(format!("end:{}", call.id));
                    ToolRun::Finished {
                        output: format!("ran {}", call.id),
                        is_error: false,
                    }
                }
                "same-1" | "same-2" => {
                    let prev = self
                        .same_path_active
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if prev > 0 {
                        self.same_path_overlap
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    self.log.lock().unwrap().push(format!("start:{}", call.id));
                    std::thread::yield_now();
                    self.log.lock().unwrap().push(format!("end:{}", call.id));
                    self.same_path_active
                        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    ToolRun::Finished {
                        output: format!("seq {}", call.id),
                        is_error: false,
                    }
                }
                _ => ToolRun::Finished {
                    output: "ok".into(),
                    is_error: false,
                },
            }
        }
    }

    let provider = Script(Mutex::new(vec![
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![
                ToolCall {
                    id: "e-a".into(),
                    name: "edit_file".into(),
                    arguments: json!({"path": "a.rs", "target": "x", "replacement": "y"})
                        .to_string(),
                },
                ToolCall {
                    id: "e-b".into(),
                    name: "edit_file".into(),
                    arguments: json!({"path": "b.rs", "target": "x", "replacement": "y"})
                        .to_string(),
                },
                ToolCall {
                    id: "cmd-1".into(),
                    name: "run_command".into(),
                    arguments: json!({"command": "cargo test"}).to_string(),
                },
                ToolCall {
                    id: "r-c".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "c.rs"}).to_string(),
                },
            ],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        },
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![
                ToolCall {
                    id: "same-1".into(),
                    name: "edit_file".into(),
                    arguments: json!({"path": "./same.rs", "target": "a", "replacement": "b"})
                        .to_string(),
                },
                ToolCall {
                    id: "same-2".into(),
                    name: "edit_file".into(),
                    arguments: json!({"path": "same.rs", "target": "b", "replacement": "c"})
                        .to_string(),
                },
            ],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        },
        answer("all waves complete"),
    ]));

    let tools = WaveToolPort {
        disjoint_barrier: Barrier::new(2),
        log: Mutex::new(Vec::new()),
        same_path_active: std::sync::atomic::AtomicUsize::new(0),
        same_path_overlap: std::sync::atomic::AtomicBool::new(false),
    };
    let store = MemoryStore::new();
    let redactor = ExactValueRedactor::new([]);
    let (outcome, _) = drive(&provider, &tools, &store, &redactor);

    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(outcome.content, "all waves complete");
    // Exact declaration order preserved in settled tool records!
    let settled_ids: Vec<&str> = outcome.tools.iter().map(|t| t.call.id.as_str()).collect();
    assert_eq!(
        settled_ids,
        vec!["e-a", "e-b", "cmd-1", "r-c", "same-1", "same-2"]
    );

    let log = tools.log.lock().unwrap().clone();
    let end_ea = log.iter().position(|e| e == "end:e-a").unwrap();
    let end_eb = log.iter().position(|e| e == "end:e-b").unwrap();
    let start_cmd = log.iter().position(|e| e == "start:cmd-1").unwrap();
    let end_cmd = log.iter().position(|e| e == "end:cmd-1").unwrap();
    let start_rc = log.iter().position(|e| e == "start:r-c").unwrap();
    assert!(
        start_cmd > end_ea && start_cmd > end_eb,
        "run_command must start strictly after both disjoint edits finish: {log:?}"
    );
    assert!(
        start_rc > end_cmd,
        "read_file after run_command must start strictly after run_command finishes: {log:?}"
    );
    assert!(
        !tools
            .same_path_overlap
            .load(std::sync::atomic::Ordering::SeqCst),
        "same-path edits `./same.rs` and `same.rs` must never execute concurrently: {log:?}"
    );
    let end_same_1 = log.iter().position(|e| e == "end:same-1").unwrap();
    let start_same_2 = log.iter().position(|e| e == "start:same-2").unwrap();
    assert!(
        start_same_2 > end_same_1,
        "same-2 must start strictly after same-1 completes: {log:?}"
    );
}

#[test]
fn length_truncated_write_file_refuses_before_entry_leaves_disk_untouched_and_succeeds_round_2() {
    use tofu_core_rs::engine::session::{run_with_runtime, RuntimeOptions};
    use tofu_core_rs::engine::tools::ProductionToolPort;

    let ws = std::env::temp_dir().join(format!("tofu-wave2-length-trunc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let target = ws.join("code.rs");
    std::fs::write(&target, "ORIGINAL_SAFE_CONTENT\n").unwrap();

    let provider = Script(Mutex::new(vec![
        // Round 1: truncated at max_tokens (`finish_reason == "length"`) with incomplete JSON.
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "call-trunc".into(),
                name: "write_file".into(),
                arguments:
                    r#"{"path":"code.rs","content":"fn broken() {\n    // truncated mid-stream"#
                        .into(),
            }],
            finish_reason: "length".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        },
        // Round 2: model recovers and writes complete file cleanly.
        ProviderOutcome::Completed {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: "call-ok".into(),
                name: "write_file".into(),
                arguments: json!({"path": "code.rs", "content": "fn complete() {}\n"}).to_string(),
            }],
            finish_reason: "tool_calls".into(),
            usage: json!({}),
            reasoning_blocks: Vec::new(),
        },
        answer("wrote cleanly on round 2"),
    ]));

    let tools = ProductionToolPort::new(ws.clone(), 7, "t-trunc", None, None);
    let store = MemoryStore::new();
    let sink = Published(Mutex::new(Vec::new()));
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let ports = Ports {
        provider: &provider,
        tools: &tools,
        store: &store,
        sink: &sink,
        redactor: &redactor,
        pause: &pause,
    };
    let runtime = RuntimeOptions {
        enable_tool_input_repair: true,
        tool_schemas: Some(&tools.tool_schemas),
        ..RuntimeOptions::default()
    };
    let outcome = run_with_runtime(
        &config(),
        vec![Message::text(Role::User, "write code.rs")],
        String::new(),
        &ports,
        &runtime,
        &CancelToken::new(),
    );

    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(outcome.content, "wrote cleanly on round 2");
    assert_eq!(outcome.tools.len(), 2);
    // Round 1 call was refused before entry (`not_started`), NOT executed!
    assert!(outcome.tools[0].is_error);
    assert!(
        outcome.tools[0].result.contains("max_tokens")
            || outcome.tools[0].result.contains("length"),
        "{:?}",
        outcome.tools[0]
    );
    assert_eq!(
        outcome.tools[0]
            .effect
            .as_ref()
            .map(|e| e.to_json()["state"].clone()),
        Some(json!("not_started"))
    );
    // Round 2 succeeded and updated disk cleanly.
    assert!(!outcome.tools[1].is_error);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "fn complete() {}\n"
    );

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn context_overflow_triggers_reactive_compaction_and_fails_immediately_when_unshrinkable() {
    use tofu_core_rs::engine::session::{run_with_runtime, RuntimeOptions};

    struct NoopTools;
    impl ToolPort for NoopTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::ReadOnly
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "ok".into(),
                is_error: false,
            }
        }
    }

    // Part A: shrinkable multi-turn history overflows on first dispatch ->
    // reactive compaction summarizes older turns -> retries on SAME primary
    // model (never fallback!) -> succeeds!
    let shrinkable_provider = Script(Mutex::new(vec![
        // 1. Primary call hits ContextOverflow
        ProviderOutcome::ContextOverflow {
            detail: "maximum context length exceeded".into(),
        },
        // 2. Reactive L2 compaction summary call succeeds with compact summary
        answer("## Summary\nUser asked about architecture; resolved earlier steps."),
        // 3. Re-dispatched main request with compacted history succeeds!
        answer("recovered after reactive compaction"),
    ]));
    let mut cfg = config();
    cfg.fallback_model = Some("fallback-model".into());

    let store = MemoryStore::new();
    let sink = Published(Mutex::new(Vec::new()));
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let ports = Ports {
        provider: &shrinkable_provider,
        tools: &NoopTools,
        store: &store,
        sink: &sink,
        redactor: &redactor,
        pause: &pause,
    };
    let long_history = vec![
        Message::text(Role::System, "You are a helpful assistant."),
        Message::text(
            Role::User,
            format!("Turn 1 details: {}", "alpha ".repeat(400)),
        ),
        Message::text(
            Role::Assistant,
            format!("Turn 1 analysis: {}", "beta ".repeat(400)),
        ),
        Message::text(
            Role::User,
            format!("Turn 2 details: {}", "gamma ".repeat(400)),
        ),
        Message::text(
            Role::Assistant,
            format!("Turn 2 analysis: {}", "delta ".repeat(400)),
        ),
        Message::text(Role::User, "Please conclude concisely."),
    ];
    let outcome = run_with_runtime(
        &cfg,
        long_history,
        String::new(),
        &ports,
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(outcome.content, "recovered after reactive compaction");
    assert!(
        outcome.fallbacks.is_empty(),
        "ContextOverflow must NEVER switch to fallback model: {:?}",
        outcome.fallbacks
    );
    // Main request was sent twice (overflow + compacted retry), both on primary model,
    // and the second request had strictly fewer messages/tokens than the first.
    assert_eq!(outcome.requests.len(), 2);
    assert_eq!(outcome.requests[0].model, "primary");
    assert_eq!(outcome.requests[1].model, "primary");
    assert!(
        tofu_core_rs::engine::context::estimate_messages_tokens(&outcome.requests[1].messages)
            < tofu_core_rs::engine::context::estimate_messages_tokens(
                &outcome.requests[0].messages
            )
    );

    // Part B: non-shrinkable single huge user message overflows -> fails
    // immediately with `context_limit` without switching fallback or looping!
    let unshrinkable_provider = Script(Mutex::new(vec![ProviderOutcome::ContextOverflow {
        detail: "413 prompt too long".into(),
    }]));
    let store2 = MemoryStore::new();
    let sink2 = Published(Mutex::new(Vec::new()));
    let ports2 = Ports {
        provider: &unshrinkable_provider,
        tools: &NoopTools,
        store: &store2,
        sink: &sink2,
        redactor: &redactor,
        pause: &pause,
    };
    let outcome2 = run_with_runtime(
        &cfg,
        vec![
            Message::text(Role::System, "sys"),
            Message::text(Role::User, "huge ".repeat(2_000)),
        ],
        String::new(),
        &ports2,
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert_eq!(outcome2.finish_reason.as_deref(), Some("context_limit"));
    assert_eq!(outcome2.error_kind.as_deref(), Some("context_limit"));
    assert!(outcome2.fallbacks.is_empty());
    assert_eq!(
        outcome2.requests.len(),
        1,
        "non-shrinkable overflow must fail immediately without retry loop"
    );
}

#[cfg(unix)]
#[test]
fn before_tool_and_after_tool_cancellation_abort_promptly_without_hook_refused() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tofu_core_rs::engine::hooks_declarative::{
        DeclarativeHookConfig, DeclarativeHookRunner, HookEventKind, HookRule,
    };
    use tofu_core_rs::engine::ports::{HarnessHook, HookDecision};
    use tofu_core_rs::engine::session::{run_with_runtime, RuntimeOptions};
    use tofu_core_rs::engine::settlement::TerminalKind;

    fn mk_tmp(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-engine-loop-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn wait_marker(path: &std::path::Path) {
        let start = Instant::now();
        while !path.is_file() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(path.is_file(), "expected marker {}", path.display());
    }

    fn kill_pid(path: &std::path::Path) {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = std::process::Command::new("kill")
                    .args(["-9", pid])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    struct CountTools(Arc<AtomicUsize>);
    impl ToolPort for CountTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolRun::Finished {
                output: "ok".into(),
                is_error: false,
            }
        }
    }

    struct MustNotRunHook(Arc<AtomicUsize>);
    impl HarnessHook for MustNotRunHook {
        fn before_tool(&self, _: u32, _: &ToolCall, _: &CancelToken) -> HookDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            HookDecision::Continue
        }
        fn after_tool(
            &self,
            _: u32,
            _: &ToolCall,
            _: &str,
            _: bool,
            _: &CancelToken,
        ) -> Option<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Some("stale-feedback".into())
        }
    }

    // 1. Slow PreToolUse hook is cancelled promptly; no second hook runs and no hook_refused is emitted.
    {
        let ws = mk_tmp("pre-hook-cancel");
        let pid = ws.join("child.pid");
        let runner = Arc::new(DeclarativeHookRunner::new(
            ws.clone(),
            DeclarativeHookConfig {
                rules: vec![HookRule {
                    event: HookEventKind::PreToolUse,
                    matcher: None,
                    tools: Vec::new(),
                    paths: Vec::new(),
                    command: format!(
                        "echo $$ > '{p}'.tmp && mv '{p}'.tmp '{p}'; exec sleep 10",
                        p = pid.display()
                    ),
                    args: Vec::new(),
                    timeout_seconds: Some(10),
                    source: ws.join(".tofu/hooks.json"),
                }],
                loaded_sources: Vec::new(),
            },
        ));
        let tool_runs = Arc::new(AtomicUsize::new(0));
        let later_hook_runs = Arc::new(AtomicUsize::new(0));
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        let tool_runs_w = Arc::clone(&tool_runs);
        let later_w = Arc::clone(&later_hook_runs);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let provider = Script(Mutex::new(vec![calls(&[
                ("w1", "write_file"),
                ("w2", "write_file"),
            ])]));
            let store = MemoryStore::new();
            let sink = Published(Mutex::new(Vec::new()));
            let tools = CountTools(tool_runs_w);
            let outcome = run_with_runtime(
                &config(),
                vec![Message::text(Role::User, "go")],
                String::new(),
                &Ports {
                    provider: &provider,
                    tools: &tools,
                    store: &store,
                    sink: &sink,
                    redactor: &ExactValueRedactor::new([]),
                    pause: &|_| {},
                },
                &RuntimeOptions::default()
                    .with_hook(runner as Arc<dyn HarnessHook>)
                    .with_hook(Arc::new(MustNotRunHook(later_w)) as Arc<dyn HarnessHook>),
                &cancel_worker,
            );
            let events = sink.0.into_inner().unwrap();
            let _ = tx.send((outcome, events));
        });
        wait_marker(&pid);
        cancel.cancel("user_stop");
        let received = rx.recv_timeout(Duration::from_millis(1500));
        kill_pid(&pid);
        let _ = std::fs::remove_dir_all(&ws);
        let (outcome, events) = match received {
            Ok(pair) => {
                let _ = handle.join();
                pair
            }
            Err(_) => {
                drop(handle);
                panic!("session did not abort promptly while blocked in PreToolUse hook");
            }
        };
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.finish_reason.as_deref(), Some("aborted"));
        assert_eq!(tool_runs.load(Ordering::SeqCst), 0);
        assert_eq!(later_hook_runs.load(Ordering::SeqCst), 0);
        assert!(
            !events
                .iter()
                .any(|e| e["rejection"]["code"] == "hook_refused"),
            "cancelled PreToolUse must not emit hook_refused: {events:?}"
        );
        assert_eq!(outcome.tools.len(), 2);
        for rec in &outcome.tools {
            assert_eq!(rec.effect.as_ref().unwrap().state.as_str(), "not_started");
            let receipt: Value = serde_json::from_str(&rec.result).unwrap();
            assert_eq!(receipt["code"], "tool_execution_cancelled");
        }
    }

    // 2. Even if a custom before_tool hook returns Refuse after cancel fires, session records Cancelled, not hook_refused.
    {
        struct RefuseOnCancel;
        impl HarnessHook for RefuseOnCancel {
            fn before_tool(&self, _: u32, _: &ToolCall, cancel: &CancelToken) -> HookDecision {
                cancel.cancel("user_stop");
                HookDecision::Refuse {
                    reason: "spurious refusal after cancel".into(),
                }
            }
        }
        let tool_runs = Arc::new(AtomicUsize::new(0));
        let later_hook_runs = Arc::new(AtomicUsize::new(0));
        let provider = Script(Mutex::new(vec![calls(&[("w1", "write_file")])]));
        let store = MemoryStore::new();
        let sink = Published(Mutex::new(Vec::new()));
        let tools = CountTools(Arc::clone(&tool_runs));
        let outcome = run_with_runtime(
            &config(),
            vec![Message::text(Role::User, "go")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &tools,
                store: &store,
                sink: &sink,
                redactor: &ExactValueRedactor::new([]),
                pause: &|_| {},
            },
            &RuntimeOptions::default()
                .with_hook(Arc::new(RefuseOnCancel) as Arc<dyn HarnessHook>)
                .with_hook(
                    Arc::new(MustNotRunHook(Arc::clone(&later_hook_runs))) as Arc<dyn HarnessHook>
                ),
            &CancelToken::new(),
        );
        let events = sink.0.into_inner().unwrap();
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.finish_reason.as_deref(), Some("aborted"));
        assert_eq!(tool_runs.load(Ordering::SeqCst), 0);
        assert_eq!(later_hook_runs.load(Ordering::SeqCst), 0);
        assert!(
            !events
                .iter()
                .any(|e| e["rejection"]["code"] == "hook_refused"),
            "Refuse after cancel must not emit hook_refused: {events:?}"
        );
        let receipt: Value = serde_json::from_str(&outcome.tools[0].result).unwrap();
        assert_eq!(receipt["code"], "tool_execution_cancelled");
    }

    // 3. Slow PostToolUse hook is cancelled promptly; subsequent after_tool hooks are skipped.
    {
        let ws = mk_tmp("post-hook-cancel");
        let pid = ws.join("child.pid");
        let runner = Arc::new(DeclarativeHookRunner::new(
            ws.clone(),
            DeclarativeHookConfig {
                rules: vec![HookRule {
                    event: HookEventKind::PostToolUse,
                    matcher: None,
                    tools: Vec::new(),
                    paths: Vec::new(),
                    command: format!(
                        "echo $$ > '{p}'.tmp && mv '{p}'.tmp '{p}'; exec sleep 10",
                        p = pid.display()
                    ),
                    args: Vec::new(),
                    timeout_seconds: Some(10),
                    source: ws.join(".tofu/hooks.json"),
                }],
                loaded_sources: Vec::new(),
            },
        ));
        let tool_runs = Arc::new(AtomicUsize::new(0));
        let later_hook_runs = Arc::new(AtomicUsize::new(0));
        let cancel = CancelToken::new();
        let cancel_worker = cancel.clone();
        let tool_runs_w = Arc::clone(&tool_runs);
        let later_w = Arc::clone(&later_hook_runs);
        let runner_w = Arc::clone(&runner);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let provider = Script(Mutex::new(vec![
                calls(&[("w1", "write_file")]),
                answer("done"),
            ]));
            let store = MemoryStore::new();
            let sink = Published(Mutex::new(Vec::new()));
            let tools = CountTools(tool_runs_w);
            let outcome = run_with_runtime(
                &config(),
                vec![Message::text(Role::User, "go")],
                String::new(),
                &Ports {
                    provider: &provider,
                    tools: &tools,
                    store: &store,
                    sink: &sink,
                    redactor: &ExactValueRedactor::new([]),
                    pause: &|_| {},
                },
                &RuntimeOptions::default()
                    .with_hook(runner_w as Arc<dyn HarnessHook>)
                    .with_hook(Arc::new(MustNotRunHook(later_w)) as Arc<dyn HarnessHook>),
                &cancel_worker,
            );
            let _ = tx.send(outcome);
        });
        wait_marker(&pid);
        cancel.cancel("user_stop");
        let received = rx.recv_timeout(Duration::from_millis(1500));
        kill_pid(&pid);
        let _ = std::fs::remove_dir_all(&ws);
        let outcome = match received {
            Ok(outcome) => {
                let _ = handle.join();
                outcome
            }
            Err(_) => {
                drop(handle);
                panic!("session did not abort promptly while blocked in PostToolUse hook");
            }
        };
        assert_eq!(outcome.kind, TerminalKind::Done);
        assert_eq!(outcome.finish_reason.as_deref(), Some("aborted"));
        assert_eq!(tool_runs.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.request_count, 1);
        assert_eq!(
            later_hook_runs.load(Ordering::SeqCst),
            1,
            "only before_tool may have run on second hook"
        );
        assert!(runner.records().is_empty());
        assert_eq!(outcome.tools.len(), 1);
    }
}

#[test]
fn post_edit_diagnostic_error_triggers_self_correction_and_heals_turn() {
    use tofu_core_rs::engine::intent_stall::DIAGNOSTIC_NUDGE_TEXT;

    struct RecordingScript {
        steps: Mutex<Vec<ProviderOutcome>>,
        requests: Mutex<Vec<Vec<Arc<Message>>>>,
    }
    impl ProviderPort for RecordingScript {
        fn stream(
            &self,
            request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.requests.lock().unwrap().push(request.messages.clone());
            let mut steps = self.steps.lock().unwrap();
            if steps.is_empty() {
                return ProviderOutcome::Internal {
                    detail: "script exhausted".into(),
                };
            }
            steps.remove(0)
        }
    }

    struct DiagEditTools;
    impl ToolPort for DiagEditTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, call: &ToolCall, _: &CancelToken) -> ToolRun {
            match call.id.as_str() {
                "edit-broken" => ToolRun::Finished {
                    output: "Edited src/lib.rs (1 replacement)\n[Diagnostics for src/lib.rs]\n  10:2: [error] expected `;`".into(),
                    is_error: false,
                },
                "edit-fix" => ToolRun::Finished {
                    output: "Edited src/lib.rs (1 replacement)".into(),
                    is_error: false,
                },
                "verify-cmd" => ToolRun::Finished {
                    output: "test result: ok. 12 passed; 0 failed".into(),
                    is_error: false,
                },
                other => ToolRun::Finished {
                    output: format!("unexpected call {other}"),
                    is_error: true,
                },
            }
        }
    }

    let provider = RecordingScript {
        steps: Mutex::new(vec![
            // Round 1: broken edit emitting post-edit AST/LSP [error] diagnostic.
            calls(&[("edit-broken", "edit_file")]),
            // Round 2: model prematurely tries to finish without fixing the diagnostic.
            answer("Done! I updated src/lib.rs."),
            // Round 3 (after automatic engine self-correction nudge): fixes edit + runs check.
            calls(&[("edit-fix", "edit_file"), ("verify-cmd", "run_command")]),
            // Round 4: settles cleanly.
            answer("Fixed the missing semicolon and verified all 12 tests pass."),
        ]),
        requests: Mutex::new(Vec::new()),
    };
    let store = MemoryStore::new();
    let redactor = ExactValueRedactor::new([]);
    let (outcome, _events) = drive(&provider, &DiagEditTools, &store, &redactor);

    assert_eq!(
        outcome.kind,
        tofu_core_rs::engine::settlement::TerminalKind::Done
    );
    let seen = provider.requests.lock().unwrap();
    assert_eq!(
        seen.len(),
        4,
        "engine must re-drive after unresolved post-edit diagnostic error before settling"
    );
    assert!(
        seen[2]
            .iter()
            .any(|m| m.role == Role::User && m.content == DIAGNOSTIC_NUDGE_TEXT),
        "Round 3 request must carry DIAGNOSTIC_NUDGE_TEXT: {:?}",
        seen[2]
    );
    assert!(
        outcome
            .content
            .contains("Fixed the missing semicolon and verified all 12 tests pass."),
        "final delivered content must contain the healed round reply: {}",
        outcome.content
    );
}

#[test]
fn post_edit_diagnostic_warning_only_does_not_nudge() {
    struct WarningOnlyEditTools;
    impl ToolPort for WarningOnlyEditTools {
        fn effect_class(&self, _: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, _: &ToolCall, _: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "Edited src/lib.rs (1 replacement)\n[LSP Diagnostics for src/lib.rs]\n  4:9: [warning] unused variable `tmp`".into(),
                is_error: false,
            }
        }
    }

    let provider = Script(Mutex::new(vec![
        calls(&[("e1", "edit_file")]),
        answer("Updated src/lib.rs."),
    ]));
    let store = MemoryStore::new();
    let redactor = ExactValueRedactor::new([]);
    let (outcome, _events) = drive(&provider, &WarningOnlyEditTools, &store, &redactor);
    assert_eq!(
        outcome.kind,
        tofu_core_rs::engine::settlement::TerminalKind::Done
    );
    assert_eq!(outcome.request_count, 2);
    assert_eq!(outcome.content, "Updated src/lib.rs.");
}
