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
/// storage ack before entry" (tests/tasks_pkg/test_tool_outcome_finality.py):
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
        "use a scratch deployment"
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
    assert!(
        seen[1].iter().any(|m| m.content == "focus on tests"),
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
