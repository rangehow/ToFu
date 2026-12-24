//! Structured error types returned by `tofu-project` RPC and CLI entry points.

use serde_json::{json, Map, Value};
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct AcceptanceRefusedError {
    pub code: String,
    pub message: String,
    pub details: Value,
    pub recovery: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProjectError {
    Value(String),
    Type(String),
    Key(String),
    Runtime(String),
    Permission(String),
    Aborted(String),
    GlobPattern(String),
    ShellStructureUnknown {
        reason: String,
        offset: usize,
    },
    WorkspaceBusy(String),
    ProjectDispatch(String),
    AcceptanceRefused(Box<AcceptanceRefusedError>),
    PublicationRefused {
        reason: String,
        recovery: String,
    },
    /// The running binary cannot contain the landing behavior its own source
    /// promises, so acting would publish with pre-fix code.
    ToolStale {
        message: String,
        details: Value,
    },
    ToolchainRegistry(String),
    WorkspacePolicy(String),
    Intent(String),
    FileReceipt(String),
    AbsPathDenied(String),
    OutsideWorkspace {
        message: String,
        path: String,
    },
    FileNotFound(String),
    Os(String),
}

impl ProjectError {
    pub fn value(msg: impl Into<String>) -> Self {
        Self::Value(msg.into())
    }

    pub fn type_err(msg: impl Into<String>) -> Self {
        Self::Type(msg.into())
    }

    pub fn key(msg: impl Into<String>) -> Self {
        Self::Key(msg.into())
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }

    pub fn os(msg: impl Into<String>) -> Self {
        Self::Os(msg.into())
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::FileNotFound(msg.into())
    }

    pub fn permission(msg: impl Into<String>) -> Self {
        Self::Permission(msg.into())
    }

    pub fn aborted(msg: impl Into<String>) -> Self {
        Self::Aborted(msg.into())
    }

    pub fn glob_pattern(msg: impl Into<String>) -> Self {
        Self::GlobPattern(msg.into())
    }

    pub fn shell_unknown(reason: impl Into<String>, offset: usize) -> Self {
        Self::ShellStructureUnknown {
            reason: reason.into(),
            offset,
        }
    }

    pub fn workspace_busy(msg: impl Into<String>) -> Self {
        Self::WorkspaceBusy(msg.into())
    }

    pub fn project_dispatch(msg: impl Into<String>) -> Self {
        Self::ProjectDispatch(msg.into())
    }

    pub fn acceptance_refused(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Value,
        recovery: impl Into<String>,
    ) -> Self {
        Self::AcceptanceRefused(Box::new(AcceptanceRefusedError {
            code: code.into(),
            message: message.into(),
            details,
            recovery: recovery.into(),
        }))
    }

    pub fn publication_refused(reason: impl Into<String>, recovery: impl Into<String>) -> Self {
        Self::PublicationRefused {
            reason: reason.into(),
            recovery: recovery.into(),
        }
    }

    pub fn tool_stale(message: impl Into<String>, details: Value) -> Self {
        Self::ToolStale {
            message: message.into(),
            details,
        }
    }

    pub fn toolchain_registry(msg: impl Into<String>) -> Self {
        Self::ToolchainRegistry(msg.into())
    }

    pub fn workspace_policy(msg: impl Into<String>) -> Self {
        Self::WorkspacePolicy(msg.into())
    }

    pub fn intent(msg: impl Into<String>) -> Self {
        Self::Intent(msg.into())
    }

    pub fn file_receipt(msg: impl Into<String>) -> Self {
        Self::FileReceipt(msg.into())
    }

    pub fn abs_path_denied(msg: impl Into<String>) -> Self {
        Self::AbsPathDenied(msg.into())
    }

    pub fn outside_workspace(message: impl Into<String>, path: impl Into<String>) -> Self {
        Self::OutsideWorkspace {
            message: message.into(),
            path: path.into(),
        }
    }

    pub fn error_type(&self) -> &'static str {
        match self {
            Self::Value(_) => "ValueError",
            Self::Type(_) => "TypeError",
            Self::Key(_) => "KeyError",
            Self::Runtime(_) => "RuntimeError",
            Self::Permission(_) => "PermissionError",
            Self::Aborted(_) => "AbortedError",
            Self::GlobPattern(_) => "GlobPatternError",
            Self::ShellStructureUnknown { .. } => "ShellStructureUnknown",
            Self::WorkspaceBusy(_) => "WorkspaceBusyError",
            Self::ProjectDispatch(_) => "ProjectDispatchError",
            Self::AcceptanceRefused(_) => "AcceptanceRefused",
            Self::PublicationRefused { .. } => "PublicationRefused",
            Self::ToolStale { .. } => "ToolStale",
            Self::ToolchainRegistry(_) => "ToolchainRegistryError",
            Self::WorkspacePolicy(_) => "WorkspacePolicyError",
            Self::Intent(_) => "IntentError",
            Self::FileReceipt(_) => "FileReceiptError",
            Self::AbsPathDenied(_) => "AbsPathDenied",
            Self::OutsideWorkspace { .. } => "OutsideWorkspaceError",
            Self::FileNotFound(_) => "FileNotFoundError",
            Self::Os(_) => "OSError",
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type().into()));
        obj.insert("error".into(), Value::String(self.to_string()));
        match self {
            Self::ShellStructureUnknown { reason, offset } => {
                obj.insert("reason".into(), Value::String(reason.clone()));
                obj.insert("offset".into(), json!(*offset));
            }
            Self::AcceptanceRefused(err) => {
                obj.insert("code".into(), Value::String(err.code.clone()));
                obj.insert("details".into(), err.details.clone());
                obj.insert("recovery".into(), Value::String(err.recovery.clone()));
            }
            Self::PublicationRefused { reason, recovery } => {
                obj.insert("reason".into(), Value::String(reason.clone()));
                obj.insert("recovery".into(), Value::String(recovery.clone()));
            }
            Self::ToolStale { message, details } => {
                obj.insert("reason".into(), Value::String(message.clone()));
                obj.insert("details".into(), details.clone());
                obj.insert(
                    "rebuild".into(),
                    Value::String(crate::landing_source_pin::REBUILD.to_owned()),
                );
            }
            Self::OutsideWorkspace { path, .. } => {
                obj.insert("path".into(), Value::String(path.clone()));
            }
            _ => {}
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| json!({"ok": false, "error": self.to_string()}).to_string())
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(m)
            | Self::Type(m)
            | Self::Key(m)
            | Self::Runtime(m)
            | Self::Permission(m)
            | Self::Aborted(m)
            | Self::GlobPattern(m)
            | Self::WorkspaceBusy(m)
            | Self::ProjectDispatch(m)
            | Self::ToolchainRegistry(m)
            | Self::WorkspacePolicy(m)
            | Self::Intent(m)
            | Self::FileReceipt(m)
            | Self::AbsPathDenied(m)
            | Self::FileNotFound(m)
            | Self::Os(m) => f.write_str(m),
            Self::ShellStructureUnknown { reason, offset } => {
                write!(f, "{reason} at offset {offset}")
            }
            Self::AcceptanceRefused(err) => f.write_str(&err.message),
            Self::PublicationRefused { reason, .. } => {
                write!(f, "Publication cannot start: {reason}")
            }
            Self::ToolStale { message, .. } => write!(
                f,
                "tool-stale: landings would run pre-fix behavior; {message}; rebuild with: {}",
                crate::landing_source_pin::REBUILD
            ),
            Self::OutsideWorkspace { message, .. } => f.write_str(message),
        }
    }
}

impl From<std::io::Error> for ProjectError {
    fn from(e: std::io::Error) -> Self {
        Self::Os(e.to_string())
    }
}

impl std::error::Error for ProjectError {}

pub type ProjectResult<T> = Result<T, ProjectError>;
