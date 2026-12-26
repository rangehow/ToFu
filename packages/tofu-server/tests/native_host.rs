//! In-process resident execution rows: start → tool round → terminal, event
//! publication, live steer, abort, owner isolation/idempotency, typed gaps and
//! the no-subprocess invariant.

use std::collections::VecDeque;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::memory_store::MemoryStore;
use tofu_core_rs::engine::ports::{
    DurableStore, EventSink, ProviderPort, ProviderRequest, StreamItem, ToolPort,
};
use tofu_core_rs::engine::redaction::{ExactValueRedactor, SettlementRedactor};
use tofu_core_rs::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};
use tofu_server::execution_host::{
    wait_for_terminal, AbortRequest, BackgroundCommandRequest, CoreSessionLauncher, EnginePorts,
    EnginePortsFactory, EventRequest, ExecutionHostPort, HostError, NativeExecutionHost,
    SessionLauncher, StartRequest, SteerRequest, TaskIdentity,
};

struct Published(Mutex<Vec<Value>>);

impl Published {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Vec::new())))
    }

    fn events(&self) -> Vec<Value> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl EventSink for Published {
    fn publish(&self, event: &Value) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event.clone());
    }
}

struct ScriptProvider {
    steps: Mutex<VecDeque<ProviderOutcome>>,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl ScriptProvider {
    fn new(steps: Vec<ProviderOutcome>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ProviderRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ProviderPort for ScriptProvider {
    fn stream(
        &self,
        request: &ProviderRequest,
        _on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request.clone());
        let mut steps = self.steps.lock().unwrap_or_else(|e| e.into_inner());
        steps.pop_front().unwrap_or(ProviderOutcome::Internal {
            detail: "script exhausted".into(),
        })
    }
}

fn tool_call() -> ProviderOutcome {
    ProviderOutcome::Completed {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: "call-1".into(),
            name: "probe".into(),
            arguments: json!({"subject": "native"}).to_string(),
        }],
        finish_reason: "tool_calls".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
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

struct ScriptTools {
    calls: Mutex<Vec<ToolCall>>,
    barrier: Option<(Arc<Barrier>, Arc<Barrier>)>,
}

impl ScriptTools {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            barrier: None,
        })
    }

    fn with_barrier(entered: Arc<Barrier>, release: Arc<Barrier>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            barrier: Some((entered, release)),
        })
    }

    fn calls(&self) -> Vec<ToolCall> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ToolPort for ScriptTools {
    fn effect_class(&self, _name: &str) -> EffectClass {
        EffectClass::ReadOnly
    }

    fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(call.clone());
        if let Some((entered, release)) = &self.barrier {
            entered.wait();
            release.wait();
        }
        ToolRun::Finished {
            output: format!("probe result for {}", call.id),
            is_error: false,
        }
    }
}

struct ScriptFactory {
    provider: Arc<ScriptProvider>,
    tools: Arc<ScriptTools>,
    store: Arc<MemoryStore>,
}

impl EnginePortsFactory for ScriptFactory {
    fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
        Ok(EnginePorts {
            provider: self.provider.clone(),
            tools: self.tools.clone(),
            store: self.store.clone(),
            redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>()))
                as Arc<dyn SettlementRedactor>,
            ledger: None,
            compaction: None,
            context_budget: None,
            artifact_offloader: None,
            tool_schemas: None,
        })
    }
}

struct Fixture {
    host: Arc<NativeExecutionHost>,
    published: Arc<Published>,
    store: Arc<MemoryStore>,
}

fn fixture(provider: Arc<ScriptProvider>, tools: Arc<ScriptTools>) -> Fixture {
    let store = Arc::new(MemoryStore::new());
    let published = Published::new();
    let factory = Arc::new(ScriptFactory {
        provider,
        tools,
        store: Arc::clone(&store),
    });
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        launcher,
        published.clone(),
    ));
    Fixture {
        host,
        published,
        store,
    }
}

fn identity(owner_user_id: u64, task_id: &str, attempt_id: &str) -> TaskIdentity {
    TaskIdentity {
        owner_user_id,
        task_id: task_id.into(),
        conversation_id: format!("conv-{task_id}"),
        turn_id: format!("turn-{task_id}"),
        attempt_id: attempt_id.into(),
    }
}

fn start_request(owner_user_id: u64, task_id: &str, attempt_id: &str) -> StartRequest {
    StartRequest {
        identity: identity(owner_user_id, task_id, attempt_id),
        model: "primary-model".into(),
        fallback_model: None,
        auto_turn_retry_max: 1,
        messages: vec![Message::text(Role::User, "go")],
        content: String::new(),
        base_revision: 0,
        context: json!({}),
    }
}

fn event_types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| event.get("type").and_then(Value::as_str))
        .collect()
}

fn wait(host: &NativeExecutionHost, task_id: &str) -> tofu_server::execution_host::SessionReport {
    wait_for_terminal(host, 7, task_id, Duration::from_secs(10))
        .expect("status query")
        .expect("task did not settle")
}

