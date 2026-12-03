//! Resident task-execution port and the HTTP gate.
//!
//! The native front claims the storage-backed API surface, and several domains
//! (single-turn LLM calls, paper pipelines, media inspection) execute directly
//! in Rust. The resident multi-round tool loop is owned by
//! `tofu-execution-host`, which drives the `tofu-core-rs` engine in-process
//! and is composed below by [`crate::composition`]. This module remains the
//! explicit boundary: [`ExecutionPort`] lets the composition decide before a
//! route consumes a body, and [`ExecutionGate`] turns a refusal into a typed
//! RFC 7807 problem instead of an ambiguous `404` fallthrough.
//!
//! [`UnavailableExecution`] is the honest default for a composition without
//! the native owner: it refuses with [`ExecutionError::HostNotComposed`]
//! (`503 execution_host_unavailable`) and spawns nothing. The composed native
//! owner admits start/abort, returns a typed
//! [`ExecutionError::UnsupportedOperation`] (`501`) for the remaining
//! execution routes, and never falls back to Python.

use std::sync::Arc;

use http::{Method, StatusCode};
use serde_json::Value;
use tofu_front_host::{RequestGate, RequestRefusal};

/// Who owns live task execution for this process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionOwner {
    /// The retained resident Python execution host.
    ResidentPythonHost,
    /// A future native executor (`tofu-core-rs` or its successor).
    NativeCore,
}

impl ExecutionOwner {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResidentPythonHost => "resident-python-execution-host",
            Self::NativeCore => "native-core",
        }
    }
}

/// Capability truth surfaced in the boot report and the gate detail.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionCapability {
    pub available: bool,
    pub owner: ExecutionOwner,
    pub reason: &'static str,
}

/// One execution start/steer/abort request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionRequest {
    pub method: Method,
    pub path: String,
    /// Authenticated owner when the request reached a route. `None` at the
    /// pre-route gate.
    pub owner_user_id: Option<u64>,
    /// Parsed JSON body for a submit, never consumed by `preflight`.
    pub body: Option<Value>,
}

/// Typed refusal when no resident execution host is composed, or when the
/// composed owner does not implement the requested operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecutionError {
    HostNotComposed {
        endpoint: String,
        owner: ExecutionOwner,
        reason: &'static str,
    },
    UnsupportedOperation {
        endpoint: String,
        owner: ExecutionOwner,
        reason: &'static str,
    },
    NativeRefusal {
        endpoint: String,
        status: StatusCode,
        code: String,
        detail: String,
    },
}

impl ExecutionError {
    pub fn code(&self) -> &str {
        match self {
            Self::HostNotComposed { .. } => "execution_host_unavailable",
            Self::UnsupportedOperation { .. } => "execution_operation_unsupported",
            Self::NativeRefusal { code, .. } => code,
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            Self::HostNotComposed { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::UnsupportedOperation { .. } => StatusCode::NOT_IMPLEMENTED,
            Self::NativeRefusal { status, .. } => *status,
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::HostNotComposed { .. } => "Execution host unavailable",
            Self::UnsupportedOperation { .. } => "Execution operation unsupported",
            Self::NativeRefusal { .. } => "Execution request refused",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::HostNotComposed {
                endpoint,
                owner,
                reason,
            } => format!(
                "`{endpoint}` starts or steers live task execution. This Rust-only \
                 composition has no resident execution host (owner: {}): {reason}. \
                 The request was refused before any route ran and no Python child \
                 was spawned.",
                owner.as_str()
            ),
            Self::UnsupportedOperation {
                endpoint,
                owner,
                reason,
            } => format!(
                "`{endpoint}` is not supported by the composed resident execution owner \
                 (owner: {}): {reason}. No Python execution host was spawned.",
                owner.as_str()
            ),
            Self::NativeRefusal {
                endpoint, detail, ..
            } => format!("`{endpoint}` was refused by the native execution owner: {detail}"),
        }
    }
}

impl std::fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail())
    }
}

impl std::error::Error for ExecutionError {}

/// A submitted execution request accepted by a native executor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionReceipt {
    pub task_id: String,
    pub accepted: bool,
}

/// The explicit resident-execution boundary.
pub trait ExecutionPort: Send + Sync {
    fn capability(&self) -> ExecutionCapability;

    /// Decide whether this process can start/steer the request **before** a
    /// route consumes the body or writes durable state.
    fn preflight(&self, request: &ExecutionRequest) -> Result<(), ExecutionError>;

    /// Hand a preflighted request to the native executor.
    fn submit(&self, request: ExecutionRequest) -> Result<ExecutionReceipt, ExecutionError>;

