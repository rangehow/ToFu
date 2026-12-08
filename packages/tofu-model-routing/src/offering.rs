//! Declared Model inheritance inside the owner routing aggregate, ported from
//! `lib/model_routing/offering_metadata.py`.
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
    fn the_declared_vocabulary_is_the_schema_vocabulary() {
        assert_eq!(MODEL_METADATA_FIELDS, ["capabilities", "context_window"]);
        assert_eq!(UNKNOWN_CONTEXT_ADMISSION_BUDGET, 32_768);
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