#[test]
fn start_drives_a_tool_round_and_commits_a_terminal() {
    let provider = ScriptProvider::new(vec![tool_call(), answer("final answer")]);
    let tools = ScriptTools::new();
    let fixture = fixture(Arc::clone(&provider), Arc::clone(&tools));
    let receipt = fixture
        .host
        .start(start_request(7, "task-1", "attempt-1"))
        .unwrap();
    assert!(receipt.accepted);
    assert!(!receipt.duplicate);

    let report = wait(&fixture.host, "task-1");
    assert_eq!(report.terminal, "done");
    assert!(report.terminal_committed);
    assert_eq!(report.content, "final answer");
    assert_eq!(report.requests, 2);
    assert_eq!(report.tools.len(), 1);
    assert_eq!(report.tools[0].name, "probe");
    assert_eq!(report.tools[0].effect_state.as_deref(), Some("returned"));
    assert_eq!(report.tools[0].result_preview, "probe result for call-1");
    assert_eq!(tools.calls().len(), 1);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.len(), 3);
    assert_eq!(requests[1].messages[2].role, Role::Tool);

    let events = fixture.published.events();
    let types = event_types(&events);
    for expected in ["round_start", "tool_start", "tool_complete", "done"] {
        assert!(
            types.contains(&expected),
            "published events missing {expected}: {types:?}"
        );
    }
    let terminal = events
        .iter()
        .find(|event| event["type"] == "done")
        .expect("done event");
    assert_eq!(terminal["finishReason"], "stop");

    let snapshot = fixture.host.status(7, "task-1").unwrap();
    assert_eq!(snapshot.status, "completed");
    assert!(snapshot.published_events >= 4);
    assert!(snapshot.terminal.is_some());
    assert!(fixture.store.terminal().is_some());

    let replay = fixture
        .host
        .start(start_request(7, "task-1", "attempt-1"))
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(
        provider.requests().len(),
        2,
        "a duplicate start reran the engine"
    );
}

#[test]
fn a_stop_after_terminal_settlement_does_not_claim_cancellation() {
    let control = tofu_server::execution_host::TaskControl::new(
        start_request(7, "done-task", "done-attempt").identity,
    );
    let report = tofu_server::execution_host::SessionReport {
        task_id: "done-task".to_owned(),
        attempt_id: "done-attempt".to_owned(),
        terminal: "done",
        terminal_committed: true,
        finish_reason: Some("stop".to_owned()),
        content: "finished".to_owned(),
        error_kind: None,
        error_detail: None,
        requests: 1,
        tools: Vec::new(),
        published_events: 1,
    };
    control.finish(report.clone());
    assert!(!control.cancel("user_abort"));
    assert!(!control.cancel_token().is_cancelled());
    assert_eq!(control.report(), Some(report));
}

#[test]
fn abort_accepts_a_stop_and_settles_the_active_provider_wait() {
    struct BlockedProvider {
        entered: Arc<Barrier>,
    }
    impl ProviderPort for BlockedProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.entered.wait();
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }

    let entered = Arc::new(Barrier::new(2));
    let store = Arc::new(MemoryStore::new());
    struct AbortFactory {
        provider: Arc<BlockedProvider>,
        store: Arc<MemoryStore>,
    }
    impl EnginePortsFactory for AbortFactory {
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: ScriptTools::new(),
                store: self.store.clone(),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }
    let factory = Arc::new(AbortFactory {
        provider: Arc::new(BlockedProvider {
            entered: Arc::clone(&entered),
        }),
        store: Arc::clone(&store),
    });
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = Arc::new(NativeExecutionHost::new(launcher));

    host.start(start_request(7, "task-abort", "attempt-abort"))
        .unwrap();
    entered.wait();
    let conversation = start_request(7, "task-abort", "attempt-abort")
        .identity
        .conversation_id;
    let stop = SystemTime::now();
    assert_eq!(host.abort_conversation_before(8, &conversation, stop), 0);
    assert_eq!(host.abort_conversation_before(7, "other", stop), 0);
    assert_eq!(
        host.abort_conversation_before(7, &conversation, UNIX_EPOCH),
        0
    );
    assert_eq!(host.abort_conversation_before(7, &conversation, stop), 1);
    assert_eq!(host.abort_conversation_before(7, &conversation, stop), 0);
    let report = wait(&host, "task-abort");
    assert!(report.terminal_committed);
    assert_eq!(report.terminal, "done");
    assert_eq!(report.finish_reason.as_deref(), Some("aborted"));
    assert_eq!(host.status(7, "task-abort").unwrap().status, "aborted");
    let terminal = store.terminal().expect("durable terminal");
    assert_eq!(terminal.0["type"], "done");
    assert_eq!(terminal.0["finishReason"], "aborted");

    let replay = host
        .abort(AbortRequest {
            owner_user_id: 7,
            task_id: "task-abort".into(),
            reason: "user_abort".into(),
        })
        .unwrap();
    assert!(!replay.accepted);
}

#[test]
fn a_live_steer_reaches_the_next_provider_request() {
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let provider = ScriptProvider::new(vec![tool_call(), answer("steered answer")]);
    let tools = ScriptTools::with_barrier(Arc::clone(&entered), Arc::clone(&release));
    let fixture = fixture(Arc::clone(&provider), tools);
    fixture
        .host
        .start(start_request(7, "task-steer", "attempt-steer"))
        .unwrap();
    entered.wait();

    let receipt = fixture
        .host
        .steer(SteerRequest {
            owner_user_id: 7,
            task_id: "task-steer".into(),
            command_id: "cmd-steer-1".into(),
            text: "please focus on the failing test".into(),
            author: Some(
                json!({"kind": "person", "id": "u7", "text": "please focus on the failing test"}),
            ),
        })
        .unwrap();
    assert!(receipt.accepted);
    assert!(receipt.block_id.starts_with("injection:user-steer:"));
    release.wait();

    let report = wait(&fixture.host, "task-steer");
    assert_eq!(report.content, "steered answer");
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let injected = requests[1]
        .messages
        .iter()
        .find(|message| {
            message.role == Role::User
                && message.content.contains("please focus on the failing test")
        })
        .expect("steer text in the second provider request");
    assert!(
        injected.content.contains("steer_id=cmd-steer-1")
            && injected
                .content
                .ends_with("\nplease focus on the failing test"),
        "expected steer carrier with steer_id and text, got: {}",
        injected.content
    );
}

