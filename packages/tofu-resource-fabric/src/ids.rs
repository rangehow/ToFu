//! Stable identities.
//!
//! Every identity is a short opaque string. Validation happens at every
//! boundary (deserialization is followed by `validate`, and the CLI validates
//! the whole snapshot) so a node cannot smuggle separators or control bytes
//! into a URI, a path binding or a receipt.
//!
//! The charset is deliberately narrower than the desktop registry's: the
//! Home's node IDs are hex, resource IDs are chosen by the owner, and the
//! colon is reserved by `tofu://` addressing.

use crate::error::{codes, FabricError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

macro_rules! identity {
    ($name:ident, $label:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn parse(text: impl Into<String>) -> Result<Self> {
                let text = text.into();
                validate_identity(&text, $label)?;
                Ok(Self(text))
            }
        }

        impl FromStr for $name {
            type Err = FabricError;

            fn from_str(text: &str) -> Result<Self> {
                Self::parse(text)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

identity!(NodeId, "node id");
identity!(ResourceId, "resource id");
identity!(WorkspaceId, "workspace id");
identity!(ServiceId, "service id");
identity!(AccessId, "access path id");
identity!(GrantId, "grant id");
identity!(StepId, "step id");
identity!(CallId, "call id");

/// Aliases are the first logical-path component. They are display-adjacent,
/// so they allow the same characters as identities but reject `.`/`..`.
pub fn validate_alias(alias: &str) -> Result<()> {
    validate_identity(alias, "workspace alias")?;
    if alias == "." || alias == ".." {
        return Err(FabricError::new(
            codes::INVALID,
            format!("{alias:?} is not a workspace alias"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_identity(text: &str, label: &str) -> Result<()> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(FabricError::new(
            codes::INVALID,
            format!("{label} must be 1..=128 bytes"),
        ));
    }
    for &byte in bytes {
        let ok = byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-');
        if !ok {
            return Err(FabricError::new(
                codes::INVALID,
                format!(
                    "{label} {text:?} contains {:?}; allowed: A-Z a-z 0-9 _ . -",
                    byte as char
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identities_accept_the_registry_charset() {
        assert_eq!(
            NodeId::parse("gpu-server-01").unwrap().as_str(),
            "gpu-server-01"
        );
        assert_eq!(
            ResourceId::parse("workspace.backend").unwrap().as_str(),
            "workspace.backend"
        );
        assert_eq!(WorkspaceId::parse("01HX7Z").unwrap().as_str(), "01HX7Z");
    }

    #[test]
    fn identities_reject_separators_and_control_bytes() {
        let too_long = "x".repeat(129);
        for bad in ["", "a/b", "a:b", "a b", "a\nb", "../x", too_long.as_str()] {
            let err = NodeId::parse(bad).expect_err(&format!("{bad:?} must be refused"));
            assert_eq!(err.code, codes::INVALID, "{bad:?}");
        }
    }

    #[test]
    fn aliases_reject_dot_components() {
        let dot = validate_alias(".").unwrap_err();
        assert_eq!(dot.code, codes::INVALID);
        let dotdot = validate_alias("..").unwrap_err();
        assert_eq!(dotdot.code, codes::INVALID);
        assert_eq!(validate_alias("backend"), Ok(()));
    }
}
