//! Declared Model inheritance inside the owner routing aggregate, ported from
//! `packages/tofu-model-routing/src`.
//!
//! The v2 Offering schema owns the two-field vocabulary. Legacy unmarked
//! values remain explicit overrides; fallback budgets never become measured
//! limits.

use serde_json::{Map, Value};

use crate::error::RoutingError;
use crate::json_util::{as_plain_object, is_positive_exact_int};

pub const MODEL_METADATA_FIELDS: [&str; 2] = ["capabilities", "context_window"];
/// Admission budget for an unbound ID-only listing, never a provider claim.
pub const UNKNOWN_CONTEXT_ADMISSION_BUDGET: i64 = 32_768;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidInheritedFields;

pub fn is_model_metadata_field(name: &str) -> bool {
    MODEL_METADATA_FIELDS.contains(&name)
}

/// Validate and sort the declared inheritance vocabulary.
pub fn normalize_field_names(names: &[String]) -> Result<Vec<String>, InvalidInheritedFields> {
    if names.len() > MODEL_METADATA_FIELDS.len() {
        return Err(InvalidInheritedFields);
    }
    let mut unique = std::collections::BTreeSet::new();
    for name in names {
        if !is_model_metadata_field(name) || !unique.insert(name.as_str()) {
            return Err(InvalidInheritedFields);
        }
    }
    Ok(unique.into_iter().map(str::to_owned).collect())
}

/// Accept only explicit positive integer catalog values (including bigints), never model-name guesses.
pub fn declared_context_window_val(row: &Value) -> Option<Value> {
    let obj = as_plain_object(row)?;
    for field in ["context_window", "context_length"] {
        if let Some(value) = obj.get(field) {
            if is_positive_exact_int(value) {
                return Some(value.clone());
            }
        }
    }
    None
}

/// Use a declared/inherited window, otherwise the bounded pending admission budget.
pub fn discovery_context_budget_val(row: &Value) -> Value {
    declared_context_window_val(row)
        .unwrap_or_else(|| Value::Number(UNKNOWN_CONTEXT_ADMISSION_BUDGET.into()))
}

/// Validate and sort `offering["inherited_model_fields"]`.
pub fn inherited_model_fields_val(offering: &Value) -> Result<Vec<String>, RoutingError> {
    let invalid = || {
        RoutingError::routing("invalid inherited Model fields").with_field("inherited_model_fields")
    };
    let Some(obj) = as_plain_object(offering) else {
        return Err(invalid());
    };
    let Some(fields) = obj.get("inherited_model_fields") else {
        return Ok(Vec::new());
    };
    let Some(arr) = fields.as_array() else {
        return Err(invalid());
    };
    let mut names = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(invalid());
        };
        names.push(s.to_owned());
    }
    normalize_field_names(&names).map_err(|_| invalid())
}

