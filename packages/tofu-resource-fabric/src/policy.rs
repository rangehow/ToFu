//! Placement policy and operation classes.
//!
//! The policy is the user's (or the planner's) constraint; placement never
//! widens it. In particular a write or an environment-bound execution is
//! refused under `any_eligible`: a node that goes offline must not silently
//! move a modification to another machine.

use crate::capability::Capability;
use crate::error::{codes, FabricError, Result};
use crate::ids::NodeId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum PlacementMode {
    /// Must run on the named node.
    Pinned,
    /// Must run where the workspace resource lives (the default).
    #[default]
    WorkspaceAffinity,
    /// Prefer nodes granting a capability; still hard-filter the rest.
    Preferred,
    /// Any eligible resource. Inference and stateless reads only.
    AnyEligible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Read,
    Write,
    Execute,
    Infer,
    ServiceInvoke,
}

impl OperationKind {
    /// Operations whose effect is bound to a concrete filesystem and
    /// environment. These may not be relocated by scoring.
    pub fn is_location_bound(self) -> bool {
        matches!(self, Self::Write | Self::Execute)
    }

    pub fn is_side_effecting(self) -> bool {
        matches!(self, Self::Write | Self::Execute | Self::ServiceInvoke)
    }

    pub fn required_capability(self) -> Option<Capability> {
        match self {
            Self::Read => Some(crate::capability::capability(
                crate::capability::WORKSPACE_READ,
            )),
            Self::Write => Some(crate::capability::capability(
                crate::capability::WORKSPACE_WRITE,
            )),
            Self::Execute => Some(crate::capability::capability(
                crate::capability::WORKSPACE_EXEC,
            )),
            Self::Infer => Some(crate::capability::capability(
                crate::capability::MODEL_INVOKE,
            )),
            Self::ServiceInvoke => Some(crate::capability::capability(
                crate::capability::SERVICE_INVOKE,
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementPolicy {
    #[serde(default)]
    pub mode: PlacementMode,
    /// Required when `mode == pinned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<NodeId>,
    /// Required when `mode == preferred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<Capability>,
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        Self {
            mode: PlacementMode::WorkspaceAffinity,
            node_id: None,
            capability: None,
        }
    }
}

impl PlacementPolicy {
    pub fn validate(&self) -> Result<()> {
        match self.mode {
            PlacementMode::Pinned if self.node_id.is_none() => Err(FabricError::new(
                codes::INVALID,
                "pinned placement requires node_id",
            )),
            PlacementMode::Preferred if self.capability.is_none() => Err(FabricError::new(
                codes::INVALID,
                "preferred placement requires capability",
            )),
            _ => Ok(()),
        }
    }

    pub fn allows_relocation_for(&self, operation: OperationKind) -> bool {
        !operation.is_location_bound()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_cannot_relocate_but_inference_can() {
        let any = PlacementPolicy {
            mode: PlacementMode::AnyEligible,
            node_id: None,
            capability: None,
        };
        assert!(!any.allows_relocation_for(OperationKind::Write));
        assert!(!any.allows_relocation_for(OperationKind::Execute));
        assert!(any.allows_relocation_for(OperationKind::Read));
        assert!(any.allows_relocation_for(OperationKind::Infer));
    }

    #[test]
    fn pinned_requires_a_node() {
        let policy = PlacementPolicy {
            mode: PlacementMode::Pinned,
            node_id: None,
            capability: None,
        };
        let err = policy.validate().unwrap_err();
        assert_eq!(err.code, codes::INVALID);
        assert_eq!(err.message, "pinned placement requires node_id");

        let pref = PlacementPolicy {
            mode: PlacementMode::Preferred,
            node_id: None,
            capability: None,
        };
        let pref_err = pref.validate().unwrap_err();
        assert_eq!(pref_err.code, codes::INVALID);
        assert_eq!(pref_err.message, "preferred placement requires capability");
    }
}
