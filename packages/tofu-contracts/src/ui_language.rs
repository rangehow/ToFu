//! Owner identity and accepted codes for the durable UI language preference.

use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::sync::OnceLock;

pub const UI_LANGUAGE_NAMESPACE: &str = "ui.language.mirror.v1";
const UI_LANGUAGES_JSON: &str = include_str!("../../../frontend/src/i18n/languages.json");

pub fn ui_languages() -> &'static BTreeSet<String> {
    static LANGUAGES: OnceLock<BTreeSet<String>> = OnceLock::new();
    LANGUAGES.get_or_init(|| {
        let document: Value = serde_json::from_str(UI_LANGUAGES_JSON)
            .expect("frontend/src/i18n/languages.json must be valid JSON");
        let mut codes = BTreeSet::new();
        if let Some(entries) = document.get("languages").and_then(Value::as_array) {
            for entry in entries {
                if let Some(code) = entry.get("code").and_then(Value::as_str) {
                    if !code.is_empty() {
                        codes.insert(code.to_owned());
                    }
                }
            }
        }
        assert!(
            !codes.is_empty(),
            "frontend/src/i18n/languages.json must declare at least one language code"
        );
        codes
    })
}

/// Authorize the exact owner key. Writes also prove the stored owner, language
/// code, and compare-and-swap revision.
pub fn owned_mirror_request(owner: u64, operation: &str, payload: &Map<String, Value>) -> bool {
    if payload.get("namespace").and_then(Value::as_str) != Some(UI_LANGUAGE_NAMESPACE)
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("key").and_then(Value::as_str) != Some(owner.to_string().as_str())
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return false;
    }
    match operation {
        "record.get" => true,
        "record.put" => payload
            .get("value")
            .and_then(Value::as_object)
            .is_some_and(|value| {
                value.len() == 2
                    && value.get("owner").and_then(Value::as_u64) == Some(owner)
                    && value
                        .get("language")
                        .and_then(Value::as_str)
                        .is_some_and(|code| ui_languages().contains(code))
                    && payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .is_some_and(|version| version >= 0)
            }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ui_languages_loads_non_empty_codes_including_english() {
        let codes = ui_languages();
        assert!(!codes.is_empty());
        assert!(codes.contains("en"));
        assert!(!codes.contains(""));
    }

    #[test]
    fn owned_mirror_request_authorizes_exact_owner_and_valid_language_writes() {
        let lang = ui_languages().iter().next().unwrap().clone();
        let get_payload = json!({
            "namespace": UI_LANGUAGE_NAMESPACE,
            "user_id": 7,
            "key": "7",
            "tenant_id": ""
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(owned_mirror_request(7, "record.get", &get_payload));
        assert!(!owned_mirror_request(8, "record.get", &get_payload));
        assert!(!owned_mirror_request(7, "record.delete", &get_payload));

        let mut foreign_tenant = get_payload.clone();
        foreign_tenant.insert("tenant_id".into(), json!("tenant-1"));
        assert!(!owned_mirror_request(7, "record.get", &foreign_tenant));

        let mut wrong_key = get_payload.clone();
        wrong_key.insert("key".into(), json!("8"));
        assert!(!owned_mirror_request(7, "record.get", &wrong_key));

        let mut wrong_ns = get_payload.clone();
        wrong_ns.insert("namespace".into(), json!("other.ns"));
        assert!(!owned_mirror_request(7, "record.get", &wrong_ns));

        let put_payload = json!({
            "namespace": UI_LANGUAGE_NAMESPACE,
            "user_id": 7,
            "key": "7",
            "expected_version": 0,
            "value": { "owner": 7, "language": lang }
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(owned_mirror_request(7, "record.put", &put_payload));

        let mut negative_ver = put_payload.clone();
        negative_ver.insert("expected_version".into(), json!(-1));
        assert!(!owned_mirror_request(7, "record.put", &negative_ver));

        let mut unknown_lang = put_payload.clone();
        unknown_lang.insert("value".into(), json!({ "owner": 7, "language": "xx-NOPE" }));
        assert!(!owned_mirror_request(7, "record.put", &unknown_lang));

        let mut extra_field = put_payload.clone();
        extra_field.insert(
            "value".into(),
            json!({ "owner": 7, "language": lang, "extra": true }),
        );
        assert!(!owned_mirror_request(7, "record.put", &extra_field));

        let mut mismatched_owner = put_payload;
        mismatched_owner.insert("value".into(), json!({ "owner": 9, "language": lang }));
        assert!(!owned_mirror_request(7, "record.put", &mismatched_owner));
    }
}
