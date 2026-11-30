//! Runtime-neutral contracts for external agent execution.
//!
//! The unit of work is an *agent turn*: one vendor runtime accepts user input,
//! performs its own model/tool loop, and reports a terminal turn. It is not a
//! `messages[]` model call; pretending otherwise would create two nested agent
//! loops and make tool attribution, token accounting and compaction false.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextAuthority {
    Tofu,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Failed,
    Interrupted,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOrigin {
    TofuTool,
    RuntimeNative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    #[serde(rename = "turn.started")]
    TurnStarted,
    #[serde(rename = "turn.completed")]
    TurnCompleted,
    #[serde(rename = "item.agent_message")]
    AgentMessage,
    #[serde(rename = "item.agent_message.delta")]
    AgentMessageDelta,
    #[serde(rename = "item.reasoning")]
    Reasoning,
    #[serde(rename = "item.command")]
    Command,
    #[serde(rename = "item.file_change")]
    FileChange,
    #[serde(rename = "item.plan")]
    Plan,
    #[serde(rename = "item.tool_call")]
    ToolCall,
    #[serde(rename = "approval.requested")]
    ApprovalRequested,
    #[serde(rename = "usage.updated")]
    Usage,
    #[serde(rename = "context.compacted")]
    Compaction,
    #[serde(rename = "warning")]
    Warning,
    #[serde(rename = "error")]
    Error,
}

/// Stable, locally constructed failure. Adapters never forward raw child
/// output, prompts, credentials or provider diagnostics in a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    Unsupported { capability: String },
    Unavailable { kind: String },
    AuthRequired { kind: String },
    Protocol { detail: String },
    Rpc { code: i64 },
    Cancelled,
    InvalidInput { detail: String },
}

impl RuntimeError {
    pub fn unsupported(capability: &str) -> Self {
        Self::Unsupported {
            capability: capability.to_string(),
        }
    }

    pub fn unavailable(kind: &str) -> Self {
        Self::Unavailable {
            kind: kind.to_string(),
        }
    }

    pub fn auth_required(kind: &str) -> Self {
        Self::AuthRequired {
            kind: kind.to_string(),
        }
    }

    pub fn protocol(detail: &str) -> Self {
        Self::Protocol {
            detail: detail.to_string(),
        }
    }

    pub fn invalid(detail: &str) -> Self {
        Self::InvalidInput {
            detail: detail.to_string(),
        }
    }

