//! Agent-round engine port.
//!
//! The resident multi-round loop is owned by `tofu-execution-host`
//! ([`crate::native_execution`]), which drives `tofu-core-rs::engine::session`
//! directly. This narrower port is the composition's single-round engine
//! boundary and is intentionally **not** composed: there is no separate
//! production round surface, so it reports `engine_not_composed` instead of
//! pretending the resident host and a per-round engine are the same owner.
//!
//! The port is intentionally narrower than [`ExecutionPort`](crate::execution):
//! execution owns task admission/steering; an engine owns one model round. A
//! future production engine implements [`EnginePort`], and the composition
//! reports it as available only then.

/// Who owns one agent/model round for this process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EngineOwner {
    /// The `tofu-core-rs` engine. The resident multi-round host composes its
    /// session loop directly; this single-round port is not used by it.
    TofuCoreRsPrototype,
    /// The retained resident Python agent loop.
    ResidentPythonAgent,
}

impl EngineOwner {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TofuCoreRsPrototype => "tofu-core-rs",
            Self::ResidentPythonAgent => "resident-python-agent",
        }
    }
}

/// Truth surfaced in the boot report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineCapability {
    pub available: bool,
    pub owner: EngineOwner,
    pub reason: &'static str,
}

/// One round request. Fields are the minimum identity an engine needs to bind
/// durable events; no prompt or tool payload is copied here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineRoundRequest {
    pub conversation_id: String,
    pub turn_id: String,
}

/// A round accepted by a native engine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineRoundReceipt {
    pub accepted: bool,
}

/// Typed refusal while no production engine exists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EngineError {
    EvidencePrototypeOnly,
}

impl EngineError {
    pub const fn code(&self) -> &'static str {
        "engine_not_composed"
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EvidencePrototypeOnly => write!(
                formatter,
                "the composition has no single-round engine owner; resident multi-round execution \
                 is composed separately through tofu-execution-host"
            ),
        }
    }
}

impl std::error::Error for EngineError {}

/// One agent-round engine boundary.
pub trait EnginePort: Send + Sync {
    fn capability(&self) -> EngineCapability;

    fn run_round(&self, request: EngineRoundRequest) -> Result<EngineRoundReceipt, EngineError>;
}

/// The honest default: no production engine is composed.
pub struct UnavailableEngine;

pub const ENGINE_REASON: &str =
    "the composition has no single-round engine owner; resident multi-round execution is \
     composed separately through tofu-execution-host";

impl EnginePort for UnavailableEngine {
    fn capability(&self) -> EngineCapability {
        EngineCapability {
            available: false,
            owner: EngineOwner::TofuCoreRsPrototype,
            reason: ENGINE_REASON,
        }
    }

    fn run_round(&self, _request: EngineRoundRequest) -> Result<EngineRoundReceipt, EngineError> {
        Err(EngineError::EvidencePrototypeOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_engine_reports_the_prototype_boundary() {
        let engine = UnavailableEngine;
        let capability = engine.capability();
        assert!(!capability.available);
        assert_eq!(capability.owner, EngineOwner::TofuCoreRsPrototype);
        assert!(capability.reason.contains("tofu-execution-host"));
        let error = engine
            .run_round(EngineRoundRequest {
                conversation_id: "c1".to_owned(),
                turn_id: "t1".to_owned(),
            })
            .unwrap_err();
        assert_eq!(error.code(), "engine_not_composed");
    }
}
