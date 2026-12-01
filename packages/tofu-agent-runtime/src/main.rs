//! Local stdio boundary for the Rust application.
//!
//! One JSON request per line, one JSON response per line. It owns no
//! conversation, routing or storage authority; callers supply an explicit
//! runtime binding and session. Vendor credentials remain with the CLI.
//!
//! `run_turn` executes on a worker thread and streams `{"event": ...}` frames.
//! A concurrent `request_cancel`, `resolve_approval` or `steer` can reach the
//! live vendor turn without taking the worker's runtime lock.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::approval::ApprovalDecision;
use tofu_agent_runtime::codex::CodexRuntime;
use tofu_agent_runtime::context::{
    build_handoff_record, project_context, ContextHandoffRecord, HandoffSummary, PreparedContext,
};
use tofu_agent_runtime::contracts::{
    RuntimeBinding, RuntimeCapabilities, RuntimeError, RuntimeEvent, RuntimeProbe, RuntimeSession,
    TurnRequest,
};
use tofu_agent_runtime::process::CancelHandle;
use tofu_agent_runtime::routing::{require_runtime_for_purpose, ExecutionPurpose};
use tofu_agent_runtime::session::RuntimeSessionBinding;

type SharedRuntime = Arc<Mutex<Runtime>>;
type SessionKey = (String, String);

enum Runtime {
    Codex(CodexRuntime),
    Acp(AcpRuntime),
}

impl Runtime {
    fn probe(&mut self) -> RuntimeProbe {
        match self {
            Self::Codex(runtime) => runtime.probe(),
            Self::Acp(runtime) => runtime.probe(),
        }
    }

    fn open_session(
        &mut self,
        conversation_id: &str,
        workspace: &str,
        metadata: &BTreeMap<String, Value>,
    ) -> Result<RuntimeSession, RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.open_session(conversation_id, workspace, metadata),
            Self::Acp(runtime) => runtime.open_session(conversation_id, workspace, metadata),
        }
    }

    fn run_turn(
        &mut self,
        session: &RuntimeSession,
        request: &TurnRequest,
        events: &mut dyn FnMut(&RuntimeEvent),
    ) -> Result<Value, RuntimeError> {
        let result = match self {
            Self::Codex(runtime) => runtime.run_turn(session, request, events)?,
            Self::Acp(runtime) => runtime.run_turn(session, request, events)?,
        };
        Ok(serde_json::to_value(result).unwrap_or(Value::Null))
    }

    fn cancel(&mut self, session: &RuntimeSession, turn_id: &str) -> Result<(), RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.cancel(session, turn_id),
            Self::Acp(runtime) => runtime.cancel(session, turn_id),
        }
    }

    fn resume(&mut self, session: &RuntimeSession) -> Result<RuntimeSession, RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.resume(session),
            Self::Acp(runtime) => runtime.resume(session),
        }
    }

    fn fork(&mut self, session: &RuntimeSession) -> Result<RuntimeSession, RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.fork(session),
            Self::Acp(runtime) => runtime.fork(session),
        }
    }

    fn list_sessions(&mut self, params: &Value) -> Result<Value, RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.list_sessions(params.clone()),
            Self::Acp(runtime) => runtime.list_sessions(),
        }
    }

    fn read_session(&mut self, session: &RuntimeSession) -> Result<Value, RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.read_session(&session.external_session_id),
            Self::Acp(_) => Err(RuntimeError::unsupported("session/read")),
        }
    }

    fn delete_session(&mut self, session: &RuntimeSession) -> Result<(), RuntimeError> {
        match self {
            Self::Codex(_) => Err(RuntimeError::unsupported("session/delete")),
            Self::Acp(runtime) => runtime.delete_session(session),
        }
    }

    fn compact(&mut self, session: &RuntimeSession) -> Result<bool, RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.compact(session),
            Self::Acp(runtime) => runtime.compact(session),
        }
    }

    fn close_session(&mut self, session: &RuntimeSession) -> Result<(), RuntimeError> {
        match self {
            Self::Codex(runtime) => runtime.close_session(session),
            Self::Acp(runtime) => runtime.close_session(session),
        }
    }

    fn cancel_handle(&self) -> Option<CancelHandle> {
        match self {
            Self::Codex(runtime) => runtime.cancel_handle(),
            Self::Acp(runtime) => runtime.cancel_handle(),
        }
    }

    fn close(&mut self) {
        match self {
            Self::Codex(runtime) => runtime.close(),
            Self::Acp(runtime) => runtime.close(),
        }
    }
}

