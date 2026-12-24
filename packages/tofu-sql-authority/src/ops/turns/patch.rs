//! Private port of `packages/tofu-core-utils/src/turn_projection.rs`: revision patches
//! (`build_projection_patch`, `apply_projection_patch`,
//! `is_text_projection_patch`).

use serde_json::{json, Map, Value};

use crate::codec::py_eq;

pub const PROJECTION_PATCH_VERSION: i64 = 1;

/// `ProjectionPatchError`: callers map it to their own storage error.
#[derive(Debug)]
pub struct PatchError;

fn path_value(path: &[Value]) -> Value {
    Value::Array(path.to_vec())
}

fn diff_value(before: &Value, after: &Value, path: &mut Vec<Value>, operations: &mut Vec<Value>) {
    if py_eq(before, after) {
        return;
    }
    match (before, after) {
        (Value::String(old), Value::String(new)) => {
            if new.starts_with(old.as_str()) {
                let suffix = &new[old.len()..];
                if !suffix.is_empty() {
                    operations.push(json!({"op": "append_text", "path": path_value(path), "value": suffix}));
                }
                return;
            }
            operations.push(json!({"op": "set", "path": path_value(path), "value": new}));
        }
        (Value::Object(old), Value::Object(new)) => {
            let mut removed: Vec<&String> = old.keys().filter(|key| !new.contains_key(*key)).collect();
            removed.sort();
            for key in removed {
                let mut child = path.clone();
                child.push(Value::String(key.clone()));
                operations.push(json!({"op": "remove", "path": child}));
            }
            let mut added: Vec<&String> = new.keys().filter(|key| !old.contains_key(*key)).collect();
            added.sort();
            for key in added {
                let mut child = path.clone();
                child.push(Value::String(key.clone()));
                operations.push(json!({"op": "set", "path": child, "value": new[key.as_str()]}));
            }
            let mut shared: Vec<&String> = old.keys().filter(|key| new.contains_key(*key)).collect();
            shared.sort();
            for key in shared {
                path.push(Value::String(key.clone()));
                diff_value(&old[key.as_str()], &new[key.as_str()], path, operations);
                path.pop();
            }
        }
        (Value::Array(old), Value::Array(new)) => {
            let (start, evicted) = evicted_run(old, new);
            if evicted == 0 {
                let shared = old.len().min(new.len());
                for index in start..shared {
                    path.push(Value::from(index as i64));
                    diff_value(&old[index], &new[index], path, operations);
                    path.pop();
                }
                if new.len() < old.len() {
                    operations.push(json!({"op": "truncate", "path": path_value(path), "length": new.len()}));
                } else if new.len() > old.len() {
                    operations.push(json!({
                        "op": "append",
                        "path": path_value(path),
                        "value": Value::Array(new[old.len()..].to_vec()),
                    }));
                }
                return;
            }
            for _ in 0..evicted {
                let mut child = path.clone();
                child.push(Value::from(start as i64));
                operations.push(json!({"op": "remove", "path": child}));
            }
            let remaining = old.len() - evicted;
            let shared = remaining.min(new.len());
            for index in start..shared {
                path.push(Value::from(index as i64));
                diff_value(&old[index + evicted], &new[index], path, operations);
                path.pop();
            }
            if new.len() < remaining {
                operations.push(json!({"op": "truncate", "path": path_value(path), "length": new.len()}));
            } else if new.len() > remaining {
                operations.push(json!({
                    "op": "append",
                    "path": path_value(path),
                    "value": Value::Array(new[remaining..].to_vec()),
                }));
            }
        }
        _ => operations.push(json!({"op": "set", "path": path_value(path), "value": after})),
    }
}

fn unaligned_items(before: &[Value], after: &[Value], offset: usize) -> usize {
    let overlap = (before.len() - offset).min(after.len());
    let changed = (0..overlap).filter(|index| !py_eq(&before[offset + index], &after[*index])).count();
    changed + after.len() - overlap
}

fn evicted_run(before: &[Value], after: &[Value]) -> (usize, usize) {
    let shared = before.len().min(after.len());
    let start = (0..shared).find(|index| !py_eq(&before[*index], &after[*index])).unwrap_or(shared);
    if start == shared {
        return (start, 0);
    }
    let evicted = (1..before.len() - start).find(|offset| py_eq(&before[start + offset], &after[start])).unwrap_or(0);
    if evicted == 0 {
        return (start, 0);
    }
    let (before, after) = (&before[start..], &after[start..]);
    let shifted = evicted + unaligned_items(before, after, evicted);
    (start, if shifted < unaligned_items(before, after, 0) { evicted } else { 0 })
}

