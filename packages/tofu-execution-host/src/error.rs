//! Typed failures of the resident execution boundary.
//!
//! Every refusal names the operation and the owner that refused it. Callers
//! render the stable `code` and HTTP status; nothing is downgraded to a
//! process-level fallback (in particular, no Python execution host is
//! spawned).

use std::fmt;

/// The stable owner string surfaced in boot reports and error details.
pub const OWNER: &str = "native-core";

/// A typed resident-execution refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    /// A request field is missing, empty or outside the contract bound.
    InvalidRequest {
        field: &'static str,
        detail: String,
    },
    /// The request owner is not positive.
    UnauthorizedOwner,
    /// No live task with this identity exists for the request owner.
    TaskNotFound { task_id: String },
    /// A different attempt of the same task is already running for this owner.
    TaskAlreadyRunning {
        task_id: String,
        running_attempt_id: String,
    },
    /// The same attempt already settled; the start is an idempotent replay.
    AlreadySettled {
        task_id: String,
        attempt_id: String,
        status: String,
    },
    /// The task exists but is no longer accepting the operation.
    TaskNotRunning { task_id: String, status: String },
    /// The operation is not implemented by this native owner.
    UnsupportedOperation {
        operation: &'static str,
        reason: String,
    },
    /// The host is draining and refuses new starts.
    ShuttingDown,
    /// The composition did not supply a provider route for the task.
    ProviderNotConfigured,
    /// The engine driver refused to build its ports for the task.
    LaunchFailed { detail: String },
    /// The OS rejected the task thread.
    ThreadSpawn { detail: String },
}

impl HostError {
    /// Stable machine code rendered in the API problem document.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest { .. } => "invalid_request",
            Self::UnauthorizedOwner => "unauthorized",
            Self::TaskNotFound { .. } => "task_not_found",
            Self::TaskAlreadyRunning { .. } => "task_already_running",
            Self::AlreadySettled { .. } => "task_already_settled",
            Self::TaskNotRunning { .. } => "task_not_running",
            Self::UnsupportedOperation { .. } => "execution_operation_unsupported",
            Self::ShuttingDown => "execution_host_shutting_down",
            Self::ProviderNotConfigured => "provider_not_configured",
            Self::LaunchFailed { .. } => "execution_launch_failed",
            Self::ThreadSpawn { .. } => "execution_thread_spawn_failed",
        }
    }

    /// HTTP status the refusal carries.
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidRequest { .. } | Self::ProviderNotConfigured => 400,
            Self::UnauthorizedOwner => 401,
            Self::TaskNotFound { .. } => 404,
            Self::TaskAlreadyRunning { .. } | Self::AlreadySettled { .. } => 409,
            Self::TaskNotRunning { .. } => 409,
            Self::UnsupportedOperation { .. } => 501,
            Self::ShuttingDown => 503,
            Self::LaunchFailed { .. } | Self::ThreadSpawn { .. } => 500,
        }
    }

    /// Short problem title.
    pub const fn title(&self) -> &'static str {
        match self {
            Self::InvalidRequest { .. } => "Invalid execution request",
            Self::UnauthorizedOwner => "Authentication required",
            Self::TaskNotFound { .. } => "Task not found",
            Self::TaskAlreadyRunning { .. } => "Task already running",
            Self::AlreadySettled { .. } => "Task already settled",
            Self::TaskNotRunning { .. } => "Task not running",
            Self::UnsupportedOperation { .. } => "Execution operation unsupported",
            Self::ShuttingDown => "Execution host shutting down",
            Self::ProviderNotConfigured => "Provider not configured",
            Self::LaunchFailed { .. } => "Execution launch failed",
            Self::ThreadSpawn { .. } => "Execution thread spawn failed",
        }
    }

    /// Human detail. Never contains a credential; provider configuration
    /// errors name the missing field, not its value.
    pub fn detail(&self) -> String {
        match self {
            Self::InvalidRequest { field, detail } => {
                format!("invalid `{field}`: {detail}")
            }
            Self::UnauthorizedOwner => {
                "resident execution requires a positive authenticated owner id".to_owned()
            }
            Self::TaskNotFound { task_id } => {
                format!("no live native execution task `{task_id}` is owned by this caller")
            }
            Self::TaskAlreadyRunning {
                task_id,
                running_attempt_id,
            } => format!(
                "task `{task_id}` is already running attempt `{running_attempt_id}`; \
                 abort it or address that attempt"
            ),
            Self::AlreadySettled {
                task_id,
                attempt_id,
                status,
            } => format!(
                "attempt `{attempt_id}` of task `{task_id}` already settled as `{status}`; \
                 the start is an idempotent replay"
            ),
            Self::TaskNotRunning { task_id, status } => {
                format!("task `{task_id}` is `{status}` and accepts no further live operation")
            }
            Self::UnsupportedOperation { operation, reason } => {
                format!("`{operation}` is not implemented by the native execution host: {reason}")
            }
            Self::ShuttingDown => {
                "the native execution host is draining; new starts are refused".to_owned()
            }
            Self::ProviderNotConfigured => {
                "the start request carries no provider route and this composition has no default \
                 provider base URL"
                    .to_owned()
            }
            Self::LaunchFailed { detail } => {
                format!("the native engine driver refused this task: {detail}")
            }
            Self::ThreadSpawn { detail } => {
                format!("the resident execution thread could not start: {detail}")
            }
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code(), self.detail())
    }
}

impl std::error::Error for HostError {}
