//! A client tool's live handoff. The active Turn owns each pending call and
//! the Session commits its interaction event before the tool waits for a reply.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::cancel::CancelToken;

pub(super) const MAX_TASK_ID_CHARS: usize = 256;
pub(super) const MAX_CALL_ID_CHARS: usize = 128;
pub(super) const MAX_RESULT_CHARS: usize = 200_000;
pub(super) const DEFAULT_TIMEOUT_SECONDS: f64 = 120.0;
const MAX_CUSTOM_SCHEMA_BYTES: i64 = 256 * 1024;

pub(super) fn valid_callback(task: &str, params: &Map<String, Value>) -> bool {
    !task.is_empty()
        && task.chars().count() <= MAX_TASK_ID_CHARS
        && params.len() == 3
        && params
            .get("call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty() && id.chars().count() <= MAX_CALL_ID_CHARS)
        && params
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|text| text.chars().count() <= MAX_RESULT_CHARS)
        && params.get("is_error").is_some_and(Value::is_boolean)
}

pub(super) struct ClientToolReply {
    pub content: String,
    pub is_error: bool,
}

pub(super) enum ClientToolOutcome {
    Answered(ClientToolReply),
    Cancelled,
    TimedOut,
}

#[derive(Default)]
struct State {
    closed: bool,
    deadline: Option<Instant>,
    reply: Option<ClientToolReply>,
}

#[derive(Default)]
pub(super) struct PendingClientTool {
    state: Mutex<State>,
    changed: Condvar,
}

impl PendingClientTool {
    pub fn deliver(&self, cancel: &CancelToken, reply: ClientToolReply) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed
            || state.reply.is_some()
            || cancel.is_cancelled()
            || state
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return false;
        }
        state.reply = Some(reply);
        self.changed.notify_one();
        true
    }

    pub fn wait(self: &Arc<Self>, timeout: Duration, cancel: &CancelToken) -> ClientToolOutcome {
        let wake = Arc::downgrade(self);
        let _cancel = cancel.on_cancel(move || {
            if let Some(slot) = wake.upgrade() {
                let _state = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                slot.changed.notify_one();
            }
        });
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        state.deadline = Some(deadline);
        loop {
            if let Some(reply) = state.reply.take() {
                state.closed = true;
                return ClientToolOutcome::Answered(reply);
            }
            if cancel.is_cancelled() {
                state.closed = true;
                return ClientToolOutcome::Cancelled;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.closed = true;
                return ClientToolOutcome::TimedOut;
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }

    pub fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
    }
}

fn validated_tool_entries<'a>(
    validated: &'a Value,
    expected: usize,
) -> Result<Vec<&'a Value>, String> {
    let tools = validated
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| "The validated custom tool catalog is unavailable.".to_owned())?;
    if tools.len() != expected {
        return Err("The validated custom tool catalog does not match the declared tools.".into());
    }
    Ok(tools.iter().collect())
}

fn validated_client_tool_name(spec: &Value) -> Result<&str, String> {
    spec.get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "A validated client tool is missing its name.".to_owned())
}

/// A client-mode tool's local execution policy. This data never enters the
/// provider request or the process-wide built-in catalog.
pub(super) struct ClientTool {
    timeout: Duration,
    pub write: bool,
    schema: Value,
}

