//! Pure-Rust core for `packages/tofu-front-rs/host/src/desktop_domain`.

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(state: &str) -> Map<String, Value> {
        json!({
            "credentialId": "cred-own", "state": state,
            "fingerprint": "AAAA-BBBB",
            "replacement": {
                "credentialId": "cred-new", "fingerprint": "CCCC-DDDD",
            },
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn own_credential_only_projects_while_pending() {
        // The node's own binding is pending only in `pending` state; once
        // active, its fingerprint must never be served as a pending poll.
        assert_eq!(
            pending_poll_fingerprint(&node("pending"), "cred-own"),
            Some("AAAA-BBBB")
        );
        assert_eq!(pending_poll_fingerprint(&node("active"), "cred-own"), None);
        assert_eq!(
            pending_poll_fingerprint(&node("pending"), "cred-other"),
            None
        );
        assert_eq!(pending_poll_fingerprint(&node("pending"), ""), None);
    }

    #[test]
    fn replacement_credential_projects_by_presence() {
        // The schema (`nr_pending_credential`) defines `replacement` as a
        // pending binding by construction — it has no state field — so a
        // matching replacement credential projects regardless of the
        // node's own state (the node may still be active under its old
        // credential while the replacement awaits confirmation).
        assert_eq!(
            pending_poll_fingerprint(&node("pending"), "cred-new"),
            Some("CCCC-DDDD")
        );
        assert_eq!(
            pending_poll_fingerprint(&node("active"), "cred-new"),
            Some("CCCC-DDDD")
        );
        // A replacement naming a different credential projects nothing.
        assert_eq!(pending_poll_fingerprint(&node("active"), "cred-old"), None);
    }

    #[test]
    fn malformed_fingerprints_never_project() {
        for bad in [
            "aaaa-bbbb",
            "AAAA-BBB",
            "AAAABBBB",
            "AAAA-BBBG",
            "",
            "AAAA-BBBBB",
        ] {
            let mut pending = node("pending");
            pending.insert("fingerprint".to_owned(), json!(bad));
            assert_eq!(
                pending_poll_fingerprint(&pending, "cred-own"),
                None,
                "malformed fingerprint {bad:?} must not project"
            );
            let mut active = node("active");
            active["replacement"]["fingerprint"] = json!(bad);
            assert_eq!(
                pending_poll_fingerprint(&active, "cred-new"),
                None,
                "malformed replacement fingerprint {bad:?} must not project"
            );
        }
        // Non-string fingerprints and missing replacements fail closed.
        let mut pending = node("pending");
        pending.insert("fingerprint".to_owned(), json!(1234));
        assert_eq!(pending_poll_fingerprint(&pending, "cred-own"), None);
        let mut bare = node("pending");
        bare.remove("replacement");
        assert_eq!(pending_poll_fingerprint(&bare, "cred-new"), None);
    }
}
