//! Condition-based retry evidence and conflict path parsing for durable delivery.
//!
//! Pure-Rust port of the pure functions in `lib/project_mod/delivery_retry.py`.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const MAX_CONFLICT_PATHS: usize = 64;
pub const MAX_CONFLICT_PATH_BYTES: usize = 4096;

fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonical_json(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

pub fn input_fingerprint(
    baseline: &Value,
    checkpoint: &Value,
    branch: &Value,
    source_tree: &Value,
    command: &Value,
    gate_options: &Value,
) -> String {
    let payload = json!({
        "baseline": baseline,
        "branch": branch,
        "checkpoint": checkpoint,
        "command": command,
        "gateOptions": gate_options,
        "sourceTree": source_tree,
    });
    let canonical = canonical_json(&payload);
    let encoded = serde_json::to_string(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn retry_evidence(
    condition: &str,
    fingerprint: &Value,
    baseline: &Value,
    checkpoint: &Value,
    source: &Value,
    paths: &[String],
) -> Value {
    let mut obj = Map::new();
    obj.insert("condition".into(), Value::String(condition.to_owned()));
    obj.insert("fingerprint".into(), fingerprint.clone());
    obj.insert("baselineSha".into(), baseline.clone());
    obj.insert("checkpointSha".into(), checkpoint.clone());
    obj.insert("sourceSha".into(), source.clone());
    if condition == "conflict_inputs_changed" {
        let mut selected: Vec<Value> = Vec::new();
        let mut encoded_bytes = 2usize;
        for path in paths {
            let size = serde_json::to_string(path).map_or(0, |s| s.len()) + 1;
            if selected.len() >= MAX_CONFLICT_PATHS
                || encoded_bytes + size > MAX_CONFLICT_PATH_BYTES
            {
                continue;
            }
            selected.push(Value::String(path.clone()));
            encoded_bytes += size;
        }
        obj.insert("conflictPaths".into(), Value::Array(selected.clone()));
        obj.insert("conflictPathCount".into(), json!(paths.len()));
        obj.insert(
            "conflictPathsTruncated".into(),
            Value::Bool(selected.len() < paths.len()),
        );
        obj.insert(
            "resolution".into(),
            Value::String("owned_repair_checkpoint_required".into()),
        );
    }
    Value::Object(obj)
}

pub fn conflicted_paths(unmerged_index: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for entry in unmerged_index.split('\0') {
        if let Some((_, path)) = entry.split_once('\t') {
            out.insert(path.to_owned());
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicted_paths_sorts_unique() {
        let idx = "100644 abc 1\tb.py\x00100644 def 2\tb.py\x00100644 ghi 1\ta.py\x00";
        assert_eq!(conflicted_paths(idx), vec!["a.py", "b.py"]);
    }
}
