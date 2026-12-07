//! Pure-Rust core for `lib/desktop/node_registry.py`.

use serde_json::{Map, Value};

fn pending_poll_credential<'a>(
    node: &'a Map<String, Value>,
    credential_id: &str,
) -> Option<&'a Map<String, Value>> {
    if node.get("credentialId").and_then(Value::as_str) == Some(credential_id) {
        (node.get("state").and_then(Value::as_str) == Some("pending")).then_some(node)
    } else {
        node.get("replacement")
            .and_then(Value::as_object)
            .filter(|binding| {
                binding.get("credentialId").and_then(Value::as_str) == Some(credential_id)
            })
    }
}

/// Project the fingerprint of the presented credential's pending binding.
pub fn pending_poll_fingerprint<'a>(
    node: &'a Map<String, Value>,
    credential_id: &str,
) -> Option<&'a str> {
    pending_poll_credential(node, credential_id)?
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|fingerprint| super::schemas::is_valid_fingerprint_str(fingerprint))
}
