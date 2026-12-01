//! Wire-level credential grant semantics, ported from
//! `lib/model_routing/wire_grants.py`.
//!
//! A credential grant is one `{creator_id, model_id}` ModelRef per official
//! model. `excluded_wire_model_ids` withholds individual request names of that
//! model's offerings inside the credential's own ProviderAccess.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::json_util::{as_plain_object, py_str, py_text_or_empty};

/// `grant_allows_wire` over an already-extracted exclusion set.
pub fn allows_wire(excluded: &BTreeSet<String>, wire_model_id: &str) -> bool {
    !excluded.contains(wire_model_id)
}

/// Extract `(creator_id, model_id)` from any grant/model-ref JSON object.
pub fn grant_key(reference: &Value) -> (String, String) {
    let Some(obj) = as_plain_object(reference) else {
        return (String::new(), String::new());
    };
    (
        py_text_or_empty(obj.get("creator_id")),
        py_text_or_empty(obj.get("model_id")),
    )
}

/// Extract `excluded_wire_model_ids` as exact strings from a grant object.
pub fn exclusion_set_val(grant: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(obj) = as_plain_object(grant) else {
        return out;
    };
    let Some(arr) = obj.get("excluded_wire_model_ids").and_then(Value::as_array) else {
        return out;
    };
    for item in arr {
        out.insert(py_str(item));
    }
    out
}

/// Return the index of the first grant in `grants` matching `reference`.
pub fn grant_for_index(grants: &[Value], reference: &Value) -> Option<usize> {
    let wanted = grant_key(reference);
    grants.iter().position(|grant| grant_key(grant) == wanted)
}

/// Return the first grant matching `reference`.
pub fn grant_for_val<'a>(grants: &'a [Value], reference: &Value) -> Option<&'a Value> {
    grant_for_index(grants, reference).map(|idx| &grants[idx])
}

/// True when `grant` exists and does not exclude `wire_model_id`.
pub fn grant_allows_wire_val(grant: Option<&Value>, wire_model_id: &str) -> bool {
    let Some(grant) = grant else {
        return false;
    };
    if grant.is_null() {
        return false;
    }
    allows_wire(&exclusion_set_val(grant), wire_model_id)
}

/// Union of every credential's wire exclusions, keyed by `(creator_id, model_id)`
/// in first-seen key order.
pub fn grant_exclusions_by_model_val(
    credentials: &[Value],
) -> Vec<((String, String), Vec<String>)> {
    let mut merged: Vec<((String, String), BTreeSet<String>)> = Vec::new();
    for credential in credentials {
        let Some(cred_obj) = as_plain_object(credential) else {
            continue;
        };
        let Some(auth) = cred_obj.get("authorization").and_then(as_plain_object) else {
            continue;
        };
        let Some(models) = auth.get("models").and_then(Value::as_array) else {
            continue;
        };
        for grant in models {
            let key = grant_key(grant);
            let excluded = exclusion_set_val(grant);
            if let Some((_, existing)) = merged.iter_mut().find(|(k, _)| *k == key) {
                existing.extend(excluded);
            } else {
                merged.push((key, excluded));
            }
        }
    }
    merged
        .into_iter()
        .map(|(k, set)| (k, set.into_iter().collect()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_excluded_wire_is_not_granted() {
        let excluded = BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]);
        assert!(allows_wire(&excluded, "gamma"));
        assert!(!allows_wire(&excluded, "alpha"));
        assert!(allows_wire(&BTreeSet::new(), "alpha"));
    }

    #[test]
    fn json_grant_helpers_preserve_order_and_exclusions() {
        let grants = vec![
            json!({"creator_id": "c", "model_id": "m", "excluded_wire_model_ids": ["w1", 1, true]}),
        ];
        assert_eq!(
            grant_for_index(&grants, &json!({"creator_id": "c", "model_id": "m"})),
            Some(0)
        );
        assert!(!grant_allows_wire_val(Some(&grants[0]), "w1"));
        assert!(!grant_allows_wire_val(Some(&grants[0]), "1"));
        assert!(!grant_allows_wire_val(Some(&grants[0]), "True"));
        assert!(grant_allows_wire_val(Some(&grants[0]), "w2"));
        assert!(!grant_allows_wire_val(None, "w2"));
    }
}
