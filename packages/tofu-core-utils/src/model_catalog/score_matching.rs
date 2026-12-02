//! Conservative exact-identity matching for external model-score datasets.

use std::collections::HashSet;

use serde_json::Value;

use super::creator_families::FAMILY_BRAND_KEYS;
use super::creator_identity::normalize_alnum;

pub fn normalize_name(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(normalize_alnum)
        .unwrap_or_default()
}

pub fn creator_identities(creator: &str) -> HashSet<String> {
    let mut identities = HashSet::new();
    if !creator.is_empty() {
        identities.insert(creator.to_owned());
    }
    for &(family, brands) in FAMILY_BRAND_KEYS {
        let mut keys = HashSet::new();
        let fam_norm = normalize_alnum(family);
        if !fam_norm.is_empty() {
            keys.insert(fam_norm);
        }
        for &brand in brands {
            let b_norm = normalize_alnum(brand);
            if !b_norm.is_empty() {
                keys.insert(b_norm);
            }
        }
        if keys.contains(creator) {
            identities.extend(keys);
        }
    }
    identities
}

fn extract_str_set(value: Option<&Value>) -> Vec<&str> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter().filter_map(Value::as_str).collect()
}

pub fn match_model_index(model: &Value, rows: &[Value]) -> Option<usize> {
    let model_id_val = model.get("model_id");
    let mut names: HashSet<String> = HashSet::new();
    let mid_norm = normalize_name(model_id_val);
    if !mid_norm.is_empty() {
        names.insert(mid_norm);
    }
    let display_norm = normalize_name(model.get("display_name"));
    if !display_norm.is_empty() {
        names.insert(display_norm);
    }
    if let Some(mid_str) = model_id_val.and_then(Value::as_str) {
        if let Some((_, leaf)) = mid_str.rsplit_once('/') {
            let leaf_norm = normalize_alnum(leaf);
            if !leaf_norm.is_empty() {
                names.insert(leaf_norm);
            }
        }
    }
    if names.is_empty() {
        return None;
    }

    let identities = creator_identities(&normalize_name(model.get("creator_id")));
    let any_creator_keys = rows
        .iter()
        .any(|row| !extract_str_set(row.get("_creator_keys")).is_empty());

    let mut matched: Option<usize> = None;
    for (idx, row) in rows.iter().enumerate() {
        if !identities.is_empty() && any_creator_keys {
            let row_creators = extract_str_set(row.get("_creator_keys"));
            let creator_ok = row_creators.iter().any(|&ck| {
                identities
                    .iter()
                    .any(|id| ck == id || ck.starts_with(id.as_str()) || id.starts_with(ck))
            });
            if !creator_ok {
                continue;
            }
        }
        let row_keys = extract_str_set(row.get("_keys"));
        if row_keys.iter().any(|&k| names.contains(k)) {
            if matched.is_some() {
                return None;
            }
            matched = Some(idx);
        }
    }
    matched
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn match_model_bridges_creator_aliases_and_blocks_cross_creator() {
        let rows = vec![
            json!({
                "aa_name": "Grok 4.1 Fast (Reasoning)",
                "aa_slug": "grok-4-1-fast-reasoning",
                "_keys": ["grok41fastreasoning"],
                "_creator_keys": ["spacexai"],
            }),
            json!({
                "aa_name": "Ling-1T",
                "aa_slug": "ling-1t",
                "_keys": ["ling1t"],
                "_creator_keys": ["inclusionai"],
            }),
            json!({
                "aa_name": "MiniCPM5-1B (Reasoning)",
                "aa_slug": "minicpm5-1b",
                "_keys": ["minicpm51breasoning", "minicpm51b"],
                "_creator_keys": ["openbmb"],
            }),
        ];
        assert_eq!(
            match_model_index(
                &json!({"creator_id": "xai", "model_id": "grok-4.1-fast-reasoning", "display_name": "Grok 4.1 Fast (Reasoning)"}),
                &rows,
            ),
            Some(0)
        );
        assert_eq!(
            match_model_index(
                &json!({"creator_id": "bailing", "model_id": "Ling-1T", "display_name": "Ling-1T"}),
                &rows,
            ),
            Some(1)
        );
        assert_eq!(
            match_model_index(
                &json!({"creator_id": "openbmb", "model_id": "minicpm5-1b", "display_name": "MiniCPM5-1B (Reasoning)"}),
                &rows,
            ),
            Some(2)
        );
        assert_eq!(
            match_model_index(
                &json!({"creator_id": "meta", "model_id": "Ling-1T", "display_name": "Ling-1T"}),
                &rows,
            ),
            None
        );
    }
}
