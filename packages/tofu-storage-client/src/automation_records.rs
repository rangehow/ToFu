//! Shared automation record keys and the SQLite owner-scoped management reads.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Partition for one authenticated owner within one tenant.
pub fn owner_prefix(owner: u64, tenant: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(tenant.as_bytes()));
    format!("{owner}:{}:", &digest[..32])
}

/// Entity IDs are the unprefixed record keys exposed by management.
pub fn is_valid_entity_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=160).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub(crate) fn sqlite_read_scope(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<bool> {
    let namespace = payload.get("namespace")?;
    let namespaces = crate::contract::automation_namespaces();
    if !matches!(operation, "record.get" | "record.list")
        || (namespace != &namespaces["definition"] && namespace != &namespaces["target"])
    {
        return None;
    }
    let prefix = owner_prefix(owner, "");
    let is_owned_key = |key: &Value| {
        key.as_str()
            .and_then(|key| key.strip_prefix(&prefix))
            .is_some_and(is_valid_entity_id)
    };
    let in_partition = if operation == "record.get" {
        payload.get("key").is_some_and(is_owned_key)
    } else {
        payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
            && payload.get("after_key").is_none_or(is_owned_key)
            && !payload.contains_key("before_key")
    };
    Some(
        in_partition
            && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
            && payload.get("tenant_id").is_none_or(|tenant| tenant == ""),
    )
}
