//! Owner-scoped sidebar folder preset validation, view projection, and
//! mutation transforms (`lib/conversations/folders.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::text::strict_i64;

pub const MAX_ROOTS: usize = 32;
pub const MAX_PATH_LENGTH: usize = 512;

pub fn is_valid_folder_color(value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    if s.is_empty() {
        return true;
    }
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'#') || (bytes.len() != 4 && bytes.len() != 7) {
        return false;
    }
    bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

pub fn clean_project_paths(raw: &Value, field: &str) -> Result<Vec<String>, RpcError> {
    let Some(arr) = raw.as_array() else {
        return Err(RpcError::bad_request(
            format!("{field} must be an array"),
            Some(field.to_owned()),
        ));
    };
    if arr.len() > MAX_ROOTS {
        return Err(RpcError::bad_request(
            format!("{field} supports at most {MAX_ROOTS} directories"),
            Some(field.to_owned()),
        ));
    }
    let mut result = Vec::new();
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(RpcError::bad_request(
                format!("{field} entries must be strings"),
                Some(field.to_owned()),
            ));
        };
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.chars().count() > MAX_PATH_LENGTH || trimmed.contains('\0')
        {
            return Err(RpcError::bad_request(
                format!(
                    "{field} entries must be nonempty paths of at most {MAX_PATH_LENGTH} characters"
                ),
                Some(field.to_owned()),
            ));
        }
        let owned = trimmed.to_owned();
        if !result.contains(&owned) {
            result.push(owned);
        }
    }
    Ok(result)
}

pub fn validate_folder_updates(body: &Value, creating: bool) -> Result<Value, RpcError> {
    let Some(obj) = body.as_object() else {
        return Err(RpcError::bad_request(
            "Folder payload must be an object",
            None,
        ));
    };
    let mut result = Map::new();
    if creating || obj.contains_key("name") {
        let name = obj.get("name").and_then(Value::as_str);
        let trimmed = name.map(str::trim).unwrap_or("");
        if name.is_none() || trimmed.is_empty() || trimmed.chars().count() > 80 {
            return Err(RpcError::bad_request(
                "Folder name must contain 1–80 characters",
                Some("name".to_owned()),
            ));
        }
        result.insert("name".to_owned(), Value::String(trimmed.to_owned()));
    }
    if let Some(color) = obj.get("color") {
        if !is_valid_folder_color(color) {
            return Err(RpcError::bad_request(
                "Folder color must be empty or a #RGB or #RRGGBB hex color",
                Some("color".to_owned()),
            ));
        }
        result.insert("color".to_owned(), color.clone());
    }
    for field in ["order", "expectedRevision"] {
        if let Some(val) = obj.get(field) {
            match strict_i64(val) {
                Some(n) if n >= 0 => {
                    result.insert(field.to_owned(), Value::from(n));
                }
                _ => {
                    return Err(RpcError::bad_request(
                        format!("{field} must be a nonnegative integer"),
                        Some(field.to_owned()),
                    ));
                }
            }
        }
    }
    if let Some(collapsed) = obj.get("collapsed") {
        if !collapsed.is_boolean() {
            return Err(RpcError::bad_request(
                "collapsed must be a boolean",
                Some("collapsed".to_owned()),
            ));
        }
        result.insert("collapsed".to_owned(), collapsed.clone());
    }
    if let Some(pp) = obj.get("projectPaths") {
        let cleaned = clean_project_paths(pp, "projectPaths")?;
        if let Some(single) = obj.get("projectPath") {
            let expected = cleaned.first().map(String::as_str).unwrap_or("");
            if single.as_str() != Some(expected) {
                return Err(RpcError::bad_request(
                    "projectPath must match the primary projectPaths entry",
                    Some("projectPath".to_owned()),
                ));
            }
        }
        result.insert(
            "projectPaths".to_owned(),
            Value::Array(cleaned.into_iter().map(Value::String).collect()),
        );
    } else if let Some(single) = obj.get("projectPath") {
        let Some(s) = single.as_str() else {
            return Err(RpcError::bad_request(
                "projectPath must be a bounded string",
                Some("projectPath".to_owned()),
            ));
        };
        let trimmed = s.trim();
        if trimmed.chars().count() > MAX_PATH_LENGTH || s.contains('\0') {
            return Err(RpcError::bad_request(
                "projectPath must be a bounded string",
                Some("projectPath".to_owned()),
            ));
        }
        let arr = if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![Value::String(trimmed.to_owned())]
        };
        result.insert("projectPaths".to_owned(), Value::Array(arr));
    } else if creating {
        result.insert("projectPaths".to_owned(), Value::Array(Vec::new()));
    }
    if let Some(ro) = obj.get("readOnlyPaths") {
        let cleaned = clean_project_paths(ro, "readOnlyPaths")?;
        result.insert(
            "readOnlyPaths".to_owned(),
            Value::Array(cleaned.into_iter().map(Value::String).collect()),
        );
    } else if creating {
        result.insert("readOnlyPaths".to_owned(), Value::Array(Vec::new()));
    }
    Ok(Value::Object(result))
}

