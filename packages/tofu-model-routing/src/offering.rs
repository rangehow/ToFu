//! Declared Model inheritance inside the owner routing aggregate, ported from
//! `lib/model_routing/offering_metadata.py`.
//!
//! The v2 Offering schema owns the two-field vocabulary. Legacy unmarked
//! values remain explicit overrides; fallback budgets never become measured
//! limits.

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