    /// Cancel active work and stop accepting starts. The default is a no-op
    /// for a port that owns no live task.
    fn shutdown(&self) {}
}

/// The honest default: execution remains with the resident Python host.
pub struct UnavailableExecution;

pub const RESIDENT_HOST_REASON: &str =
    "this composition did not compose the native resident execution host; the retained Python \
     execution host is not spawned as a fallback in this process";

impl ExecutionPort for UnavailableExecution {
    fn capability(&self) -> ExecutionCapability {
        ExecutionCapability {
            available: false,
            owner: ExecutionOwner::ResidentPythonHost,
            reason: RESIDENT_HOST_REASON,
        }
    }

    fn preflight(&self, request: &ExecutionRequest) -> Result<(), ExecutionError> {
        Err(ExecutionError::HostNotComposed {
            endpoint: format!("{} {}", request.method, request.path),
            owner: ExecutionOwner::ResidentPythonHost,
            reason: RESIDENT_HOST_REASON,
        })
    }

    fn submit(&self, request: ExecutionRequest) -> Result<ExecutionReceipt, ExecutionError> {
        self.preflight(&request).and_then(|()| {
            Err(ExecutionError::HostNotComposed {
                endpoint: format!("{} {}", request.method, request.path),
                owner: ExecutionOwner::ResidentPythonHost,
                reason: RESIDENT_HOST_REASON,
            })
        })
    }
}

/// Routes that start or steer resident work. `{name}` matches exactly one
/// non-empty path segment; literals match exactly. Keep this list to execution
/// owners: storage-only mutations must pass through to the native routes.
const EXECUTION_ROUTES: &[(&str, &str)] = &[
    ("POST", "/api/v4/tasks/start"),
    ("POST", "/api/v4/tasks/{task_id}/abort"),
    ("POST", "/api/v4/tasks/{task_id}/tool_result"),
    ("POST", "/api/v4/orchestrations/run"),
    ("POST", "/api/v4/orchestrations/tasks"),
    ("POST", "/api/v4/chat/abort/{task_id}"),
    ("POST", "/api/v4/chat/interrupt-command/{task_id}"),
    ("POST", "/api/v4/chat/background-command/{task_id}"),
    ("POST", "/api/v4/chat/stdin-response"),
    ("POST", "/api/v4/chat/human-response"),
    ("POST", "/api/v4/scheduler/tasks/{task_id}/trigger"),
    ("POST", "/api/v4/timer/{timer_id}/trigger"),
    ("POST", "/api/v4/channels/outbox/{item_id}/approve"),
    ("POST", "/api/v4/motion/videos"),
    (
        "POST",
        "/api/v4/motion/videos/{task_id}/scenes/{scene_id}/regen",
    ),
    (
        "POST",
        "/api/v4/motion/videos/{task_id}/scenes/{scene_id}/edit",
    ),
    (
        "POST",
        "/api/v4/motion/videos/{task_id}/scenes/{scene_id}/revert",
    ),
    ("POST", "/api/v4/motion/videos/{task_id}/subtitle-style"),
    ("POST", "/api/v4/project/coordination/assignments/dispatch"),
    ("POST", "/api/v4/project/coordination/batches/dispatch"),
    ("POST", "/api/v4/research/actions/{task_id}/resume"),
    ("POST", "/api/v4/research/records/{task_id}/resume"),
    ("POST", "/api/v4/swarm/abort/{task_id}"),
    (
        "POST",
        "/api/v4/swarm/runs/{swarm_id}/agents/{agent_id}/stop",
    ),
];

/// Whether `method path` starts or steers resident execution.
pub fn is_execution_request(method: &Method, path: &str) -> bool {
    EXECUTION_ROUTES.iter().any(|(expected_method, pattern)| {
        method.as_str() == *expected_method && pattern_matches(pattern, path)
    })
}

