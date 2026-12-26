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
    Unsupported {
        capability: String,
    },
    Unavailable {
        kind: String,
        retry_after_ms: Option<u64>,
    },
    AuthRequired {
        kind: String,
    },
    Protocol {
        detail: String,
    },
    Rpc {
        code: i64,
    },
    Cancelled,
    InvalidInput {
        detail: String,
    },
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
            retry_after_ms: None,
        }
    }

    pub fn unavailable_with_retry(kind: &str, retry_after_ms: Option<u64>) -> Self {
        Self::Unavailable {
            kind: kind.to_string(),
            retry_after_ms: retry_after_ms.filter(|ms| *ms > 0),
        }
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::Unavailable { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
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
        match self {
            Self::Unavailable { kind, .. } => {
                !matches!(
                    kind.as_str(),
                    "free_limit_exceeded"
                        | "go_limit_exceeded"
                        | "budget_limit_exceeded"
                        | "quota_exceeded"
                        | "usage_limit_exceeded"
                        | "content_filter"
                        | "invalid_request"
                        | "model_unavailable"
                        | "model_limit"
                        | "permission_rejected"
                        | "opencode_cli_missing"
                        | "antigravity_cli_missing"
                        | "codex_command_missing"
                        | "claude_command_missing"
                        | "agent_cli_missing"
                ) && !crate::registry::all_specs()
                    .iter()
                    .any(|spec| spec.missing_cli_issue == kind.as_str())
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported { capability } => {
                write!(formatter, "runtime does not support {capability}")
            }
            Self::Unavailable { kind, .. } => write!(formatter, "runtime unavailable: {kind}"),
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
    pub local_images: Vec<String>,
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
        if self.local_images.iter().any(|path| path.trim().is_empty()) {
            return Err(RuntimeError::invalid("local image path must be nonempty"));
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn empty_caps() -> RuntimeCapabilities {
        RuntimeCapabilities {
            context_authority: ContextAuthority::External,
            supports_model_round: false,
            supports_system_prompt: false,
            supports_context_injection: false,
            supports_native_resume: false,
            supports_native_fork: false,
            supports_native_compaction: false,
            supports_steering: false,
            supports_mcp: false,
            supports_approvals: false,
            supports_usage: false,
            supports_background_execution: false,
            protocol_version: String::new(),
            evidence: Vec::new(),
        }
    }

    #[test]
    fn runtime_error_kinds_retryability_and_display_cover_every_variant() {
        let cases = [
            (
                RuntimeError::unsupported("supports_mcp"),
                "runtime_unsupported",
                false,
                "runtime does not support supports_mcp",
            ),
            (
                RuntimeError::unavailable("agent_cli_closed"),
                "runtime_unavailable",
                true,
                "runtime unavailable: agent_cli_closed",
            ),
            (
                RuntimeError::auth_required("antigravity_login_required"),
                "runtime_auth_required",
                false,
                "runtime login required: antigravity_login_required",
            ),
            (
                RuntimeError::protocol("invalid frame"),
                "runtime_protocol_error",
                false,
                "runtime protocol error: invalid frame",
            ),
            (
                RuntimeError::Rpc { code: -32601 },
                "runtime_rpc_error",
                false,
                "runtime rejected a request (code -32601)",
            ),
            (
                RuntimeError::Cancelled,
                "runtime_cancelled",
                false,
                "runtime turn cancelled",
            ),
            (
                RuntimeError::invalid("driver is required"),
                "runtime_invalid_input",
                false,
                "invalid runtime input: driver is required",
            ),
        ];
        for (err, expected_kind, expected_retryable, expected_display) in cases {
            assert_eq!(err.kind(), expected_kind);
            assert_eq!(err.retryable(), expected_retryable);
            assert_eq!(err.to_string(), expected_display);
        }
    }

    #[test]
    fn capabilities_supports_require_and_missing_cover_all_declared_names() {
        let mut caps = empty_caps();
        for name in CAPABILITY_NAMES {
            assert!(!caps.supports(name), "{name} should start false");
            assert_eq!(caps.require(name), Err(RuntimeError::unsupported(name)));
        }
        assert!(!caps.supports("unknown_capability"));
        assert_eq!(
            caps.require("unknown_capability"),
            Err(RuntimeError::unsupported("unknown_capability"))
        );
        assert_eq!(
            caps.missing(CAPABILITY_NAMES),
            CAPABILITY_NAMES
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );

        caps.supports_model_round = true;
        caps.supports_system_prompt = true;
        caps.supports_context_injection = true;
        caps.supports_native_resume = true;
        caps.supports_native_fork = true;
        caps.supports_native_compaction = true;
        caps.supports_steering = true;
        caps.supports_mcp = true;
        caps.supports_approvals = true;
        caps.supports_usage = true;
        caps.supports_background_execution = true;

        for name in CAPABILITY_NAMES {
            assert!(caps.supports(name), "{name} should be supported");
            assert_eq!(caps.require(name), Ok(()));
        }
        assert!(caps.missing(CAPABILITY_NAMES).is_empty());
        assert_eq!(
            caps.missing(&["supports_mcp", "nonexistent"]),
            vec!["nonexistent".to_string()]
        );
    }

    #[test]
    fn binding_session_and_turn_request_validation_enforce_exact_contracts() {
        let mut binding = RuntimeBinding {
            runtime_instance_id: "  ".to_string(),
            driver: "codex_app_server".to_string(),
            environment_id: "local".to_string(),
            executable: String::new(),
            cwd: String::new(),
            model_provider: String::new(),
            options: BTreeMap::from([
                ("home".to_string(), json!("/tmp/home")),
                ("count".to_string(), json!(42)),
            ]),
        };
        assert_eq!(
            binding.validate(),
            Err(RuntimeError::invalid("runtime_instance_id is required"))
        );
        binding.runtime_instance_id = "rt-1".to_string();
        binding.driver = "\n".to_string();
        assert_eq!(
            binding.validate(),
            Err(RuntimeError::invalid("driver is required"))
        );
        binding.driver = "codex_app_server".to_string();
        assert_eq!(binding.validate(), Ok(()));
        assert_eq!(binding.option_string("home").as_deref(), Some("/tmp/home"));
        assert_eq!(binding.option_string("count"), None);
        assert_eq!(binding.option_string("missing"), None);
        assert_eq!(binding.option_value("count"), Some(&json!(42)));
        assert_eq!(binding.option_value("missing"), None);

        let mut session = RuntimeSession {
            runtime_instance_id: "".to_string(),
            external_session_id: "ext-1".to_string(),
            conversation_id: "conv-1".to_string(),
            environment_id: "local".to_string(),
            workspace_id: String::new(),
            generation: 1,
            metadata: BTreeMap::new(),
        };
        assert_eq!(
            session.validate(),
            Err(RuntimeError::invalid("runtime_instance_id is required"))
        );
        session.runtime_instance_id = "rt-1".to_string();
        session.external_session_id = "  ".to_string();
        assert_eq!(
            session.validate(),
            Err(RuntimeError::invalid("external_session_id is required"))
        );
        session.external_session_id = "ext-1".to_string();
        session.generation = 0;
        assert_eq!(
            session.validate(),
            Err(RuntimeError::invalid("generation must be positive"))
        );
        session.generation = 1;
        assert_eq!(session.validate(), Ok(()));

        for policy in ["never", "on-request", "untrusted"] {
            let req = TurnRequest {
                text: "do work".to_string(),
                model: String::new(),
                workspace: String::new(),
                approval_policy: policy.to_string(),
                local_images: Vec::new(),
                metadata: BTreeMap::new(),
            };
            assert_eq!(req.validate(), Ok(()));
        }
        let blank_req = TurnRequest {
            text: "   \n ".to_string(),
            model: String::new(),
            workspace: String::new(),
            approval_policy: "never".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        assert_eq!(
            blank_req.validate(),
            Err(RuntimeError::invalid("an agent turn needs nonempty text"))
        );
        let bad_policy = TurnRequest {
            text: "hello".to_string(),
            model: String::new(),
            workspace: String::new(),
            approval_policy: "always".to_string(),
            local_images: Vec::new(),
            metadata: BTreeMap::new(),
        };
        assert_eq!(
            bad_policy.validate(),
            Err(RuntimeError::invalid("unsupported approval policy"))
        );
        let blank_image = TurnRequest {
            text: "hello".to_string(),
            model: String::new(),
            workspace: String::new(),
            approval_policy: "never".to_string(),
            local_images: vec!["  ".to_string()],
            metadata: BTreeMap::new(),
        };
        assert_eq!(
            blank_image.validate(),
            Err(RuntimeError::invalid("local image path must be nonempty"))
        );
    }

    #[test]
    fn usage_is_known_only_when_token_counts_are_present() {
        let mut usage = RuntimeUsage {
            cached_input_tokens: Some(50),
            reasoning_output_tokens: Some(10),
            cost_usd: Some(0.01),
            source: "test".to_string(),
            ..RuntimeUsage::default()
        };
        assert!(!usage.is_known());
        usage.input_tokens = Some(1);
        assert!(usage.is_known());

        let out_only = RuntimeUsage {
            output_tokens: Some(2),
            ..RuntimeUsage::default()
        };
        assert!(out_only.is_known());

        let total_only = RuntimeUsage {
            total_tokens: Some(3),
            ..RuntimeUsage::default()
        };
        assert!(total_only.is_known());
    }

    #[test]
    fn event_kinds_and_runtime_event_serde_preserve_wire_names_and_deny_unknown_fields() {
        let all_kinds = [
            (EventKind::TurnStarted, "turn.started"),
            (EventKind::TurnCompleted, "turn.completed"),
            (EventKind::AgentMessage, "item.agent_message"),
            (EventKind::AgentMessageDelta, "item.agent_message.delta"),
            (EventKind::Reasoning, "item.reasoning"),
            (EventKind::Command, "item.command"),
            (EventKind::FileChange, "item.file_change"),
            (EventKind::Plan, "item.plan"),
            (EventKind::ToolCall, "item.tool_call"),
            (EventKind::ApprovalRequested, "approval.requested"),
            (EventKind::Usage, "usage.updated"),
            (EventKind::Compaction, "context.compacted"),
            (EventKind::Warning, "warning"),
            (EventKind::Error, "error"),
        ];
        for (kind, wire) in all_kinds {
            let ev = RuntimeEvent::new(kind, "t-1", 4).with_payload(json!({"k": "v"}));
            let val = serde_json::to_value(&ev).unwrap();
            assert_eq!(val["kind"], json!(wire));
            assert_eq!(val["origin"], json!("runtime_native"));
            assert_eq!(val["turn_id"], json!("t-1"));
            assert_eq!(val["sequence"], json!(4));
            assert_eq!(val["payload"], json!({"k": "v"}));
            let decoded: RuntimeEvent = serde_json::from_value(val).unwrap();
            assert_eq!(decoded, ev);
        }

        // Default deserialization fills expected defaults and rejects unknown fields.
        let binding: RuntimeBinding = serde_json::from_value(json!({
            "runtime_instance_id": "rt-1",
            "driver": "acp"
        }))
        .unwrap();
        assert_eq!(binding.environment_id, "local");

        let unknown_err = serde_json::from_value::<RuntimeBinding>(json!({
            "runtime_instance_id": "rt-1",
            "driver": "acp",
            "unexpected": true
        }))
        .unwrap_err();
        assert!(
            unknown_err.to_string().contains("unknown field"),
            "expected deny_unknown_fields error, got: {unknown_err}"
        );

        let turn_req: TurnRequest = serde_json::from_value(json!({"text": "hi"})).unwrap();
        assert_eq!(turn_req.approval_policy, "never");
    }

    #[test]
    fn all_registry_missing_cli_issues_are_non_retryable() {
        for spec in crate::registry::all_specs() {
            let err = RuntimeError::unavailable(spec.missing_cli_issue);
            assert!(
                !err.retryable(),
                "missing CLI issue {} for driver {} must not be retryable",
                spec.missing_cli_issue,
                spec.driver
            );
        }
        assert!(RuntimeError::unavailable("upstream_timeout").retryable());
    }
}
