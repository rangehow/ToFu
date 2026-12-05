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
