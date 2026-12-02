//! Structured error types for `tofu-paper` pure-Rust APIs and JSONL RPC.

use serde_json::{Map, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub struct PaperErrorInner {
    pub error_type: &'static str,
    pub message: String,
    pub code: Option<String>,
    pub detail: Option<Map<String, Value>>,
}

#[derive(Debug, Clone)]
pub struct PaperError(Box<PaperErrorInner>);

impl std::ops::Deref for PaperError {
    type Target = PaperErrorInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PaperError {
    fn from_inner(inner: PaperErrorInner) -> Self {
        Self(Box::new(inner))
    }

    pub fn value_error(message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "ValueError",
            message: message.into(),
            code: None,
            detail: None,
        })
    }

    pub fn type_error(message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "TypeError",
            message: message.into(),
            code: None,
            detail: None,
        })
    }

    pub fn key_error(message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "KeyError",
            message: message.into(),
            code: None,
            detail: None,
        })
    }

    pub fn runtime_error(message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "RuntimeError",
            message: message.into(),
            code: None,
            detail: None,
        })
    }

    pub fn build_error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "BuildError",
            message: message.into(),
            code: Some(code.into()),
            detail: None,
        })
    }

    pub fn script_parse_error(message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "ScriptParseError",
            message: message.into(),
            code: None,
            detail: None,
        })
    }

    pub fn arxiv_query_syntax_error(message: impl Into<String>) -> Self {
        Self::from_inner(PaperErrorInner {
            error_type: "ArxivQuerySyntaxError",
            message: message.into(),
            code: None,
            detail: None,
        })
    }

    pub fn to_response_map(&self) -> Map<String, Value> {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_type".into(), Value::String(self.error_type.into()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(ref code) = self.code {
            obj.insert("code".into(), Value::String(code.clone()));
        }
        if let Some(ref detail) = self.detail {
            obj.insert("detail".into(), Value::Object(detail.clone()));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

impl fmt::Display for PaperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ref code) = self.code {
            write!(f, "{}[{}]: {}", self.error_type, code, self.message)
        } else {
            write!(f, "{}: {}", self.error_type, self.message)
        }
    }
}

impl std::error::Error for PaperError {}

pub type PaperResult<T> = Result<T, PaperError>;