/// `build_projection_patch(before, after, base_revision=, target_revision=)`.
pub fn build_projection_patch(before: &Value, after: &Value, base_revision: i64, target_revision: i64) -> Value {
    let empty = Value::Object(Map::new());
    let previous = if before.is_object() { before } else { &empty };
    let current = if after.is_object() { after } else { &empty };
    let mut operations = Vec::new();
    diff_value(previous, current, &mut Vec::new(), &mut operations);
    json!({
        "version": PROJECTION_PATCH_VERSION,
        "baseRevision": base_revision,
        "targetRevision": target_revision,
        "operations": operations,
    })
}

fn strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

fn update_at_path_mut<F>(value: &mut Value, path: &[Value], update: F) -> Result<(), PatchError>
where
    F: FnOnce(&mut Value) -> Result<(), PatchError>,
{
    let mut current = value;
    for part in path {
        match current {
            Value::Array(items) => {
                let index = match strict_int(part) {
                    Some(index) if index >= 0 && (index as usize) < items.len() => index as usize,
                    _ => return Err(PatchError),
                };
                current = &mut items[index];
            }
            Value::Object(map) => {
                let Value::String(key) = part else { return Err(PatchError) };
                if !map.contains_key(key) {
                    map.insert(key.clone(), Value::Null);
                }
                current = map.get_mut(key).expect("key was just verified or inserted");
            }
            _ => return Err(PatchError),
        }
    }
    update(current)
}

fn remove_at_path_mut(value: &mut Value, path: &[Value]) -> Result<(), PatchError> {
    let Some((leaf, parent)) = path.split_last() else { return Err(PatchError) };
    update_at_path_mut(value, parent, |container| match container {
        Value::Array(items) => {
            let index = match strict_int(leaf) {
                Some(index) if index >= 0 && (index as usize) < items.len() => index as usize,
                _ => return Err(PatchError),
            };
            items.remove(index);
            Ok(())
        }
        Value::Object(map) => {
            let Value::String(key) = leaf else { return Err(PatchError) };
            map.shift_remove(key);
            Ok(())
        }
        _ => Err(PatchError),
    })
}

/// In-place variant of [`apply_projection_patch`]: mutates an owned projection
/// directly along each operation path in O(depth) instead of cloning the root
/// map and intermediate arrays on every patch op (O(Ops * TurnSize) -> O(Ops)).
/// Note: on error the consumed value is dropped; callers keeping a fallback
/// copy should clone before calling or use [`apply_projection_patch`].
pub fn apply_projection_patch_owned(projection: Value, raw_patch: &Value) -> Result<Value, PatchError> {
    let Value::Object(patch) = raw_patch else { return Err(PatchError) };
    let version = patch.get("version").and_then(strict_int);
    let Some(Value::Array(operations)) = patch.get("operations") else { return Err(PatchError) };
    if version != Some(PROJECTION_PATCH_VERSION) {
        return Err(PatchError);
    }
    let mut next = match projection {
        Value::Object(map) => Value::Object(map),
        _ => Value::Object(Map::new()),
    };
    for raw_operation in operations {
        let Value::Object(operation) = raw_operation else { return Err(PatchError) };
        let Some(Value::Array(path)) = operation.get("path") else { return Err(PatchError) };
        if !path.iter().all(|part| part.is_string() || strict_int(part).is_some_and(|value| value >= 0)) {
            return Err(PatchError);
        }
        let op = operation.get("op").and_then(Value::as_str);
        match op {
            Some("set") => {
                let value = operation.get("value").cloned().unwrap_or(Value::Null);
                update_at_path_mut(&mut next, path, move |slot| {
                    *slot = value;
                    Ok(())
                })?;
            }
            Some("remove") => remove_at_path_mut(&mut next, path)?,
            Some("append_text") => {
                let Some(Value::String(suffix)) = operation.get("value") else { return Err(PatchError) };
                update_at_path_mut(&mut next, path, |current| match current {
                    Value::String(text) => {
                        text.push_str(suffix);
                        Ok(())
                    }
                    _ => Err(PatchError),
                })?;
            }
            Some("append") => {
                let Some(Value::Array(extra)) = operation.get("value") else { return Err(PatchError) };
                update_at_path_mut(&mut next, path, |current| match current {
                    Value::Array(items) => {
                        items.extend(extra.iter().cloned());
                        Ok(())
                    }
                    _ => Err(PatchError),
                })?;
            }
            Some("truncate") => {
                let length = match operation.get("length").and_then(strict_int) {
                    Some(length) if length >= 0 => length as usize,
                    _ => return Err(PatchError),
                };
                update_at_path_mut(&mut next, path, |current| match current {
                    Value::Array(items) if length <= items.len() => {
                        items.truncate(length);
                        Ok(())
                    }
                    _ => Err(PatchError),
                })?;
            }
            _ => return Err(PatchError),
        }
    }
    if !next.is_object() {
        return Err(PatchError);
    }
    Ok(next)
}

