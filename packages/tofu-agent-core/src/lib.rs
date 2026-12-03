//! Pure-Rust agent-core domain engine for ToFu (Phase 5).
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and strict
//! Design Principle 3 compliance (zero CPU/RAM-sized worker caps or concurrency
//! semaphores).

#![forbid(unsafe_code)]

pub mod archive_policy;
pub mod budget;
pub mod budget_ops;
pub mod budget_state;
pub mod clock_delivery;
pub mod direct_stream;
pub mod events;
pub mod fair_lane;
pub mod frontier;
pub mod limits;
pub mod native_controllers;
pub mod native_protocol;
pub mod policy;
pub mod progress;
pub mod push;
pub mod push_bus;
pub mod push_front_door;
pub mod push_hub;
pub mod rpc;
pub mod run_contract;
pub mod runtime_helpers;
pub mod session;
pub mod task_runtime;
pub mod worker_pool;

/// Crate version reported by `tofu-agent-core-cli --version` and `version` RPC.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Structured error returned by pure-Rust domain routines and mapped cleanly
/// across the JSON-lines RPC boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreError {
    pub error_type: &'static str,
    pub message: String,
    pub code: String,
}

impl CoreError {
    pub fn value(msg: impl Into<String>) -> Self {
        Self {
            error_type: "ValueError",
            message: msg.into(),
            code: String::new(),
        }
    }

    pub fn type_err(msg: impl Into<String>) -> Self {
        Self {
            error_type: "TypeError",
            message: msg.into(),
            code: String::new(),
        }
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self {
            error_type: "RuntimeError",
            message: msg.into(),
            code: String::new(),
        }
    }

    pub fn typed(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            error_type,
            message: msg.into(),
            code: String::new(),
        }
    }

    pub fn with_code(
        error_type: &'static str,
        code: impl Into<String>,
        msg: impl Into<String>,
    ) -> Self {
        Self {
            error_type,
            message: msg.into(),
            code: code.into(),
        }
    }

    pub fn to_response_map(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), serde_json::Value::Bool(false));
        obj.insert(
            "error".into(),
            serde_json::Value::String(self.message.clone()),
        );
        obj.insert(
            "error_type".into(),
            serde_json::Value::String(self.error_type.to_owned()),
        );
        if !self.code.is_empty() {
            obj.insert("code".into(), serde_json::Value::String(self.code.clone()));
        }
        obj
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&serde_json::Value::Object(self.to_response_map()))
            .unwrap_or_else(|_| self.message.clone())
    }
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.error_type, self.message)
    }
}

impl std::error::Error for CoreError {}