#[test]
fn start_is_owner_scoped_and_idempotent() {
    struct BlockedProvider {
        entered: Arc<Barrier>,
    }
    impl ProviderPort for BlockedProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.entered.wait();
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }
    struct Factory {
        provider: Arc<BlockedProvider>,
    }
    impl EnginePortsFactory for Factory {
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: ScriptTools::new(),
                store: Arc::new(MemoryStore::new()),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }
    let entered = Arc::new(Barrier::new(2));
    let factory = Arc::new(Factory {
        provider: Arc::new(BlockedProvider {
            entered: Arc::clone(&entered),
        }),
    });
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = NativeExecutionHost::new(launcher);

    host.start(start_request(7, "task-owner", "attempt-1"))
        .unwrap();
    entered.wait();

    let duplicate = host
        .start(start_request(7, "task-owner", "attempt-1"))
        .unwrap();
    assert!(duplicate.accepted);
    assert!(duplicate.duplicate);

    let next_attempt = host
        .start(start_request(7, "task-owner", "attempt-2"))
        .unwrap_err();
    assert_eq!(next_attempt.code(), "task_already_running");

    let foreign = host
        .start(start_request(8, "task-owner", "attempt-3"))
        .unwrap_err();
    assert_eq!(foreign.code(), "task_not_found");
    assert_eq!(
        host.status(8, "task-owner").unwrap_err().code(),
        "task_not_found"
    );
    assert_eq!(
        host.abort(AbortRequest {
            owner_user_id: 8,
            task_id: "task-owner".into(),
            reason: "user_abort".into(),
        })
        .unwrap_err()
        .code(),
        "task_not_found"
    );

    assert!(
        host.abort(AbortRequest {
            owner_user_id: 7,
            task_id: "task-owner".into(),
            reason: "user_abort".into(),
        })
        .unwrap()
        .accepted
    );
    let report = wait(&host, "task-owner");
    assert_eq!(report.finish_reason.as_deref(), Some("aborted"));
}

#[test]
fn unsupported_operations_are_typed_and_never_fall_back() {
    struct BlockedProvider {
        entered: Arc<Barrier>,
    }
    impl ProviderPort for BlockedProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.entered.wait();
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }
    struct Factory {
        provider: Arc<BlockedProvider>,
    }
    impl EnginePortsFactory for Factory {
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: ScriptTools::new(),
                store: Arc::new(MemoryStore::new()),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }
    let entered = Arc::new(Barrier::new(2));
    let factory = Arc::new(Factory {
        provider: Arc::new(BlockedProvider {
            entered: Arc::clone(&entered),
        }),
    });
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = NativeExecutionHost::new(launcher);
    host.start(start_request(7, "task-gap", "attempt-gap"))
        .unwrap();
    entered.wait();

    let background = host
        .background_command(BackgroundCommandRequest {
            owner_user_id: 7,
            task_id: "task-gap".into(),
            command_id: "cmd-1".into(),
            payload: json!({"action": "handoff"}),
        })
        .unwrap_err();
    assert_eq!(background.code(), "execution_operation_unsupported");
    let event = host
        .submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-gap".into(),
            event: json!({"type": "tool_result"}),
        })
        .unwrap_err();
    assert_eq!(event.code(), "execution_operation_unsupported");
    assert_eq!(
        host.background_command(BackgroundCommandRequest {
            owner_user_id: 8,
            task_id: "task-gap".into(),
            command_id: "cmd-2".into(),
            payload: json!({}),
        })
        .unwrap_err()
        .code(),
        "task_not_found"
    );
    host.abort(AbortRequest {
        owner_user_id: 7,
        task_id: "task-gap".into(),
        reason: "user_abort".into(),
    })
    .unwrap();
    let _ = wait(&host, "task-gap");
}

