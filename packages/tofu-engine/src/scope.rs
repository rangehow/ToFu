//! Multi-tenant isolation boundary (`Scope`).
//!
//! ## Responsibility
//! Every branch, snapshot pin, transaction, and blob operation in `tofu-engine`
//! requires an explicit `Scope { tenant_id, owner_id }`. There are zero
//! single-user global defaults baked into engine internals.
//!
//! ## Invariants
//! - `tenant_id` and `owner_id` are non-empty UTF-8 identifiers containing no
//!   NUL bytes (`\0`) and bounded to `MAX_SCOPE_PART_LEN` bytes.
//! - Scoped key prefixes (`Scope::key_prefix`) are bijective and collision-free
//!   via explicit length-prefixed framing.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{EngineError, Result};

/// Maximum length in bytes of a `tenant_id` or `owner_id` component.
pub const MAX_SCOPE_PART_LEN: usize = 256;

/// Explicit multi-tenant ownership scope.
///
/// Single-user deployments pass a consistent scope (for example
/// `Scope::new("default", "local")?`), while multi-tenant deployments pass
/// per-tenant and per-owner identifiers to guarantee strict isolation across
/// branches, snapshots, and blobs.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct Scope {
    pub tenant_id: String,
    pub owner_id: String,
}

impl Scope {
    /// Constructs and validates a new multi-tenant `Scope`.
    pub fn new(tenant_id: impl Into<String>, owner_id: impl Into<String>) -> Result<Self> {
        let tenant_id = tenant_id.into();
        let owner_id = owner_id.into();
        validate_scope_part("tenant_id", &tenant_id)?;
        validate_scope_part("owner_id", &owner_id)?;
        Ok(Self {
            tenant_id,
            owner_id,
        })
    }

    /// Validates an existing `Scope` (e.g., deserialized from untrusted input).
    pub fn validate(&self) -> Result<()> {
        validate_scope_part("tenant_id", &self.tenant_id)?;
        validate_scope_part("owner_id", &self.owner_id)?;
        Ok(())
    }

    /// Returns a collision-free binary prefix for callers that wish to
    /// namespace keys within a shared keyspace.
    ///
    /// Format: `[tenant_len: u16 BE | tenant_bytes | owner_len: u16 BE | owner_bytes]`
    pub fn key_prefix(&self) -> Vec<u8> {
        let t = self.tenant_id.as_bytes();
        let o = self.owner_id.as_bytes();
        let mut out = Vec::with_capacity(4 + t.len() + o.len());
        out.extend_from_slice(&(t.len() as u16).to_be_bytes());
        out.extend_from_slice(t);
        out.extend_from_slice(&(o.len() as u16).to_be_bytes());
        out.extend_from_slice(o);
        out
    }

    /// Prefixes `logical_key` with [`Scope::key_prefix`].
    pub fn prefix_key(&self, logical_key: &[u8]) -> Vec<u8> {
        let mut out = self.key_prefix();
        out.extend_from_slice(logical_key);
        out
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.tenant_id, self.owner_id)
    }
}

fn validate_scope_part(field: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(EngineError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    if value.len() > MAX_SCOPE_PART_LEN {
        return Err(EngineError::InvalidArgument(format!(
            "{field} exceeds maximum length of {MAX_SCOPE_PART_LEN} bytes"
        )));
    }
    if value.as_bytes().contains(&0) {
        return Err(EngineError::InvalidArgument(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    Ok(())
}

/// Validates a branch name or snapshot pin identifier.
pub(crate) fn validate_identifier(kind: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(EngineError::InvalidArgument(format!(
            "{kind} must not be empty"
        )));
    }
    if name.len() > MAX_SCOPE_PART_LEN {
        return Err(EngineError::InvalidArgument(format!(
            "{kind} exceeds maximum length of {MAX_SCOPE_PART_LEN} bytes"
        )));
    }
    if name.as_bytes().contains(&0) {
        return Err(EngineError::InvalidArgument(format!(
            "{kind} must not contain NUL bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_validation_and_bijective_prefix() {
        let s1 = Scope::new("ab", "c").unwrap();
        let s2 = Scope::new("a", "bc").unwrap();
        assert_ne!(s1.key_prefix(), s2.key_prefix());
        assert_ne!(s1.prefix_key(b"k"), s2.prefix_key(b"k"));

        assert!(Scope::new("", "owner").is_err());
        assert!(Scope::new("tenant", "").is_err());
        assert!(Scope::new("t\0x", "owner").is_err());
        assert!(Scope::new("x".repeat(MAX_SCOPE_PART_LEN + 1), "owner").is_err());
    }
}