pub fn folder_view(row: &Value) -> Value {
    let mut obj = row.as_object().cloned().unwrap_or_default();
    let color = obj
        .get("color")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let valid_color = if is_valid_folder_color(&color) {
        color
    } else {
        Value::String(String::new())
    };
    obj.insert("color".to_owned(), valid_color);

    let raw_paths: Vec<Value> = match obj.get("projectPaths").and_then(Value::as_array) {
        Some(arr) => arr.clone(),
        None => match obj.get("projectPath") {
            Some(v) if crate::text::is_truthy(v) => vec![v.clone()],
            _ => Vec::new(),
        },
    };
    let mut deduped: Vec<Value> = Vec::new();
    for p in raw_paths {
        if !deduped.contains(&p) {
            deduped.push(p);
        }
    }
    let primary = deduped
        .first()
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let ro: Vec<Value> = obj
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|p| deduped.contains(p))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    obj.insert("projectPaths".to_owned(), Value::Array(deduped));
    obj.insert("projectPath".to_owned(), primary);
    obj.insert("readOnlyPaths".to_owned(), Value::Array(ro));
    if !obj.contains_key("revision") {
        obj.insert("revision".to_owned(), Value::from(0));
    }
    obj.remove("ownerUserId");
    Value::Object(obj)
}

fn row_owner(row: &Value, legacy_owner: i64) -> i64 {
    row.get("ownerUserId")
        .and_then(strict_i64)
        .unwrap_or(legacy_owner)
}

pub fn validate_rows(value: &Value) -> Result<&Vec<Value>, RpcError> {
    let Some(arr) = value.as_array() else {
        return Err(RpcError::new(
            "json_store_read_error",
            "Existing folder store is not a record array; refusing data loss",
        ));
    };
    if arr.iter().any(|r| !r.is_object()) {
        return Err(RpcError::new(
            "json_store_read_error",
            "Existing folder store is not a record array; refusing data loss",
        ));
    }
    Ok(arr)
}

pub fn folder_list_views(
    rows: &Value,
    owner: i64,
    legacy_owner: i64,
) -> Result<Vec<Value>, RpcError> {
    let arr = validate_rows(rows)?;
    Ok(arr
        .iter()
        .filter(|row| row_owner(row, legacy_owner) == owner)
        .map(folder_view)
        .collect())
}

