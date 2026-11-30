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
pub const SERVICE_INVOKE: &str = "service.invoke";
pub const BROWSER_CONTROL: &str = "browser.control";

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
    SERVICE_INVOKE,
    BROWSER_CONTROL,
];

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