struct RuntimeEntry {
    runtime: SharedRuntime,
    capabilities: Option<RuntimeCapabilities>,
    control: Option<CancelHandle>,
    driver: String,
}

#[derive(Clone)]
struct PendingDelivery {
    text: String,
    digest: String,
    handoff: Option<ContextHandoffRecord>,
}

struct Service {
    runtimes: BTreeMap<String, RuntimeEntry>,
    deliveries: Arc<Mutex<BTreeMap<SessionKey, PendingDelivery>>>,
    bindings: Arc<Mutex<BTreeMap<SessionKey, RuntimeSessionBinding>>>,
    workers: Vec<JoinHandle<()>>,
    output: Arc<Mutex<std::io::Stdout>>,
}

impl Service {
    fn new() -> Self {
        Self {
            runtimes: BTreeMap::new(),
            deliveries: Arc::new(Mutex::new(BTreeMap::new())),
            bindings: Arc::new(Mutex::new(BTreeMap::new())),
            workers: Vec::new(),
            output: Arc::new(Mutex::new(std::io::stdout())),
        }
    }

    fn write(&self, response: Value) {
        write_response(&self.output, response);
    }

    fn handle(&mut self, method: &str, params: &Value) -> Result<Value, RuntimeError> {
        match method {
            "probe" => {
                let (id, driver, mut runtime) = open_runtime(params)?;
                let probe = runtime.probe();
                let capabilities = probe.capabilities.clone();
                let control = runtime.cancel_handle();
                let result = serde_json::to_value(&probe).unwrap_or(Value::Null);
                self.runtimes.insert(
                    id,
                    RuntimeEntry {
                        runtime: Arc::new(Mutex::new(runtime)),
                        capabilities,
                        control,
                        driver,
                    },
                );
                Ok(result)
            }
            "open" | "open_session" => self.open(params),
            "resume" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = lock_runtime(&entry.runtime);
                let resumed = runtime.resume(&session)?;
                drop(runtime);
                let mut response =
                    json!({"session": serde_json::to_value(&resumed).unwrap_or(Value::Null)});
                if let Some(binding) = self
                    .bindings
                    .lock()
                    .ok()
                    .and_then(|bindings| bindings.get(&key(params, &resumed)).cloned())
                {
                    response["binding"] = serde_json::to_value(binding).unwrap_or(Value::Null);
                }
                Ok(response)
            }
            "fork" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = lock_runtime(&entry.runtime);
                Ok(serde_json::to_value(runtime.fork(&session)?).unwrap_or(Value::Null))
            }
            "list_sessions" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let list_params = params.get("params").cloned().unwrap_or(json!({}));
                let mut runtime = lock_runtime(&entry.runtime);
                runtime.list_sessions(&list_params)
            }
            "read_session" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = lock_runtime(&entry.runtime);
                runtime.read_session(&session)
            }
            "delete_session" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = lock_runtime(&entry.runtime);
                runtime.delete_session(&session)?;
                Ok(json!({"deleted": true}))
            }
            "compact" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = lock_runtime(&entry.runtime);
                Ok(json!({"compacted": runtime.compact(&session)?}))
            }
            "cancel" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let turn_id = params
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut runtime = lock_runtime(&entry.runtime);
                runtime.cancel(&session, turn_id)?;
                Ok(json!({"cancelled": true}))
            }
            "request_cancel" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let control = entry
                    .control
                    .as_ref()
                    .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
                control.request_cancel();
                Ok(json!({"cancel_requested": true}))
            }
            "resolve_approval" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let control = entry
                    .control
                    .as_ref()
                    .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
                let approval_id = params
                    .get("approval_id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RuntimeError::invalid("approval_id is required"))?;
                let decision = approval_decision(params.get("decision"))?;
                if control.resolve_approval(approval_id, decision) {
                    Ok(json!({"resolved": true}))
                } else {
                    Err(RuntimeError::unavailable("approval_not_pending"))
                }
            }
            "steer" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                if entry.driver != "codex_app_server" {
                    return Err(RuntimeError::unsupported("supports_steering"));
                }
                let control = entry
                    .control
                    .as_ref()
                    .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
                let session = session_param(params)?;
                let turn_id = params
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| RuntimeError::invalid("turn_id is required"))?;
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| RuntimeError::invalid("steer text is required"))?;
                let result = control.request(
                    "turn/steer",
                    json!({
                        "threadId": session.external_session_id,
                        "expectedTurnId": turn_id,
                        "input": [{"type": "text", "text": text}],
                    }),
                )?;
                Ok(json!({
                    "steered": true,
                    "turn_id": result.get("turnId").and_then(Value::as_str).unwrap_or(turn_id),
                }))
            }
            "close_session" => {
                let entry = runtime_entry(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = lock_runtime(&entry.runtime);
                runtime.close_session(&session)?;
                Ok(json!({"closed": true}))
            }
            "close" => {
                let id = runtime_id(params)?;
                if let Some(entry) = self.runtimes.remove(id) {
                    if let Ok(mut runtime) = entry.runtime.lock() {
                        runtime.close();
                    }
                }
                Ok(json!({"closed": true}))
            }
            "shutdown" => Ok(json!({"shutdown": true})),
            other => Err(RuntimeError::invalid(&format!("unknown method: {other}"))),
        }
    }

    fn open(&mut self, params: &Value) -> Result<Value, RuntimeError> {
        let id = runtime_id(params)?.to_string();
        let entry = self
            .runtimes
            .get_mut(&id)
            .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
        if entry.capabilities.is_none() {
            let mut runtime = lock_runtime(&entry.runtime);
            let probe = runtime.probe();
            entry.capabilities = probe.capabilities.clone();
            entry.control = runtime.cancel_handle();
        }
        let capabilities = entry
            .capabilities
            .clone()
            .ok_or_else(|| RuntimeError::unavailable("runtime_not_ready"))?;
        let conversation_id = params
            .get("conversation_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| RuntimeError::invalid("conversation_id is required"))?;
        let owner_id = params
            .get("owner_id")
            .and_then(Value::as_str)
            .unwrap_or("local");
        let workspace = params
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut metadata = match params.get("metadata") {
            Some(Value::Object(rows)) => rows
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            _ => BTreeMap::new(),
        };
        let prepared = params
            .get("context")
            .cloned()
            .map(serde_json::from_value::<PreparedContext>)
            .transpose()
            .map_err(|_| RuntimeError::invalid("invalid context"))?;
        let handoff = params
            .get("handoff")
            .cloned()
            .map(serde_json::from_value::<HandoffSummary>)
            .transpose()
            .map_err(|_| RuntimeError::invalid("invalid handoff"))?;
        let system_prompt = params
            .get("system_prompt")
            .and_then(Value::as_str)
            .or_else(|| metadata.get("system_prompt").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string();
        let projection = if prepared.is_some() || handoff.is_some() {
            Some(project_context(
                &prepared.unwrap_or_default(),
                &capabilities,
                handoff.as_ref(),
                &system_prompt,
                None,
            ))
        } else {
            None
        };
        if let Some(projection) = &projection {
            if !projection.system_prompt.is_empty() {
                metadata.insert(
                    "system_prompt".to_string(),
                    Value::String(projection.system_prompt.clone()),
                );
            }
        }
        let session = {
            let mut runtime = lock_runtime(&entry.runtime);
            let session = runtime.open_session(conversation_id, workspace, &metadata)?;
            entry.control = runtime.cancel_handle();
            session
        };
        let session_key = (id.clone(), session.external_session_id.clone());
        let mut response = json!({
            "session": serde_json::to_value(&session).unwrap_or(Value::Null),
            "runtime_instance_id": id,
        });
        if let Some(projection) = projection {
            let handoff_record = if projection.initial_text.is_empty() {
                None
            } else {
                Some(build_handoff_record(
                    conversation_id,
                    &session,
                    &projection,
                    now(),
                ))
            };
            if !projection.initial_text.is_empty() {
                self.deliveries
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(
                        session_key.clone(),
                        PendingDelivery {
                            text: projection.initial_text.clone(),
                            digest: projection.digest.clone(),
                            handoff: handoff_record.clone(),
                        },
                    );
            }
            let base = RuntimeSessionBinding::from_session(
                conversation_id,
                owner_id,
                &session,
                workspace,
            )?;
            let binding = base.committed("", &projection.digest, handoff_record.as_ref(), now());
            self.bindings
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert((id, conversation_id.to_string()), binding.clone());
            response["projection"] = serde_json::to_value(&projection).unwrap_or(Value::Null);
            response["handoff"] = serde_json::to_value(&handoff_record).unwrap_or(Value::Null);
            response["binding"] = serde_json::to_value(binding).unwrap_or(Value::Null);
        }
        Ok(response)
    }

    fn spawn_turn(&mut self, id: Value, params: &Value) {
        let runtime_id = match runtime_id(params) {
            Ok(id) => id.to_string(),
            Err(error) => {
                self.write(error_response(id, error));
                return;
            }
        };
        let entry = match self.runtimes.get(&runtime_id) {
            Some(entry) => entry,
            None => {
                self.write(error_response(
                    id,
                    RuntimeError::unavailable("runtime_not_open"),
                ));
                return;
            }
        };
        let purpose = match execution_purpose(params.get("purpose")) {
            Ok(purpose) => purpose,
            Err(error) => {
                self.write(error_response(id, error));
                return;
            }
        };
        if let Some(capabilities) = &entry.capabilities {
            if let Err(error) = require_runtime_for_purpose(capabilities, purpose) {
                self.write(error_response(id, error));
                return;
            }
        }
        let runtime = Arc::clone(&entry.runtime);
        let session = match session_param(params) {
            Ok(session) => session,
            Err(error) => {
                self.write(error_response(id, error));
                return;
            }
        };
        let mut request: TurnRequest = match params
            .get("request")
            .cloned()
            .ok_or_else(|| RuntimeError::invalid("request is required"))
            .and_then(|value| {
                serde_json::from_value(value)
                    .map_err(|_| RuntimeError::invalid("invalid turn request"))
            }) {
            Ok(request) => request,
            Err(error) => {
                self.write(error_response(id, error));
                return;
            }
        };
        let owner_id = params
            .get("owner_id")
            .and_then(Value::as_str)
            .unwrap_or("local")
            .to_string();
        let conversation_id = if session.conversation_id.is_empty() {
            params
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        } else {
            session.conversation_id.clone()
        };
        let session_key = (runtime_id.clone(), session.external_session_id.clone());
        let delivery = self
            .deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&session_key)
            .cloned();
        if let Some(delivery) = &delivery {
            request.text = format!("{}\n\n{}", delivery.text, request.text);
        }
        let output = Arc::clone(&self.output);
        let event_output = Arc::clone(&self.output);
        let deliveries = Arc::clone(&self.deliveries);
        let bindings = Arc::clone(&self.bindings);
        let worker = thread::spawn(move || {
            let result = {
                let mut runtime = lock_runtime(&runtime);
                runtime.run_turn(&session, &request, &mut |event| {
                    write_response(&event_output, json!({"event": event}));
                })
            };
            let response = match result {
                Ok(result) => {
                    let status = result
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let turn_id = result
                        .get("turn_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let mut response = json!({"id": id, "result": result});
                    if status != "cancelled" {
                        if let Ok(mut deliveries) = deliveries.lock() {
                            deliveries.remove(&session_key);
                        }
                        let base = bindings
                            .lock()
                            .ok()
                            .and_then(|bindings| {
                                bindings
                                    .get(&(runtime_id.clone(), conversation_id.clone()))
                                    .cloned()
                            })
                            .or_else(|| {
                                RuntimeSessionBinding::from_session(
                                    &conversation_id,
                                    &owner_id,
                                    &session,
                                    &session.workspace_id,
                                )
                                .ok()
                            });
                        if let Some(base) = base {
                            let delivered_digest = delivery
                                .as_ref()
                                .map(|delivery| delivery.digest.clone())
                                .unwrap_or_else(|| base.delivered_context_digest.clone());
                            let handoff = delivery
                                .as_ref()
                                .and_then(|delivery| delivery.handoff.clone());
                            let committed = base.committed(
                                if status == "completed" { turn_id } else { "" },
                                &delivered_digest,
                                handoff.as_ref(),
                                now(),
                            );
                            if let Ok(mut bindings) = bindings.lock() {
                                bindings.insert(
                                    (runtime_id.clone(), conversation_id.clone()),
                                    committed.clone(),
                                );
                            }
                            response["binding"] =
                                serde_json::to_value(committed).unwrap_or(Value::Null);
                        }
                    }
                    response
                }
                Err(error) => error_response(id, error),
            };
            write_response(&output, response);
        });
        self.workers.push(worker);
    }

    fn shutdown(&mut self) {
        for entry in self.runtimes.values() {
            if let Some(control) = &entry.control {
                control.request_cancel();
            }
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        for (_, entry) in std::mem::take(&mut self.runtimes) {
            if let Ok(mut runtime) = entry.runtime.lock() {
                runtime.close();
            }
        }
    }
}

fn lock_runtime(runtime: &SharedRuntime) -> std::sync::MutexGuard<'_, Runtime> {
    runtime.lock().unwrap_or_else(|error| error.into_inner())
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn key(params: &Value, session: &RuntimeSession) -> SessionKey {
    (
        params
            .get("runtime_instance_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        session.conversation_id.clone(),
    )
}

fn write_response(output: &Arc<Mutex<std::io::Stdout>>, response: Value) {
    if let Ok(mut output) = output.lock() {
        let _ = writeln!(output, "{response}");
        let _ = output.flush();
    }
}

fn approval_decision(value: Option<&Value>) -> Result<ApprovalDecision, RuntimeError> {
    match value {
        Some(Value::String(name)) => match name.as_str() {
            "allow" => Ok(ApprovalDecision::Allow),
            "allow_for_session" => Ok(ApprovalDecision::AllowForSession),
            "deny" => Ok(ApprovalDecision::Deny),
            "cancel" => Ok(ApprovalDecision::Cancel),
            other => Err(RuntimeError::invalid(&format!(
                "unknown approval decision: {other}"
            ))),
        },
        Some(Value::Object(object)) => {
            let option_id = object
                .get("select")
                .or_else(|| object.get("option_id"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| RuntimeError::invalid("approval select needs an option id"))?;
            Ok(ApprovalDecision::Select(option_id.to_string()))
        }
        _ => Err(RuntimeError::invalid("approval decision is required")),
    }
}

fn execution_purpose(value: Option<&Value>) -> Result<ExecutionPurpose, RuntimeError> {
    match value.and_then(Value::as_str) {
        None | Some("") | Some("agent_turn") => Ok(ExecutionPurpose::AgentTurn),
        Some("model_round") => Ok(ExecutionPurpose::ModelRound),
        Some("support_task") => Ok(ExecutionPurpose::SupportTask),
        Some("multi_agent_worker") => Ok(ExecutionPurpose::MultiAgentWorker),
        Some(other) => Err(RuntimeError::invalid(&format!(
            "unknown execution purpose: {other}"
        ))),
    }
}

fn error_response(id: Value, error: RuntimeError) -> Value {
    json!({
        "id": id,
        "error": {"kind": error.kind(), "message": error.to_string()}
    })
}

fn main() {
    let stdin = std::io::stdin();
    let mut service = Service::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => {
                service.write(json!({"error": {"kind": "invalid_request"}}));
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        if method == "run_turn" {
            service.spawn_turn(id, &params);
            continue;
        }
        let response = match service.handle(method, &params) {
            Ok(result) => json!({"id": id, "result": result}),
            Err(error) => error_response(id, error),
        };
        service.write(response);
        if method == "shutdown" {
            break;
        }
    }
    service.shutdown();
}

fn open_runtime(params: &Value) -> Result<(String, String, Runtime), RuntimeError> {
    let binding: RuntimeBinding = serde_json::from_value(
        params
            .get("binding")
            .cloned()
            .ok_or_else(|| RuntimeError::invalid("binding is required"))?,
    )
    .map_err(|_| RuntimeError::invalid("invalid binding"))?;
    binding.validate()?;
    let runtime_instance_id = binding.runtime_instance_id.clone();
    let driver = binding.driver.clone();
    let runtime = match driver.as_str() {
        "codex_app_server" => Runtime::Codex(CodexRuntime::new(binding)?),
        "acp" | "opencode_acp" => Runtime::Acp(AcpRuntime::new(binding)?),
        other => {
            return Err(RuntimeError::invalid(&format!(
                "unknown runtime driver: {other}"
            )))
        }
    };
    Ok((runtime_instance_id, driver, runtime))
}

fn runtime_id(params: &Value) -> Result<&str, RuntimeError> {
    params
        .get("runtime_instance_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RuntimeError::invalid("runtime_instance_id is required"))
}

fn runtime_entry<'a>(
    params: &Value,
    runtimes: &'a BTreeMap<String, RuntimeEntry>,
) -> Result<&'a RuntimeEntry, RuntimeError> {
    let id = runtime_id(params)?;
    runtimes
        .get(id)
        .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))
}

fn session_param(params: &Value) -> Result<RuntimeSession, RuntimeError> {
    serde_json::from_value(
        params
            .get("session")
            .cloned()
            .ok_or_else(|| RuntimeError::invalid("session is required"))?,
    )
    .map_err(|_| RuntimeError::invalid("invalid session"))
}
