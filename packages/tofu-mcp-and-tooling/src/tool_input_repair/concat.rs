//! Detect concatenated real tool names (unique segmentation check).

use serde_json::{json, Value};

use crate::error::RpcResult;

const MAX_PARTS: usize = 4;
const MAX_SOLUTIONS: usize = 2;

pub fn split_concatenated_tool_name(name: &str, known: &[String]) -> Option<Vec<String>> {
    if name.is_empty() || known.is_empty() || known.iter().any(|k| k == name) {
        return None;
    }
    let candidates: Vec<&str> = known
        .iter()
        .map(String::as_str)
        .filter(|k| !k.is_empty() && name.contains(*k))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let mut solutions: Vec<Vec<String>> = Vec::new();
    let mut acc: Vec<String> = Vec::new();

    fn walk(
        rest: &str,
        candidates: &[&str],
        acc: &mut Vec<String>,
        solutions: &mut Vec<Vec<String>>,
    ) {
        if solutions.len() >= MAX_SOLUTIONS {
            return;
        }
        if rest.is_empty() {
            if acc.len() >= 2 {
                solutions.push(acc.clone());
            }
            return;
        }
        if acc.len() >= MAX_PARTS {
            return;
        }
        for &part in candidates {
            if let Some(tail) = rest.strip_prefix(part) {
                acc.push(part.to_owned());
                walk(tail, candidates, acc, solutions);
                acc.pop();
                if solutions.len() >= MAX_SOLUTIONS {
                    return;
                }
            }
        }
    }

    walk(name, &candidates, &mut acc, &mut solutions);
    if solutions.len() == 1 {
        Some(solutions.remove(0))
    } else {
        None
    }
}

pub fn op_split_concatenated_tool_name(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let known: Vec<String> = payload
        .get("known")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(match split_concatenated_tool_name(name, &known) {
        Some(parts) => json!(parts),
        None => Value::Null,
    })
}