/// `apply_projection_patch(projection, raw_patch)`.
#[cfg(test)]
pub fn apply_projection_patch(projection: &Value, raw_patch: &Value) -> Result<Value, PatchError> {
    let owned = match projection {
        Value::Object(map) => Value::Object(map.clone()),
        _ => Value::Object(Map::new()),
    };
    apply_projection_patch_owned(owned, raw_patch)
}

/// `is_text_projection_patch(patch)`.
pub fn is_text_projection_patch(patch: &Value) -> bool {
    let Value::Object(patch) = patch else { return false };
    if patch.get("version").and_then(strict_int) != Some(PROJECTION_PATCH_VERSION) {
        return false;
    }
    let Some(Value::Array(operations)) = patch.get("operations") else { return false };
    if operations.len() > 2 {
        return false;
    }
    let mut fields: Vec<&str> = Vec::new();
    for operation in operations {
        let Value::Object(operation) = operation else { return false };
        let Some(Value::Array(path)) = operation.get("path") else { return false };
        if path.len() != 1 {
            return false;
        }
        let Some(field) = path[0].as_str() else { return false };
        if !matches!(field, "content" | "thinking")
            || fields.contains(&field)
            || !matches!(operation.get("op").and_then(Value::as_str), Some("set" | "append_text"))
            || !operation.get("value").is_some_and(Value::is_string)
        {
            return false;
        }
        fields.push(field);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_round_trip_with_appends_and_evictions() {
        let before = json!({"content": "ab", "rows": [1, 2, 3, 4], "gone": 1, "x": {"y": [1]}});
        let after = json!({"content": "abc", "rows": [2, 3, 4, 5], "x": {"y": [1, 2]}, "new": true});
        let patch = build_projection_patch(&before, &after, 1, 2);
        let ops = patch["operations"].as_array().unwrap();
        assert_eq!(ops[0], json!({"op": "remove", "path": ["gone"]}));
        assert!(ops.iter().any(|op| op == &json!({"op": "remove", "path": ["rows", 0]})));
        let applied = apply_projection_patch(&before, &patch).unwrap();
        assert!(py_eq(&applied, &after));
        let applied_owned = apply_projection_patch_owned(before.clone(), &patch).unwrap();
        assert!(py_eq(&applied_owned, &after));
    }

    #[test]
    fn in_place_patch_matches_cloning_patch_over_many_rounds_and_text_appends() {
        let mut base = json!({
            "content": "start",
            "thinking": "plan",
            "toolRounds": (0..64).map(|i| json!({
                "roundNum": i,
                "toolCallId": format!("call-{i}"),
                "toolName": "read_file",
                "toolContent": "x".repeat(4096),
                "status": "done"
            })).collect::<Vec<_>>(),
            "segments": (0..64).map(|i| json!({
                "type": "tool_use",
                "blockId": format!("tool:call-{i}"),
                "id": format!("call-{i}"),
                "name": "read_file",
                "input": {"path": format!("file_{i}.rs")}
            })).collect::<Vec<_>>(),
        });
        for step in 0..32_i64 {
            let patch = json!({
                "version": 1,
                "baseRevision": step,
                "targetRevision": step + 1,
                "operations": [
                    {"op": "append_text", "path": ["content"], "value": " chunk"},
                    {"op": "set", "path": ["toolRounds", 63, "status"], "value": format!("step-{step}")},
                    {"op": "append", "path": ["segments"], "value": [{"type": "text", "blockId": format!("t:{step}"), "text": "ok"}]},
                ]
            });
            let cloned_out = apply_projection_patch(&base, &patch).unwrap();
            let owned_out = apply_projection_patch_owned(base, &patch).unwrap();
            assert!(py_eq(&owned_out, &cloned_out));
            base = owned_out;
        }
        assert_eq!(base["segments"].as_array().unwrap().len(), 96);
        assert_eq!(base["toolRounds"][63]["status"], "step-31");
    }
}