#[test]
fn in_process_lifecycle_executes_without_subprocess_or_python() {
    use std::thread::ThreadId;
    use tofu_server::execution_host::{NativeEngineConfig, NativeEnginePortsFactory};

    struct InProcessProvider {
        worker_pid: Mutex<Option<u32>>,
        worker_thread: Mutex<Option<ThreadId>>,
        stream_text: String,
        entered: Option<Arc<Barrier>>,
    }

    impl ProviderPort for InProcessProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            *self.worker_pid.lock().unwrap() = Some(std::process::id());
            *self.worker_thread.lock().unwrap() = Some(std::thread::current().id());
            if let Some(entered) = &self.entered {
                let (tx, rx) = std::sync::mpsc::channel();
                let _guard = cancel.on_cancel(move || {
                    let _ = tx.send(());
                });
                entered.wait();
                let _ = rx.recv();
                return ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                };
            }
            on_item(StreamItem::Text(self.stream_text.clone()));
            ProviderOutcome::Completed {
                text: self.stream_text.clone(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({"prompt_tokens": 5, "completion_tokens": 3}),
                reasoning_blocks: Vec::new(),
            }
        }
    }

    struct ProviderFactory {
        provider: Arc<InProcessProvider>,
        store: Arc<MemoryStore>,
    }

    impl EnginePortsFactory for ProviderFactory {
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: ScriptTools::new(),
                store: self.store.clone(),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }

    // 1. Full start -> event stream -> settle -> snapshot lifecycle runs on an
    // in-process OS thread inside this exact PID without any subprocess or Python.
    let provider = Arc::new(InProcessProvider {
        worker_pid: Mutex::new(None),
        worker_thread: Mutex::new(None),
        stream_text: "hello pure-rust host".into(),
        entered: None,
    });
    let store = Arc::new(MemoryStore::new());
    let published = Published::new();
    let host = NativeExecutionHost::with_event_sink(
        Arc::new(CoreSessionLauncher::new(Arc::new(ProviderFactory {
            provider: Arc::clone(&provider),
            store: Arc::clone(&store),
        }))),
        published.clone(),
    );
    let receipt = host
        .start(start_request(7, "task-inproc-done", "attempt-inproc-1"))
        .expect("in-process task starts");
    assert!(receipt.accepted);
    assert!(!receipt.duplicate);

    let report = wait_for_terminal(&host, 7, "task-inproc-done", Duration::from_secs(5))
        .expect("status read succeeds")
        .expect("task settles");
    assert_eq!(report.terminal, "done");
    assert!(report.terminal_committed);
    assert_eq!(report.content, "hello pure-rust host");
    assert_eq!(
        *provider.worker_pid.lock().unwrap(),
        Some(std::process::id()),
        "execution must occur inside the host process PID"
    );
    assert_ne!(
        *provider.worker_thread.lock().unwrap(),
        Some(std::thread::current().id()),
        "execution must run on a dedicated in-process worker thread"
    );

    let events = published.events();
    assert!(
        events.iter().any(|ev| {
            ev["taskId"] == "task-inproc-done"
                && ev["conversationId"] == "conv-task-inproc-done"
                && ev["attemptId"] == "attempt-inproc-1"
                && ev["type"] == "delta"
                && ev["content"] == "hello pure-rust host"
        }),
        "contracted delta event must be stamped and published: {events:?}"
    );
    assert!(
        events.iter().any(|ev| {
            ev["taskId"] == "task-inproc-done"
                && ev["conversationId"] == "conv-task-inproc-done"
                && ev["attemptId"] == "attempt-inproc-1"
                && ev["type"] == "done"
        }),
        "contracted terminal event must be stamped and published: {events:?}"
    );
    let rows = host.snapshot_owned(7);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["task_id"], "task-inproc-done");
    assert_eq!(rows[0]["status"], "completed");
    assert!(host.snapshot_owned(8).is_empty());

    // 2. Active task -> snapshot -> deterministic abort -> terminal settlement
    // runs purely in-process via CancelToken without spawning any helper process.
    let entered = Arc::new(Barrier::new(2));
    let abort_provider = Arc::new(InProcessProvider {
        worker_pid: Mutex::new(None),
        worker_thread: Mutex::new(None),
        stream_text: String::new(),
        entered: Some(Arc::clone(&entered)),
    });
    let abort_host = NativeExecutionHost::new(Arc::new(CoreSessionLauncher::new(Arc::new(
        ProviderFactory {
            provider: Arc::clone(&abort_provider),
            store: Arc::new(MemoryStore::new()),
        },
    ))));
    abort_host
        .start(start_request(7, "task-inproc-abort", "attempt-inproc-2"))
        .expect("abortable task starts");
    entered.wait();
    assert_eq!(
        *abort_provider.worker_pid.lock().unwrap(),
        Some(std::process::id())
    );
    assert_eq!(
        abort_host.status(7, "task-inproc-abort").unwrap().status,
        "running"
    );
    let aborted = abort_host
        .abort(AbortRequest {
            owner_user_id: 7,
            task_id: "task-inproc-abort".into(),
            reason: "user_abort".into(),
        })
        .expect("abort accepted");
    assert!(aborted.accepted);
    let abort_report =
        wait_for_terminal(&abort_host, 7, "task-inproc-abort", Duration::from_secs(5))
            .expect("abort status read")
            .expect("aborted task settles");
    assert_eq!(
        abort_report.status(),
        tofu_server::execution_host::TaskStatus::Aborted
    );
    assert_eq!(abort_report.finish_reason.as_deref(), Some("aborted"));

    // 3. Production NativeEnginePortsFactory without provider route or storage
    // refuses synchronously with a typed error instead of falling back to Python.
    let production_host = NativeExecutionHost::new(Arc::new(CoreSessionLauncher::new(Arc::new(
        NativeEnginePortsFactory::new(NativeEngineConfig::default()),
    ))));
    let refusal = production_host
        .start(start_request(7, "task-no-provider", "attempt-no-provider"))
        .expect_err("missing provider route must be refused synchronously");
    assert_eq!(refusal, HostError::ProviderNotConfigured);
    assert_eq!(refusal.code(), "provider_not_configured");
    assert_eq!(refusal.status_code(), 400);
    assert!(production_host.snapshot_owned(7).is_empty());
}

#[test]
fn shutdown_cancels_and_joins_every_active_task() {
    struct BlockedProvider {
        entered: Arc<Barrier>,
    }
    impl ProviderPort for BlockedProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.entered.wait();
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }
    struct Factory {
        provider: Arc<BlockedProvider>,
    }
    impl EnginePortsFactory for Factory {
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: ScriptTools::new(),
                store: Arc::new(MemoryStore::new()),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }
    let entered = Arc::new(Barrier::new(2));
    let factory = Arc::new(Factory {
        provider: Arc::new(BlockedProvider {
            entered: Arc::clone(&entered),
        }),
    });
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = NativeExecutionHost::new(launcher);
    host.start(start_request(7, "task-shutdown", "attempt-shutdown"))
        .unwrap();
    entered.wait();
    assert_eq!(host.shutdown("server_shutdown"), 1);
    let report = host.status(7, "task-shutdown").unwrap().terminal.unwrap();
    assert_eq!(report.finish_reason.as_deref(), Some("aborted"));
    assert_eq!(
        host.start(start_request(7, "task-next", "attempt-next"))
            .unwrap_err()
            .code(),
        "execution_host_shutting_down"
    );
}

