//! The explicit internal execution port.
//!
//! The HTTP front, the scheduler owner and tests all describe work with these
//! values. They carry identity, the already-resolved Turn input and an opaque
//! per-task `context` document for the composed engine port factory; they never
//! carry a Python callable, a subprocess spec or a second task store.

use serde_json::Value;
use tofu_core_rs::engine::types::Message;

/// Wire format of the internal port. The HTTP layer renders its own envelope;
/// this constant names the contract for logs, tests and the boot report.
pub const FORMAT: &str = "tofu.native-execution-host/v1";

/// One operation the resident host accepts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Start,
    Steer,
    Abort,
    BackgroundCommand,
    Event,
}

impl Operation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Steer => "steer",
            Self::Abort => "abort",
            Self::BackgroundCommand => "background-command",
            Self::Event => "event",
        }
    }
}

/// Boot truth for the host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostCapability {
    pub available: bool,
    pub owner: &'static str,
    pub reason: &'static str,
}

/// Owner-scoped task identity. `owner_user_id` is an explicit parameter, never
/// process-global state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskIdentity {
    pub owner_user_id: u64,
    pub task_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
}

impl TaskIdentity {
    /// Validate the same identity bounds the storage.v2 engine binding uses.
    pub fn validate(&self) -> Result<(), crate::execution_host::HostError> {
        use crate::execution_host::HostError;
        if self.owner_user_id == 0 {
            return Err(HostError::UnauthorizedOwner);
        }
        for (field, value, maximum) in [
            ("task_id", self.task_id.as_str(), 256),
            ("conversation_id", self.conversation_id.as_str(), 256),
            ("turn_id", self.turn_id.as_str(), 256),
            ("attempt_id", self.attempt_id.as_str(), 128),
        ] {
            if value.is_empty() {
                return Err(HostError::InvalidRequest {
                    field,
                    detail: "must be non-empty".to_owned(),
                });
            }
            if value.chars().count() > maximum {
                return Err(HostError::InvalidRequest {
                    field,
                    detail: format!("exceeds {maximum} characters"),
                });
            }
        }
        Ok(())
    }
}

/// Start one accepted Turn attempt on the resident engine.
#[derive(Clone, Debug)]
pub struct StartRequest {
    pub identity: TaskIdentity,
    pub model: String,
    pub fallback_model: Option<String>,
    pub auto_turn_retry_max: u32,
    /// The model-visible Turn input, already reconstructed by the caller.
    pub messages: Vec<Message>,
    /// Presentation prefix already committed for this attempt.
    pub content: String,
    /// Base projection revision the driver's durable store must patch from.
    pub base_revision: u64,
    /// Opaque per-task driver configuration (provider route, workspace,
    /// tool policy). The host never interprets credentials.
    pub context: Value,
}

impl StartRequest {
    pub fn validate(&self) -> Result<(), crate::execution_host::HostError> {
        use crate::execution_host::HostError;
        self.identity.validate()?;
        if self.model.trim().is_empty() {
            return Err(HostError::InvalidRequest {
                field: "model",
                detail: "must be non-empty".to_owned(),
            });
        }
        if self.messages.is_empty() && self.content.is_empty() {
            return Err(HostError::InvalidRequest {
                field: "messages",
                detail: "the Turn has no model-visible input".to_owned(),
            });
        }
        Ok(())
    }
}

/// Queue an owner steer for injection at the next round boundary.
#[derive(Clone, Debug)]
pub struct SteerRequest {
    pub owner_user_id: u64,
    pub task_id: String,
    pub command_id: String,
    pub text: String,
    /// The owner's authored words, preserved across requeue.
    pub author: Option<Value>,
}

/// Accept a Stop for one active task.
#[derive(Clone, Debug)]
pub struct AbortRequest {
    pub owner_user_id: u64,
    pub task_id: String,
    /// A reason from `engine::abort::ABORT_CAUSES`; defaults to `user_abort`.
    pub reason: String,
}

/// A foreground-to-background command handoff operation.
#[derive(Clone, Debug)]
pub struct BackgroundCommandRequest {
    pub owner_user_id: u64,
    pub task_id: String,
    pub command_id: String,
    pub payload: Value,
}

/// A task-scoped external event (`tool_result`, `human-response`, `stdin-response`).
#[derive(Clone, Debug)]
pub struct EventRequest {
    pub owner_user_id: u64,
    pub task_id: String,
    pub event: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StartReceipt {
    pub task_id: String,
    pub attempt_id: String,
    pub accepted: bool,
    /// True when an identical live or settled attempt already existed; no
    /// second engine round was started.
    pub duplicate: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteerReceipt {
    pub task_id: String,
    pub block_id: String,
    pub accepted: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AbortReceipt {
    pub task_id: String,
    pub accepted: bool,
    /// True when the Stop was already accepted; the call stays idempotent.
    pub already_cancelled: bool,
}

/// Live status projection. The terminal report is present once settlement
/// committed (or failed closed).
#[derive(Clone, Debug)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub attempt_id: String,
    pub status: &'static str,
    pub terminal: Option<crate::execution_host::SessionReport>,
    pub queued_steers: usize,
    pub published_events: usize,
    pub last_activity_at_ms: u64,
}

/// Outcome of [`ExecutionHostPort::shutdown_until`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShutdownSummary {
    pub active: usize,
    pub joined: usize,
    pub detached: usize,
    pub detached_threads: Vec<String>,
}

/// The single resident-execution boundary.
pub trait ExecutionHostPort: Send + Sync {
    fn capability(&self) -> HostCapability;

    fn start(
        &self,
        request: StartRequest,
    ) -> Result<StartReceipt, crate::execution_host::HostError>;

    fn steer(
        &self,
        request: SteerRequest,
    ) -> Result<SteerReceipt, crate::execution_host::HostError>;

    fn abort(
        &self,
        request: AbortRequest,
    ) -> Result<AbortReceipt, crate::execution_host::HostError>;

    fn background_command(
        &self,
        request: BackgroundCommandRequest,
    ) -> Result<Value, crate::execution_host::HostError>;

    fn submit_event(
        &self,
        request: EventRequest,
    ) -> Result<Value, crate::execution_host::HostError>;

    fn status(
        &self,
        owner_user_id: u64,
        task_id: &str,
    ) -> Result<TaskSnapshot, crate::execution_host::HostError>;

    /// Cancel every active task with `reason` and join their threads. Returns
    /// the number of tasks that were still active. New starts are refused
    /// afterwards.
    fn shutdown(&self, reason: &str) -> usize;

    /// Cancel every active task with `reason` and wait until `deadline` for
    /// worker threads to exit, detaching any thread still running past
    /// `deadline`. New starts are refused afterwards.
    fn shutdown_until(&self, reason: &str, _deadline: std::time::Instant) -> ShutdownSummary {
        let active = self.shutdown(reason);
        ShutdownSummary {
            active,
            joined: active,
            detached: 0,
            detached_threads: Vec::new(),
        }
    }
}

/// Whether `operation` has a live implementation in this owner.
pub const fn is_supported(operation: Operation) -> bool {
    matches!(
        operation,
        Operation::Start
            | Operation::Steer
            | Operation::Abort
            | Operation::BackgroundCommand
            | Operation::Event
    )
}
