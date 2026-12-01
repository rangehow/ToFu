//! Execution generation plan source-drift predicate (`serverctl_pkg/execution_plan.py`).
//!
//! Responsibility: determine whether two prepared execution plans differ only
//! in executable source identity (`sourceSha256`, `sourceFiles`) while sharing
//! identical launch policy (`format`, `python`, `environmentFingerprint`,
//! `configurationSha256`).
//!
//! Entry points: [`source_only_change`]. Dependencies: `serde_json`.

use serde_json::Value;

pub const PLAN_FORMAT: &str = "tofu.execution-plan/v1";
pub const SOURCE_FIELDS: [&str; 2] = ["sourceSha256", "sourceFiles"];
pub const POLICY_FIELDS: [&str; 4] = [
    "format",
    "python",
    "environmentFingerprint",
    "configurationSha256",
];
pub const PLAN_FIELDS: [&str; 6] = [
    "format",
    "python",
    "environmentFingerprint",
    "configurationSha256",
    "sourceSha256",
    "sourceFiles",
];

/// Exact port of `serverctl_pkg.execution_plan.source_only_change`.
///
/// Returns `true` iff both plans are complete `tofu.execution-plan/v1` objects
/// with the exact `PLAN_FIELDS` key set, identical launch-policy fields, and
/// at least one differing source-identity field.
pub fn source_only_change(expected: &Value, actual: &Value) -> bool {
    let (Some(expected), Some(actual)) = (expected.as_object(), actual.as_object()) else {
        return false;
    };
    if expected.len() != PLAN_FIELDS.len()
        || actual.len() != PLAN_FIELDS.len()
        || !PLAN_FIELDS
            .iter()
            .all(|key| expected.contains_key(*key) && actual.contains_key(*key))
    {
        return false;
    }
    if expected.get("format").and_then(Value::as_str) != Some(PLAN_FORMAT) {
        return false;
    }
    if POLICY_FIELDS
        .iter()
        .any(|key| expected.get(*key) != actual.get(*key))
    {
        return false;
    }
    SOURCE_FIELDS
        .iter()
        .any(|key| expected.get(*key) != actual.get(*key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_plan() -> Value {
        json!({
            "format": PLAN_FORMAT,
            "python": "/env/python",
            "environmentFingerprint": "installed-fp",
            "configurationSha256": "config-sha",
            "sourceSha256": "source-sha-1",
            "sourceFiles": 3,
        })
    }

    #[test]
    fn distinguishes_source_only_drift_from_launch_policy_changes() {
        let expected = sample_plan();
        // Identical plan has no change -> false.
        assert!(!source_only_change(&expected, &expected));

        // Source-only fields -> true.
        for (field, new_value) in [
            ("sourceSha256", json!("source-sha-2")),
            ("sourceFiles", json!(4)),
        ] {
            let mut actual = expected.clone();
            actual
                .as_object_mut()
                .unwrap()
                .insert(field.into(), new_value);
            assert!(source_only_change(&expected, &actual), "field={field}");
        }

        // Both source fields changed -> true.
        let mut both_source = expected.clone();
        both_source
            .as_object_mut()
            .unwrap()
            .insert("sourceSha256".into(), json!("source-sha-2"));
        both_source
            .as_object_mut()
            .unwrap()
            .insert("sourceFiles".into(), json!(4));
        assert!(source_only_change(&expected, &both_source));

        // Any policy field change (alone or alongside source drift) -> false.
        for (field, new_value) in [
            ("python", json!("/env/other")),
            ("configurationSha256", json!("config-sha-2")),
            ("environmentFingerprint", json!("other-fp")),
            ("environmentFingerprint", json!(null)),
            ("format", json!("tofu.execution-plan/v2")),
        ] {
            let mut actual = expected.clone();
            actual
                .as_object_mut()
                .unwrap()
                .insert(field.into(), new_value);
            assert!(!source_only_change(&expected, &actual), "field={field}");
            actual
                .as_object_mut()
                .unwrap()
                .insert("sourceSha256".into(), json!("source-sha-2"));
            assert!(
                !source_only_change(&expected, &actual),
                "field={field} + sourceSha256"
            );
        }
    }

    #[test]
    fn rejects_incomplete_extra_wrong_format_or_non_object_plans() {
        let expected = sample_plan();

        // Missing key in expected or actual.
        let mut missing = expected.clone();
        missing.as_object_mut().unwrap().remove("sourceFiles");
        assert!(!source_only_change(&missing, &expected));
        assert!(!source_only_change(&expected, &missing));

        // Extra key in actual.
        let mut extra = expected.clone();
        extra
            .as_object_mut()
            .unwrap()
            .insert("sourceSha256".into(), json!("source-sha-2"));
        extra
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), json!(true));
        assert!(!source_only_change(&expected, &extra));

        // Wrong format even when both share the wrong format.
        let mut wrong_expected = expected.clone();
        wrong_expected
            .as_object_mut()
            .unwrap()
            .insert("format".into(), json!("tofu.execution-plan/v2"));
        let mut wrong_actual = wrong_expected.clone();
        wrong_actual
            .as_object_mut()
            .unwrap()
            .insert("sourceSha256".into(), json!("source-sha-2"));
        assert!(!source_only_change(&wrong_expected, &wrong_actual));

        // Non-object values.
        assert!(!source_only_change(&json!(null), &expected));
        assert!(!source_only_change(&expected, &json!([])));

        // Null environmentFingerprint in both is valid when only source changes.
        let mut null_fp_expected = expected.clone();
        null_fp_expected
            .as_object_mut()
            .unwrap()
            .insert("environmentFingerprint".into(), Value::Null);
        let mut null_fp_actual = null_fp_expected.clone();
        null_fp_actual
            .as_object_mut()
            .unwrap()
            .insert("sourceSha256".into(), json!("source-sha-2"));
        assert!(source_only_change(&null_fp_expected, &null_fp_actual));
    }
}