// Keep the unused-import check honest for the shared fixture helpers.
#[allow(dead_code)]
fn _store_trait_object(store: Arc<MemoryStore>) -> Arc<dyn DurableStore> {
    store
}

fn drain_push_frames(client: &tofu_front_host::push::client::PushClient) -> Vec<Value> {
    let mut out = Vec::new();
    while let Some(tofu_front_host::push::client::Outgoing::Text(text)) = client.try_next() {
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            out.push(val);
        }
    }
    out
}

#[test]
fn background_command_and_submit_event_resolve_pending_commands_and_gates() {
    use tofu_core_rs::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};
    use tofu_core_rs::engine::tools::ClientOnlyToolPort;
    use tofu_server::execution_host::{is_supported, Operation};

    assert!(is_supported(Operation::BackgroundCommand));
    assert!(is_supported(Operation::Event));

    let commands = ActiveTurnRegistry::new();
    let human_gates = PendingHumanGateRegistry::new();
    let entered = Arc::new(Barrier::new(2));

    struct GateAwareProvider {
        entered: Arc<Barrier>,
    }
    impl ProviderPort for GateAwareProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            _on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.entered.wait();
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            ProviderOutcome::Cancelled {
                partial_text: String::new(),
            }
        }
    }

    struct WiredFactory {
        provider: Arc<GateAwareProvider>,
        commands: Arc<ActiveTurnRegistry>,
        human_gates: Arc<PendingHumanGateRegistry>,
    }
    impl EnginePortsFactory for WiredFactory {
        fn command_registry(&self) -> Option<&Arc<ActiveTurnRegistry>> {
            Some(&self.commands)
        }
        fn human_gates(&self) -> Option<&Arc<PendingHumanGateRegistry>> {
            Some(&self.human_gates)
        }
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: ScriptTools::new(),
                store: Arc::new(MemoryStore::new()),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }

    let factory = Arc::new(WiredFactory {
        provider: Arc::new(GateAwareProvider {
            entered: Arc::clone(&entered),
        }),
        commands: Arc::clone(&commands),
        human_gates: Arc::clone(&human_gates),
    });
    let launcher: Arc<dyn SessionLauncher> = Arc::new(CoreSessionLauncher::new(factory));
    let host = NativeExecutionHost::new(launcher)
        .with_command_registry(Arc::clone(&commands))
        .with_human_gates(Arc::clone(&human_gates));

    host.start(start_request(7, "task-wired", "attempt-1"))
        .unwrap();
    entered.wait();

    // 1. Background command handoff resolves through ActiveTurnRegistry.
    let _round_guard = commands
        .bind_command_round("task-wired", "call-bg-1", 1)
        .expect("bind command round");
    commands.register_foreground_command(
        "task-wired",
        "call-bg-1",
        4242,
        CancelToken::new(),
        Arc::new(|_deadline| Some("bg-cmd-99".to_owned())),
    );
    assert_eq!(
        host.background_command(BackgroundCommandRequest {
            owner_user_id: 8,
            task_id: "task-wired".into(),
            command_id: "call-bg-1".into(),
            payload: json!({"roundNum": 1, "toolCallId": "call-bg-1"}),
        })
        .unwrap_err()
        .code(),
        "task_not_found"
    );
    assert_eq!(
        host.background_command(BackgroundCommandRequest {
            owner_user_id: 7,
            task_id: "task-wired".into(),
            command_id: "call-bg-1".into(),
            payload: json!({"roundNum": 0, "toolCallId": "call-bg-1"}),
        })
        .unwrap_err()
        .code(),
        "invalid_request"
    );
    let bg = host
        .background_command(BackgroundCommandRequest {
            owner_user_id: 7,
            task_id: "task-wired".into(),
            command_id: "call-bg-1".into(),
            payload: json!({"roundNum": 1, "toolCallId": "call-bg-1"}),
        })
        .expect("background_command resolves live foreground handoff");
    assert_eq!(bg["backgrounded"], true);
    assert_eq!(bg["commandId"], "bg-cmd-99");

    // 2. submit_event("human-response") wakes PendingHumanGateRegistry waiter.
    let gate_cancel = CancelToken::new();
    let waiter = human_gates
        .open_gate(7, "guide-live-1", &gate_cancel)
        .expect("open gate");
    let waiter_thread = std::thread::spawn(move || waiter.wait_timeout(Duration::from_secs(5)));
    assert_eq!(
        host.submit_event(EventRequest {
            owner_user_id: 8,
            task_id: "task-wired".into(),
            event: json!({"type": "human-response", "guidanceId": "guide-live-1", "response": "approve"}),
        })
        .unwrap_err()
        .code(),
        "task_not_found"
    );
    let guided = host
        .submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-wired".into(),
            event: json!({"type": "human-response", "guidanceId": "guide-live-1", "response": "approve"}),
        })
        .expect("human-response resolves pending gate");
    assert_eq!(guided["resolved"], true);
    assert_eq!(guided["guidanceId"], "guide-live-1");
    assert_eq!(waiter_thread.join().unwrap().as_deref(), Some("approve"));

    // 3. submit_event("tool_result") wakes a real pending ClientOnlyToolPort call.
    let mut specs = vec![json!({
        "type": "function",
        "function": {
            "name": "custom__client_probe",
            "description": "client tool",
            "parameters": {"type": "object", "properties": {}}
        }
    })];
    let client_tools =
        ClientOnlyToolPort::new(Arc::clone(&commands), 7, "task-wired", &mut specs).unwrap();
    let (call_id_tx, call_id_rx) = std::sync::mpsc::channel::<String>();
    let tool_cancel = CancelToken::new();
    let tool_thread = std::thread::spawn(move || {
        client_tools.run_with_live_events(
            &ToolCall {
                id: "model-call-1".into(),
                name: "custom__client_probe".into(),
                arguments: "{}".into(),
            },
            1,
            "op-client-1",
            Arc::new(move |_kind, payload| {
                if let Some(cid) = payload["callId"].as_str() {
                    let _ = call_id_tx.send(cid.to_owned());
                }
                let (tx, rx) = std::sync::mpsc::channel();
                let _ = tx.send(true);
                Some(rx)
            }),
            &tool_cancel,
        )
    });
    let published_call_id = call_id_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ClientOnlyToolPort published custom_tool_call with callId");
    let tool_res = host
        .submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-wired".into(),
            event: json!({
                "type": "tool_result",
                "call_id": published_call_id,
                "content": "client-output-ok",
                "is_error": false
            }),
        })
        .expect("submit_event(tool_result) resolves pending client tool");
    assert_eq!(tool_res["resolved"], true);
    assert_eq!(tool_res["callId"], published_call_id);
    match tool_thread.join().unwrap() {
        ToolRun::Finished { output, is_error } => {
            assert_eq!(output, "client-output-ok");
            assert!(!is_error);
        }
        other => panic!("expected Finished client tool run, got {other:?}"),
    }

    // 4. submit_event("stdin-response") returns typed 404 when no waiter exists,
    //    and unknown event.type returns typed 400 invalid_request.
    assert_eq!(
        host.submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-wired".into(),
            event: json!({"type": "stdin-response", "stdinId": "missing-stdin", "input": "hi"}),
        })
        .unwrap_err()
        .code(),
        "task_not_found"
    );
    assert_eq!(
        host.submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-wired".into(),
            event: json!({"type": "unknown_event_kind"}),
        })
        .unwrap_err()
        .code(),
        "invalid_request"
    );

    host.abort(AbortRequest {
        owner_user_id: 7,
        task_id: "task-wired".into(),
        reason: "user_abort".into(),
    })
    .unwrap();
    let _ = wait(&host, "task-wired");
}