pub fn folder_mutate_create(
    rows: &Value,
    owner: i64,
    legacy_owner: i64,
    fields: &Value,
    folder_id: &str,
    created_at_ms: i64,
) -> Result<Value, RpcError> {
    let arr = validate_rows(rows)?;
    let f = fields
        .as_object()
        .ok_or_else(|| RpcError::value("fields must be an object"))?;
    let paths = f
        .get("projectPaths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let readonly = f
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if readonly.iter().any(|p| !paths.contains(p)) {
        return Err(RpcError::bad_request(
            "readOnlyPaths must be a subset of projectPaths",
            Some("readOnlyPaths".to_owned()),
        ));
    }
    let order = arr
        .iter()
        .filter(|row| row_owner(row, legacy_owner) == owner)
        .count() as i64;
    let primary = paths
        .first()
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let created = json!({
        "id": folder_id,
        "name": f.get("name").cloned().unwrap_or(Value::String(String::new())),
        "color": f.get("color").cloned().unwrap_or(Value::String(String::new())),
        "collapsed": false,
        "order": order,
        "projectPaths": paths,
        "projectPath": primary,
        "readOnlyPaths": readonly,
        "revision": 1,
        "ownerUserId": owner,
        "createdAt": created_at_ms,
    });
    let mut next_rows = arr.clone();
    next_rows.push(created.clone());
    Ok(json!({
        "rows": next_rows,
        "view": folder_view(&created),
    }))
}

pub fn folder_mutate_update(
    rows: &Value,
    owner: i64,
    legacy_owner: i64,
    folder_id: &str,
    fields: &Value,
) -> Result<Value, RpcError> {
    let arr = validate_rows(rows)?;
    let f = fields
        .as_object()
        .ok_or_else(|| RpcError::value("fields must be an object"))?;
    let mut next_rows = arr.clone();
    let mut found_view = Value::Null;
    for row in &mut next_rows {
        if row.get("id").and_then(Value::as_str) != Some(folder_id)
            || row_owner(row, legacy_owner) != owner
        {
            continue;
        }
        let revision = row.get("revision").and_then(strict_i64).unwrap_or(0);
        if let Some(expected) = f.get("expectedRevision").and_then(strict_i64) {
            if expected != revision {
                return Err(RpcError::folder_conflict(
                    "Project settings changed elsewhere. Reload before saving again.",
                ));
            }
        }
        let view = folder_view(row);
        let paths = f
            .get("projectPaths")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                view.get("projectPaths")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            });
        let readonly = match f.get("readOnlyPaths").and_then(Value::as_array) {
            Some(ro) => ro.clone(),
            None => view
                .get("readOnlyPaths")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter(|p| paths.contains(p)).cloned().collect())
                .unwrap_or_default(),
        };
        if readonly.iter().any(|p| !paths.contains(p)) {
            return Err(RpcError::bad_request(
                "readOnlyPaths must be a subset of projectPaths",
                Some("readOnlyPaths".to_owned()),
            ));
        }
        let Some(row_obj) = row.as_object_mut() else {
            continue;
        };
        for (k, v) in f {
            if !matches!(
                k.as_str(),
                "expectedRevision" | "projectPaths" | "readOnlyPaths"
            ) {
                row_obj.insert(k.clone(), v.clone());
            }
        }
        let primary = paths
            .first()
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        row_obj.insert("ownerUserId".to_owned(), Value::from(owner));
        row_obj.insert("revision".to_owned(), Value::from(revision + 1));
        row_obj.insert("projectPaths".to_owned(), Value::Array(paths));
        row_obj.insert("projectPath".to_owned(), primary);
        row_obj.insert("readOnlyPaths".to_owned(), Value::Array(readonly));
        found_view = folder_view(row);
        break;
    }
    Ok(json!({
        "rows": next_rows,
        "view": found_view,
    }))
}

pub fn folder_mutate_delete(
    rows: &Value,
    owner: i64,
    legacy_owner: i64,
    folder_id: &str,
) -> Result<Value, RpcError> {
    let arr = validate_rows(rows)?;
    let mut kept = Vec::with_capacity(arr.len());
    let mut deleted = false;
    for row in arr {
        if row.get("id").and_then(Value::as_str) == Some(folder_id)
            && row_owner(row, legacy_owner) == owner
        {
            deleted = true;
        } else {
            kept.push(row.clone());
        }
    }
    Ok(json!({
        "rows": kept,
        "deleted": deleted,
    }))
}

pub fn folder_mutate_reorder(
    rows: &Value,
    owner: i64,
    legacy_owner: i64,
    folder_ids: &[String],
) -> Result<Value, RpcError> {
    let arr = validate_rows(rows)?;
    let mut ranks: HashMap<&str, usize> = HashMap::new();
    let mut seen = HashSet::new();
    let mut rank_idx = 0usize;
    for id in folder_ids {
        if seen.insert(id.as_str()) {
            ranks.insert(id.as_str(), rank_idx);
            rank_idx += 1;
        }
    }
    let rank_len = ranks.len();
    let mut next_rows = arr.clone();
    let mut owned_indices: Vec<usize> = next_rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row_owner(row, legacy_owner) == owner)
        .map(|(i, _)| i)
        .collect();
    owned_indices.sort_by_key(|&idx| {
        let row = &next_rows[idx];
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        let rank = ranks.get(id).copied().unwrap_or(rank_len);
        let order = row.get("order").and_then(strict_i64).unwrap_or(0);
        (rank, order)
    });
    for (new_order, idx) in owned_indices.into_iter().enumerate() {
        if let Some(obj) = next_rows[idx].as_object_mut() {
            obj.insert("order".to_owned(), Value::from(new_order as i64));
            obj.insert("ownerUserId".to_owned(), Value::from(owner));
        }
    }
    Ok(Value::Array(next_rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_and_updates_validate_correctly() {
        assert!(is_valid_folder_color(&json!("")));
        assert!(is_valid_folder_color(&json!("#abc")));
        assert!(is_valid_folder_color(&json!("#00ffAA")));
        assert!(!is_valid_folder_color(&json!("red")));
        assert!(!is_valid_folder_color(&json!("#1234")));

        let res = validate_folder_updates(
            &json!({"name": "  Work ", "color": "#123", "projectPaths": ["/a", "/a", "/b"]}),
            true,
        )
        .unwrap();
        assert_eq!(res["name"], "Work");
        assert_eq!(res["projectPaths"], json!(["/a", "/b"]));
    }
}
