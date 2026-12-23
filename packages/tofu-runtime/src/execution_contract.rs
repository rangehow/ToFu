//! Execution lifecycle, resource disposition, and usage key constants shared
//! by `session`, `task`, and checkpoint actor fee accounting.

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExecutionPhase {
    Created,
    Routed,
    Reserved,
    Admitted,
    Dispatching,
    Settling,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}
impl ExecutionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Routed => "routed",
            Self::Reserved => "reserved",
            Self::Admitted => "admitted",
            Self::Dispatching => "dispatching",
            Self::Settling => "settling",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Completed | Self::Failed | Self::TimedOut
        )
    }
    pub fn lifecycle_order(self) -> Option<u8> {
        match self {
            Self::Created => Some(0),
            Self::Routed => Some(1),
            Self::Reserved => Some(2),
            Self::Admitted => Some(3),
            Self::Dispatching => Some(4),
            Self::Settling => Some(5),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceDisposition {
    Released,
    Deferred,
    Failed,
}
impl ResourceDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Released => "released",
            Self::Deferred => "deferred",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceName {
    Admission,
    Billing,
    ModelRoute,
    RepositoryScanner,
    Route,
    ToolEnvironment,
    Upstream,
}
impl ResourceName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Billing => "billing",
            Self::ModelRoute => "model_route",
            Self::RepositoryScanner => "repository_scanner",
            Self::Route => "route",
            Self::ToolEnvironment => "tool_environment",
            Self::Upstream => "upstream",
        }
    }
}

pub const TASK_REPLAY_EVENT_TYPE_FIELD: &str = "type";
pub const TASK_REPLAY_TERMINAL_EVENT_TYPES: &[&str] = &["done", "error", "aborted"];
pub const MAX_RESOURCES_PER_EXECUTION: usize = 16;

pub(crate) const USAGE_INPUT_KEYS: &[&str] = &["prompt_tokens", "input_tokens"];
pub(crate) const USAGE_OUTPUT_KEYS: &[&str] = &["completion_tokens", "output_tokens"];
pub(crate) const USAGE_CACHE_WRITE_KEYS: &[&str] =
    &["cache_write_tokens", "cache_creation_input_tokens"];
pub(crate) const USAGE_CACHE_READ_KEYS: &[&str] = &[
    "cache_read_tokens",
    "cache_read_input_tokens",
    "cached_tokens",
    "effectiveCachedTokens",
    "prompt_cache_hit_tokens",
    "cached_content_token_count",
];
pub(crate) const USAGE_THINKING_KEYS: &[&str] = &["reasoning_tokens", "thinking_tokens"];
pub(crate) const USAGE_CACHE_READ_NESTED: &[(&str, &str)] = &[
    ("prompt_tokens_details", "cached_tokens"),
    ("input_tokens_details", "cached_tokens"),
];
pub(crate) const USAGE_THINKING_NESTED: &[(&str, &str)] =
    &[("completion_tokens_details", "reasoning_tokens")];
