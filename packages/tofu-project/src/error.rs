//! Structured error types returned by `tofu-project` RPC and CLI entry points.

use serde_json::{json, Map, Value};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectError {
    Value(String),
    Type(String),
    Key(String),
    Runtime(String),
    GlobPattern(String),
    ShellStructureUnknown { reason: String, offset: usize },
    WorkspaceBusy(String),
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

    pub fn error_type(&self) -> &'static str {
        match self {
            Self::Value(_) => "ValueError",
            Self::Type(_) => "TypeError",
            Self::Key(_) => "KeyError",
            Self::Runtime(_) => "RuntimeError",
            Self::GlobPattern(_) => "GlobPatternError",
            Self::ShellStructureUnknown { .. } => "ShellStructureUnknown",
            Self::WorkspaceBusy(_) => "WorkspaceBusyError",
        }
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type().into()));
        obj.insert("error".into(), Value::String(self.to_string()));
        if let Self::ShellStructureUnknown { reason, offset } = self {
            obj.insert("reason".into(), Value::String(reason.clone()));
            obj.insert("offset".into(), json!(*offset));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| format!("{{\"ok\":false,\"error\":\"{self}\"}}"))
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(m)
            | Self::Type(m)
            | Self::Key(m)
            | Self::Runtime(m)
            | Self::GlobPattern(m)
            | Self::WorkspaceBusy(m) => f.write_str(m),
            Self::ShellStructureUnknown { reason, offset } => {
                write!(f, "{reason} at offset {offset}")
            }
        }
    }
}

impl std::error::Error for ProjectError {}

pub type ProjectResult<T> = Result<T, ProjectError>;
