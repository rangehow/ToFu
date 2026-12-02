//! Pure snapshot-log v2 delta codec.
//!
//! Encodes a materialized FileHistory snapshot into either a full anchor or a
//! base-id-guarded delta, and reconstructs deltas for readers. Performs no I/O.

use serde_json::{Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const SNAPSHOT_STORAGE_VERSION: i64 = 2;
pub const SNAPSHOT_DELTA_ANCHOR_EVERY: i64 = 64;
pub const MIN_DELTA_SAVINGS_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq)]
pub struct MaterializedSnapshot {
    pub record: Value,
    pub snapshot_id: String,
    pub files: Map<String, Value>,
    pub delta_depth: i64,
}

/// Canonical compact UTF-8 JSON representation used by JSONL (no extra spaces,
/// non-ASCII preserved verbatim, insertion key order preserved).
pub fn compact_json_string(payload: &Value) -> CoreUtilsResult<String> {
    serde_json::to_string(payload)
        .map_err(|e| CoreUtilsError::value_error(format!("failed to serialize snapshot json: {e}")))
}

pub fn files_map(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

pub fn forward_delta(
    previous_files: &Map<String, Value>,
    current_files: &Map<String, Value>,
) -> Value {
    let mut changed = Map::new();
    for (path, version) in current_files {
        if previous_files.get(path) != Some(version) {
            changed.insert(path.clone(), version.clone());
        }
    }
    let removed: Vec<Value> = previous_files
        .keys()
        .filter(|path| !current_files.contains_key(*path))
        .map(|path| Value::String(path.clone()))
        .collect();
    let mut out = Map::with_capacity(2);
    out.insert("set".to_owned(), Value::Object(changed));
    out.insert("remove".to_owned(), Value::Array(removed));
    Value::Object(out)
}

/// Return `(stored_record, new_delta_depth)`.
pub fn encode_snapshot_record(
    record: &Value,
    previous_record: Option<&Value>,
    delta_depth: i64,
    anchor_every: i64,
    min_delta_savings: usize,
) -> CoreUtilsResult<(Value, i64)> {
    let Some(full_map) = record.as_object() else {
        return Err(CoreUtilsError::type_error(
            "snapshot record must be a JSON object",
        ));
    };
    let full_record = Value::Object(full_map.clone());
    let current_files = files_map(full_map.get("files"));
    let previous_obj = previous_record.and_then(Value::as_object);
    let previous_files = previous_obj.and_then(|obj| files_map(obj.get("files")));
    let previous_id = previous_obj
        .and_then(|obj| obj.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let (Some(cur_files), Some(prev_files), Some(prev_id)) =
        (current_files, previous_files, previous_id)
    else {
        return Ok((full_record, 0));
    };
    if delta_depth >= anchor_every - 1 {
        return Ok((full_record, 0));
    }

    let delta = forward_delta(prev_files, cur_files);
    let mut stored_map = Map::with_capacity(full_map.len() + 1);
    for (key, value) in full_map {
        if key != "files" {
            stored_map.insert(key.clone(), value.clone());
        }
    }
    stored_map.insert(
        "storageVersion".to_owned(),
        Value::from(SNAPSHOT_STORAGE_VERSION),
    );
    let mut files_delta = Map::with_capacity(3);
    files_delta.insert("baseId".to_owned(), Value::String(prev_id.to_owned()));
    if let Value::Object(delta_obj) = delta {
        for (k, v) in delta_obj {
            files_delta.insert(k, v);
        }
    }
    stored_map.insert("filesDelta".to_owned(), Value::Object(files_delta));
    let stored = Value::Object(stored_map);

    let stored_len = compact_json_string(&stored)?.len();
    let full_len = compact_json_string(&full_record)?.len();
    if stored_len + min_delta_savings >= full_len {
        return Ok((full_record, 0));
    }
    Ok((stored, delta_depth + 1))
}

/// Materialize one stored row, or return `None` for a broken/invalid row.
pub fn materialize_snapshot_record(
    stored_record: &Value,
    base_id: Option<&str>,
    base_files: Option<&Map<String, Value>>,
    delta_depth: i64,
) -> Option<MaterializedSnapshot> {
    let obj = stored_record.as_object()?;
    let snapshot_id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();

    if let Some(full_files) = files_map(obj.get("files")) {
        let files = full_files.clone();
        let mut materialized = obj.clone();
        materialized.insert("files".to_owned(), Value::Object(files.clone()));
        return Some(MaterializedSnapshot {
            record: Value::Object(materialized),
            snapshot_id,
            files,
            delta_depth: 0,
        });
    }

    if obj.get("storageVersion").and_then(Value::as_i64) != Some(SNAPSHOT_STORAGE_VERSION) {
        return None;
    }
    let delta = obj.get("filesDelta").and_then(Value::as_object)?;
    let base_files = base_files?;
    let delta_base_id = delta.get("baseId").and_then(Value::as_str)?;
    if Some(delta_base_id) != base_id {
        return None;
    }
    let changed = files_map(delta.get("set"))?;
    let removed_arr = delta.get("remove").and_then(Value::as_array)?;
    let mut removed_keys = Vec::with_capacity(removed_arr.len());
    for item in removed_arr {
        let path = item.as_str()?;
        if changed.contains_key(path) {
            return None;
        }
        removed_keys.push(path);
    }

    let mut files = base_files.clone();
    for (path, version) in changed {
        files.insert(path.clone(), version.clone());
    }
    for path in removed_keys {
        files.shift_remove(path);
    }

    let mut materialized = Map::with_capacity(obj.len());
    for (key, value) in obj {
        if key != "storageVersion" && key != "filesDelta" {
            materialized.insert(key.clone(), value.clone());
        }
    }
    materialized.insert("files".to_owned(), Value::Object(files.clone()));
    Some(MaterializedSnapshot {
        record: Value::Object(materialized),
        snapshot_id,
        files,
        delta_depth: delta_depth + 1,
    })
}

/// Encode the small patch that reconstructs the preceding file map.
pub fn build_reverse_files_delta(
    previous_files: Option<&Map<String, Value>>,
    current_files: &Map<String, Value>,
) -> Option<Value> {
    previous_files.map(|prev| forward_delta(current_files, prev))
}

/// Apply a cache delta to a copy of `files`; reject malformed input.
pub fn apply_files_delta(files: &Map<String, Value>, delta: &Value) -> Option<Map<String, Value>> {
    let delta_obj = delta.as_object()?;
    let changed = files_map(delta_obj.get("set"))?;
    let removed_arr = delta_obj.get("remove").and_then(Value::as_array)?;
    let mut removed_keys = Vec::with_capacity(removed_arr.len());
    for item in removed_arr {
        let path = item.as_str()?;
        if changed.contains_key(path) {
            return None;
        }
        removed_keys.push(path);
    }
    let mut restored = files.clone();
    for (path, version) in changed {
        restored.insert(path.clone(), version.clone());
    }
    for path in removed_keys {
        restored.shift_remove(path);
    }
    Some(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delta_encoding_saves_space_and_round_trips() {
        let mut files = Map::new();
        for i in 0..200 {
            files.insert(format!("src/mod_{i:04}.py"), json!(1));
        }
        let first = json!({"id": "snap-1", "files": files});
        let mut files2 = files.clone();
        files2.insert("src/mod_0005.py".to_owned(), json!(2));
        files2.shift_remove("src/mod_0001.py");
        let second = json!({"id": "snap-2", "files": files2});

        let (stored, depth) = encode_snapshot_record(
            &second,
            Some(&first),
            0,
            SNAPSHOT_DELTA_ANCHOR_EVERY,
            MIN_DELTA_SAVINGS_BYTES,
        )
        .unwrap();
        assert_eq!(depth, 1);
        assert_eq!(stored["storageVersion"], json!(2));
        assert!(stored.get("files").is_none());

        let m1 = materialize_snapshot_record(&first, None, None, 0).unwrap();
        let m2 = materialize_snapshot_record(
            &stored,
            Some(&m1.snapshot_id),
            Some(&m1.files),
            m1.delta_depth,
        )
        .unwrap();
        assert_eq!(m2.record, second);
        assert_eq!(m2.delta_depth, 1);
    }

    #[test]
    fn anchor_forced_at_max_depth() {
        let mut files = Map::new();
        for i in 0..200 {
            files.insert(format!("src/mod_{i:04}.py"), json!(1));
        }
        let first = json!({"id": "snap-1", "files": files});
        let second = json!({"id": "snap-2", "files": files});
        let (stored, depth) = encode_snapshot_record(
            &second,
            Some(&first),
            SNAPSHOT_DELTA_ANCHOR_EVERY - 1,
            SNAPSHOT_DELTA_ANCHOR_EVERY,
            MIN_DELTA_SAVINGS_BYTES,
        )
        .unwrap();
        assert_eq!(depth, 0);
        assert!(stored.get("files").is_some());
    }

    #[test]
    fn reverse_delta_reconstructs_previous() {
        let prev: Map<String, Value> =
            serde_json::from_value(json!({"a.py": 1, "b.py": 2})).unwrap();
        let cur: Map<String, Value> =
            serde_json::from_value(json!({"a.py": 3, "c.py": 1})).unwrap();
        let rev = build_reverse_files_delta(Some(&prev), &cur).unwrap();
        let restored = apply_files_delta(&cur, &rev).unwrap();
        assert_eq!(restored, prev);
    }

    #[test]
    fn conflicting_set_and_remove_rejected() {
        let base: Map<String, Value> = serde_json::from_value(json!({"a.py": 1})).unwrap();
        let bad = json!({"set": {"a.py": 2}, "remove": ["a.py"]});
        assert!(apply_files_delta(&base, &bad).is_none());
    }
}
