//! Bind the host's per-task control to the `tofu-core-rs` agent loop.
//!
//! [`CoreSessionLauncher`] is the only production driver. It asks an
//! [`EnginePortsFactory`] for the already-composed provider, tool, durable
//! store and redaction ports, wraps the store with the task's live steer lane,
//! and runs one `engine::session` attempt. A scripted test uses the same path;
//! there is no test-only execution branch and no subprocess fallback.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::context::{ArtifactOffloadPort, ContextBudgetConfig};
use tofu_core_rs::engine::ports::{
    ApprovalDecision, ApprovalGatePort, CompactionWorkerPort, ContextLedgerPort, DurableStore,
    EventSink, ProviderPort, StoreError, ToolPort,
};
use tofu_core_rs::engine::redaction::SettlementRedactor;
use tofu_core_rs::engine::resident::ActiveTurnRegistration;
pub use tofu_core_rs::engine::resident::{
    ActiveTurnRegistry, CommandControlClient, ControlEndpoint, PendingHumanGateRegistry,
    EXECUTION_SERVICE_STATE_NAME,
};
use tofu_core_rs::engine::session::{
    run_with_runtime, LedgerBinding, Ports, RuntimeOptions, SessionConfig, SessionOutcome,
};
use tofu_core_rs::engine::settlement::TerminalKind;
use tofu_core_rs::engine::tools::{builtin_tool_schemas, ProductionToolPort, SessionRole};
use tofu_core_rs::engine::types::ToolCall;

use crate::execution_host::error::HostError;
use crate::execution_host::ops::StartRequest;
use crate::execution_host::task::{SessionReport, TaskControl, ToolCallReport};

/// The already-composed engine side effects for one task.
pub struct EnginePorts {
    pub provider: Arc<dyn ProviderPort>,
    pub tools: Arc<dyn ToolPort>,
    pub store: Arc<dyn DurableStore>,
    pub redactor: Arc<dyn SettlementRedactor>,
    /// Unified context-ledger adapter. `None` keeps the legacy in-memory loop
    /// (scripted parities and compositions without a storage authority).
    pub ledger: Option<Arc<dyn ContextLedgerPort>>,
    /// Resident archive worker for the tickets the ledger returns.
    pub compaction: Option<Arc<dyn CompactionWorkerPort>>,
    /// Context admission and price-cliff / coordinator cap budget.
    pub context_budget: Option<ContextBudgetConfig>,
    /// Durable artifact offloader for oversized tool results (`read_artifact`).
    pub artifact_offloader: Option<Arc<dyn ArtifactOffloadPort>>,
    /// Per-tool JSON parameter schemas enforced before tool entry.
    pub tool_schemas: Option<HashMap<String, Value>>,
}

/// Builds the engine ports for one accepted task. Composition owns provider
/// route resolution, tool policy and the durable store; the host never
/// invents a second task/projection/event authority.
pub trait EnginePortsFactory: Send + Sync {
    /// Synchronous admission check before a task thread is created. The
    /// default accepts; a production factory refuses a missing provider route
    /// here so the caller receives a typed 400 instead of an accepted task
    /// that can only fail asynchronously.
    fn validate(&self, _task: &StartRequest) -> Result<(), HostError> {
        Ok(())
    }

    fn ports(&self, task: &StartRequest) -> Result<EnginePorts, HostError>;

    /// Validate and construct ports once (unlocked) before task admission.
    /// Factories that construct provider/store ports as part of validation
    /// override this to avoid duplicate setup.
    fn prepare(&self, task: &StartRequest) -> Result<EnginePorts, HostError> {
        self.validate(task)?;
        self.ports(task)
    }

    /// Invoked strictly AFTER task admission succeeds on the worker thread to
    /// commit any deferred post-admission side effects (such as tool-wire
    /// baseline persistence).
    fn on_task_admitted(&self, _task: &StartRequest) {}

    /// Invoked when a prepared task is rejected before launch OR after a
    /// launched task exits, so per-attempt factory staging state (such as
    /// `pending_lifecycle_tails`) can never leak.
    fn cleanup_attempt_staging(&self, _attempt_id: &str) {}

    /// Registry shared by command tools and the host's owner-scoped control port.
    fn command_registry(&self) -> Option<&Arc<ActiveTurnRegistry>> {
        None
    }

    /// Pending human-gate registry shared by approval gates and human-response handlers.
    fn human_gates(&self) -> Option<&Arc<PendingHumanGateRegistry>> {
        None
    }

    /// Optional KV-prefix-safe 2-layer context enrichment (`My Context` / `AGENTS.md` /
    /// `skills_index` at Layer 1, hybrid memories & `$skill-id` expansion at Layer 4 tail).
    fn enrich_messages(
        &self,
        _task: &StartRequest,
        _messages: &mut Vec<tofu_core_rs::engine::types::Message>,
    ) {
    }

    /// Optional hook invoked after a Turn settles so conversation watch
    /// subscribers wake immediately in standalone `NativeExecutionHost` mode.
    fn on_turn_settled(&self, _task: &StartRequest, _outcome: &SessionOutcome) {}

    /// Optional turn-boundary shadow-git checkpoint hook for workspace-bearing turns.
    fn shadow_checkpoint_hook(
        &self,
        _task: &StartRequest,
    ) -> Option<Arc<tofu_core_rs::engine::tools::checkpoint_git::TurnShadowCheckpointHook>> {
        None
    }

    /// Optional workspace-scoped declarative `.tofu/hooks.json` lifecycle runner.
    fn declarative_hooks(
        &self,
        _task: &StartRequest,
    ) -> Option<Arc<tofu_core_rs::engine::hooks_declarative::DeclarativeHookRunner>> {
        None
    }
}

/// Opaque prepared launch payload built unlocked before admission locks are
/// taken, then handed straight to [`SessionLauncher::launch_prepared`].
pub type PreparedLaunch = Box<dyn Any + Send>;

/// Execute one accepted task and return its settled report.
pub trait SessionLauncher: Send + Sync {
    /// Admission check the host runs before registering a live task.
    fn validate(&self, _task: &StartRequest) -> Result<(), HostError> {
        Ok(())
    }

    /// Perform request validation and expensive port setup **unlocked** before
    /// the host acquires table locks. Defaults to [`Self::validate`] with no
    /// prepared payload.
    fn prepare(&self, task: &StartRequest) -> Result<PreparedLaunch, HostError> {
        self.validate(task)?;
        Ok(Box::new(()))
    }

    fn launch(
        &self,
        task: &StartRequest,
        control: Arc<TaskControl>,
        cancel: CancelToken,
        sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError>;

    /// Execute one accepted task using the payload returned by
    /// [`Self::prepare`]. Defaults to [`Self::launch`].
    fn launch_prepared(
        &self,
        task: &StartRequest,
        _prepared: PreparedLaunch,
        control: Arc<TaskControl>,
        cancel: CancelToken,
        sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        self.launch(task, control, cancel, sink)
    }
}

/// Drives `tofu-core-rs::engine::session` for every accepted task.
pub struct CoreSessionLauncher {
    factory: Arc<dyn EnginePortsFactory>,
}

impl CoreSessionLauncher {
    pub fn new(factory: Arc<dyn EnginePortsFactory>) -> Self {
        Self { factory }
    }

