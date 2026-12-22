//! Capability names and the effective-capability rule.
//!
//! A resource publishes three sets: what its owner declared, what the user
//! granted, and what is available right now. The Agent may use only their
//! intersection:
//!
//! `C_effective = C_declared ∩ C_granted ∩ C_available`
//!
//! Grant checking is separate from inventory projection: a node reporting a
//! capability never grants it. See `domain::Grant`.

use crate::error::{codes, FabricError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// One operation a resource can perform for the Agent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Capability(String);

impl Capability {
    pub fn parse(text: impl Into<String>) -> Result<Self> {
        let text = text.into();
        let bytes = text.as_bytes();
        if bytes.is_empty() || bytes.len() > 64 {
            return Err(FabricError::new(
                codes::INVALID,
                "capability must be 1..=64 bytes",
            ));
        }
        if !text.contains('.') {
            return Err(FabricError::new(
                codes::INVALID,
                format!("capability {text:?} must be namespaced (namespace.name)"),
            ));
        }
        for &byte in bytes {
            let ok = byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'.' | b'-');
            if !ok {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!(
                        "capability {text:?} contains {:?}; allowed: a-z 0-9 _ . -",
                        byte as char
                    ),
                ));
            }
        }
        Ok(Self(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Known capabilities drive adapters; an extension may declare another
    /// namespaced capability, which never satisfies a known requirement.
    pub fn is_known(&self) -> bool {
        KNOWN.contains(&self.0.as_str())
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub const WORKSPACE_READ: &str = "workspace.read";
pub const WORKSPACE_SEARCH: &str = "workspace.search";
pub const WORKSPACE_WRITE: &str = "workspace.write";
pub const WORKSPACE_EXEC: &str = "workspace.exec";
pub const WORKSPACE_TEST: &str = "workspace.test";
pub const WORKSPACE_STREAM: &str = "workspace.stream";
pub const WORKSPACE_TRACE: &str = "workspace.trace";
pub const WORKSPACE_GUI: &str = "workspace.gui";
pub const WORKSPACE_ADVERTISE: &str = "workspace.advertise";
pub const MODEL_SERVE: &str = "model.serve";
pub const MODEL_INVOKE: &str = "model.invoke";
pub const COMPUTE_GPU: &str = "compute.gpu";
pub const COMPUTE_EXECUTE: &str = "compute.execute";
pub const RUNTIME_EXECUTE: &str = "runtime.execute";
pub const SERVICE_INVOKE: &str = "service.invoke";
pub const BROWSER_CONTROL: &str = "browser.control";
pub const INTERACTION_SKYDIVE: &str = "interaction.skydive";
pub const NETWORK_EGRESS: &str = "network.egress";
pub const NETWORK_SERVICE_RELAY: &str = "network.service_relay";
pub const NETWORK_GATEWAY: &str = "network.gateway";

pub const KNOWN: &[&str] = &[
    WORKSPACE_READ,
    WORKSPACE_SEARCH,
    WORKSPACE_WRITE,
    WORKSPACE_EXEC,
    WORKSPACE_TEST,
    WORKSPACE_STREAM,
    WORKSPACE_TRACE,
    WORKSPACE_GUI,
    WORKSPACE_ADVERTISE,
    MODEL_SERVE,
    MODEL_INVOKE,
    COMPUTE_GPU,
    COMPUTE_EXECUTE,
    RUNTIME_EXECUTE,
    SERVICE_INVOKE,
    BROWSER_CONTROL,
    INTERACTION_SKYDIVE,
    NETWORK_EGRESS,
    NETWORK_SERVICE_RELAY,
    NETWORK_GATEWAY,
];

/// Seven unified resource dimensions (Resource Fabric 2.0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDimension {
    Compute,
    Storage,
    Network,
    Runtime,
    Model,
    Service,
    Interaction,
}

/// Bidirectional permission evaluation:
/// `P_effective = P_home ∩ P_node ∩ P_resource ∩ P_task`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BidirectionalPermission {
    pub home_allowed: bool,
    pub node_exported: bool,
    pub resource_allowed: bool,
    pub task_authorized: bool,
    pub effective: bool,
    pub reasons: Vec<String>,
}

impl BidirectionalPermission {
    pub fn evaluate(
        home_allowed: bool,
        node_exported: bool,
        resource_allowed: bool,
        task_authorized: bool,
    ) -> Self {
        let mut reasons = Vec::new();
        if !home_allowed {
            reasons.push("home policy does not permit this network export".into());
        }
        if !node_exported {
            reasons.push("provider node has not exported this service".into());
        }
        if !resource_allowed {
            reasons.push("target resource does not allow shared access".into());
        }
        if !task_authorized {
            reasons.push("current task lacks an active grant for this resource".into());
        }
        let effective = home_allowed && node_exported && resource_allowed && task_authorized;
        Self {
            home_allowed,
            node_exported,
            resource_allowed,
            task_authorized,
            effective,
            reasons,
        }
    }
}

/// Contract-aligned capability view (`tofu.resource-capability/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCapabilityReport {
    pub schema: String,
    pub resource_id: crate::ids::ResourceId,
    pub dimension: ResourceDimension,
    pub declared: BTreeSet<Capability>,
    pub granted: BTreeSet<Capability>,
    pub available: BTreeSet<Capability>,
    pub effective: BTreeSet<Capability>,
    pub usable: BTreeSet<Capability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_permission: Option<BidirectionalPermission>,
}

pub fn capability(value: &str) -> Capability {
    Capability::parse(value).expect("static capability is valid")
}

pub fn workspace_capabilities() -> BTreeSet<Capability> {
    [
        WORKSPACE_READ,
        WORKSPACE_SEARCH,
        WORKSPACE_WRITE,
        WORKSPACE_EXEC,
        WORKSPACE_TEST,
        WORKSPACE_STREAM,
        WORKSPACE_TRACE,
        WORKSPACE_ADVERTISE,
    ]
    .into_iter()
    .map(capability)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_are_required() {
        assert!(Capability::parse("workspace.read").is_ok());
        assert!(Capability::parse("read").is_err());
        assert!(Capability::parse("workspace.READ").is_err());
        assert!(Capability::parse("workspace..read").is_ok());
    }

    #[test]
    fn unknown_extensions_are_kept_but_not_known() {
        let custom = Capability::parse("acme.thermal_scan").unwrap();
        assert!(!custom.is_known());
        assert_eq!(custom.as_str(), "acme.thermal_scan");
    }
}