/// Resolve marked inherited fields onto `offering` in place; explicit overrides stay untouched.
pub fn apply_inherited_model_fields_val(
    offering: &mut Map<String, Value>,
    model: Option<&Map<String, Value>>,
) -> Result<(), RoutingError> {
    let fields = inherited_model_fields_val(&Value::Object(offering.clone()))?;
    if offering.contains_key("inherited_model_fields") {
        offering.insert(
            "inherited_model_fields".to_owned(),
            Value::Array(fields.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(model) = model {
        for key in &fields {
            if let Some(val) = model.get(key) {
                offering.insert(key.clone(), val.clone());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn inheritance_names_are_validated_and_sorted() {
        assert_eq!(
            normalize_field_names(&names(&["context_window", "capabilities"])),
            Ok(names(&["capabilities", "context_window"]))
        );
        assert_eq!(normalize_field_names(&names(&[])), Ok(Vec::new()));
        let invalid_cases: [&[&str]; 4] = [
            &["capabilities", "capabilities"],
            &["pricing"],
            &["context_window", "capabilities", "pricing"],
            &[""],
        ];
        for invalid in invalid_cases {
            assert_eq!(
                normalize_field_names(&names(invalid)),
                Err(InvalidInheritedFields),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn inherited_vocabulary_matches_v2_schema_and_rejects_unknown_or_malformed_fields() {
        let schema: Value = serde_json::from_str(include_str!(
            "../../../contracts/model_routing_v2.schema.json"
        ))
        .unwrap();
        let prop = &schema["$defs"]["offering"]["properties"]["inherited_model_fields"];
        let schema_vocab: Vec<&str> = prop["items"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(schema_vocab, MODEL_METADATA_FIELDS.to_vec());
        assert_eq!(
            prop["maxItems"].as_u64(),
            Some(MODEL_METADATA_FIELDS.len() as u64)
        );

        // Missing field yields empty list; valid vocabulary sorts deterministically.
        assert_eq!(
            inherited_model_fields_val(&json!({})).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            inherited_model_fields_val(&json!({
                "inherited_model_fields": ["context_window", "capabilities"]
            }))
            .unwrap(),
            names(&["capabilities", "context_window"])
        );

        // Non-object, non-array, non-string element, unknown field, and duplicates all fail with exact field.
        for bad in [
            json!("not-an-object"),
            json!({"inherited_model_fields": "capabilities"}),
            json!({"inherited_model_fields": [123]}),
            json!({"inherited_model_fields": ["actual_pricing"]}),
            json!({"inherited_model_fields": ["capabilities", "capabilities"]}),
        ] {
            let err = inherited_model_fields_val(&bad).unwrap_err();
            assert_eq!(err.field, "inherited_model_fields");
            assert_eq!(err.message, "invalid inherited Model fields");
        }
    }

    #[test]
    fn apply_inherited_model_fields_refreshes_marked_fields_and_preserves_explicit_overrides() {
        let model = json!({
            "capabilities": ["chat", "vision"],
            "context_window": 256_000,
        })
        .as_object()
        .unwrap()
        .clone();

        // Only `context_window` marked inherited -> `capabilities` explicit override stays intact.
        let mut partial = json!({
            "inherited_model_fields": ["context_window"],
            "capabilities": ["chat"],
            "context_window": 32_768,
        })
        .as_object()
        .unwrap()
        .clone();
        apply_inherited_model_fields_val(&mut partial, Some(&model)).unwrap();
        assert_eq!(partial["capabilities"], json!(["chat"]));
        assert_eq!(partial["context_window"], json!(256_000));
        assert_eq!(partial["inherited_model_fields"], json!(["context_window"]));

        // Both marked in reverse order -> sorted and both refreshed from model.
        let mut both = json!({
            "inherited_model_fields": ["context_window", "capabilities"],
            "capabilities": ["chat"],
            "context_window": 8_192,
        })
        .as_object()
        .unwrap()
        .clone();
        apply_inherited_model_fields_val(&mut both, Some(&model)).unwrap();
        assert_eq!(
            both["inherited_model_fields"],
            json!(["capabilities", "context_window"])
        );
        assert_eq!(both["capabilities"], json!(["chat", "vision"]));
        assert_eq!(both["context_window"], json!(256_000));

        // Pending identity (model = None) validates/sorts field names without clobbering local values.
        let mut pending = json!({
            "inherited_model_fields": ["context_window", "capabilities"],
            "context_window": 32_768,
        })
        .as_object()
        .unwrap()
        .clone();
        apply_inherited_model_fields_val(&mut pending, None).unwrap();
        assert_eq!(
            pending["inherited_model_fields"],
            json!(["capabilities", "context_window"])
        );
        assert_eq!(pending["context_window"], json!(32_768));

        // Unknown field inside apply_inherited_model_fields_val is rejected.
        let mut invalid = json!({"inherited_model_fields": ["pricing"]})
            .as_object()
            .unwrap()
            .clone();
        let err = apply_inherited_model_fields_val(&mut invalid, Some(&model)).unwrap_err();
        assert_eq!(err.field, "inherited_model_fields");
    }

    #[test]
    fn discovery_context_budget_enforces_positive_exact_ints_and_falls_back_to_admission_budget() {
        // Explicit context_window wins over context_length.
        assert_eq!(
            discovery_context_budget_val(
                &json!({"context_window": 128_000, "context_length": 64_000})
            ),
            json!(128_000)
        );
        // Falls back to context_length when context_window is invalid.
        assert_eq!(
            discovery_context_budget_val(&json!({"context_window": 0, "context_length": 65_536})),
            json!(65_536)
        );
        // Zero, negative, bool, float, string, missing, and non-object all fall back to admission budget.
        for fallback_case in [
            json!({}),
            json!({"context_window": 0}),
            json!({"context_window": -4096}),
            json!({"context_window": true}),
            json!({"context_window": 128000.5}),
            json!({"context_window": "128000"}),
            json!(["not-an-object"]),
        ] {
            assert_eq!(
                declared_context_window_val(&fallback_case),
                None,
                "expected None for {fallback_case}"
            );
            assert_eq!(
                discovery_context_budget_val(&fallback_case),
                json!(UNKNOWN_CONTEXT_ADMISSION_BUDGET),
                "expected admission budget for {fallback_case}"
            );
        }
    }

    #[test]
    fn declared_context_window_accepts_large_ints_and_rejects_bools() {
        // Standard serde_json stores integer literals beyond `u64` as `f64`
        // (the workspace keeps `arbitrary_precision` disabled so internally
        // tagged enums keep decoding), so the admitted value is the rounded
        // finite integer rather than the original literal.
        let big: Value =
            serde_json::from_str(r#"{"context_window": 1208925819614629174706176}"#).unwrap();
        let declared = declared_context_window_val(&big).unwrap();
        let declared = declared.as_f64().unwrap();
        assert!(declared > 1.0e24 && declared.fract() == 0.0);
        assert_eq!(
            declared_context_window_val(&json!({"context_window": true, "context_length": 16384})),
            Some(json!(16384))
        );
    }
}