    fn run_with_ports(
        &self,
        task: &StartRequest,
        ports: EnginePorts,
        control: Arc<TaskControl>,
        cancel: CancelToken,
        sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        let _active_turn = self
            .factory
            .command_registry()
            .map(|registry| {
                registry
                    .register(ActiveTurnRegistration {
                        owner_user_id: task.identity.owner_user_id,
                        task_id: task.identity.task_id.clone(),
                        conversation_id: task.identity.conversation_id.clone(),
                        turn_id: task.identity.turn_id.clone(),
                        attempt_id: task.identity.attempt_id.clone(),
                        status: "running".to_owned(),
                        cancel: cancel.clone(),
                        pid: None,
                    })
                    .map_err(|detail| HostError::LaunchFailed {
                        detail: detail.to_owned(),
                    })
            })
            .transpose()?;
        let store = Arc::new(LiveSteerStore::new(
            Arc::clone(&ports.store),
            Arc::clone(&control),
        ));
        let pause_cancel = cancel.clone();
        let pause = move |seconds: f64| {
            if !seconds.is_finite() || seconds <= 0.0 || pause_cancel.is_cancelled() {
                return;
            }
            let Ok(duration) = Duration::try_from_secs_f64(seconds) else {
                return;
            };
            let Some(deadline) = Instant::now().checked_add(duration) else {
                return;
            };
            let signal = Arc::new((Mutex::new(false), Condvar::new()));
            let wake_signal = Arc::clone(&signal);
            let _cancel_guard = pause_cancel.on_cancel(move || {
                let (lock, cv) = &*wake_signal;
                let mut cancelled = lock.lock().unwrap_or_else(|e| e.into_inner());
                *cancelled = true;
                cv.notify_all();
            });
            let (lock, cv) = &*signal;
            let mut cancelled = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*cancelled && !pause_cancel.is_cancelled() {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                let (guard, _) = cv
                    .wait_timeout(cancelled, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                cancelled = guard;
            }
        };
        let config = SessionConfig {
            task_id: task.identity.task_id.clone(),
            attempt_id: task.identity.attempt_id.clone(),
            turn_id: task.identity.turn_id.clone(),
            owner_user_id: task.identity.owner_user_id,
            primary_model: task.model.clone(),
            fallback_model: task.fallback_model.clone(),
            resumed_accepted_model: None,
            auto_turn_retry_max: task.auto_turn_retry_max,
        };
        let resumed = task
            .context
            .get("resumed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ledger = ports.ledger.as_ref().map(|port| LedgerBinding {
            port: port.as_ref(),
            worker: ports.compaction.as_deref(),
            conversation_id: task.identity.conversation_id.clone(),
            frame_id: task
                .context
                .get("frameId")
                .or_else(|| task.context.get("frame_id"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            append_initial: !resumed,
            cold_resume: resumed,
        });
        let require_action_on_open_work = matches!(
            task.context
                .get("sessionRole")
                .or_else(|| task.context.get("session_role"))
                .and_then(Value::as_str),
            Some("global_router_l0" | "project_coordinator_l1" | "attended_project_coordinator")
        );
        let approval_tools = resolve_approval_tools(&task.context);
        let approval_gate = (!approval_tools.is_empty())
            .then(|| self.factory.human_gates())
            .flatten()
            .map(|human_gates| EmbeddedApprovalGate {
                require_tools: approval_tools,
                owner_user_id: task.identity.owner_user_id,
                task_id: task.identity.task_id.clone(),
                registry: self.factory.command_registry().cloned(),
                human_gates: Arc::clone(human_gates),
            });
        let mut merged_schemas: Option<HashMap<String, Value>> = None;
        let tool_schemas = if let Some(schemas) = ports.tool_schemas.as_ref() {
            Some(schemas)
        } else {
            let context_schemas = extract_context_tool_schemas(&task.context);
            if !context_schemas.is_empty() {
                let mut map = builtin_tool_schemas();
                map.extend(context_schemas);
                Some(&*merged_schemas.insert(map))
            } else {
                static BUILTIN_SCHEMAS: OnceLock<HashMap<String, Value>> = OnceLock::new();
                Some(BUILTIN_SCHEMAS.get_or_init(builtin_tool_schemas))
            }
        };
        let shadow_checkpoint = self.factory.shadow_checkpoint_hook(task);
        let declarative_hooks = self.factory.declarative_hooks(task);
        let mut hooks: Vec<Arc<dyn tofu_core_rs::engine::ports::HarnessHook>> = Vec::new();
        if let Some(ref hook) = shadow_checkpoint {
            hooks.push(Arc::clone(hook) as Arc<dyn tofu_core_rs::engine::ports::HarnessHook>);
        }
        if let Some(ref hook) = declarative_hooks {
            hooks.push(Arc::clone(hook) as Arc<dyn tofu_core_rs::engine::ports::HarnessHook>);
        }
        let runtime = RuntimeOptions {
            context_budget: ports.context_budget.clone(),
            scheduled_summary: None,
            artifact_offloader: ports.artifact_offloader.as_deref(),
            enable_tool_input_repair: true,
            tool_schemas,
            enable_streaming_tool_exec: true,
            emit_round_usage: true,
            approval_gate: approval_gate.as_ref().map(|g| g as &dyn ApprovalGatePort),
            ledger,
            require_action_on_open_work,
            omit_trace_history: true,
            hooks,
            conversation_id: task.identity.conversation_id.clone(),
            ..Default::default()
        };
        let mut messages = task.messages.clone();
        self.factory.enrich_messages(task, &mut messages);
        let outcome = run_with_runtime(
            &config,
            messages,
            task.content.clone(),
            &Ports {
                provider: ports.provider.as_ref(),
                tools: ports.tools.as_ref(),
                store: store.as_ref(),
                sink: sink.as_ref(),
                redactor: ports.redactor.as_ref(),
                pause: &pause,
            },
            &runtime,
            &cancel,
        );
        if let Some(ref hook) = shadow_checkpoint {
            let summary = (!outcome.content.trim().is_empty()).then_some(outcome.content.as_str());
            let _ = hook.finalize_turn(summary);
        }
        self.factory.on_turn_settled(task, &outcome);
        Ok(report_from_outcome(task, &outcome, control.event_count()))
    }
}

struct PreparedCoreLaunch {
    ports: Option<EnginePorts>,
    factory: Arc<dyn EnginePortsFactory>,
    attempt_id: String,
    committed: bool,
}

impl Drop for PreparedCoreLaunch {
    fn drop(&mut self) {
        if !self.committed {
            self.factory.cleanup_attempt_staging(&self.attempt_id);
        }
    }
}

struct AttemptStagingCleanupGuard {
    factory: Arc<dyn EnginePortsFactory>,
    attempt_id: String,
}

impl Drop for AttemptStagingCleanupGuard {
    fn drop(&mut self) {
        self.factory.cleanup_attempt_staging(&self.attempt_id);
    }
}

impl SessionLauncher for CoreSessionLauncher {
    fn validate(&self, task: &StartRequest) -> Result<(), HostError> {
        self.factory.validate(task)
    }

    fn prepare(&self, task: &StartRequest) -> Result<PreparedLaunch, HostError> {
        let ports = self.factory.prepare(task)?;
        Ok(Box::new(PreparedCoreLaunch {
            ports: Some(ports),
            factory: Arc::clone(&self.factory),
            attempt_id: task.identity.attempt_id.clone(),
            committed: false,
        }))
    }

    fn launch(
        &self,
        task: &StartRequest,
        control: Arc<TaskControl>,
        cancel: CancelToken,
        sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        let _staging_guard = AttemptStagingCleanupGuard {
            factory: Arc::clone(&self.factory),
            attempt_id: task.identity.attempt_id.clone(),
        };
        let ports = self.factory.ports(task)?;
        self.factory.on_task_admitted(task);
        self.run_with_ports(task, ports, control, cancel, sink)
    }

    fn launch_prepared(
        &self,
        task: &StartRequest,
        prepared: PreparedLaunch,
        control: Arc<TaskControl>,
        cancel: CancelToken,
        sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        let _staging_guard = AttemptStagingCleanupGuard {
            factory: Arc::clone(&self.factory),
            attempt_id: task.identity.attempt_id.clone(),
        };
        let ports = match prepared.downcast::<PreparedCoreLaunch>() {
            Ok(mut staged) => {
                staged.committed = true;
                match staged.ports.take() {
                    Some(ports) => ports,
                    None => self.factory.ports(task)?,
                }
            }
            Err(other) => match other.downcast::<EnginePorts>() {
                Ok(ports) => *ports,
                Err(_) => self.factory.ports(task)?,
            },
        };
        self.factory.on_task_admitted(task);
        self.run_with_ports(task, ports, control, cancel, sink)
    }
}

fn report_from_outcome(
    task: &StartRequest,
    outcome: &SessionOutcome,
    published_events: usize,
) -> SessionReport {
    let terminal = match outcome.kind {
        TerminalKind::Done => "done",
        TerminalKind::Error => "error",
        TerminalKind::Aborted => "aborted",
    };
    let error_detail = outcome
        .settlement_error
        .as_ref()
        .map(|error| error.message.clone())
        .or_else(|| {
            outcome.pending_terminal.as_ref().and_then(|candidate| {
                candidate
                    .event
                    .get("error")
                    .and_then(|error| {
                        error
                            .get("message")
                            .or_else(|| error.get("detail"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned)
            })
        });
    SessionReport {
        task_id: task.identity.task_id.clone(),
        attempt_id: task.identity.attempt_id.clone(),
        terminal,
        terminal_committed: outcome.terminal_committed,
        finish_reason: outcome.finish_reason.clone(),
        content: outcome.content.clone(),
        error_kind: outcome.error_kind.clone(),
        error_detail,
        requests: outcome.request_count,
        tools: outcome
            .tools
            .iter()
            .map(|record| ToolCallReport {
                round: record.round,
                call_id: record.call.id.clone(),
                name: record.call.name.clone(),
                effect_state: record
                    .effect
                    .as_ref()
                    .map(|effect| effect.state.as_str().to_owned()),
                is_error: record.is_error,
                result_chars: record.result.chars().count(),
                result_preview: record.result.chars().take(300).collect(),
            })
            .collect(),
        published_events,
    }
}

/// Tracks which steer `blockId`s originated from durable storage versus the
/// live-only host lane so dual-written steers (present in both `inner` and
/// `control`) are always confirmed/requeued on BOTH lanes, while live-only
/// steers never hit `inner` (where `StorageV2DurableStore::requeue_steers`
/// requires a committed durable source record).
#[derive(Default)]
struct SteerProvenance {
    stored: HashSet<String>,
    live_only: HashSet<String>,
}

/// Merge this process's live steer lane over the task's durable store. Storage
/// records stay owned by the durable store; live records stay owned by the
/// host. When a steer is dual-written into both lanes with the same `blockId`,
/// confirmation and requeue are forwarded to both lanes so neither drops or
/// stalls the steer.
struct LiveSteerStore {
    inner: Arc<dyn DurableStore>,
    control: Arc<TaskControl>,
    provenance: Mutex<SteerProvenance>,
}

impl LiveSteerStore {
    fn new(inner: Arc<dyn DurableStore>, control: Arc<TaskControl>) -> Self {
        Self {
            inner,
            control,
            provenance: Mutex::new(SteerProvenance::default()),
        }
    }

    /// Partition `steers` into the `blockId`s owned by `self.control` and the
    /// steer records that must also be forwarded to `self.inner`. Dual-written
    /// steers appear in BOTH outputs; steers observed exclusively from the live
    /// lane are routed to `self.control` only.
    fn route_targets(&self, steers: &[Value]) -> (Vec<String>, Vec<Value>) {
        let live: HashSet<String> = self.control.live_block_ids().into_iter().collect();
        let provenance = self.provenance.lock().unwrap_or_else(|e| e.into_inner());
        let mut live_ids = Vec::new();
        let mut stored_items = Vec::new();
        for steer in steers {
            match steer.get("blockId").and_then(Value::as_str) {
                Some(block) => {
                    let is_live = live.contains(block);
                    if is_live {
                        live_ids.push(block.to_owned());
                    }
                    if !provenance.live_only.contains(block) {
                        stored_items.push(steer.clone());
                    }
                }
                None => stored_items.push(steer.clone()),
            }
        }
        (live_ids, stored_items)
    }
}

impl DurableStore for LiveSteerStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_intent(intent)
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_settlement(settlement)
    }

    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
        self.inner.save_checkpoint(checkpoint)
    }

    fn save_compaction_archive(&self, archive: &Value) -> Result<(), StoreError> {
        self.inner.save_compaction_archive(archive)
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.inner.record_events(events)
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        self.inner.settle_terminal(terminal, projection)
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        let mut records = self.inner.take_steers()?;
        let mut seen: HashSet<String> = records
            .iter()
            .filter_map(|record| {
                record
                    .get("blockId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect();
        let mut provenance = self.provenance.lock().unwrap_or_else(|e| e.into_inner());
        for block in &seen {
            provenance.live_only.remove(block);
            provenance.stored.insert(block.clone());
        }
        for record in self.control.live_records() {
            if let Some(block) = record.get("blockId").and_then(Value::as_str) {
                if seen.insert(block.to_owned()) {
                    if !provenance.stored.contains(block) {
                        provenance.live_only.insert(block.to_owned());
                    }
                    records.push(record);
                }
            }
        }
        Ok(records)
    }

    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let (live_ids, stored) = self.route_targets(steers);
        if !stored.is_empty() {
            self.inner.confirm_steers(&stored)?;
        }
        if !live_ids.is_empty() {
            self.control.confirm_steers(&live_ids);
        }
        let mut provenance = self.provenance.lock().unwrap_or_else(|e| e.into_inner());
        for steer in steers {
            if let Some(block) = steer.get("blockId").and_then(Value::as_str) {
                provenance.stored.remove(block);
                provenance.live_only.remove(block);
            }
        }
        Ok(())
    }

    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let (live_ids, stored) = self.route_targets(steers);
        if !live_ids.is_empty() {
            self.control.requeue_steers(&live_ids);
        }
        if stored.is_empty() {
            return Ok(());
        }
        self.inner.requeue_steers(&stored)
    }
}

/// Publish one event to every composed sink in order.
pub struct TeeSink {
    sinks: Vec<Arc<dyn EventSink>>,
}

impl TeeSink {
    pub fn new(sinks: Vec<Arc<dyn EventSink>>) -> Self {
        Self { sinks }
    }
}

impl EventSink for TeeSink {
    fn publish(&self, event: &Value) {
        for sink in &self.sinks {
            sink.publish(event);
        }
    }
}

/// A sink that drops events. Useful when the terminal report is the only
/// observer.
pub struct NullEventSink;

impl EventSink for NullEventSink {
    fn publish(&self, _event: &Value) {}
}

/// Mirror every published event into the task's bounded status log.
pub struct ControlEventSink {
    control: Arc<TaskControl>,
}

impl ControlEventSink {
    pub fn new(control: Arc<TaskControl>) -> Self {
        Self { control }
    }
}

impl EventSink for ControlEventSink {
    fn publish(&self, event: &Value) {
        self.control.record_event(event);
    }
}

/// Stamp contracted `taskId`, `conversationId`, and `attemptId` envelope fields
/// onto task events that omit them (such as terminal `done`/`error`/`aborted`
/// frames) before forwarding to the host's composed [`EventSink`].
pub(crate) struct TaskEnvelopeEventSink {
    inner: Arc<dyn EventSink>,
    task_id: String,
    conversation_id: String,
    attempt_id: String,
}

impl TaskEnvelopeEventSink {
    pub(crate) fn new(
        inner: Arc<dyn EventSink>,
        task_id: String,
        conversation_id: String,
        attempt_id: String,
    ) -> Self {
        Self {
            inner,
            task_id,
            conversation_id,
            attempt_id,
        }
    }
}

impl EventSink for TaskEnvelopeEventSink {
    fn publish(&self, event: &Value) {
        let Some(obj) = event.as_object() else {
            self.inner.publish(event);
            return;
        };
        let needs_task = !obj.contains_key("taskId") && !obj.contains_key("task_id");
        let needs_conv = !obj.contains_key("conversationId") && !obj.contains_key("convId");
        let needs_attempt = !obj.contains_key("attemptId") && !obj.contains_key("attempt_id");
        if !needs_task && !needs_conv && !needs_attempt {
            self.inner.publish(event);
            return;
        }
        let mut stamped = obj.clone();
        if needs_task && !self.task_id.is_empty() {
            stamped.insert("taskId".to_owned(), Value::String(self.task_id.clone()));
        }
        if needs_conv && !self.conversation_id.is_empty() {
            stamped.insert(
                "conversationId".to_owned(),
                Value::String(self.conversation_id.clone()),
            );
        }
        if needs_attempt && !self.attempt_id.is_empty() {
            stamped.insert(
                "attemptId".to_owned(),
                Value::String(self.attempt_id.clone()),
            );
        }
        self.inner.publish(&Value::Object(stamped));
    }
}

/// Interactive human-approval gate backed by [`PendingHumanGateRegistry`]
/// and optional [`ActiveTurnRegistry`], matching `ResidentApprovalGate`
/// semantics in `tofu-engine serve`.
pub struct EmbeddedApprovalGate {
    pub require_tools: HashSet<String>,
    pub owner_user_id: u64,
    pub task_id: String,
    pub registry: Option<Arc<ActiveTurnRegistry>>,
    pub human_gates: Arc<PendingHumanGateRegistry>,
}

impl ApprovalGatePort for EmbeddedApprovalGate {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        self.require_tools.contains("*") || self.require_tools.contains(&call.name)
    }

    fn await_approval(
        &self,
        guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        let Some(waiter) = self
            .human_gates
            .open_gate(self.owner_user_id, guidance_id, cancel)
        else {
            return ApprovalDecision::Denied("human guidance ID is already pending".into());
        };
        if let Some(registry) = &self.registry {
            registry.set_status(&self.task_id, "waiting_human");
        }
        let answer = loop {
            if cancel.is_cancelled() {
                break None;
            }
            if let Some(direct) = self.registry.as_ref().and_then(|registry| {
                registry
                    .drain_guidance_answers(&self.task_id)
                    .into_iter()
                    .next()
            }) {
                break Some(direct);
            }
            if let Some(ans) = waiter.wait_timeout(Duration::from_millis(50)) {
                break Some(ans);
            }
        };
        if let Some(registry) = &self.registry {
            registry.set_status(&self.task_id, "running");
        }
        match answer {
            None => ApprovalDecision::Cancelled,
            Some(resp) => {
                let norm = resp.trim().to_ascii_lowercase();
                if matches!(
                    norm.as_str(),
                    "approve" | "approved" | "yes" | "y" | "allow" | "ok" | "true"
                ) {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Denied(format!(
                        "human denied approval for tool {:?}: {}",
                        call.name,
                        resp.trim()
                    ))
                }
            }
        }
    }
}

/// Resolve the set of tool names requiring interactive approval for an
/// embedded session, matching `tofu-engine serve` (`execute_job.rs`).
pub(crate) fn resolve_approval_tools(context: &Value) -> HashSet<String> {
    let mut approval_tools: HashSet<String> = context
        .get("requireApprovalTools")
        .or_else(|| context.get("require_approval_tools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let role = SessionRole::resolve(
        context
            .get("sessionRole")
            .or_else(|| context.get("session_role"))
            .and_then(Value::as_str),
        context
            .get("dagNodeId")
            .or_else(|| context.get("dag_node_id"))
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty()),
    );
    let auto_apply_disabled = context.get("autoApply") == Some(&Value::Bool(false))
        || context.get("auto_apply") == Some(&Value::Bool(false));
    if role == SessionRole::Unspecified
        && ProductionToolPort::permits_conversation_input(context.as_object())
        && auto_apply_disabled
    {
        for tool in [
            "write_file",
            "edit_file",
            "multi_edit",
            "delete_file",
            "move_file",
            "apply_patch",
            "run_command",
        ] {
            approval_tools.insert(tool.to_owned());
        }
    }
    approval_tools
}

/// Extract per-tool parameter JSON schemas declared under `context.provider.tools`
/// or `context.tools`.
pub(crate) fn extract_context_tool_schemas(context: &Value) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    for arr in [
        context.get("tools").and_then(Value::as_array),
        context
            .get("provider")
            .and_then(|p| p.get("tools"))
            .and_then(Value::as_array),
    ]
    .into_iter()
    .flatten()
    {
        for spec in arr {
            let function = spec.get("function").unwrap_or(spec);
            let Some(name) = function
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            let Some(params) = function.get("parameters").filter(|p| p.is_object()) else {
                continue;
            };
            out.insert(name.to_owned(), params.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_host::ops::TaskIdentity;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, Mutex};
    use tofu_core_rs::engine::cost::TurnUsageTotals;
    use tofu_core_rs::engine::memory_store::MemoryStore;
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::redaction::ExactValueRedactor;
    use tofu_core_rs::engine::session::ToolRecord;
    use tofu_core_rs::engine::settlement::TerminalCandidate;
    use tofu_core_rs::engine::tool_effect::{
        EffectScope, EffectState, ExecutionEffect, RecoveryPolicy,
    };
    use tofu_core_rs::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolRun};

    fn sample_request() -> StartRequest {
        StartRequest {
            identity: TaskIdentity {
                owner_user_id: 7,
                task_id: "task-engine-1".into(),
                conversation_id: "conv-engine-1".into(),
                turn_id: "turn-1".into(),
                attempt_id: "attempt-1".into(),
            },
            model: "test-model".into(),
            fallback_model: None,
            auto_turn_retry_max: 0,
            messages: vec![Message::text(Role::User, "hello")],
            content: String::new(),
            base_revision: 0,
            context: json!({}),
        }
    }

    fn base_outcome(kind: TerminalKind) -> SessionOutcome {
        SessionOutcome {
            kind,
            terminal_committed: true,
            settlement_error: None,
            pending_terminal: None,
            pending_steer_acks: Vec::new(),
            pending_steer_requeues: Vec::new(),
            pending_background_acks: Vec::new(),
            control_errors: Vec::new(),
            finish_reason: Some("stop".into()),
            content: "ok".into(),
            end_turn_reason: None,
            silent: false,
            error_kind: None,
            error_detail: None,
            request_count: 1,
            requests: Vec::new(),
            tools: Vec::new(),
            fallbacks: Vec::new(),
            billing_labels: Vec::new(),
            usage_rounds: Vec::new(),
            usage_totals: TurnUsageTotals::default(),
            messages: Vec::new(),
            events: Vec::new(),
        }
    }

    #[test]
    fn report_from_outcome_maps_terminals_error_sources_and_tool_previews() {
        let req = sample_request();
        let long_result = "x".repeat(450);
        let mut done = base_outcome(TerminalKind::Done);
        done.tools.push(ToolRecord {
            round: 2,
            call: ToolCall {
                id: "call-1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            effect: Some(ExecutionEffect {
                operation_id: "op-1".into(),
                state: EffectState::Returned,
                recovery: RecoveryPolicy::ReadOnly,
                scope: EffectScope::Attempt,
                reconciliation: None,
                inspection: None,
            }),
            is_error: false,
            result: long_result,
        });
        let rep = report_from_outcome(&req, &done, 9);
        assert_eq!(rep.terminal, "done");
        assert!(rep.terminal_committed);
        assert_eq!(rep.published_events, 9);
        assert_eq!(rep.tools.len(), 1);
        assert_eq!(rep.tools[0].result_chars, 450);
        assert_eq!(rep.tools[0].result_preview.chars().count(), 300);
        assert_eq!(rep.tools[0].effect_state.as_deref(), Some("returned"));

        // settlement_error wins over pending_terminal detail.
        let mut settled_err = base_outcome(TerminalKind::Error);
        settled_err.terminal_committed = false;
        settled_err.settlement_error = Some(StoreError {
            code: "storage_down".into(),
            message: "authority offline".into(),
            transient: false,
            not_dispatched: false,
        });
        settled_err.pending_terminal = Some(TerminalCandidate {
            kind: TerminalKind::Error,
            event: json!({"error": {"message": "ignored fallback"}}),
            projection: json!({}),
        });
        let rep_err = report_from_outcome(&req, &settled_err, 3);
        assert_eq!(rep_err.terminal, "error");
        assert_eq!(rep_err.error_detail.as_deref(), Some("authority offline"));

        // Without settlement_error, pending_terminal error.detail is extracted.
        let mut fallback_err = base_outcome(TerminalKind::Error);
        fallback_err.pending_terminal = Some(TerminalCandidate {
            kind: TerminalKind::Error,
            event: json!({"error": {"detail": "provider timed out"}}),
            projection: json!({}),
        });
        assert_eq!(
            report_from_outcome(&req, &fallback_err, 1)
                .error_detail
                .as_deref(),
            Some("provider timed out")
        );

        let aborted = base_outcome(TerminalKind::Aborted);
        assert_eq!(report_from_outcome(&req, &aborted, 0).terminal, "aborted");
    }

    #[test]
    fn live_steer_store_merges_dedups_and_routes_live_vs_stored_steers() {
        let store = Arc::new(MemoryStore::new());
        let stored_only = json!({"blockId": "stored-1", "deliveryState": "pending", "text": "s1"});
        let shared = json!({"blockId": "shared-1", "deliveryState": "pending", "text": "sh"});
        let live_only = json!({"blockId": "live-1", "deliveryState": "pending", "text": "l1"});
        let live_requeue = json!({"blockId": "live-2", "deliveryState": "pending", "text": "l2"});
        store.push_steer(stored_only.clone());
        store.push_steer(shared.clone());

        let control = TaskControl::new(sample_request().identity);
        assert!(control.enqueue_steer(shared.clone()));
        assert!(control.enqueue_steer(live_only.clone()));
        assert!(control.enqueue_steer(live_requeue.clone()));

        let adapter = LiveSteerStore::new(
            Arc::clone(&store) as Arc<dyn DurableStore>,
            Arc::clone(&control),
        );

        // Passthrough durable commits reach the backing MemoryStore.
        adapter
            .commit_tool_intent(&json!({"type": "tool_effect", "id": "i1"}))
            .expect("intent");
        adapter
            .commit_tool_settlement(&json!({"type": "tool_effect", "id": "s1"}))
            .expect("settlement");
        adapter
            .save_checkpoint(&json!({"round": 1}))
            .expect("checkpoint");
        adapter
            .save_compaction_archive(&json!({"archive_id": "a1"}))
            .expect("archive");
        adapter
            .record_events(&[json!({"type": "delta"})])
            .expect("events");
        adapter
            .settle_terminal(&json!({"type": "done"}), &json!({"content": "fin"}))
            .expect("terminal");
        assert_eq!(store.intents().len(), 1);
        assert_eq!(store.settlements().len(), 1);
        // MemoryStore's default save_compaction_archive forwards to save_checkpoint.
        assert_eq!(store.checkpoints().len(), 2);
        assert!(store.terminal().is_some());

        // take_steers merges stored + live and deduplicates shared-1.
        let taken = adapter.take_steers().expect("take steers");
        let taken_ids: Vec<&str> = taken.iter().filter_map(|v| v["blockId"].as_str()).collect();
        assert_eq!(taken_ids, vec!["stored-1", "shared-1", "live-1", "live-2"]);

        // confirm_steers routes live-1 to TaskControl only and stored-1 to MemoryStore.
        adapter
            .confirm_steers(&[live_only.clone(), stored_only.clone()])
            .expect("confirm mixed");
        assert!(!control.live_block_ids().contains(&"live-1".to_owned()));
        assert_eq!(store.snapshot()["confirmedSteers"], json!([stored_only]));

        // Dual-written shared-1 confirm reaches BOTH TaskControl AND inner store.
        adapter
            .confirm_steers(std::slice::from_ref(&shared))
            .expect("confirm dual-written");
        assert!(!control.live_block_ids().contains(&"shared-1".to_owned()));
        assert_eq!(
            store.snapshot()["confirmedSteers"],
            json!([stored_only, shared])
        );

        // requeue_steers returns live-2 back to TaskControl's live pending queue
        // (without touching inner store) and routes stored-1 to inner store.
        adapter
            .requeue_steers(&[live_requeue.clone(), stored_only.clone()])
            .expect("requeue mixed");
        assert!(control.live_block_ids().contains(&"live-2".to_owned()));
        assert_eq!(control.queued_steers(), 1);
        assert_eq!(store.snapshot()["requeuedSteers"], json!([stored_only]));

        // Live-only requeued steer is yielded again on the next take_steers().
        let retaken = adapter.take_steers().expect("retake requeued live steer");
        assert!(retaken.iter().any(|v| v["blockId"] == "live-2"));
    }

    #[test]
    fn live_steer_store_dual_written_requeue_and_confirm_reach_both_lanes() {
        let store = Arc::new(MemoryStore::new());
        let dual = json!({"blockId": "dual-1", "deliveryState": "pending", "text": "steer both"});
        store.push_steer(dual.clone());

        let control = TaskControl::new(sample_request().identity);
        assert!(control.enqueue_steer(dual.clone()));

        let adapter = LiveSteerStore::new(
            Arc::clone(&store) as Arc<dyn DurableStore>,
            Arc::clone(&control),
        );

        let taken = adapter.take_steers().expect("take dual steer");
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0]["blockId"], "dual-1");