#[test]
fn core_session_launcher_enforces_approval_gate_approve_and_deny() {
    use tofu_core_rs::engine::resident::{ActiveTurnRegistry, PendingHumanGateRegistry};

    struct WriteToolPort {
        calls: Mutex<Vec<ToolCall>>,
    }
    impl WriteToolPort {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
            })
        }
        fn calls(&self) -> Vec<ToolCall> {
            self.calls.lock().unwrap().clone()
        }
    }
    impl ToolPort for WriteToolPort {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::Mutating
        }
        fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
            self.calls.lock().unwrap().push(call.clone());
            ToolRun::Finished {
                output: "wrote file".into(),
                is_error: false,
            }
        }
    }

    struct ApprovalFactory {
        provider: Arc<ScriptProvider>,
        tools: Arc<WriteToolPort>,
        commands: Arc<ActiveTurnRegistry>,
        human_gates: Arc<PendingHumanGateRegistry>,
    }
    impl EnginePortsFactory for ApprovalFactory {
        fn command_registry(&self) -> Option<&Arc<ActiveTurnRegistry>> {
            Some(&self.commands)
        }
        fn human_gates(&self) -> Option<&Arc<PendingHumanGateRegistry>> {
            Some(&self.human_gates)
        }
        fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
            Ok(EnginePorts {
                provider: self.provider.clone(),
                tools: self.tools.clone(),
                store: Arc::new(MemoryStore::new()),
                redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                ledger: None,
                compaction: None,
                context_budget: None,
                artifact_offloader: None,
                tool_schemas: None,
            })
        }
    }

    let write_call = || ProviderOutcome::Completed {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: "call-write-1".into(),
            name: "write_file".into(),
            arguments: json!({"path": "notes.md", "content": "hello"}).to_string(),
        }],
        finish_reason: "tool_calls".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    };

    // Case A: approved via PendingHumanGateRegistry (triggered by autoApply: false).
    let commands = ActiveTurnRegistry::new();
    let human_gates = PendingHumanGateRegistry::new();
    let published = Published::new();
    let tools = WriteToolPort::new();
    let provider = ScriptProvider::new(vec![write_call(), answer("approved and written")]);
    let factory = Arc::new(ApprovalFactory {
        provider,
        tools: Arc::clone(&tools),
        commands: Arc::clone(&commands),
        human_gates: Arc::clone(&human_gates),
    });
    let host = Arc::new(
        NativeExecutionHost::with_event_sink(
            Arc::new(CoreSessionLauncher::new(factory)),
            published.clone(),
        )
        .with_command_registry(Arc::clone(&commands))
        .with_human_gates(Arc::clone(&human_gates)),
    );

    let mut req = start_request(7, "task-approve", "att-approve");
    req.context = json!({"autoApply": false});
    host.start(req).unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let guidance_id = loop {
        if let Some(gid) = published.events().iter().find_map(|ev| {
            let t = ev["type"].as_str()?;
            if matches!(
                t,
                "approval_required" | "write_approval_request" | "human_guidance_request"
            ) {
                ev.get("guidanceId")
                    .or_else(|| ev.get("guidance_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            }
        }) {
            break gid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "approval gate did not emit request event; seen={:?}",
            published.events()
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let resolved = host
        .submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-approve".into(),
            event: json!({"type": "human-response", "guidanceId": guidance_id, "response": "approve"}),
        })
        .expect("approve pending write gate");
    assert_eq!(resolved["resolved"], true);

    let report = wait(&host, "task-approve");
    assert_eq!(report.terminal, "done");
    assert_eq!(report.content, "approved and written");
    assert_eq!(tools.calls().len(), 1);
    assert_eq!(tools.calls()[0].name, "write_file");

    // Case B: denied via PendingHumanGateRegistry (triggered by requireApprovalTools).
    let commands_b = ActiveTurnRegistry::new();
    let human_gates_b = PendingHumanGateRegistry::new();
    let published_b = Published::new();
    let tools_b = WriteToolPort::new();
    let provider_b = ScriptProvider::new(vec![write_call(), answer("acknowledged denial")]);
    let factory_b = Arc::new(ApprovalFactory {
        provider: provider_b,
        tools: Arc::clone(&tools_b),
        commands: Arc::clone(&commands_b),
        human_gates: Arc::clone(&human_gates_b),
    });
    let host_b = Arc::new(
        NativeExecutionHost::with_event_sink(
            Arc::new(CoreSessionLauncher::new(factory_b)),
            published_b.clone(),
        )
        .with_command_registry(Arc::clone(&commands_b))
        .with_human_gates(Arc::clone(&human_gates_b)),
    );

    let mut req_b = start_request(7, "task-deny", "att-deny");
    req_b.context = json!({"requireApprovalTools": ["write_file"]});
    host_b.start(req_b).unwrap();

    let deadline_b = std::time::Instant::now() + Duration::from_secs(5);
    let gid_b = loop {
        if let Some(gid) = published_b.events().iter().find_map(|ev| {
            let t = ev["type"].as_str()?;
            if matches!(
                t,
                "approval_required" | "write_approval_request" | "human_guidance_request"
            ) {
                ev.get("guidanceId")
                    .or_else(|| ev.get("guidance_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            }
        }) {
            break gid;
        }
        assert!(
            std::time::Instant::now() < deadline_b,
            "deny gate did not emit request"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    host_b
        .submit_event(EventRequest {
            owner_user_id: 7,
            task_id: "task-deny".into(),
            event: json!({"type": "human-response", "guidanceId": gid_b, "response": "deny"}),
        })
        .expect("deny pending write gate");

    let report_b = wait(&host_b, "task-deny");
    assert_eq!(report_b.terminal, "done");
    assert!(
        tools_b.calls().is_empty(),
        "denied write tool must never execute"
    );
}

#[test]
fn core_session_launcher_enforces_tool_schemas_validation_and_coercion() {
    let invalid_call = ProviderOutcome::Completed {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: "call-bad-schema".into(),
            name: "strict_counter".into(),
            arguments: json!({"wrong_field": "oops"}).to_string(),
        }],
        finish_reason: "tool_calls".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    };
    let coerced_call = ProviderOutcome::Completed {
        text: String::new(),
        tool_calls: vec![ToolCall {
            id: "call-good-schema".into(),
            name: "strict_counter".into(),
            arguments: json!({"count": "42"}).to_string(),
        }],
        finish_reason: "tool_calls".into(),
        usage: json!({}),
        reasoning_blocks: Vec::new(),
    };

    let provider = ScriptProvider::new(vec![invalid_call, coerced_call, answer("schema enforced")]);
    let tools = ScriptTools::new();
    let fixture = fixture(Arc::clone(&provider), Arc::clone(&tools));

    let mut req = start_request(7, "task-schema", "att-schema");
    req.context = json!({
        "provider": {
            "tools": [{
                "type": "function",
                "function": {
                    "name": "strict_counter",
                    "description": "Counts items",
                    "parameters": {
                        "type": "object",
                        "required": ["count"],
                        "properties": {
                            "count": {"type": "integer"}
                        },
                        "additionalProperties": false
                    }
                }
            }]
        }
    });
    fixture.host.start(req).unwrap();

    let report = wait(&fixture.host, "task-schema");
    assert_eq!(report.terminal, "done");
    assert_eq!(report.content, "schema enforced");

    let events = fixture.published.events();
    assert!(
        events.iter().any(|ev| ev["type"] == "tool_schema_rejected"),
        "CoreSessionLauncher must wire tool_schemas and emit tool_schema_rejected on bad args; events={events:?}"
    );
    let executed = tools.calls();
    assert_eq!(
        executed.len(),
        1,
        "bad-schema call must be rejected before ToolPort::run"
    );
    assert_eq!(executed[0].id, "call-good-schema");
    let parsed_args: Value = serde_json::from_str(&executed[0].arguments).unwrap();
    assert_eq!(
        parsed_args["count"],
        json!(42),
        "schema coercion must turn string \"42\" into integer 42"
    );
}

#[test]
fn push_hub_event_sink_emits_contracted_swarm_compaction_and_chat_frames() {
    use tofu_contracts::generated_events_v1::ContractedPushFrame;
    use tofu_front_host::push::client::PushClient;
    use tofu_front_host::push::hub::PushHub;
    use tofu_server::execution_host::{
        deliver_summary_delta, deliver_summary_done, deliver_summary_failed, deliver_summary_start,
        deliver_swarm_autocontinue_started, deliver_swarm_complete, deliver_swarm_started,
        PushHubEventSink,
    };

    let hub = Arc::new(PushHub::new());
    let owner7 = Arc::new(PushClient::new("7".into(), "req-7".into(), 256));
    let owner8 = Arc::new(PushClient::new("8".into(), "req-8".into(), 256));
    let sid7 = hub.register(Arc::clone(&owner7), hub.generation()).unwrap();
    let sid8 = hub.register(Arc::clone(&owner8), hub.generation()).unwrap();
    for channel in ["chat", "swarm", "compaction"] {
        hub.subscribe(sid7, channel, "*");
        hub.subscribe(sid8, channel, "*");
    }

    let sink = Arc::new(PushHubEventSink::new(Arc::clone(&hub)));
    let provider = ScriptProvider::new(vec![answer("hello over push")]);
    let tools = ScriptTools::new();
    let store = Arc::new(MemoryStore::new());
    let factory = Arc::new(ScriptFactory {
        provider,
        tools,
        store,
    });
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CoreSessionLauncher::new(factory)),
        Arc::clone(&sink) as Arc<dyn EventSink>,
    ));
    let weak = Arc::downgrade(&host);
    sink.bind_scope_lookup(Arc::new(move |tid| weak.upgrade()?.task_scope(tid)));

    host.start(start_request(7, "task-push-1", "att-push-1"))
        .unwrap();
    let report = wait(&host, "task-push-1");
    assert_eq!(report.terminal, "done");
    // ControlEventSink still counted events alongside PushHubEventSink.
    assert!(report.published_events >= 2);

    // Emit contracted swarm + compaction frames directly & via EventSink.
    deliver_swarm_started(&hub, 7, "conv-push-1", Some("swarm-run-1"));
    deliver_swarm_autocontinue_started(&hub, 7, "conv-push-1", "task-next-2");
    deliver_swarm_complete(
        &hub,
        7,
        "conv-push-1",
        Some("swarm-run-1"),
        Some("completed"),
    );
    deliver_summary_start(&hub, 7, "conv-push-1", Some(json!("arch-1")));
    deliver_summary_delta(&hub, 7, "conv-push-1", Some(json!("arch-1")), "chunk");
    deliver_summary_done(
        &hub,
        7,
        "conv-push-1",
        &json!({
            "archiveId": "arch-1",
            "tokensBefore": 5000,
            "tokensAfter": 1200,
            "tokenCountKind": "estimated",
            "msgsBefore": 12,
            "msgsAfter": 4,
            "reductionPct": 76.0,
            "receipt": {"trigger": "manual", "status": "completed"}
        }),
    );
    deliver_summary_failed(
        &hub,
        7,
        "conv-push-1",
        Some(json!("arch-2")),
        "compaction_summary_failed",
        None,
    );

    // Also route a spawn_agents tool_complete through PushHubEventSink.
    sink.publish(&json!({
        "type": "tool_complete",
        "taskId": "task-push-1",
        "name": "spawn_agents",
        "isError": false,
        "result": json!({"ok": true, "swarm_run_id": "swarm-from-tool"}).to_string()
    }));

    let frames7 = drain_push_frames(&owner7);
    let frames8 = drain_push_frames(&owner8);
    assert!(
        frames8.is_empty(),
        "foreign owner must never receive owner 7 frames: {frames8:?}"
    );
    assert!(
        frames7
            .iter()
            .any(|f| f["channel"] == "chat" && f["type"] == "done"),
        "expected live chat done frame on PushHub: {frames7:?}"
    );

    let mut saw_swarm_started = false;
    let mut saw_swarm_from_tool = false;
    let mut saw_swarm_autocontinue = false;
    let mut saw_swarm_complete = false;
    let mut saw_summary_start = false;
    let mut saw_summary_delta = false;
    let mut saw_summary_done = false;
    let mut saw_summary_failed = false;

    for frame in &frames7 {
        match frame["channel"].as_str() {
            Some("swarm") => {
                let parsed: ContractedPushFrame = serde_json::from_value(frame.clone())
                    .unwrap_or_else(|e| panic!("invalid swarm ContractedPushFrame {frame}: {e}"));
                match parsed {
                    ContractedPushFrame::SwarmStarted(s) => {
                        if s.swarm_id.as_deref() == Some("swarm-from-tool") {
                            saw_swarm_from_tool = true;
                        } else {
                            saw_swarm_started = true;
                        }
                    }
                    ContractedPushFrame::SwarmAutocontinueStarted(a) => {
                        assert_eq!(a.conv_id, "conv-push-1");
                        assert_eq!(a.new_task_id, "task-next-2");
                        saw_swarm_autocontinue = true;
                    }
                    ContractedPushFrame::SwarmComplete(c) => {
                        assert_eq!(c.status.as_deref(), Some("completed"));
                        saw_swarm_complete = true;
                    }
                    other => panic!("unexpected swarm frame variant: {other:?}"),
                }
            }
            Some("compaction") => {
                let parsed: ContractedPushFrame = serde_json::from_value(frame.clone())
                    .unwrap_or_else(|e| {
                        panic!("invalid compaction ContractedPushFrame {frame}: {e}")
                    });
                match parsed {
                    ContractedPushFrame::SummaryStart(_) => saw_summary_start = true,
                    ContractedPushFrame::SummaryDelta(d) => {
                        assert_eq!(d.text, "chunk");
                        saw_summary_delta = true;
                    }
                    ContractedPushFrame::SummaryDone(d) => {
                        assert_eq!(d.tokens_before, Some(5000));
                        assert_eq!(d.tokens_after, Some(1200));
                        saw_summary_done = true;
                    }
                    ContractedPushFrame::SummaryFailed(f) => {
                        assert_eq!(f.reason.as_deref(), Some("compaction_summary_failed"));
                        saw_summary_failed = true;
                    }
                    other => panic!("unexpected compaction frame variant: {other:?}"),
                }
            }
            _ => {}
        }
    }
    assert!(saw_swarm_started, "missing swarm_started");
    assert!(
        saw_swarm_from_tool,
        "missing swarm_started from spawn_agents"
    );
    assert!(saw_swarm_autocontinue, "missing swarm_autocontinue_started");
    assert!(saw_swarm_complete, "missing swarm_complete");
    assert!(saw_summary_start, "missing summary_start");
    assert!(saw_summary_delta, "missing summary_delta");
    assert!(saw_summary_done, "missing summary_done");
    assert!(saw_summary_failed, "missing summary_failed");
}