impl ClientTool {
    pub fn prepare(
        provider_tools: &mut [Value],
        builtins: &std::collections::HashSet<String>,
    ) -> Result<std::collections::HashMap<String, Self>, String> {
        use crate::tools_catalog::process_and_restart::{
            validate_custom_tool_specs, CUSTOM_TOOL_PREFIX,
        };

        let mut positions = Vec::new();
        let mut definitions = Vec::new();
        for (index, tool) in provider_tools.iter().enumerate() {
            if tool
                .pointer("/function/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with(CUSTOM_TOOL_PREFIX))
            {
                positions.push(index);
                definitions.push(tool.clone());
            }
        }
        if definitions.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let definitions = Value::Array(definitions);
        let size = crate::pyjson::byte_len_sorted_ascii(&definitions) as i64;
        let definition_list = definitions
            .as_array()
            .ok_or_else(|| "Custom tool definitions must be a list.".to_owned())?;
        let validated = validate_custom_tool_specs(
            definition_list,
            0,
            size,
            MAX_CUSTOM_SCHEMA_BYTES,
            builtins,
            false,
        )
        .map_err(|error| error.message.clone())?;
        let entries = validated_tool_entries(&validated, positions.len())?;
        let mut calls = std::collections::HashMap::new();
        for (index, spec) in positions.into_iter().zip(entries) {
            if spec["mode"] != "client" {
                return Err("The resident executor requires client mode for custom tools.".into());
            }
            let name = validated_client_tool_name(spec)?;
            let timeout = spec["execution"]["timeout_s"]
                .as_f64()
                .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
            calls.insert(
                name.to_owned(),
                Self {
                    timeout: Duration::from_secs_f64(timeout),
                    write: spec["write"] == true,
                    schema: spec["schema"].clone(),
                },
            );
            provider_tools[index] = spec["schema"].clone();
        }
        Ok(calls)
    }

    pub fn invoke(
        &self,
        registry: &Arc<super::resident::ActiveTurnRegistry>,
        owner: u64,
        task: &str,
        call: &super::types::ToolCall,
        publish: super::ports::ToolEventPublisher,
    ) -> super::types::ToolRun {
        use super::types::ToolRun;
        use serde_json::json;
        use std::fmt::Write as _;

        let arguments = match super::tool_repair::parse_and_repair_tool_arguments(
            &call.name,
            &call.arguments,
            Some(&self.schema),
        ) {
            Ok(input) => input.args,
            Err(error) => {
                return ToolRun::RefusedBeforeEntry {
                    reason: error.message,
                }
            }
        };
        let mut random = [0; 16];
        if rustls::crypto::ring::default_provider()
            .secure_random
            .fill(&mut random)
            .is_err()
        {
            return ToolRun::RefusedBeforeEntry {
                reason: "Could not assign a client tool call ID.".into(),
            };
        }
        let mut call_id = String::from("ctool_");
        for byte in random {
            let _ = write!(call_id, "{byte:02x}");
        }
        let Some(waiter) = registry.open_client_tool(owner, task, call_id.clone()) else {
            return ToolRun::RefusedBeforeEntry {
                reason: "The owning task no longer accepts client tools.".into(),
            };
        };
        let committed = publish(
            "custom_tool_call",
            json!({
                "callId": call_id, "toolName": call.name, "arguments": arguments,
            }),
        )
        .is_some_and(|ack| ack.recv() == Ok(true));
        if !committed {
            return ToolRun::RefusedBeforeEntry {
                reason: "Client tool request could not be published.".into(),
            };
        }
        match waiter.wait(self.timeout) {
            ClientToolOutcome::Answered(reply) => ToolRun::Finished {
                output: reply.content, is_error: reply.is_error,
            },
            ClientToolOutcome::Cancelled => ToolRun::Cancelled { entered: true },
            ClientToolOutcome::TimedOut => ToolRun::LostAfterEntry {
                detail: "Client tool result timed out. Inspect the client outcome before repeating the call.".into(),
            },
        }
    }
}

/// A headless request owns exactly its declared client tools.
pub struct ClientOnlyToolPort {
    registry: Arc<super::resident::ActiveTurnRegistry>,
    owner: u64,
    task: String,
    tools: std::collections::HashMap<String, ClientTool>,
}

impl ClientOnlyToolPort {
    /// The trusted headless text launcher has no tool authority.
    pub fn text_only(
        registry: Arc<super::resident::ActiveTurnRegistry>,
        owner: u64,
        task: &str,
    ) -> Self {
        Self {
            registry,
            owner,
            task: task.to_owned(),
            tools: Default::default(),
        }
    }