        // Requeuing a dual-written steer must requeue in BOTH control and inner store.
        adapter
            .requeue_steers(std::slice::from_ref(&dual))
            .expect("requeue dual steer");
        assert_eq!(control.queued_steers(), 1);
        assert!(control.live_block_ids().contains(&"dual-1".to_owned()));
        assert_eq!(store.snapshot()["requeuedSteers"], json!([dual]));

        // Next round sees it once again, and confirming reaches BOTH lanes.
        let taken_again = adapter.take_steers().expect("retake dual steer");
        assert_eq!(taken_again.len(), 1);
        assert_eq!(taken_again[0]["blockId"], "dual-1");

        adapter
            .confirm_steers(std::slice::from_ref(&dual))
            .expect("confirm dual steer");
        assert!(!control.live_block_ids().contains(&"dual-1".to_owned()));
        assert_eq!(store.snapshot()["confirmedSteers"], json!([dual]));
    }

    #[test]
    fn event_sinks_stamp_envelopes_preserve_existing_fields_and_fan_out_in_order() {
        struct RecordingSink(Mutex<Vec<Value>>);
        impl EventSink for RecordingSink {
            fn publish(&self, event: &Value) {
                self.0.lock().unwrap().push(event.clone());
            }
        }

        let first = Arc::new(RecordingSink(Mutex::new(Vec::new())));
        let second = Arc::new(RecordingSink(Mutex::new(Vec::new())));
        let control = TaskControl::new(sample_request().identity);

        let envelope = Arc::new(TaskEnvelopeEventSink::new(
            Arc::clone(&first) as Arc<dyn EventSink>,
            "t-1".into(),
            "c-1".into(),
            "a-1".into(),
        ));
        let tee = TeeSink::new(vec![
            envelope,
            Arc::new(ControlEventSink::new(Arc::clone(&control))),
            Arc::clone(&second) as Arc<dyn EventSink>,
            Arc::new(NullEventSink),
        ]);

        // Non-object event passes through untouched.
        tee.publish(&json!("raw-frame"));
        // Missing envelope fields are stamped.
        tee.publish(&json!({"type": "done"}));
        // Existing snake_case / convId aliases are preserved without overwriting.
        tee.publish(&json!({
            "type": "delta",
            "task_id": "keep-t",
            "convId": "keep-c",
            "attempt_id": "keep-a",
        }));

        let first_events = first.0.lock().unwrap().clone();
        assert_eq!(first_events.len(), 3);
        assert_eq!(first_events[0], json!("raw-frame"));
        assert_eq!(
            first_events[1],
            json!({"type": "done", "taskId": "t-1", "conversationId": "c-1", "attemptId": "a-1"})
        );
        assert_eq!(first_events[2]["task_id"], "keep-t");
        assert!(first_events[2].get("taskId").is_none());
        assert_eq!(first_events[2]["convId"], "keep-c");
        assert!(first_events[2].get("conversationId").is_none());
        assert_eq!(first_events[2]["attempt_id"], "keep-a");
        assert_eq!(control.event_count(), 3);
        assert_eq!(second.0.lock().unwrap().len(), 3);
    }

