//! Worker verdict ledger transforms for evidence-driven lesson trust.
//!
//! Pure-Rust owner replacing pure logic in `lib/memory/verification.py`.

use serde_json::{json, Map, Value};

use crate::contracts::{
    normalize_memory_verdict, validate_memory_id, ContractError, MEMORY_VERIFIED_BY_ACCEPTED_RESULT,
};
use crate::frontmatter::value_to_py_str;
use crate::storage::{is_active_lesson, now_iso_utc};

#[allow(clippy::too_many_arguments)]
pub fn prepare_verdict_entry(
    memory_id: &Value,
    verdict: &Value,
    lesson: Option<&Map<String, Value>>,
    project_path: Option<&str>,
    extra_paths: &[String],
    conversation_id: &str,
    turn_id: &str,
) -> Result<Map<String, Value>, ContractError> {
    let norm_verdict = normalize_memory_verdict(verdict)?;
    let mem_id = validate_memory_id(memory_id, "memory_id")?;
    if conversation_id.is_empty() || turn_id.is_empty() {
        return Err(ContractError::bad_request(
            "A verdict needs the recording Turn",
            "verdict",
        ));
    }
    let Some(lesson) = lesson else {
        return Err(ContractError::bad_request(
            format!(
                "No lesson has id {}",
                crate::contracts::py_repr_str(&mem_id)
            ),
            "memory_id",
        ));
    };
    if lesson.get("is_package") == Some(&Value::Bool(true)) {
        return Err(ContractError::bad_request(
            format!(
                "No lesson has id {}",
                crate::contracts::py_repr_str(&mem_id)
            ),
            "memory_id",
        ));
    }
    if !is_active_lesson(lesson) {
        let status = lesson.get("status").and_then(Value::as_str).unwrap_or("");
        return Err(ContractError::bad_request(
            format!(
                "Lesson {} is {status}; only an active lesson can be verified or disproved",
                crate::contracts::py_repr_str(&mem_id)
            ),
            "memory_id",
        ));
    }
    if lesson
        .get("provenance")
        .and_then(Value::as_object)
        .and_then(|p| p.get("turn_id"))
        .and_then(Value::as_str)
        == Some(turn_id)
    {
        return Err(ContractError::bad_request(
            "A Turn cannot verify a lesson it wrote itself",
            "memory_id",
        ));
    }
    let mut entry = Map::new();
    entry.insert("memory_id".into(), Value::String(mem_id));
    for (k, v) in norm_verdict {
        entry.insert(k, v);
    }
    entry.insert("at".into(), Value::String(now_iso_utc()));
    entry.insert(
        "project_path".into(),
        Value::String(project_path.unwrap_or("").to_string()),
    );
    entry.insert(
        "extra_paths".into(),
        Value::Array(extra_paths.iter().cloned().map(Value::String).collect()),
    );
    Ok(entry)
}

pub fn add_verdict_to_ledger(
    ledger: Option<&Map<String, Value>>,
    turn_id: &str,
    entry: &Map<String, Value>,
) -> Map<String, Value> {
    let mut next = ledger.cloned().unwrap_or_default();
    let mem_id = entry.get("memory_id").and_then(Value::as_str).unwrap_or("");
    let mut rows: Vec<Value> = next
        .get(turn_id)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("memory_id").and_then(Value::as_str) != Some(mem_id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    rows.push(Value::Object(entry.clone()));
    next.insert(turn_id.to_string(), Value::Array(rows));
    next
}

pub fn build_accepted_verification(
    conversation_id: &str,
    turn_id: &str,
    evidence: &str,
    accepted_by: &Map<String, Value>,
) -> Map<String, Value> {
    let accepted_str = ["actor", "conversation_id", "assignment_id"]
        .iter()
        .map(|&k| {
            accepted_by
                .get(k)
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
                .map(value_to_py_str)
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(":");
    let mut out = Map::new();
    out.insert("by".into(), json!(MEMORY_VERIFIED_BY_ACCEPTED_RESULT));
    out.insert("conversation_id".into(), json!(conversation_id));
    out.insert("turn_id".into(), json!(turn_id));
    out.insert("evidence".into(), json!(evidence));
    out.insert("at".into(), json!(now_iso_utc()));
    out.insert("accepted_by".into(), json!(accepted_str));
    out
}
