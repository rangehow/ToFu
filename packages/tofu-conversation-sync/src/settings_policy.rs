//! Public conversation-settings filtering policy, ported from
//! `packages/tofu-conversation-sync/src`.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

/// Copy public settings keys without inspecting private values.
pub fn public_conversation_settings(
    settings: &Map<String, Value>,
    private_keys: &BTreeSet<String>,
) -> Map<String, Value> {
    let mut out = Map::with_capacity(settings.len());
    for (key, value) in settings {
        if !private_keys.contains(key) {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

/// Sanitize settings carried by create/append/queued turn defaults.
/// Non-mapping `settings` values are preserved verbatim for admission checks.
pub fn public_conversation_defaults(
    defaults: Option<&Map<String, Value>>,
    private_keys: &BTreeSet<String>,
) -> Map<String, Value> {
    let mut result = defaults.cloned().unwrap_or_default();
    if let Some(Value::Object(settings)) = result.get("settings") {
        let filtered = public_conversation_settings(settings, private_keys);
        result.insert("settings".to_owned(), Value::Object(filtered));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn filters_private_keys_and_preserves_malformed_defaults() {
        let private: BTreeSet<String> = ["_mcpWireDeclarations", "_portableImport"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let raw = json!({"theme": "dark", "_mcpWireDeclarations": {"s": 1}, "model": "m"});
        let filtered = public_conversation_settings(raw.as_object().unwrap(), &private);
        assert_eq!(
            Value::Object(filtered),
            json!({"theme": "dark", "model": "m"})
        );

        let defs = json!({"settings": {"theme": "dark", "_portableImport": true}, "title": "t"});
        let out = public_conversation_defaults(Some(defs.as_object().unwrap()), &private);
        assert_eq!(
            Value::Object(out),
            json!({"settings": {"theme": "dark"}, "title": "t"})
        );

        let malformed = json!({"settings": "not-a-mapping"});
        let out2 = public_conversation_defaults(Some(malformed.as_object().unwrap()), &private);
        assert_eq!(Value::Object(out2), malformed);
    }

    #[test]
    fn defaults_handle_none_empty_private_set_and_preserve_nested_keys() {
        let private: BTreeSet<String> = ["_mcpWireDeclarations", "_portableImport"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        // None defaults produce an empty map without injecting a settings object.
        assert_eq!(
            Value::Object(public_conversation_defaults(None, &private)),
            json!({})
        );

        // Empty private key set preserves all keys untouched.
        let raw = json!({"theme": "light", "_portableImport": true});
        assert_eq!(
            Value::Object(public_conversation_settings(
                raw.as_object().unwrap(),
                &BTreeSet::new()
            )),
            raw
        );

        // Only top-level keys inside settings are stripped; nested structures stay intact.
        let nested = json!({
            "settings": {
                "_portableImport": true,
                "custom": {"_portableImport": "keep-nested", "enabled": true}
            },
            "_portableImport": "top-level-non-settings-preserved"
        });
        assert_eq!(
            Value::Object(public_conversation_defaults(
                Some(nested.as_object().unwrap()),
                &private
            )),
            json!({
                "settings": {
                    "custom": {"_portableImport": "keep-nested", "enabled": true}
                },
                "_portableImport": "top-level-non-settings-preserved"
            })
        );

        // Non-object settings values (null, array, integer, bool) pass through for downstream admission.
        for bad_settings in [json!(null), json!([]), json!(42), json!(false)] {
            let input = json!({"settings": bad_settings, "title": "t"});
            assert_eq!(
                Value::Object(public_conversation_defaults(
                    Some(input.as_object().unwrap()),
                    &private
                )),
                input
            );
        }
    }
}