fn pattern_matches(pattern: &str, path: &str) -> bool {
    let mut pattern_segments = pattern.split('/');
    let mut path_segments = path.split('/');
    loop {
        match (pattern_segments.next(), path_segments.next()) {
            (None, None) => return true,
            (Some(pattern), Some(segment)) => {
                let is_parameter =
                    pattern.starts_with('{') && pattern.ends_with('}') && pattern.len() > 2;
                if is_parameter {
                    if segment.is_empty() {
                        return false;
                    }
                } else if pattern != segment {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// The HTTP gate installed into `tofu-front-host`.
pub struct ExecutionGate {
    port: Arc<dyn ExecutionPort>,
}

impl ExecutionGate {
    pub fn new(port: Arc<dyn ExecutionPort>) -> Arc<Self> {
        Arc::new(Self { port })
    }

    pub fn port(&self) -> &Arc<dyn ExecutionPort> {
        &self.port
    }
}

impl RequestGate for ExecutionGate {
    fn refuse(&self, method: &Method, path: &str) -> Option<RequestRefusal> {
        if !is_execution_request(method, path) {
            return None;
        }
        let request = ExecutionRequest {
            method: method.clone(),
            path: path.to_owned(),
            owner_user_id: None,
            body: None,
        };
        match self.port.preflight(&request) {
            Ok(()) => None,
            Err(error) => Some(RequestRefusal::new(
                error.status(),
                error.code(),
                error.title(),
                error.detail(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable_gate() -> Arc<ExecutionGate> {
        ExecutionGate::new(Arc::new(UnavailableExecution))
    }

    #[test]
    fn matches_resident_execution_routes_only() {
        for (method, path) in [
            ("POST", "/api/v4/tasks/start"),
            ("POST", "/api/v4/tasks/task-1/abort"),
            ("POST", "/api/v4/tasks/task-1/tool_result"),
            ("POST", "/api/v4/orchestrations/run"),
            ("POST", "/api/v4/orchestrations/tasks"),
            ("POST", "/api/v4/chat/abort/task-1"),
            ("POST", "/api/v4/chat/stdin-response"),
            ("POST", "/api/v4/scheduler/tasks/t1/trigger"),
            ("POST", "/api/v4/timer/t1/trigger"),
            ("POST", "/api/v4/channels/outbox/item/approve"),
            ("POST", "/api/v4/motion/videos"),
            ("POST", "/api/v4/motion/videos/v1/scenes/s1/regen"),
            ("POST", "/api/v4/project/coordination/batches/dispatch"),
            ("POST", "/api/v4/research/actions/t1/resume"),
            ("POST", "/api/v4/swarm/abort/t1"),
        ] {
            assert!(
                is_execution_request(&Method::from_bytes(method.as_bytes()).unwrap(), path),
                "{method} {path} must be execution-gated"
            );
        }
        for (method, path) in [
            ("GET", "/api/v4/tasks/start"),
            ("POST", "/api/v4/tasks/start/extra"),
            ("POST", "/api/v4/folders"),
            ("POST", "/api/v4/paper/translate/start"),
            ("POST", "/api/v4/paper/report/start"),
            ("POST", "/api/v4/chat/completions"),
            ("POST", "/api/v4/chat/autopilot/kick"),
            ("DELETE", "/api/v4/tasks/task-1"),
            ("GET", "/api/v4/tasks/task-1"),
        ] {
            assert!(
                !is_execution_request(&Method::from_bytes(method.as_bytes()).unwrap(), path),
                "{method} {path} must keep its native/storage route"
            );
        }
    }

    #[test]
    fn gate_refuses_with_typed_503() {
        let gate = unavailable_gate();
        let refusal = gate
            .refuse(&Method::POST, "/api/v4/tasks/start")
            .expect("unavailable execution refuses");
        assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refusal.code, "execution_host_unavailable");
        assert!(refusal.detail.contains("no Python child was spawned"));
        assert!(refusal
            .detail
            .contains("did not compose the native resident execution host"));
    }

    #[test]
    fn gate_leaves_storage_routes_alone() {
        let gate = unavailable_gate();
        assert!(gate.refuse(&Method::POST, "/api/v4/folders").is_none());
        assert!(gate
            .refuse(&Method::POST, "/api/v4/paper/translate/start")
            .is_none());
        assert!(gate.refuse(&Method::GET, "/api/v4/tasks/start").is_none());
    }

    struct AvailableExecution;

    impl ExecutionPort for AvailableExecution {
        fn capability(&self) -> ExecutionCapability {
            ExecutionCapability {
                available: true,
                owner: ExecutionOwner::NativeCore,
                reason: "test executor",
            }
        }

        fn preflight(&self, _request: &ExecutionRequest) -> Result<(), ExecutionError> {
            Ok(())
        }

        fn submit(&self, request: ExecutionRequest) -> Result<ExecutionReceipt, ExecutionError> {
            Ok(ExecutionReceipt {
                task_id: request.path,
                accepted: true,
            })
        }
    }

    #[test]
    fn gate_admits_when_the_port_is_available() {
        let gate = ExecutionGate::new(Arc::new(AvailableExecution));
        assert!(gate.refuse(&Method::POST, "/api/v4/tasks/start").is_none());
    }
}