    pub fn kind(&self) -> &str {
        match self {
            Self::Unsupported { .. } => "runtime_unsupported",
            Self::Unavailable { .. } => "runtime_unavailable",
            Self::AuthRequired { .. } => "runtime_auth_required",
            Self::Protocol { .. } => "runtime_protocol_error",
            Self::Rpc { .. } => "runtime_rpc_error",
            Self::Cancelled => "runtime_cancelled",
            Self::InvalidInput { .. } => "runtime_invalid_input",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(self, Self::Unavailable { .. })
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported { capability } => {
                write!(formatter, "runtime does not support {capability}")
            }
            Self::Unavailable { kind } => write!(formatter, "runtime unavailable: {kind}"),
            Self::AuthRequired { kind } => write!(formatter, "runtime login required: {kind}"),
            Self::Protocol { detail } => write!(formatter, "runtime protocol error: {detail}"),
            Self::Rpc { code } => write!(formatter, "runtime rejected a request (code {code})"),
            Self::Cancelled => write!(formatter, "runtime turn cancelled"),
            Self::InvalidInput { detail } => write!(formatter, "invalid runtime input: {detail}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCapabilities {
    pub context_authority: ContextAuthority,
    #[serde(default)]
    pub supports_model_round: bool,
    #[serde(default)]
    pub supports_system_prompt: bool,
    /// Accepts a bounded ToFu projection when a session opens (native
    /// instruction field or handoff text), not mid-session history rewrites.
    #[serde(default)]
    pub supports_context_injection: bool,
    #[serde(default)]
    pub supports_native_resume: bool,
    #[serde(default)]
    pub supports_native_fork: bool,
    #[serde(default)]
    pub supports_native_compaction: bool,
    #[serde(default)]
    pub supports_steering: bool,
    #[serde(default)]
    pub supports_mcp: bool,
    #[serde(default)]
    pub supports_approvals: bool,
    #[serde(default)]
    pub supports_usage: bool,
    #[serde(default)]
    pub supports_background_execution: bool,
    #[serde(default)]
    pub protocol_version: String,
    #[serde(default)]
    pub evidence: Vec<String>,
}

pub const CAPABILITY_NAMES: &[&str] = &[
    "supports_model_round",
    "supports_system_prompt",
    "supports_context_injection",
    "supports_native_resume",
    "supports_native_fork",
    "supports_native_compaction",
    "supports_steering",
    "supports_mcp",
    "supports_approvals",
    "supports_usage",
    "supports_background_execution",
];

impl RuntimeCapabilities {
    pub fn supports(&self, name: &str) -> bool {
        match name {
            "supports_model_round" => self.supports_model_round,
            "supports_system_prompt" => self.supports_system_prompt,
            "supports_context_injection" => self.supports_context_injection,
            "supports_native_resume" => self.supports_native_resume,
            "supports_native_fork" => self.supports_native_fork,
            "supports_native_compaction" => self.supports_native_compaction,
            "supports_steering" => self.supports_steering,
            "supports_mcp" => self.supports_mcp,
            "supports_approvals" => self.supports_approvals,
            "supports_usage" => self.supports_usage,
            "supports_background_execution" => self.supports_background_execution,
            _ => false,
        }
    }

    pub fn require(&self, name: &str) -> Result<(), RuntimeError> {
        if self.supports(name) {
            Ok(())
        } else {
            Err(RuntimeError::unsupported(name))
        }
    }

    pub fn missing(&self, required: &[&str]) -> Vec<String> {
        required
            .iter()
            .filter(|name| !self.supports(name))
            .map(|name| (*name).to_string())
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeBinding {
    pub runtime_instance_id: String,
    pub driver: String,
    #[serde(default = "default_environment")]
    pub environment_id: String,
    #[serde(default)]
    pub executable: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub model_provider: String,
    #[serde(default)]
    pub options: BTreeMap<String, serde_json::Value>,
}

fn default_environment() -> String {
    "local".to_string()
}

impl RuntimeBinding {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.runtime_instance_id.trim().is_empty() {
            return Err(RuntimeError::invalid("runtime_instance_id is required"));
        }
        if self.driver.trim().is_empty() {
            return Err(RuntimeError::invalid("driver is required"));
        }
        Ok(())
    }

    pub fn option_string(&self, name: &str) -> Option<String> {
        self.options
            .get(name)
            .and_then(|value| value.as_str())
            .map(|value| value.to_string())
    }

    pub fn option_value(&self, name: &str) -> Option<&serde_json::Value> {
        self.options.get(name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSession {
    pub runtime_instance_id: String,
    pub external_session_id: String,
    #[serde(default)]
    pub conversation_id: String,
    #[serde(default = "default_environment")]
    pub environment_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

fn default_generation() -> u64 {
    1
}

impl RuntimeSession {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.runtime_instance_id.trim().is_empty() {
            return Err(RuntimeError::invalid("runtime_instance_id is required"));
        }
        if self.external_session_id.trim().is_empty() {
            return Err(RuntimeError::invalid("external_session_id is required"));
        }
        if self.generation == 0 {
            return Err(RuntimeError::invalid("generation must be positive"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeModel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub source: String,
}

impl RuntimeUsage {
    pub fn is_known(&self) -> bool {
        self.input_tokens.is_some() || self.output_tokens.is_some() || self.total_tokens.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeEvent {
    pub kind: EventKind,
    #[serde(default = "default_origin")]
    pub origin: ExecutionOrigin,
    #[serde(default)]
    pub turn_id: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub payload: serde_json::Value,
}

fn default_origin() -> ExecutionOrigin {
    ExecutionOrigin::RuntimeNative
}

impl RuntimeEvent {
    pub fn new(kind: EventKind, turn_id: &str, sequence: u64) -> Self {
        Self {
            kind,
            origin: ExecutionOrigin::RuntimeNative,
            turn_id: turn_id.to_string(),
            sequence,
            payload: serde_json::Value::Object(serde_json::Map::new()),
        }
    }

    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = payload;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRequest {
    pub text: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default = "default_approval_policy")]
    pub approval_policy: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

fn default_approval_policy() -> String {
    "never".to_string()
}

impl TurnRequest {
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.text.trim().is_empty() {
            return Err(RuntimeError::invalid("an agent turn needs nonempty text"));
        }
        if !matches!(
            self.approval_policy.as_str(),
            "never" | "on-request" | "untrusted"
        ) {
            return Err(RuntimeError::invalid("unsupported approval policy"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeTurnResult {
    pub session: RuntimeSession,
    pub turn_id: String,
    pub status: TurnStatus,
    #[serde(default)]
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<RuntimeUsage>,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeProbe {
    pub state: String,
    pub driver: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<RuntimeCapabilities>,
    #[serde(default)]
    pub models: Vec<RuntimeModel>,
    #[serde(default)]
    pub account: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub issue: String,
}
