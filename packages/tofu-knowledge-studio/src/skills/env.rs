//! Skill environment key normalization, validation, and redacted status projection.
//!
//! Secret hygiene invariant: plaintext credential values NEVER cross into this module.

use crate::error::{StudioError, StudioResult};
use crate::skills::{py_repr_str, py_val_to_str_or_empty};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

const ENTRY_PREFIX: &str = "skill.";

static ENV_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\z").expect("valid ENV_NAME_RE"));
static ID_SANITIZE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9_.-]+").expect("valid ID_SANITIZE_RE"));

pub fn norm_skill_id(skill_id: &str) -> String {
    let lowered = skill_id.trim().to_lowercase();
    let replaced = ID_SANITIZE_RE.replace_all(&lowered, "-");
    replaced.trim_matches(['-', '.', '_']).to_string()
}

pub fn entry_prefix(skill_id: &str, owner_user_id: Option<i64>) -> String {
    let normalized = norm_skill_id(skill_id);
    match owner_user_id {
        None => format!("{ENTRY_PREFIX}{normalized}."),
        Some(owner) => format!("{ENTRY_PREFIX}u{owner}.{normalized}."),
    }
}

pub fn read_prefixes(skill_id: &str, owner_user_id: Option<i64>, is_personal: bool) -> Vec<String> {
    let primary = entry_prefix(skill_id, owner_user_id);
    if owner_user_id.is_some() && is_personal {
        vec![primary, entry_prefix(skill_id, None)]
    } else {
        vec![primary]
    }
}

pub fn declared_env(skill: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = skill.get("requires_env").and_then(Value::as_array) {
        for raw in arr {
            let n = py_val_to_str_or_empty(raw).trim().to_string();
            if !n.is_empty() && !out.contains(&n) {
                out.push(n);
            }
        }
    }
    if let Some(primary) = skill.get("primary_env") {
        let p = py_val_to_str_or_empty(primary).trim().to_string();
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn map_entries(entries: &[Value], prefixes: &[String]) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    // Legacy first, owner-specific last so explicit owner wins.
    for prefix in prefixes.iter().rev() {
        for meta in entries {
            let entry = meta.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(rest) = entry.strip_prefix(prefix.as_str()) {
                out.insert(rest.to_uppercase(), meta.clone());
            }
        }
    }
    out
}

pub fn op_read_prefixes(payload: &Value) -> StudioResult<Value> {
    let skill_id = payload
        .get("skill_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let owner = payload.get("owner_user_id").and_then(Value::as_i64);
    let is_personal = payload
        .get("is_personal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!(read_prefixes(&skill_id, owner, is_personal)))
}

pub fn op_entry_name(payload: &Value) -> StudioResult<Value> {
    let skill_id = payload
        .get("skill_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let env_name = payload
        .get("env_name")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let owner = payload.get("owner_user_id").and_then(Value::as_i64);
    let prefix = entry_prefix(&skill_id, owner);
    Ok(Value::String(format!(
        "{prefix}{}",
        env_name.trim().to_lowercase()
    )))
}

pub fn op_name_from_entry(payload: &Value) -> StudioResult<Value> {
    let entry = payload
        .get("entry")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let skill_id = payload
        .get("skill_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let owner = payload.get("owner_user_id").and_then(Value::as_i64);
    let is_personal = payload
        .get("is_personal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for prefix in read_prefixes(&skill_id, owner, is_personal) {
        if let Some(rest) = entry.strip_prefix(&prefix) {
            return Ok(Value::String(rest.to_uppercase()));
        }
    }
    Ok(Value::Null)
}

pub fn op_declared(payload: &Value) -> StudioResult<Value> {
    let skill = payload.get("skill").unwrap_or(&Value::Null);
    Ok(json!(declared_env(skill)))
}

pub fn op_validate_set(payload: &Value) -> StudioResult<Value> {
    let skill_id = payload
        .get("skill_id")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let env_raw = payload
        .get("env_name")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let name = env_raw.trim();
    if !ENV_NAME_RE.is_match(name) {
        return Err(StudioError::bad_request(
            format!(
                "{} is not a valid environment variable name",
                py_repr_str(name)
            ),
            "name",
        ));
    }
    let owner = payload.get("owner_user_id").and_then(Value::as_i64);
    let entry = format!("{}{}", entry_prefix(&skill_id, owner), name.to_lowercase());
    let note = format!("skill {skill_id} env {}", name.to_uppercase());
    Ok(json!({
        "entry_name": entry,
        "note": note,
    }))
}

pub fn op_map_metadata(payload: &Value) -> StudioResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefixes: Vec<String> = payload
        .get("prefixes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let mapped = map_entries(entries, &prefixes);
    let obj: Map<String, Value> = mapped.into_iter().collect();
    Ok(Value::Object(obj))
}

pub fn op_status(payload: &Value) -> StudioResult<Value> {
    let skill = payload.get("skill").unwrap_or(&Value::Null);
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefixes: Vec<String> = payload
        .get("prefixes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let declared = declared_env(skill);
    let configured = map_entries(entries, &prefixes);

    let mut rows: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for name in declared {
        let upper = name.to_uppercase();
        let meta = configured.get(&upper);
        let hint = meta
            .and_then(|m| m.get("hint"))
            .and_then(Value::as_str)
            .unwrap_or("");
        rows.push(json!({
            "name": name,
            "declared": true,
            "configured": meta.is_some(),
            "hint": hint,
        }));
        seen.insert(upper);
    }
    for (upper, meta) in configured {
        if seen.contains(&upper) {
            continue;
        }
        let hint = meta.get("hint").and_then(Value::as_str).unwrap_or("");
        rows.push(json!({
            "name": upper,
            "declared": false,
            "configured": true,
            "hint": hint,
        }));
    }
    Ok(Value::Array(rows))
}

pub fn op_clear_targets(payload: &Value) -> StudioResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let prefixes: Vec<String> = payload
        .get("prefixes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let mut targets: Vec<Value> = Vec::new();
    for meta in entries {
        let entry = meta.get("name").and_then(Value::as_str).unwrap_or("");
        if prefixes.iter().any(|p| entry.starts_with(p.as_str())) {
            targets.push(Value::String(entry.to_string()));
        }
    }
    Ok(Value::Array(targets))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entry_name_and_reverse() {
        let entry = op_entry_name(&json!({
            "skill_id": "soyoung-clinic-tools",
            "env_name": "SOYOUNG_API_KEY",
            "owner_user_id": null,
        }))
        .unwrap();
        assert_eq!(entry, "skill.soyoung-clinic-tools.soyoung_api_key");
        let rev = op_name_from_entry(&json!({
            "entry": entry,
            "skill_id": "soyoung-clinic-tools",
            "owner_user_id": null,
            "is_personal": false,
        }))
        .unwrap();
        assert_eq!(rev, "SOYOUNG_API_KEY");
    }

    #[test]
    fn test_bad_env_name_rejected() {
        for bad in ["", "1STARTS_WITH_DIGIT", "has space", "has-dash"] {
            assert!(op_validate_set(&json!({"skill_id": "mypkg", "env_name": bad})).is_err());
        }
    }
}
