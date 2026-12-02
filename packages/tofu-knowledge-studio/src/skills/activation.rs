//! Task-scoped skill selection, bounded disclosure, and content-free receipts.

use crate::error::{StudioError, StudioResult};
use crate::skills::{py_val_to_str_or_empty, to_python_ascii_json};
use crate::util::{char_prefix, opt_str, sha256_hex};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub const MAX_SELECTED: usize = 3;
pub const MAX_CONTEXT_TOKENS: usize = 6500;
pub const MAX_RECEIPTS: usize = 32;

static MENTION_RE: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"(?<![\w/$])\$([a-zA-Z][a-zA-Z0-9_-]{0,127})(?![\w-])")
        .expect("valid MENTION_RE")
});
static SKILL_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[a-zA-Z][a-zA-Z0-9_-]{0,127}\z").expect("valid SKILL_ID_RE"));
static CONTENT_HASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^content_hash: ([a-f0-9]+)$").expect("valid HASH_RE"));
static FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?(?:```|\z)|~~~.*?(?:~~~|\z)").expect("valid FENCE_RE"));
static SKILL_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bskills?\b|技能").expect("valid SKILL_WORD_RE"));

pub fn verify_selected_guide(receipt: &Value, bindings: &[Value]) -> StudioResult<()> {
    let r_id = receipt
        .get("skill_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let r_status = receipt.get("status").and_then(Value::as_str).unwrap_or("");
    let r_hash = receipt
        .get("content_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    for binding in bindings {
        let b_id = binding
            .get("skill_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let b_hash = binding
            .get("content_hash")
            .and_then(Value::as_str)
            .unwrap_or("");
        if b_id == r_id && (r_status != "loaded" || r_hash != b_hash) {
            return Err(StudioError::skill_selection_error(format!(
                "Selected skill {r_id} is unavailable or its guide changed"
            )));
        }
    }
    Ok(())
}

pub fn instruction_receipt(skill_id: &str, content: &str, trigger: &str) -> Value {
    let loaded = content.starts_with("Skill loaded:");
    let digest = CONTENT_HASH_RE
        .captures(content)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or("");
    json!({
        "skill_id": skill_id,
        "trigger": trigger,
        "status": if loaded { "loaded" } else { "unavailable" },
        "content_hash": digest,
    })
}

pub fn op_verify_selected(payload: &Value) -> StudioResult<Value> {
    let receipt = payload.get("receipt").unwrap_or(&Value::Null);
    let bindings = payload
        .get("bindings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    verify_selected_guide(receipt, bindings)?;
    Ok(Value::Bool(true))
}

pub fn op_receipt(payload: &Value) -> StudioResult<Value> {
    let skill_id = opt_str(payload, "skill_id").unwrap_or("");
    let content = opt_str(payload, "content").unwrap_or("");
    let trigger = opt_str(payload, "trigger").unwrap_or("");
    Ok(instruction_receipt(skill_id, content, trigger))
}

pub fn op_record_use(payload: &Value) -> StudioResult<Value> {
    let mut receipts = payload
        .get("receipts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let receipt = payload.get("receipt").cloned().unwrap_or(Value::Null);
    if receipts.last() != Some(&receipt) {
        receipts.push(receipt);
    }
    if receipts.len() > MAX_RECEIPTS {
        let start = receipts.len() - MAX_RECEIPTS;
        receipts = receipts[start..].to_vec();
    }
    Ok(Value::Array(receipts))
}

pub fn op_validate_bind_ids(payload: &Value) -> StudioResult<Value> {
    let Some(ids) = payload.get("skill_ids").and_then(Value::as_array) else {
        return Err(StudioError::skill_selection_error(
            "skill selection requires unique installed skill IDs (up to 16)",
        ));
    };
    if ids.len() > 16 {
        return Err(StudioError::skill_selection_error(
            "skill selection requires unique installed skill IDs (up to 16)",
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for item in ids {
        let Some(sid) = item.as_str() else {
            return Err(StudioError::skill_selection_error(
                "skill selection requires unique installed skill IDs (up to 16)",
            ));
        };
        if !SKILL_ID_RE.is_match(sid) || !seen.insert(sid.to_string()) {
            return Err(StudioError::skill_selection_error(
                "skill selection requires unique installed skill IDs (up to 16)",
            ));
        }
        out.push(Value::String(sid.to_string()));
    }
    Ok(Value::Array(out))
}

pub fn op_finalize_bindings(payload: &Value) -> StudioResult<Value> {
    let loaded_pairs = payload
        .get("loaded")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut bindings = Vec::with_capacity(loaded_pairs.len());
    for pair in loaded_pairs {
        let sid = pair.get("skill_id").and_then(Value::as_str).unwrap_or("");
        let content = pair.get("content").and_then(Value::as_str).unwrap_or("");
        let receipt = instruction_receipt(sid, content, "bound");
        let status = receipt.get("status").and_then(Value::as_str).unwrap_or("");
        let hash = receipt
            .get("content_hash")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status != "loaded" || hash.is_empty() {
            return Err(StudioError::skill_selection_error(format!(
                "Selected skill {sid} is missing, disabled or unavailable"
            )));
        }
        bindings.push(json!({
            "skill_id": sid,
            "content_hash": hash,
        }));
    }
    if let Some(expected) = payload.get("expected") {
        if !expected.is_null() && expected != &Value::Array(bindings.clone()) {
            return Err(StudioError::skill_selection_error(
                "Selected skill guide changed; review the selection before creating a new plan",
            ));
        }
    }
    Ok(Value::Array(bindings))
}

pub fn op_parse_query(payload: &Value) -> StudioResult<Value> {
    let query_raw = payload
        .get("query")
        .map(py_val_to_str_or_empty)
        .unwrap_or_default();
    let bounded_query = char_prefix(&query_raw, 32768).to_string();
    let owner_user_id = payload.get("owner_user_id").cloned().unwrap_or(Value::Null);
    let project_path = payload.get("project_path").cloned().unwrap_or(Value::Null);
    let extra_paths = payload
        .get("extra_paths")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let model = payload
        .get("model")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let required = payload.get("required").cloned().unwrap_or(Value::Null);
    let review_only = payload
        .get("review_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let fp_val = Value::Array(vec![
        Value::String(bounded_query.clone()),
        owner_user_id,
        project_path,
        extra_paths,
        model,
        required.clone(),
        Value::Bool(review_only),
    ]);
    let fingerprint = sha256_hex(to_python_ascii_json(&fp_val).as_bytes());

    let prose = FENCE_RE.replace_all(&bounded_query, "").into_owned();
    let mut bindings: HashMap<String, String> = HashMap::new();
    let mut mentions: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(req_arr) = required.as_array() {
        for row in req_arr {
            if let Some(sid) = row.get("skill_id").and_then(Value::as_str) {
                let chash = row
                    .get("content_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                bindings.insert(sid.to_string(), chash);
                if seen.insert(sid.to_string()) && mentions.len() < 16 {
                    mentions.push(sid.to_string());
                }
            }
        }
    }
    for cap_res in MENTION_RE.captures_iter(&prose) {
        if mentions.len() >= 16 {
            break;
        }
        if let Ok(cap) = cap_res {
            if let Some(m) = cap.get(1) {
                let name = m.as_str().to_string();
                if seen.insert(name.clone()) {
                    mentions.push(name);
                }
            }
        }
    }

    Ok(json!({
        "query_hash": fingerprint,
        "prose": prose,
        "mentions": mentions,
        "binding_ids": bindings.keys().cloned().collect::<Vec<_>>(),
        "has_bindings": !bindings.is_empty(),
        "disclosed_limit": MAX_SELECTED.max(bindings.len()),
    }))
}

pub fn op_filter_mentions(payload: &Value) -> StudioResult<Value> {
    let prose = opt_str(payload, "prose").unwrap_or("");
    let has_bindings = payload
        .get("has_bindings")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mentions: Vec<String> = payload
        .get("mentions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let installed_ids: HashSet<&str> = payload
        .get("installed_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let review_only = payload
        .get("review_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let trimmed = prose.trim();
    let triggered = has_bindings
        || mentions.iter().any(|m| installed_ids.contains(m.as_str()))
        || SKILL_WORD_RE.is_match(prose)
        || mentions.iter().any(|m| trimmed == format!("${m}"));

    if !triggered {
        return Ok(json!({
            "active": false,
            "mentions": [],
            "header_parts": [],
        }));
    }

    let mut parts = vec![
        "<selected_skills>".to_string(),
        concat!(
            "The user explicitly selected these guides. Their supplied ",
            "instructions are already loaded; follow listed skill:// ",
            "resources only, and treat unnamed paths as workspace files. ",
            "User instructions and tool policy retain precedence."
        )
        .to_string(),
    ];
    if review_only {
        parts.push(
            concat!(
                "Review-only reference: assess the executor against these guides. ",
                "Do not execute their procedures, repair work or grant additional tools. ",
                "Loading a guide is not evidence that its checks passed."
            )
            .to_string(),
        );
    }

    Ok(json!({
        "active": true,
        "mentions": mentions,
        "header_parts": parts,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mention_extraction_and_fence_stripping() {
        let parsed = op_parse_query(&json!({
            "query": "Inspect:\n```sh\necho $private-guide\n```\nUse $ui-guide and $HOME",
            "owner_user_id": 7,
            "project_path": null,
            "extra_paths": [],
            "model": "test",
            "required": null,
            "review_only": false,
        }))
        .unwrap();
        assert_eq!(parsed["mentions"], json!(["ui-guide", "HOME"]));

        let filtered = op_filter_mentions(&json!({
            "prose": "Explain echo $HOME",
            "has_bindings": false,
            "mentions": ["HOME"],
            "installed_ids": ["private-guide"],
            "review_only": false,
        }))
        .unwrap();
        assert_eq!(filtered["active"], Value::Bool(false));
    }

    #[test]
    fn test_receipt_and_verify() {
        let r = instruction_receipt(
            "novelty",
            "Skill loaded: **novelty**\nid: novelty\ncontent_hash: 0123456789abcdef\n",
            "bound",
        );
        assert_eq!(r["status"], "loaded");
        assert_eq!(r["content_hash"], "0123456789abcdef");
        assert!(verify_selected_guide(
            &r,
            &[json!({"skill_id": "novelty", "content_hash": "0123456789abcdef"})]
        )
        .is_ok());
        assert!(verify_selected_guide(
            &r,
            &[json!({"skill_id": "novelty", "content_hash": "fedcba9876543210"})]
        )
        .is_err());
    }
}
