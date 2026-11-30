//! Local stdio boundary for the Python application.
//!
//! One JSON request per line, one JSON response per line. It owns no
//! conversation, routing or storage authority; callers supply an explicit
//! runtime binding and session. Vendor credentials remain with the CLI.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use tofu_agent_runtime::acp::AcpRuntime;
use tofu_agent_runtime::codex::CodexRuntime;
use tofu_agent_runtime::contracts::{
    RuntimeBinding, RuntimeError, RuntimeEvent, RuntimeSession, TurnRequest,
};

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
    ) -> Result<(Value, Vec<RuntimeEvent>), RuntimeError> {
        let mut events = Vec::new();
        let mut sink = |event: &RuntimeEvent| events.push(event.clone());
        let result = match self {
            Self::Codex(runtime) => runtime.run_turn(session, request, &mut sink)?,
            Self::Acp(runtime) => runtime.run_turn(session, request, &mut sink)?,
        };
        Ok((serde_json::to_value(result).unwrap_or(Value::Null), events))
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
            Self::Acp(_) => Err(RuntimeError::unsupported("supports_native_fork")),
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

    fn request_cancel(&self) {
        match self {
            Self::Codex(runtime) => runtime.request_cancel(),
            Self::Acp(runtime) => runtime.request_cancel(),
        }
    }
}

fn main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut runtimes: BTreeMap<String, Runtime> = BTreeMap::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => {
                let _ = writeln!(stdout, "{}", json!({"error": {"kind": "invalid_request"}}));
                let _ = stdout.flush();
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or(Value::Null);
        let response = match handle(method, &params, &mut runtimes) {
            Ok(result) => json!({"id": id, "result": result}),
            Err(error) => json!({
                "id": id,
                "error": {"kind": error.kind(), "message": error.to_string()}
            }),
        };
        if writeln!(stdout, "{response}").is_err() {
            break;
        }
        let _ = stdout.flush();
        if method == "shutdown" {
            break;
        }
    }
    for (_, mut runtime) in runtimes {
        match &mut runtime {
            Runtime::Codex(runtime) => runtime.close(),
            Runtime::Acp(runtime) => runtime.close(),
        }
    }
}

fn handle(
    method: &str,
    params: &Value,
    runtimes: &mut BTreeMap<String, Runtime>,
) -> Result<Value, RuntimeError> {
    match method {
        "probe" | "open" => {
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
                "acp" => Runtime::Acp(AcpRuntime::new(binding.clone())?),
                other => {
                    return Err(RuntimeError::invalid(&format!(
                        "unknown runtime driver: {other}"
                    )))
                }
            };
            runtimes.insert(binding.runtime_instance_id.clone(), runtime);
            if method == "probe" {
                Ok(runtimes
                    .get_mut(&binding.runtime_instance_id)
                    .map(Runtime::probe)
                    .unwrap_or(Value::Null))
            } else {
                open(params, runtimes)
            }
        }
        "open_session" => open(params, runtimes),
        "run_turn" => {
            let runtime = runtime_mut(params, runtimes)?;
            let session: RuntimeSession = serde_json::from_value(
                params
                    .get("session")
                    .cloned()
                    .ok_or_else(|| RuntimeError::invalid("session is required"))?,
            )
            .map_err(|_| RuntimeError::invalid("invalid session"))?;
            let request: TurnRequest = serde_json::from_value(
                params
                    .get("request")
                    .cloned()
                    .ok_or_else(|| RuntimeError::invalid("request is required"))?,
            )
            .map_err(|_| RuntimeError::invalid("invalid turn request"))?;
            let (result, events) = runtime.run_turn(&session, &request)?;
            Ok(json!({"result": result, "events": events}))
        }
        "resume" => {
            let runtime = runtime_mut(params, runtimes)?;
            let session = session_param(params)?;
            Ok(serde_json::to_value(runtime.resume(&session)?).unwrap_or(Value::Null))
        }
        "fork" => {
            let runtime = runtime_mut(params, runtimes)?;
            let session = session_param(params)?;
            Ok(serde_json::to_value(runtime.fork(&session)?).unwrap_or(Value::Null))
        }
        "compact" => {
            let runtime = runtime_mut(params, runtimes)?;
            let session = session_param(params)?;
            Ok(json!({"compacted": runtime.compact(&session)?}))
        }
        "cancel" => {
            let runtime = runtime_mut(params, runtimes)?;
            let session = session_param(params)?;
            let turn_id = params
                .get("turn_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            runtime.cancel(&session, turn_id)?;
            Ok(json!({"cancelled": true}))
        }
        "request_cancel" => {
            let runtime = runtime_mut(params, runtimes)?;
            runtime.request_cancel();
            Ok(json!({"cancel_requested": true}))
        }
        "close_session" => {
            let runtime = runtime_mut(params, runtimes)?;
            let session = session_param(params)?;
            runtime.close_session(&session)?;
            Ok(json!({"closed": true}))
        }
        "close" => {
            let runtime_id = runtime_id(params)?;
            if let Some(mut runtime) = runtimes.remove(runtime_id) {
                match &mut runtime {
                    Runtime::Codex(runtime) => runtime.close(),
                    Runtime::Acp(runtime) => runtime.close(),
                }
            }
            Ok(json!({"closed": true}))
        }
        "shutdown" => Ok(json!({"shutdown": true})),
        other => Err(RuntimeError::invalid(&format!("unknown method: {other}"))),
    }
}

fn open(params: &Value, runtimes: &mut BTreeMap<String, Runtime>) -> Result<Value, RuntimeError> {
    let runtime = runtime_mut(params, runtimes)?;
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
    let session = runtime.open_session(conversation_id, workspace, &metadata)?;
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
    runtimes: &'a mut BTreeMap<String, Runtime>,
) -> Result<&'a mut Runtime, RuntimeError> {
    let id = runtime_id(params)?;
    runtimes
        .get_mut(id)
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
