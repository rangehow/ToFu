//! Owner-only bridge for the legacy environment operation namespace.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::contract::{environment_operations_manifest, ENVIRONMENT_GET, ENVIRONMENT_PUT};

pub(super) fn operation_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Result<Option<&'static str>, ()> {
    if operation == "plugin.register" {
        let manifest = environment_operations_manifest();
        let submitted = payload.get("manifest").unwrap_or(&Value::Null);
        if submitted["namespace"] == manifest["namespace"] {
            return if payload.len() == 2
                && payload.get("user_id").and_then(Value::as_u64) == Some(owner)
                && submitted == manifest
            {
                Ok(Some("command"))
            } else {
                Err(())
            };
        }
        return Ok(None);
    }
    let (kind, key) = match operation {
        ENVIRONMENT_GET => ("query", payload.get("key")),
        ENVIRONMENT_PUT => (
            "command",
            payload
                .get("document")
                .and_then(|document| document.get("key")),
        ),
        _ => return Ok(None),
    };

    // The original SDK seals the compact JSON tuple [tenant, owner]. The
    // storage.v1 connector only opens tenantless sessions, so the tenant is "".
    let scope = format!("{:x}:", Sha256::digest(format!("[\"\",{owner}]")));
    if key
        .and_then(Value::as_str)
        .and_then(|key| key.strip_prefix(&scope))
        .is_some_and(|operation| !operation.is_empty())
    {
        Ok(Some(kind))
    } else {
        Err(())
    }
}