    pub fn new(
        registry: Arc<super::resident::ActiveTurnRegistry>,
        owner: u64,
        task: &str,
        provider_tools: &mut [Value],
    ) -> Result<Self, String> {
        if provider_tools.iter().any(|tool| tool["idempotent"] == true) {
            return Err(
                "Declared idempotent reuse is unavailable for headless client tools.".into(),
            );
        }
        let tools = ClientTool::prepare(provider_tools, &Default::default())?;
        if tools.is_empty() || tools.len() != provider_tools.len() {
            return Err(
                "Headless tool calls require a non-empty catalog of custom__ client tools.".into(),
            );
        }
        Ok(Self {
            registry,
            owner,
            task: task.to_owned(),
            tools,
        })
    }
}

impl super::ports::ToolPort for ClientOnlyToolPort {
    fn run_with_live_events(
        &self,
        call: &super::types::ToolCall,
        _round: u32,
        _operation_id: &str,
        publish: super::ports::ToolEventPublisher,
        cancel: &CancelToken,
    ) -> super::types::ToolRun {
        match self.tools.get(&call.name) {
            Some(tool) => tool.invoke(&self.registry, self.owner, &self.task, call, publish),
            None => self.run(call, cancel),
        }
    }

    fn effect_class(&self, name: &str) -> super::types::EffectClass {
        if self.tools.get(name).is_some_and(|tool| tool.write) {
            super::types::EffectClass::Mutating
        } else {
            super::types::EffectClass::ReadOnly
        }
    }

    fn requires_live_events(&self, _name: &str) -> bool {
        true
    }

    fn run(&self, _call: &super::types::ToolCall, _cancel: &CancelToken) -> super::types::ToolRun {
        super::types::ToolRun::RefusedBeforeEntry {
            reason: "The task cannot run that tool outside its declared client handoff.".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_custom_tool_shapes_return_errors_without_panicking() {
        assert!(validated_tool_entries(&json!({"tools": "not-a-list"}), 1).is_err());
        assert!(validated_tool_entries(&json!({}), 1).is_err());
        assert!(validated_tool_entries(&json!({"tools": [{"name": "custom__a"}]}), 2).is_err());
        assert!(validated_tool_entries(&json!({"tools": [{"name": "custom__a"}]}), 1).is_ok());
        assert!(validated_client_tool_name(&json!({"schema": {}})).is_err());
        assert_eq!(
            validated_client_tool_name(&json!({"name": "custom__a"})).unwrap(),
            "custom__a"
        );

        let mut tools =
            vec![json!({"type": "function", "function": {"name": "custom__not a valid name"}})];
        let error = match ClientTool::prepare(&mut tools, &Default::default()) {
            Err(error) => error,
            Ok(_) => panic!("malformed custom tool must return an error"),
        };
        assert!(!error.is_empty());
    }

    #[test]
    fn timeout_and_cancellation_close_the_receipt() {
        let cancel = CancelToken::new();
        let expired = Arc::new(PendingClientTool::default());
        assert!(matches!(
            expired.wait(Duration::ZERO, &cancel),
            ClientToolOutcome::TimedOut
        ));
        assert!(!expired.deliver(
            &cancel,
            ClientToolReply {
                content: String::new(),
                is_error: false
            }
        ));

        let pending = Arc::new(PendingClientTool::default());
        std::thread::scope(|scope| {
            let result = scope.spawn(|| pending.wait(Duration::from_secs(120), &cancel));
            assert!(cancel.cancel("user_abort"));
            assert!(matches!(
                result.join().unwrap(),
                ClientToolOutcome::Cancelled
            ));
        });
        assert!(!pending.deliver(
            &cancel,
            ClientToolReply {
                content: String::new(),
                is_error: false
            }
        ));
    }
}