    #[test]
    fn embedded_approval_gate_handles_approve_deny_duplicate_cancel_and_direct_guidance() {
        let registry = ActiveTurnRegistry::new();
        let human_gates = PendingHumanGateRegistry::new();
        let call = ToolCall {
            id: "call-write".into(),
            name: "write_file".into(),
            arguments: "{}".into(),
        };
        let read_call = ToolCall {
            id: "call-read".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };

        let gate = EmbeddedApprovalGate {
            require_tools: HashSet::from(["write_file".to_owned()]),
            owner_user_id: 7,
            task_id: "task-gate".into(),
            registry: Some(Arc::clone(&registry)),
            human_gates: Arc::clone(&human_gates),
        };
        assert!(gate.requires_approval(&call));
        assert!(!gate.requires_approval(&read_call));

        let wildcard_gate = EmbeddedApprovalGate {
            require_tools: HashSet::from(["*".to_owned()]),
            owner_user_id: 7,
            task_id: "task-gate".into(),
            registry: None,
            human_gates: Arc::clone(&human_gates),
        };
        assert!(wildcard_gate.requires_approval(&read_call));

        let cancel = CancelToken::new();
        let _reg = registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "task-gate".into(),
                conversation_id: "conv-gate".into(),
                turn_id: "turn-1".into(),
                attempt_id: "attempt-1".into(),
                status: "running".into(),
                cancel: cancel.clone(),
                pid: None,
            })
            .expect("register active turn");

        // Duplicate pending guidance ID is refused immediately.
        let held = human_gates
            .open_gate(7, "dup-id", &cancel)
            .expect("first open succeeds");
        assert_eq!(
            gate.await_approval("dup-id", &call, &cancel),
            ApprovalDecision::Denied("human guidance ID is already pending".into())
        );
        drop(held);

        // Approve path restores status from waiting_human -> running.
        let g_approve = Arc::new(gate);
        let worker_gate = Arc::clone(&g_approve);
        let worker_call = call.clone();
        let worker_cancel = cancel.clone();
        let approve_handle = std::thread::spawn(move || {
            worker_gate.await_approval("gate-approve", &worker_call, &worker_cancel)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while human_gates
            .resolve_owned(7, "gate-approve", "Yes")
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "gate-approve not opened"
            );
            std::thread::yield_now();
        }
        assert_eq!(approve_handle.join().unwrap(), ApprovalDecision::Approved);

        // Deny path includes tool name and human reason.
        let worker_gate = Arc::clone(&g_approve);
        let worker_call = call.clone();
        let worker_cancel = cancel.clone();
        let deny_handle = std::thread::spawn(move || {
            worker_gate.await_approval("gate-deny", &worker_call, &worker_cancel)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while human_gates
            .resolve_owned(7, "gate-deny", "do not overwrite")
            .is_none()
        {
            assert!(std::time::Instant::now() < deadline, "gate-deny not opened");
            std::thread::yield_now();
        }
        assert_eq!(
            deny_handle.join().unwrap(),
            ApprovalDecision::Denied(
                "human denied approval for tool \"write_file\": do not overwrite".into()
            )
        );

        // Direct guidance answer delivered via ActiveTurnRegistry resolves gate.
        assert_eq!(
            registry.resolve_guidance_owned(7, "task-gate", "approved"),
            Some(json!({"resolved": true}))
        );
        assert_eq!(
            g_approve.await_approval("gate-direct", &call, &cancel),
            ApprovalDecision::Approved
        );

        // Cancel path returns ApprovalDecision::Cancelled.
        let cancel_tok = CancelToken::new();
        cancel_tok.cancel("user_abort");
        assert_eq!(
            g_approve.await_approval("gate-cancelled", &call, &cancel_tok),
            ApprovalDecision::Cancelled
        );
    }

    #[test]
    fn resolve_approval_tools_and_extract_context_tool_schemas_enforce_role_and_shape() {
        let explicit = resolve_approval_tools(&json!({
            "requireApprovalTools": [" custom_tool ", "", "run_command"]
        }));
        assert_eq!(
            explicit,
            HashSet::from(["custom_tool".to_owned(), "run_command".to_owned()])
        );

        // autoApply: false with unspecified role adds all 7 mutating tools.
        let manual = resolve_approval_tools(&json!({"autoApply": false}));
        for tool in [
            "write_file",
            "edit_file",
            "multi_edit",
            "delete_file",
            "move_file",
            "apply_patch",
            "run_command",
        ] {
            assert!(manual.contains(tool), "missing mutating tool {tool}");
        }

        // Named coordinator role or dagNodeId suppresses the autoApply fallback.
        assert!(resolve_approval_tools(&json!({
            "auto_apply": false,
            "sessionRole": "project_coordinator_l1"
        }))
        .is_empty());
        assert!(resolve_approval_tools(&json!({
            "autoApply": false,
            "dagNodeId": "node-1"
        }))
        .is_empty());

        let schemas = extract_context_tool_schemas(&json!({
            "tools": [
                {"name": "flat_tool", "parameters": {"type": "object", "properties": {}}},
                {"name": "   ", "parameters": {"type": "object"}},
                {"name": "bad_params", "parameters": "not-an-object"}
            ],
            "provider": {
                "tools": [
                    {"type": "function", "function": {"name": "wrapped_tool", "parameters": {"type": "object"}}}
                ]
            }
        }));
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas["flat_tool"]["type"], "object");
        assert_eq!(schemas["wrapped_tool"]["type"], "object");
    }

    #[test]
    fn core_session_launcher_validates_prepares_once_and_handles_mismatched_prepared_payload() {
        struct StubProvider;
        impl ProviderPort for StubProvider {
            fn stream(
                &self,
                _request: &ProviderRequest,
                _on_item: &mut dyn FnMut(tofu_core_rs::engine::ports::StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                ProviderOutcome::Completed {
                    text: "prepared answer".into(),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
        struct StubTools;
        impl ToolPort for StubTools {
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
        struct CountingFactory {
            reject: bool,
            ports_calls: AtomicUsize,
            registry: Arc<ActiveTurnRegistry>,
            barrier: Option<Arc<Barrier>>,
        }
        impl EnginePortsFactory for CountingFactory {
            fn validate(&self, _task: &StartRequest) -> Result<(), HostError> {
                if self.reject {
                    return Err(HostError::ProviderNotConfigured);
                }
                Ok(())
            }
            fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
                self.ports_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(barrier) = &self.barrier {
                    barrier.wait();
                }
                Ok(EnginePorts {
                    provider: Arc::new(StubProvider),
                    tools: Arc::new(StubTools),
                    store: Arc::new(MemoryStore::new()),
                    redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                    ledger: None,
                    compaction: None,
                    context_budget: None,
                    artifact_offloader: None,
                    tool_schemas: None,
                })
            }
            fn command_registry(&self) -> Option<&Arc<ActiveTurnRegistry>> {
                Some(&self.registry)
            }
        }

        // Validation refusal surfaces before ports construction.
        let rejecting = Arc::new(CountingFactory {
            reject: true,
            ports_calls: AtomicUsize::new(0),
            registry: ActiveTurnRegistry::new(),
            barrier: None,
        });
        let launcher =
            CoreSessionLauncher::new(Arc::clone(&rejecting) as Arc<dyn EnginePortsFactory>);
        assert_eq!(
            launcher.validate(&sample_request()),
            Err(HostError::ProviderNotConfigured)
        );
        assert_eq!(
            launcher.prepare(&sample_request()).err(),
            Some(HostError::ProviderNotConfigured)
        );
        assert_eq!(rejecting.ports_calls.load(Ordering::SeqCst), 0);

        // prepare() + launch_prepared() invokes ports() exactly once.
        let factory = Arc::new(CountingFactory {
            reject: false,
            ports_calls: AtomicUsize::new(0),
            registry: ActiveTurnRegistry::new(),
            barrier: None,
        });
        let launcher =
            CoreSessionLauncher::new(Arc::clone(&factory) as Arc<dyn EnginePortsFactory>);
        let req = sample_request();
        let prepared = launcher.prepare(&req).expect("prepare succeeds");
        assert_eq!(factory.ports_calls.load(Ordering::SeqCst), 1);
        let control = TaskControl::new(req.identity.clone());
        let report = launcher
            .launch_prepared(
                &req,
                prepared,
                control,
                CancelToken::new(),
                Arc::new(NullEventSink),
            )
            .expect("launch_prepared succeeds");
        assert_eq!(factory.ports_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.terminal, "done");
        assert_eq!(report.content, "prepared answer");

        // Mismatched PreparedLaunch payload falls back cleanly to factory.ports().
        let control = TaskControl::new(req.identity.clone());
        let fallback_report = launcher
            .launch_prepared(
                &req,
                Box::new(42_usize),
                control,
                CancelToken::new(),
                Arc::new(NullEventSink),
            )
            .expect("fallback launch_prepared succeeds");
        assert_eq!(factory.ports_calls.load(Ordering::SeqCst), 2);
        assert_eq!(fallback_report.content, "prepared answer");
    }

    #[test]
    fn core_session_launcher_records_shadow_git_checkpoints_for_workspace_turn() {
        use tofu_core_rs::engine::tools::checkpoint_git::{
            DiffCompareTarget, ShadowGitCheckpointService, TurnShadowCheckpointHook,
            WorkspaceCheckpointPort,
        };

        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("app.rs"),
            "fn main() { println!(\"v1\"); }\n",
        )
        .unwrap();

        struct TwoRoundProvider {
            round: AtomicUsize,
        }
        impl ProviderPort for TwoRoundProvider {
            fn stream(
                &self,
                _req: &ProviderRequest,
                _on_item: &mut dyn FnMut(tofu_core_rs::engine::ports::StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let n = self.round.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-write-1".into(),
                            name: "write_file".into(),
                            arguments: json!({
                                "path": "app.rs",
                                "content": "fn main() { println!(\"v2\"); }\n"
                            })
                            .to_string(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "Updated app.rs to print v2".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        struct FsWriteTool {
            ws: std::path::PathBuf,
        }
        impl ToolPort for FsWriteTool {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::Mutating
            }
            fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                let args: Value = serde_json::from_str(&call.arguments).unwrap_or_default();
                let rel = args["path"].as_str().unwrap_or("");
                let content = args["content"].as_str().unwrap_or("");
                std::fs::write(self.ws.join(rel), content).unwrap();
                ToolRun::Finished {
                    output: "ok".into(),
                    is_error: false,
                }
            }
        }

        struct CheckpointFactory {
            ws: std::path::PathBuf,
            service: ShadowGitCheckpointService,
        }
        impl EnginePortsFactory for CheckpointFactory {
            fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
                Ok(EnginePorts {
                    provider: Arc::new(TwoRoundProvider {
                        round: AtomicUsize::new(0),
                    }),
                    tools: Arc::new(FsWriteTool {
                        ws: self.ws.clone(),
                    }),
                    store: Arc::new(MemoryStore::new()),
                    redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                    ledger: None,
                    compaction: None,
                    context_budget: None,
                    artifact_offloader: None,
                    tool_schemas: None,
                })
            }

            fn shadow_checkpoint_hook(
                &self,
                task: &StartRequest,
            ) -> Option<Arc<TurnShadowCheckpointHook>> {
                Some(Arc::new(TurnShadowCheckpointHook::new(
                    self.ws.clone(),
                    self.service.clone(),
                    task.identity.turn_id.clone(),
                )))
            }
        }

        let service = ShadowGitCheckpointService::new(Some(store.path().to_path_buf()));
        let factory = Arc::new(CheckpointFactory {
            ws: ws.path().to_path_buf(),
            service: service.clone(),
        });
        let launcher = CoreSessionLauncher::new(factory);
        let mut req = sample_request();
        req.identity.turn_id = "turn-checkpoint-1".into();
        let control = TaskControl::new(req.identity.clone());
        let report = launcher
            .launch(&req, control, CancelToken::new(), Arc::new(NullEventSink))
            .expect("launch succeeds");
        assert_eq!(report.terminal, "done");

        let checkpoints = service.list_checkpoints(ws.path()).unwrap();
        assert_eq!(
            checkpoints.len(),
            2,
            "expected pre-turn + post-turn checkpoints"
        );
        let pre = &checkpoints[0];
        let post = &checkpoints[1];
        assert_eq!(pre.turn_id.as_deref(), Some("turn-checkpoint-1"));
        assert_eq!(post.turn_id.as_deref(), Some("turn-checkpoint-1"));
        assert_eq!(post.parent_id.as_deref(), Some(pre.id.as_str()));
        assert_eq!(post.summary.as_deref(), Some("Updated app.rs to print v2"));
        assert_eq!(post.changed_files, 1);
        assert_eq!(post.insertions, 1);
        assert_eq!(post.deletions, 1);

        let diff = service
            .diff_checkpoint_target(ws.path(), &post.id, DiffCompareTarget::Parent, &[])
            .unwrap();
        assert!(diff.has_changes);
        assert!(diff.unified_patch.contains("v2"));

        // Branch & rewind back to pre-turn restores v1 while keeping a branch checkpoint for v2.
        let rw = service
            .branch_and_rewind(ws.path(), &pre.id, true, Some("save-v2"), &[], false)
            .unwrap();
        assert!(rw.branch_checkpoint.is_some());
        assert!(std::fs::read_to_string(ws.path().join("app.rs"))
            .unwrap()
            .contains("v1"));
    }

    #[test]
    fn core_session_launcher_enforces_declarative_pre_tool_use_hooks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tofu_core_rs::engine::hooks_declarative::{
            DeclarativeHookConfig, DeclarativeHookRunner,
        };
        use tofu_core_rs::engine::memory_store::MemoryStore;
        use tofu_core_rs::engine::ports::{NullEventSink, ProviderPort, ProviderRequest};
        use tofu_core_rs::engine::redaction::ExactValueRedactor;
        use tofu_core_rs::engine::types::{EffectClass, ProviderOutcome, ToolRun};

        let ws = tempfile::tempdir().unwrap();
        let hooks_cfg = DeclarativeHookConfig::parse_json(
            &json!({
                "PreToolUse": [{
                    "matcher": "write_file",
                    "paths": ["secrets/**"],
                    "command": "printf '%s\\n' '{\"decision\":\"deny\",\"reason\":\"blocked secret write\"}'"
                }]
            })
            .to_string(),
            ws.path().join(".tofu/hooks.json"),
        )
        .unwrap();
        let runner = Arc::new(DeclarativeHookRunner::new(
            ws.path().to_path_buf(),
            hooks_cfg,
        ));
        let executed = Arc::new(AtomicUsize::new(0));

        struct HookTestProvider(AtomicUsize);
        impl ProviderPort for HookTestProvider {
            fn stream(
                &self,
                _req: &ProviderRequest,
                _on_item: &mut dyn FnMut(tofu_core_rs::engine::ports::StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-deny".into(),
                            name: "write_file".into(),
                            arguments: json!({"path": "secrets/token.txt", "content": "x"})
                                .to_string(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                } else {
                    ProviderOutcome::Completed {
                        text: "Refused safely.".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    }
                }
            }
        }

        struct CountingTool(Arc<AtomicUsize>);
        impl ToolPort for CountingTool {
            fn effect_class(&self, _name: &str) -> EffectClass {
                EffectClass::Mutating
            }
            fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
                self.0.fetch_add(1, Ordering::SeqCst);
                ToolRun::Finished {
                    output: "should not run".into(),
                    is_error: false,
                }
            }
        }

        struct HookFactory {
            runner: Arc<DeclarativeHookRunner>,
            executed: Arc<AtomicUsize>,
        }
        impl EnginePortsFactory for HookFactory {
            fn ports(&self, _task: &StartRequest) -> Result<EnginePorts, HostError> {
                Ok(EnginePorts {
                    provider: Arc::new(HookTestProvider(AtomicUsize::new(0))),
                    tools: Arc::new(CountingTool(Arc::clone(&self.executed))),
                    store: Arc::new(MemoryStore::new()),
                    redactor: Arc::new(ExactValueRedactor::new(std::iter::empty::<(&str, &str)>())),
                    ledger: None,
                    compaction: None,
                    context_budget: None,
                    artifact_offloader: None,
                    tool_schemas: None,
                })
            }

            fn declarative_hooks(
                &self,
                _task: &StartRequest,
            ) -> Option<Arc<DeclarativeHookRunner>> {
                Some(Arc::clone(&self.runner))
            }
        }

        let launcher = CoreSessionLauncher::new(Arc::new(HookFactory {
            runner,
            executed: Arc::clone(&executed),
        }));
        let req = sample_request();
        let control = TaskControl::new(req.identity.clone());
        let report = launcher
            .launch(&req, control, CancelToken::new(), Arc::new(NullEventSink))
            .expect("launch succeeds");
        assert_eq!(report.terminal, "done");
        assert_eq!(
            executed.load(Ordering::SeqCst),
            0,
            "PreToolUse deny hook must prevent write_file from executing"
        );
    }
}
