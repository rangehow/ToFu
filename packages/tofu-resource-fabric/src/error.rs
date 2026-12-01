//! Stable, model-visible refusals.
//!
//! A refusal always names a machine code, a short message and the concrete
//! reasons that produced it. Callers (the CLI boundary, tests, the Home's
//! projection glue) map the code; they never parse the message.

use std::fmt;

pub type Result<T> = std::result::Result<T, FabricError>;

/// Machine codes shared by the JSON boundary and the Rust callers.
pub mod codes {
    pub const INVALID: &str = "invalid_request";
    pub const UNKNOWN_NODE: &str = "unknown_node";
    pub const UNKNOWN_RESOURCE: &str = "unknown_resource";
    pub const UNKNOWN_WORKSPACE: &str = "unknown_workspace";
    pub const UNKNOWN_ALIAS: &str = "unknown_workspace_alias";
    pub const UNKNOWN_SERVICE: &str = "unknown_service";
    pub const UNKNOWN_STEP: &str = "unknown_step";
    pub const DUPLICATE: &str = "duplicate_identity";
    pub const CAPABILITY_MISSING: &str = "capability_missing";
    pub const NO_ACCESS_PATH: &str = "no_access_path";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const REVOKED: &str = "revoked";
    pub const NODE_OFFLINE: &str = "node_offline";
    pub const SERVICE_UNHEALTHY: &str = "service_unhealthy";
    pub const PATH_ESCAPE: &str = "path_escape";
    pub const PATH_INVALID: &str = "path_invalid";
    pub const WRITE_REQUIRES_AFFINITY: &str = "write_requires_affinity";
    pub const VERSION_CONFLICT: &str = "version_conflict";
    pub const VERSION_UNKNOWN: &str = "version_unknown";
    pub const NO_CANDIDATE: &str = "no_eligible_resource";
    pub const INVALID_PLAN: &str = "invalid_plan";
    pub const CYCLE: &str = "cycle";
    pub const STEP_BLOCKED: &str = "step_blocked";
    pub const CONTRACT: &str = "contract_violation";
    pub const MANIFEST_RESYNC_REQUIRED: &str = "manifest_resync_required";
    pub const SECRET_FORBIDDEN: &str = "secret_forbidden";
    pub const POLICY_DENIED: &str = "policy_denied";
    pub const DATA_RESIDENCY_DENIED: &str = "data_residency_denied";
    pub const AUTH_REQUIRED: &str = "auth_required";
    pub const TRANSITIVE_DENIED: &str = "transitive_sharing_denied";
    pub const NETWORK_UNAVAILABLE: &str = "network_unavailable";
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FabricError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

impl FabricError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            reasons: Vec::new(),
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reasons.push(reason.into());
        self
    }

    pub fn with_reasons<I, S>(mut self, reasons: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.reasons.extend(reasons.into_iter().map(Into::into));
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(codes::INVALID, message)
    }
}

impl fmt::Display for FabricError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if !self.reasons.is_empty() {
            write!(f, " ({})", self.reasons.join("; "))?;
        }
        Ok(())
    }
}

impl std::error::Error for FabricError {}
