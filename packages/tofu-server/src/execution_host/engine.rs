//! Bind the host's per-task control to the `tofu-core-rs` agent loop.
//!
//! [`CoreSessionLauncher`] is the only production driver. It asks an
//! [`EnginePortsFactory`] for the already-composed provider, tool, durable
//! store and redaction ports, wraps the store with the task's live steer lane,
//! and runs one `engine::session` attempt. A scripted test uses the same path;
//! there is no test-only execution branch and no subprocess fallback.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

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
            if seconds <= 0.0 || pause_cancel.is_cancelled() {
                return;
            }
            let deadline = std::time::Instant::now() + Duration::from_secs_f64(seconds);
            while std::time::Instant::now() < deadline && !pause_cancel.is_cancelled() {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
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
        self.factory.on_turn_settled(task, &outcome);
        Ok(report_from_outcome(task, &outcome, control.event_count()))
    }
}

impl SessionLauncher for CoreSessionLauncher {
    fn validate(&self, task: &StartRequest) -> Result<(), HostError> {
        self.factory.validate(task)
    }

    fn prepare(&self, task: &StartRequest) -> Result<PreparedLaunch, HostError> {
        let ports = self.factory.prepare(task)?;
        Ok(Box::new(ports))
    }

    fn launch(
        &self,
        task: &StartRequest,
        control: Arc<TaskControl>,
        cancel: CancelToken,
        sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        let ports = self.factory.ports(task)?;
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
        let ports = match prepared.downcast::<EnginePorts>() {
            Ok(ports) => *ports,
            Err(_) => self.factory.ports(task)?,
        };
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

/// Merge this process's live steer lane over the task's durable store. Storage
/// records stay owned by the durable store; live records stay owned by the
/// host and are confirmed/requeued without being written into storage by this
/// adapter (the steer API's commit owner does that).
struct LiveSteerStore {
    inner: Arc<dyn DurableStore>,
    control: Arc<TaskControl>,
}

impl LiveSteerStore {
    fn new(inner: Arc<dyn DurableStore>, control: Arc<TaskControl>) -> Self {
        Self { inner, control }
    }

    fn split<'a>(&self, steers: &'a [Value]) -> (Vec<Value>, Vec<&'a Value>) {
        let live: HashSet<String> = self.control.live_block_ids().into_iter().collect();
        let mut live_items = Vec::new();
        let mut stored_items = Vec::new();
        for steer in steers {
            match steer.get("blockId").and_then(Value::as_str) {
                Some(block) if live.contains(block) => live_items.push(steer.clone()),
                _ => stored_items.push(steer),
            }
        }
        (live_items, stored_items)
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
        for record in self.control.live_records() {
            if let Some(block) = record.get("blockId").and_then(Value::as_str) {
                if seen.insert(block.to_owned()) {
                    records.push(record);
                }
            }
        }
        Ok(records)
    }

    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let (live, stored) = self.split(steers);
        if !live.is_empty() {
            let ids: Vec<String> = live
                .iter()
                .filter_map(|s| s.get("blockId").and_then(Value::as_str).map(str::to_owned))
                .collect();
            self.control.confirm_steers(&ids);
        }
        if stored.is_empty() {
            return Ok(());
        }
        let stored: Vec<Value> = stored.into_iter().cloned().collect();
        self.inner.confirm_steers(&stored)
    }

    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let (live, stored) = self.split(steers);
        if !live.is_empty() {
            let ids: Vec<String> = live
                .iter()
                .filter_map(|s| s.get("blockId").and_then(Value::as_str).map(str::to_owned))
                .collect();
            self.control.requeue_steers(&ids);
        }
        if stored.is_empty() {
            return Ok(());
        }
        let stored: Vec<Value> = stored.into_iter().cloned().collect();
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
