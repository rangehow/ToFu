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
            message.role == Role::User && message.content == "please focus on the failing test"
        })
        .expect("steer text in the second provider request");
    assert_eq!(injected.content, "please focus on the failing test");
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
fn the_host_has_no_subprocess_or_python_path() {
    let sources = [
        include_str!("../src/execution_host/mod.rs"),
        include_str!("../src/execution_host/host.rs"),
        include_str!("../src/execution_host/engine.rs"),
        include_str!("../src/execution_host/storage.rs"),
        include_str!("../src/execution_host/ops.rs"),
        include_str!("../src/execution_host/task.rs"),
        include_str!("../src/execution_host/error.rs"),
    ];
    for source in sources {
        assert!(!source.contains("std::process::Command"));
        assert!(!source.contains("Command::new"));
        assert!(!source.contains("python"));
    }
    let pid = std::process::id();
    assert!(pid > 0);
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
