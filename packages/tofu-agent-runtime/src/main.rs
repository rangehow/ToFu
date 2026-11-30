//! Local stdio boundary for the Python application.
//!
//! One JSON request per line, one JSON response per line. It owns no
//! conversation, routing or storage authority; callers supply an explicit
//! runtime binding and session. Vendor credentials remain with the CLI.
//!
//! `run_turn` executes on a worker thread so a concurrent `request_cancel`
//! can wake the active request and send the vendor's interrupt/cancel before
//! the turn returns.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::approval::ApprovalDecision;
use tofu_agent_runtime::codex::CodexRuntime;
use tofu_agent_runtime::contracts::{
    RuntimeBinding, RuntimeError, RuntimeEvent, RuntimeSession, TurnRequest,
};
use tofu_agent_runtime::process::CancelHandle;

type SharedRuntime = Arc<Mutex<Runtime>>;

enum Runtime {
    Codex(CodexRuntime),
    Acp(AcpRuntime),
}

impl Runtime {
    fn probe(&mut self) -> Value {
        match self {
            Self::Codex(runtime) => serde_json::to_value(runtime.probe()).unwrap_or(Value::Null),
            Self::Acp(runtime) => serde_json::to_value(runtime.probe()).unwrap_or(Value::Null),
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

    fn list_sessions(&mut self) -> Result<Value, RuntimeError> {
        match self {
            Self::Codex(_) => Err(RuntimeError::unsupported("session/list")),
            Self::Acp(runtime) => runtime.list_sessions(),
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

struct Service {
    runtimes: BTreeMap<String, SharedRuntime>,
    cancels: BTreeMap<String, CancelHandle>,
    workers: Vec<JoinHandle<()>>,
    output: Arc<Mutex<std::io::Stdout>>,
}

impl Service {
    fn new() -> Self {
        Self {
            runtimes: BTreeMap::new(),
            cancels: BTreeMap::new(),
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
                let (id, mut runtime) = open_runtime(params)?;
                let result = runtime.probe();
                let handle = runtime.cancel_handle();
                self.runtimes
                    .insert(id.clone(), Arc::new(Mutex::new(runtime)));
                if let Some(handle) = handle {
                    self.cancels.insert(id, handle);
                }
                Ok(result)
            }
            "open" | "open_session" => open(&mut self.runtimes, &mut self.cancels, params),
            "resume" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                Ok(serde_json::to_value(runtime.resume(&session)?).unwrap_or(Value::Null))
            }
            "fork" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                Ok(serde_json::to_value(runtime.fork(&session)?).unwrap_or(Value::Null))
            }
            "list_sessions" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.list_sessions()
            }
            "delete_session" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.delete_session(&session)?;
                Ok(json!({"deleted": true}))
            }
            "compact" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                Ok(json!({"compacted": runtime.compact(&session)?}))
            }
            "cancel" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let session = session_param(params)?;
                let turn_id = params
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.cancel(&session, turn_id)?;
                Ok(json!({"cancelled": true}))
            }
            "request_cancel" => {
                let id = runtime_id(params)?;
                let handle = self
                    .cancels
                    .get(id)
                    .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
                handle.request_cancel();
                Ok(json!({"cancel_requested": true}))
            }
            "resolve_approval" => {
                let id = runtime_id(params)?;
                let handle = self
                    .cancels
                    .get(id)
                    .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
                let approval_id = params
                    .get("approval_id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| RuntimeError::invalid("approval_id is required"))?;
                let decision = approval_decision(params.get("decision"))?;
                if handle.resolve_approval(approval_id, decision) {
                    Ok(json!({"resolved": true}))
                } else {
                    Err(RuntimeError::unavailable("approval_not_pending"))
                }
            }
            "close_session" => {
                let runtime = runtime_mut(params, &self.runtimes)?;
                let session = session_param(params)?;
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.close_session(&session)?;
                Ok(json!({"closed": true}))
            }
            "close" => {
                let id = runtime_id(params)?;
                self.cancels.remove(id);
                if let Some(runtime) = self.runtimes.remove(id) {
                    if let Ok(mut runtime) = runtime.lock() {
                        runtime.close();
                    }
                }
                Ok(json!({"closed": true}))
            }
            "shutdown" => Ok(json!({"shutdown": true})),
            other => Err(RuntimeError::invalid(&format!("unknown method: {other}"))),
        }
    }

    fn spawn_turn(&mut self, id: Value, params: &Value) {
        let runtime = match runtime_mut(params, &self.runtimes) {
            Ok(runtime) => Arc::clone(runtime),
            Err(error) => {
                self.write(error_response(id, error));
                return;
            }
        };
        let session = match session_param(params) {
            Ok(session) => session,
            Err(error) => {
                self.write(error_response(id, error));
                return;
            }
        };
        let request: TurnRequest = match params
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
        let output = Arc::clone(&self.output);
        let event_output = Arc::clone(&self.output);
        let worker = thread::spawn(move || {
            let result = {
                let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
                runtime.run_turn(&session, &request, &mut |event| {
                    write_response(&event_output, json!({"event": event}));
                })
            };
            let response = match result {
                Ok(result) => json!({"id": id, "result": result}),
                Err(error) => error_response(id, error),
            };
            write_response(&output, response);
        });
        self.workers.push(worker);
    }

    fn shutdown(&mut self) {
        for handle in self.cancels.values() {
            handle.request_cancel();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        for (_, runtime) in std::mem::take(&mut self.runtimes) {
            if let Ok(mut runtime) = runtime.lock() {
                runtime.close();
            }
        }
        self.cancels.clear();
    }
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

fn open_runtime(params: &Value) -> Result<(String, Runtime), RuntimeError> {
    let binding: RuntimeBinding = serde_json::from_value(
        params
            .get("binding")
            .cloned()
            .ok_or_else(|| RuntimeError::invalid("binding is required"))?,
    )
    .map_err(|_| RuntimeError::invalid("invalid binding"))?;
    binding.validate()?;
    let runtime = match binding.driver.as_str() {
        "codex_app_server" => Runtime::Codex(CodexRuntime::new(binding.clone())?),
        "acp" | "opencode_acp" => Runtime::Acp(AcpRuntime::new(binding.clone())?),
        other => {
            return Err(RuntimeError::invalid(&format!(
                "unknown runtime driver: {other}"
            )))
        }
    };
    Ok((binding.runtime_instance_id, runtime))
}

fn open(
    runtimes: &mut BTreeMap<String, SharedRuntime>,
    cancels: &mut BTreeMap<String, CancelHandle>,
    params: &Value,
) -> Result<Value, RuntimeError> {
    let id = runtime_id(params)?;
    let runtime = runtimes
        .get(id)
        .ok_or_else(|| RuntimeError::unavailable("runtime_not_open"))?;
    let conversation_id = params
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let workspace = params
        .get("workspace")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let metadata = match params.get("metadata") {
        Some(Value::Object(rows)) => rows
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
        _ => BTreeMap::new(),
    };
    let mut runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
    let session = runtime.open_session(conversation_id, workspace, &metadata)?;
    if let Some(handle) = runtime.cancel_handle() {
        cancels.insert(id.to_string(), handle);
    }
    Ok(serde_json::to_value(session).unwrap_or(Value::Null))
}

fn runtime_id(params: &Value) -> Result<&str, RuntimeError> {
    params
        .get("runtime_instance_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RuntimeError::invalid("runtime_instance_id is required"))
}

fn runtime_mut<'a>(
    params: &Value,
    runtimes: &'a BTreeMap<String, SharedRuntime>,
) -> Result<&'a SharedRuntime, RuntimeError> {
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
